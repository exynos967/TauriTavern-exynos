//! Thin QuickJS sandbox runtime shared by workspace JavaScript and prompt template evaluators.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
}
