//! Thin QuickJS sandbox runtime shared by workspace JavaScript and prompt template evaluators.

pub mod js_regex;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use js_regex::{DEFAULT_JS_REGEX_TIMEOUT, QuickJsRegexFallback};
pub use rquickjs;
use rquickjs::{Coerced, Context, Ctx, FromJs, Runtime};
use tokio::sync::{Semaphore, SemaphorePermit, watch};
use tt_domain::errors::DomainError;

/// Unified 32 MiB QuickJS heap hard limit across all sandbox consumers.
pub const DEFAULT_MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
/// Unified 256 KiB QuickJS call-stack hard limit across all sandbox consumers.
pub const DEFAULT_MAX_STACK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxLimits {
    pub memory_limit: usize,
    pub max_stack_size: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            memory_limit: DEFAULT_MEMORY_LIMIT_BYTES,
            max_stack_size: DEFAULT_MAX_STACK_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterruptReason {
    Timeout(Duration),
    Cancelled,
    External(String),
}

impl InterruptReason {
    pub fn into_message(self) -> String {
        match self {
            Self::Timeout(limit) => {
                format!(
                    "JavaScript execution timed out after {} ms",
                    limit.as_millis()
                )
            }
            Self::Cancelled => "JavaScript execution cancelled".to_string(),
            Self::External(message) => message,
        }
    }
}

type ExternalCheck = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

#[derive(Default)]
pub struct SandboxInterrupt {
    deadline: Option<(Instant, Duration)>,
    cancel: Option<watch::Receiver<bool>>,
    external_check: Option<ExternalCheck>,
}

impl SandboxInterrupt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.deadline = Some((Instant::now() + timeout, timeout));
        self
    }

    pub fn with_deadline(mut self, deadline: Instant, timeout: Duration) -> Self {
        self.deadline = Some((deadline, timeout));
        self
    }

    pub fn with_cancel(mut self, cancel: watch::Receiver<bool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn with_external_check<F>(mut self, check: F) -> Self
    where
        F: Fn() -> Result<(), String> + Send + Sync + 'static,
    {
        self.external_check = Some(Box::new(check));
        self
    }
}

#[derive(Clone, Default)]
pub struct SandboxInterruptGuard {
    reason: Arc<Mutex<Option<InterruptReason>>>,
}

impl SandboxInterruptGuard {
    pub fn reason(&self) -> Option<InterruptReason> {
        self.reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn record(&self, reason: InterruptReason) {
        let mut slot = self
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some(reason);
        }
    }
}

pub struct QuickJsSandbox {
    runtime: Runtime,
    interrupt: SandboxInterruptGuard,
}

impl QuickJsSandbox {
    pub fn new(limits: SandboxLimits, interrupt: SandboxInterrupt) -> Result<Self, DomainError> {
        let runtime = Runtime::new().map_err(init_error)?;
        runtime.set_memory_limit(limits.memory_limit);
        runtime.set_max_stack_size(limits.max_stack_size);

        let guard = SandboxInterruptGuard::default();
        let has_checks = interrupt.deadline.is_some()
            || interrupt.cancel.is_some()
            || interrupt.external_check.is_some();
        if has_checks {
            let guard_for_handler = guard.clone();
            let deadline = interrupt.deadline;
            let cancel = interrupt.cancel;
            let external_check = interrupt.external_check;
            runtime.set_interrupt_handler(Some(Box::new(move || {
                if let Some(ref cancel_rx) = cancel
                    && *cancel_rx.borrow()
                {
                    guard_for_handler.record(InterruptReason::Cancelled);
                    return true;
                }
                if let Some((until, limit)) = deadline
                    && Instant::now() >= until
                {
                    guard_for_handler.record(InterruptReason::Timeout(limit));
                    return true;
                }
                if let Some(ref check) = external_check
                    && let Err(message) = check()
                {
                    guard_for_handler.record(InterruptReason::External(message));
                    return true;
                }
                false
            })));
        }

        Ok(Self {
            runtime,
            interrupt: guard,
        })
    }

    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    pub fn new_full_context(&self) -> Result<Context, DomainError> {
        Context::full(&self.runtime).map_err(init_error)
    }

    pub fn interrupt_reason(&self) -> Option<InterruptReason> {
        self.interrupt.reason()
    }
}

pub struct QuickJsConcurrencyPool {
    semaphore: Semaphore,
}

impl QuickJsConcurrencyPool {
    pub const fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Semaphore::const_new(max_concurrent),
        }
    }

    pub async fn acquire(&self) -> Result<SemaphorePermit<'_>, DomainError> {
        self.semaphore.acquire().await.map_err(|error| {
            DomainError::InternalError(format!("JavaScript execution queue closed: {error}"))
        })
    }
}

pub fn init_error(error: rquickjs::Error) -> DomainError {
    DomainError::InternalError(format!("Cannot initialize JavaScript runtime: {error}"))
}

pub fn format_exception(ctx: &Ctx<'_>, error: &rquickjs::Error) -> String {
    if matches!(error, rquickjs::Error::WouldBlock) {
        return "The awaited Promise is still pending, but no work remains to resolve it.".into();
    }
    if !matches!(error, rquickjs::Error::Exception) {
        return error.to_string();
    }
    let thrown = ctx.catch();
    let message = Coerced::<String>::from_js(ctx, thrown.clone())
        .map(|value| value.0)
        .unwrap_or_else(|_| "JavaScript threw a value that cannot be rendered.".into());
    let stack = thrown
        .as_object()
        .and_then(|object| object.get::<_, String>("stack").ok());
    match stack {
        Some(stack) if !stack.trim().is_empty() => format!("{message}\n{stack}"),
        _ => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_timeout_interrupt_and_reports_reason() {
        let sandbox = QuickJsSandbox::new(
            SandboxLimits::default(),
            SandboxInterrupt::new().with_timeout(Duration::from_millis(25)),
        )
        .expect("sandbox");
        let context = sandbox.new_full_context().expect("context");
        let outcome: Result<(), rquickjs::Error> =
            context.with(|ctx| ctx.eval::<(), _>("while (true) {}"));
        assert!(outcome.is_err());
        assert!(matches!(
            sandbox.interrupt_reason(),
            Some(InterruptReason::Timeout(_))
        ));
    }

    #[test]
    fn enforces_cancellation_watch_channel() {
        let (tx, rx) = watch::channel(true);
        let _keep = tx;
        let sandbox = QuickJsSandbox::new(
            SandboxLimits::default(),
            SandboxInterrupt::new().with_cancel(rx),
        )
        .expect("sandbox");
        let context = sandbox.new_full_context().expect("context");
        let outcome: Result<(), rquickjs::Error> = context
            .with(|ctx| ctx.eval::<(), _>("let x = 0; for (let i = 0; i < 1e7; i++) x += i;"));
        assert!(outcome.is_err());
        assert_eq!(sandbox.interrupt_reason(), Some(InterruptReason::Cancelled));
    }

    #[test]
    fn formats_thrown_exceptions_with_stack() {
        let sandbox = QuickJsSandbox::new(SandboxLimits::default(), SandboxInterrupt::new())
            .expect("sandbox");
        let context = sandbox.new_full_context().expect("context");
        let message = context.with(|ctx| {
            let err = ctx
                .eval::<(), _>("function boom() { throw new Error('kaboom'); } boom();")
                .expect_err("must throw");
            format_exception(&ctx, &err)
        });
        assert!(message.contains("kaboom"), "message: {message}");
        assert!(message.contains("boom"), "message: {message}");
    }

    #[test]
    fn enforces_memory_limit_with_clean_oom_error() {
        let limits = SandboxLimits {
            memory_limit: 2 * 1024 * 1024,
            max_stack_size: DEFAULT_MAX_STACK_BYTES,
        };
        let sandbox = QuickJsSandbox::new(limits, SandboxInterrupt::new()).expect("sandbox");
        let context = sandbox.new_full_context().expect("context");

        let within_limit: usize = context
            .with(|ctx| ctx.eval("new Uint8Array(64 * 1024).length"))
            .expect("allocation within limit must succeed");
        assert_eq!(within_limit, 64 * 1024);

        let message = context.with(|ctx| {
            let err = ctx
                .eval::<usize, _>("new Uint8Array(4 * 1024 * 1024).length")
                .expect_err("allocation exceeding memory_limit must fail");
            format_exception(&ctx, &err)
        });
        assert!(sandbox.interrupt_reason().is_none());
        assert!(
            message.to_ascii_lowercase().contains("memory"),
            "expected OOM error message, got: {message}"
        );
    }

    #[test]
    fn enforces_stack_overflow_protection_for_default_and_custom_limits() {
        assert_eq!(SandboxLimits::default().max_stack_size, 256 * 1024);

        // Default 256 KiB stack limit stops unbounded recursion cleanly without crashing.
        let default_sandbox =
            QuickJsSandbox::new(SandboxLimits::default(), SandboxInterrupt::new())
                .expect("sandbox");
        let default_ctx = default_sandbox.new_full_context().expect("context");
        let overflow_message = default_ctx.with(|ctx| {
            let err = ctx
                .eval::<(), _>("function boom(n) { return boom(n + 1) + 1; } boom(0);")
                .expect_err("unbounded recursion must overflow stack");
            format_exception(&ctx, &err)
        });
        assert!(
            overflow_message.contains("Maximum call stack size exceeded"),
            "message: {overflow_message}"
        );

        // Verify custom max_stack_size is actually applied to the runtime regardless of
        // debug/release frame sizes: a 64 KiB stack must overflow strictly shallower than
        // the default 256 KiB stack.
        let measure_script = r#"
            let maxDepth = 0;
            function measure(n) {
                maxDepth = n;
                return measure(n + 1);
            }
            try {
                measure(0);
            } catch (e) {
                if (!(e instanceof RangeError)) throw e;
            }
            maxDepth
        "#;
        let default_depth: usize = default_ctx
            .with(|ctx| ctx.eval(measure_script))
            .expect("measure under default 256 KiB stack");

        let tight_sandbox = QuickJsSandbox::new(
            SandboxLimits {
                max_stack_size: 64 * 1024,
                ..SandboxLimits::default()
            },
            SandboxInterrupt::new(),
        )
        .expect("tight sandbox");
        let tight_ctx = tight_sandbox.new_full_context().expect("tight context");
        let tight_depth: usize = tight_ctx
            .with(|ctx| ctx.eval(measure_script))
            .expect("measure under tight 64 KiB stack");

        assert!(
            tight_depth < default_depth,
            "64 KiB stack ({tight_depth}) should overflow shallower than 256 KiB stack ({default_depth})"
        );
    }

    #[test]
    fn enforces_external_check_and_deadline_interrupts() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let checks = Arc::new(AtomicUsize::new(0));
        let checks_for_cb = Arc::clone(&checks);
        let sandbox = QuickJsSandbox::new(
            SandboxLimits::default(),
            SandboxInterrupt::new().with_external_check(move || {
                if checks_for_cb.fetch_add(1, Ordering::Relaxed) >= 2 {
                    Err("budget exhausted".to_string())
                } else {
                    Ok(())
                }
            }),
        )
        .expect("sandbox");
        let context = sandbox.new_full_context().expect("context");
        let outcome: Result<(), rquickjs::Error> =
            context.with(|ctx| ctx.eval("let x = 0; while (true) { x++; }"));
        assert!(outcome.is_err());
        assert!(checks.load(Ordering::Relaxed) >= 3);
        assert_eq!(
            sandbox.interrupt_reason(),
            Some(InterruptReason::External("budget exhausted".to_string()))
        );
        assert_eq!(
            sandbox.interrupt_reason().unwrap().into_message(),
            "budget exhausted"
        );

        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let deadline_sandbox = QuickJsSandbox::new(
            SandboxLimits::default(),
            SandboxInterrupt::new().with_deadline(past, Duration::from_millis(42)),
        )
        .expect("deadline sandbox");
        let deadline_ctx = deadline_sandbox.new_full_context().expect("context");
        let outcome: Result<(), rquickjs::Error> =
            deadline_ctx.with(|ctx| ctx.eval("while (true) {}"));
        assert!(outcome.is_err());
        assert_eq!(
            deadline_sandbox.interrupt_reason(),
            Some(InterruptReason::Timeout(Duration::from_millis(42)))
        );
        assert_eq!(
            deadline_sandbox.interrupt_reason().unwrap().into_message(),
            "JavaScript execution timed out after 42 ms"
        );
    }

    #[test]
    fn enforces_interrupt_precedence_cancelled_over_timeout_over_external() {
        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let future = Instant::now() + Duration::from_secs(60);

        // Cancelled wins over Timeout and External.
        let (tx_cancelled, rx_cancelled) = watch::channel(true);
        let _keep1 = tx_cancelled;
        let sandbox_cancelled = QuickJsSandbox::new(
            SandboxLimits::default(),
            SandboxInterrupt::new()
                .with_cancel(rx_cancelled)
                .with_deadline(past, Duration::from_millis(77))
                .with_external_check(|| Err("external failure".to_string())),
        )
        .expect("sandbox");
        let ctx_cancelled = sandbox_cancelled.new_full_context().expect("context");
        let _ = ctx_cancelled.with(|ctx| ctx.eval::<(), _>("while (true) {}"));
        assert_eq!(
            sandbox_cancelled.interrupt_reason(),
            Some(InterruptReason::Cancelled)
        );

        // Timeout wins over External when not cancelled.
        let (tx_open, rx_open) = watch::channel(false);
        let _keep2 = tx_open;
        let sandbox_timeout = QuickJsSandbox::new(
            SandboxLimits::default(),
            SandboxInterrupt::new()
                .with_cancel(rx_open)
                .with_deadline(past, Duration::from_millis(77))
                .with_external_check(|| Err("external failure".to_string())),
        )
        .expect("sandbox");
        let ctx_timeout = sandbox_timeout.new_full_context().expect("context");
        let _ = ctx_timeout.with(|ctx| ctx.eval::<(), _>("while (true) {}"));
        assert_eq!(
            sandbox_timeout.interrupt_reason(),
            Some(InterruptReason::Timeout(Duration::from_millis(77)))
        );

        // External fires when neither cancelled nor timed out.
        let (tx_open2, rx_open2) = watch::channel(false);
        let _keep3 = tx_open2;
        let sandbox_external = QuickJsSandbox::new(
            SandboxLimits::default(),
            SandboxInterrupt::new()
                .with_cancel(rx_open2)
                .with_deadline(future, Duration::from_secs(60))
                .with_external_check(|| Err("external failure".to_string())),
        )
        .expect("sandbox");
        let ctx_external = sandbox_external.new_full_context().expect("context");
        let _ = ctx_external.with(|ctx| ctx.eval::<(), _>("while (true) {}"));
        assert_eq!(
            sandbox_external.interrupt_reason(),
            Some(InterruptReason::External("external failure".to_string()))
        );
    }

    #[test]
    fn concurrency_pool_limits_permits_and_wakes_waiter_on_release() {
        use std::future::Future;
        use std::pin::pin;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context as TaskContext, Poll, Wake, Waker};

        struct CountingWake(AtomicUsize);
        impl Wake for CountingWake {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let pool = QuickJsConcurrencyPool::new(2);
        let counter = Arc::new(CountingWake(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = TaskContext::from_waker(&waker);

        let permit1 = match pin!(pool.acquire()).poll(&mut cx) {
            Poll::Ready(Ok(permit)) => permit,
            other => panic!("first permit should succeed immediately, got {other:?}"),
        };
        let permit2 = match pin!(pool.acquire()).poll(&mut cx) {
            Poll::Ready(Ok(permit)) => permit,
            other => panic!("second permit should succeed immediately, got {other:?}"),
        };

        let mut third = pin!(pool.acquire());
        assert!(
            matches!(third.as_mut().poll(&mut cx), Poll::Pending),
            "third acquisition must wait while both permits are held"
        );
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);

        drop(permit1);
        assert!(
            counter.0.load(Ordering::SeqCst) >= 1,
            "releasing a permit must wake the waiting acquirer"
        );

        let permit3 = match third.as_mut().poll(&mut cx) {
            Poll::Ready(Ok(permit)) => permit,
            other => panic!("third permit should succeed after release, got {other:?}"),
        };

        let mut fourth = pin!(pool.acquire());
        assert!(matches!(fourth.as_mut().poll(&mut cx), Poll::Pending));

        drop(permit2);
        drop(permit3);
        let _permit4 = match fourth.as_mut().poll(&mut cx) {
            Poll::Ready(Ok(permit)) => permit,
            other => panic!("fourth permit should succeed after releases, got {other:?}"),
        };
        assert!(matches!(
            pin!(pool.acquire()).poll(&mut cx),
            Poll::Ready(Ok(_))
        ));
    }

    #[test]
    fn format_exception_handles_would_block_null_prototype_and_non_exception_errors() {
        let sandbox = QuickJsSandbox::new(SandboxLimits::default(), SandboxInterrupt::new())
            .expect("sandbox");
        let context = sandbox.new_full_context().expect("context");

        context.with(|ctx| {
            // Unresolved Promise produces rquickjs::Error::WouldBlock.
            let pending: rquickjs::Promise = ctx.eval("new Promise(() => {})").expect("promise");
            let would_block = pending
                .finish::<rquickjs::Value>()
                .expect_err("pending promise must return WouldBlock");
            assert!(
                matches!(would_block, rquickjs::Error::WouldBlock),
                "expected WouldBlock, got {would_block:?}"
            );
            assert_eq!(
                format_exception(&ctx, &would_block),
                "The awaited Promise is still pending, but no work remains to resolve it."
            );

            // Throwing Object.create(null) cannot be string-coerced; must not panic.
            let null_proto_err = ctx
                .eval::<(), _>("throw Object.create(null);")
                .expect_err("must throw");
            assert_eq!(
                format_exception(&ctx, &null_proto_err),
                "JavaScript threw a value that cannot be rendered."
            );

            // Throwing a plain string without a stack returns just the string.
            let plain_err = ctx
                .eval::<(), _>("throw 'plain failure';")
                .expect_err("must throw");
            assert_eq!(format_exception(&ctx, &plain_err), "plain failure");

            // Non-exception rquickjs error falls back to error.to_string().
            let type_err = ctx
                .eval::<i32, _>("'not_an_integer'")
                .expect_err("type mismatch must fail");
            assert!(!matches!(
                type_err,
                rquickjs::Error::Exception | rquickjs::Error::WouldBlock
            ));
            assert_eq!(format_exception(&ctx, &type_err), type_err.to_string());
        });
    }
}
