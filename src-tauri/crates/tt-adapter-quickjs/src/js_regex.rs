//! Bounded ECMAScript fallback for unsupported SillyTavern regex patterns and
//! matches that exceed the native backtracking budget.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use rquickjs::{Array, Context, Ctx, Function, Object, Value};
use tt_domain::errors::DomainError;
use tt_domain::models::regex_script::{JsRegexFallback, JsRegexMatch};

use crate::{
    DEFAULT_MEMORY_LIMIT_BYTES, InterruptReason, QuickJsSandbox, SandboxInterrupt, SandboxLimits,
    format_exception,
};

/// Dedicated worker OS thread stack size (2 MiB) so QuickJS always retains generous native stack
/// headroom even when called from deep Tokio worker stacks on Windows, macOS, or Android.
const REGEX_WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;
/// QuickJS call-stack limit for regex fallback evaluation.
const REGEX_JS_MAX_STACK_BYTES: usize = 512 * 1024;
/// Default per-call timeout protecting against catastrophic JS regex backtracking.
pub const DEFAULT_JS_REGEX_TIMEOUT: Duration = Duration::from_millis(500);
/// Hard cap on matches collected in a single fallback regex execution.
const MAX_JS_REGEX_MATCHES: usize = 100_000;
/// Maximum number of compiled `RegExp` objects retained in the warm JS worker cache.
const MAX_JS_REGEX_CACHE_ENTRIES: usize = 128;

const REGEX_HELPER_JS: &str = r#"
const __tt_regex_cache = new Map();
const __tt_regex_cache_limit = 128;

function __tt_get_regex(pattern, flags) {
    const key = flags + '\u0000' + pattern;
    let re = __tt_regex_cache.get(key);
    if (re !== undefined) {
        __tt_regex_cache.delete(key);
        __tt_regex_cache.set(key, re);
        return re;
    }
    re = new RegExp(pattern, flags);
    if (__tt_regex_cache.size >= __tt_regex_cache_limit) {
        const oldest = __tt_regex_cache.keys().next().value;
        __tt_regex_cache.delete(oldest);
    }
    __tt_regex_cache.set(key, re);
    return re;
}

function __tt_validate_regex(pattern, flags) {
    __tt_get_regex(pattern, flags);
    return true;
}

function __tt_find_matches(pattern, flags, input, maxMatches) {
    const re = __tt_get_regex(pattern, flags);
    const isGlobal = re.global;
    re.lastIndex = 0;
    const out = [];
    while (true) {
        const m = re.exec(input);
        if (!m) break;
        const groups = new Array(m.length);
        for (let i = 0; i < m.length; i++) {
            groups[i] = m[i] === undefined ? null : String(m[i]);
        }
        let named = null;
        if (m.groups) {
            const entries = Object.entries(m.groups);
            if (entries.length > 0) {
                named = Object.create(null);
                for (let i = 0; i < entries.length; i++) {
                    const k = entries[i][0];
                    const v = entries[i][1];
                    if (v !== undefined) {
                        named[k] = String(v);
                    }
                }
            }
        }
        out.push({
            utf16Start: m.index,
            utf16End: m.index + m[0].length,
            groups,
            named,
        });
        if (!isGlobal) break;
        if (out.length >= maxMatches) {
            throw new Error('JS regex match count exceeded safety limit');
        }
        if (m[0].length === 0) {
            if (re.lastIndex >= input.length) break;
            const cp = input.codePointAt(re.lastIndex);
            re.lastIndex += cp !== undefined && cp > 0xFFFF ? 2 : 1;
        }
    }
    return out;
}
"#;

struct RawJsMatch {
    utf16_start: usize,
    utf16_end: usize,
    numbered_groups: Vec<Option<String>>,
    named_groups: HashMap<String, String>,
}

enum WorkerRequest {
    Validate {
        pattern: String,
        flags: String,
        timeout: Duration,
        reply: mpsc::Sender<Result<(), DomainError>>,
    },
    FindMatches {
        pattern: String,
        flags: String,
        input: String,
        timeout: Duration,
        reply: mpsc::Sender<Result<Vec<JsRegexMatch>, DomainError>>,
    },
}

struct WarmRegexRuntime {
    sandbox: QuickJsSandbox,
    context: Context,
    epoch: Instant,
    deadline_nanos: Arc<AtomicU64>,
}

impl WarmRegexRuntime {
    fn create() -> Result<Self, DomainError> {
        let epoch = Instant::now();
        let deadline_nanos = Arc::new(AtomicU64::new(0));
        let deadline_for_check = Arc::clone(&deadline_nanos);

        let limits = SandboxLimits {
            memory_limit: DEFAULT_MEMORY_LIMIT_BYTES,
            max_stack_size: REGEX_JS_MAX_STACK_BYTES,
        };
        let interrupt = SandboxInterrupt::new().with_external_check(move || {
            let limit = deadline_for_check.load(Ordering::Relaxed);
            if limit != 0 {
                let elapsed = epoch.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                if elapsed >= limit {
                    return Err("JS regex execution timed out".to_string());
                }
            }
            Ok(())
        });

        let sandbox = QuickJsSandbox::new(limits, interrupt)?;
        let context = sandbox.new_full_context()?;
        let init_result: Result<(), String> = context.with(|ctx| {
            ctx.eval::<(), _>(REGEX_HELPER_JS)
                .map_err(|err| format_exception(&ctx, &err))
        });
        if let Err(message) = init_result {
            return Err(DomainError::InternalError(format!(
                "Failed to initialize QuickJS regex helper: {message}"
            )));
        }

        let _ = MAX_JS_REGEX_CACHE_ENTRIES;
        Ok(Self {
            sandbox,
            context,
            epoch,
            deadline_nanos,
        })
    }

    fn arm_deadline(&self, timeout: Duration) -> DeadlineGuard<'_> {
        let now_nanos = self.epoch.elapsed().as_nanos();
        let target = now_nanos
            .saturating_add(timeout.as_nanos().max(1))
            .min(u64::MAX as u128) as u64;
        self.deadline_nanos.store(target.max(1), Ordering::Release);
        DeadlineGuard {
            deadline_nanos: &self.deadline_nanos,
        }
    }

    fn validate(
        &self,
        pattern: &str,
        flags: &str,
        timeout: Duration,
    ) -> (Result<(), DomainError>, bool) {
        let _guard = self.arm_deadline(timeout);
        let outcome: Result<(), String> = self.context.with(|ctx| {
            let func: Function = ctx
                .globals()
                .get("__tt_validate_regex")
                .map_err(|err| format_exception(&ctx, &err))?;
            let _: bool = func
                .call((pattern, flags))
                .map_err(|err| format_exception(&ctx, &err))?;
            Ok(())
        });
        self.classify_outcome(outcome)
    }

    fn find_matches(
        &self,
        pattern: &str,
        flags: &str,
        input: &str,
        timeout: Duration,
    ) -> (Result<Vec<JsRegexMatch>, DomainError>, bool) {
        let _guard = self.arm_deadline(timeout);
        let outcome: Result<Vec<RawJsMatch>, String> = self.context.with(|ctx| {
            let func: Function = ctx
                .globals()
                .get("__tt_find_matches")
                .map_err(|err| format_exception(&ctx, &err))?;
            let arr: Array = func
                .call((pattern, flags, input, MAX_JS_REGEX_MATCHES))
                .map_err(|err| format_exception(&ctx, &err))?;
            extract_raw_matches(&ctx, arr)
        });
        let (raw_result, needs_reset) = self.classify_outcome(outcome);
        let mapped = raw_result.and_then(|raw| convert_raw_matches_utf16_to_utf8(input, raw));
        (mapped, needs_reset)
    }

    fn classify_outcome<T>(&self, outcome: Result<T, String>) -> (Result<T, DomainError>, bool) {
        match outcome {
            Ok(value) => (Ok(value), false),
            Err(message) => {
                if let Some(reason) = self.sandbox.interrupt_reason() {
                    let detail = match reason {
                        InterruptReason::External(msg) => msg,
                        other => other.into_message(),
                    };
                    return (
                        Err(DomainError::InvalidData(format!(
                            "JS regex execution failed: {detail}"
                        ))),
                        true,
                    );
                }
                let lower = message.to_ascii_lowercase();
                let is_resource_fault = lower.contains("out of memory")
                    || lower.contains("stack overflow")
                    || lower.contains("maximum call stack")
                    || lower.contains("allocation")
                    || lower.contains("interrupted")
                    || lower.contains("cannot be rendered")
                    || lower.trim() == "null";
                (
                    Err(DomainError::InvalidData(format!(
                        "JS regex error: {message}"
                    ))),
                    is_resource_fault,
                )
            }
        }
    }
}

struct DeadlineGuard<'a> {
    deadline_nanos: &'a AtomicU64,
}

impl Drop for DeadlineGuard<'_> {
    fn drop(&mut self) {
        self.deadline_nanos.store(0, Ordering::Release);
    }
}

fn extract_raw_matches<'js>(ctx: &Ctx<'js>, arr: Array<'js>) -> Result<Vec<RawJsMatch>, String> {
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr.iter::<Object<'js>>() {
        let obj = entry.map_err(|err| format_exception(ctx, &err))?;
        let utf16_start: usize = obj
            .get("utf16Start")
            .map_err(|err| format_exception(ctx, &err))?;
        let utf16_end: usize = obj
            .get("utf16End")
            .map_err(|err| format_exception(ctx, &err))?;
        let groups_arr: Array<'js> = obj
            .get("groups")
            .map_err(|err| format_exception(ctx, &err))?;
        let mut numbered_groups = Vec::with_capacity(groups_arr.len());
        for group_val in groups_arr.iter::<Option<String>>() {
            numbered_groups.push(group_val.map_err(|err| format_exception(ctx, &err))?);
        }
        let named_val: Value<'js> = obj
            .get("named")
            .map_err(|err| format_exception(ctx, &err))?;
        let mut named_groups = HashMap::new();
        if let Some(named_obj) = named_val.into_object() {
            for prop in named_obj.props::<String, String>() {
                let (k, v) = prop.map_err(|err| format_exception(ctx, &err))?;
                named_groups.insert(k, v);
            }
        }
        out.push(RawJsMatch {
            utf16_start,
            utf16_end,
            numbered_groups,
            named_groups,
        });
    }
    Ok(out)
}

/// Converts monotonically ordered UTF-16 code-unit offsets from JS `RegExp.exec` into UTF-8 byte
/// offsets in a single O(n) pass over `input`.
fn convert_raw_matches_utf16_to_utf8(
    input: &str,
    raw_matches: Vec<RawJsMatch>,
) -> Result<Vec<JsRegexMatch>, DomainError> {
    if raw_matches.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(raw_matches.len());
    let mut chars = input.char_indices().peekable();
    let mut cur_utf16 = 0usize;
    let mut cur_byte = 0usize;

    let advance_to_utf16 = |target_utf16: usize,
                            chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
                            cur_utf16: &mut usize,
                            cur_byte: &mut usize|
     -> Result<usize, DomainError> {
        if target_utf16 < *cur_utf16 {
            return Err(DomainError::InvalidData(format!(
                "JS regex returned non-monotonic UTF-16 offset {target_utf16} < {}",
                *cur_utf16
            )));
        }
        while *cur_utf16 < target_utf16 {
            let Some((idx, ch)) = chars.next() else {
                return Err(DomainError::InvalidData(format!(
                    "JS regex UTF-16 offset {target_utf16} out of bounds for input"
                )));
            };
            let step = ch.len_utf16();
            if *cur_utf16 + step > target_utf16 {
                return Err(DomainError::InvalidData(format!(
                    "JS regex matched inside a UTF-16 surrogate pair at code unit {target_utf16}"
                )));
            }
            *cur_utf16 += step;
            *cur_byte = idx + ch.len_utf8();
        }
        Ok(*cur_byte)
    };

    for raw in raw_matches {
        let start = advance_to_utf16(raw.utf16_start, &mut chars, &mut cur_utf16, &mut cur_byte)?;
        let end = advance_to_utf16(raw.utf16_end, &mut chars, &mut cur_utf16, &mut cur_byte)?;
        out.push(JsRegexMatch {
            start,
            end,
            numbered_groups: raw.numbered_groups,
            named_groups: raw.named_groups,
        });
    }
    Ok(out)
}

fn spawn_regex_worker() -> Result<mpsc::Sender<WorkerRequest>, DomainError> {
    let (tx, rx) = mpsc::channel::<WorkerRequest>();
    std::thread::Builder::new()
        .name("tt-quickjs-regex".to_string())
        .stack_size(REGEX_WORKER_STACK_BYTES)
        .spawn(move || {
            let mut runtime: Option<WarmRegexRuntime> = None;
            while let Ok(request) = rx.recv() {
                if runtime.is_none() {
                    match WarmRegexRuntime::create() {
                        Ok(created) => runtime = Some(created),
                        Err(err) => {
                            match request {
                                WorkerRequest::Validate { reply, .. } => {
                                    let _ = reply.send(Err(err));
                                }
                                WorkerRequest::FindMatches { reply, .. } => {
                                    let _ = reply.send(Err(err));
                                }
                            }
                            continue;
                        }
                    }
                }
                let rt = runtime.as_ref().expect("initialized above");
                let needs_reset = match request {
                    WorkerRequest::Validate {
                        pattern,
                        flags,
                        timeout,
                        reply,
                    } => {
                        let (res, reset) = rt.validate(&pattern, &flags, timeout);
                        let _ = reply.send(res);
                        reset
                    }
                    WorkerRequest::FindMatches {
                        pattern,
                        flags,
                        input,
                        timeout,
                        reply,
                    } => {
                        let (res, reset) = rt.find_matches(&pattern, &flags, &input, timeout);
                        let _ = reply.send(res);
                        reset
                    }
                };
                if needs_reset {
                    runtime = None;
                }
            }
        })
        .map_err(|err| {
            DomainError::InternalError(format!("Failed to spawn QuickJS regex worker: {err}"))
        })?;
    Ok(tx)
}

/// Thread-safe QuickJS-backed [`JsRegexFallback`] with lazy dedicated worker initialization,
/// warm `RegExp` cache, bounded memory/stack, and per-call timeout + automatic fault recovery.
pub struct QuickJsRegexFallback {
    timeout: Duration,
    worker: Mutex<Option<mpsc::Sender<WorkerRequest>>>,
}

impl Default for QuickJsRegexFallback {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickJsRegexFallback {
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_JS_REGEX_TIMEOUT)
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            worker: Mutex::new(None),
        }
    }

    fn send_request(&self, request: WorkerRequest) -> Result<(), DomainError> {
        let mut guard = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            *guard = Some(spawn_regex_worker()?);
        }
        let sender = guard.as_ref().expect("worker initialized");
        match sender.send(request) {
            Ok(()) => Ok(()),
            Err(mpsc::SendError(unsent)) => {
                // Respawn once if the worker thread exited unexpectedly.
                let respawned = spawn_regex_worker()?;
                let result = respawned.send(unsent).map_err(|_| {
                    DomainError::InternalError("QuickJS regex worker channel closed".to_string())
                });
                *guard = Some(respawned);
                result
            }
        }
    }
}

impl JsRegexFallback for QuickJsRegexFallback {
    fn validate(&self, pattern: &str, flags: &str) -> Result<(), DomainError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_request(WorkerRequest::Validate {
            pattern: pattern.to_string(),
            flags: flags.to_string(),
            timeout: self.timeout,
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| {
            DomainError::InternalError("QuickJS regex worker dropped validate reply".to_string())
        })?
    }

    fn find_matches(
        &self,
        pattern: &str,
        flags: &str,
        input: &str,
    ) -> Result<Vec<JsRegexMatch>, DomainError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_request(WorkerRequest::FindMatches {
            pattern: pattern.to_string(),
            flags: flags.to_string(),
            input: input.to_string(),
            timeout: self.timeout,
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| {
            DomainError::InternalError("QuickJS regex worker dropped match reply".to_string())
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tt_domain::models::regex_script::{
        RegexPlacement, RegexScript, run_regex_script_with_fallback,
    };

    fn make_script(find: &str, replace: &str) -> RegexScript {
        RegexScript {
            id: "mvu".to_string(),
            script_name: "MVU Strip".to_string(),
            find_regex: find.to_string(),
            replace_string: replace.to_string(),
            trim_strings: Vec::new(),
            placement: vec![RegexPlacement::AiOutput.code()],
            disabled: false,
            markdown_only: false,
            prompt_only: true,
            run_on_edit: false,
            substitute_regex: 0,
            min_depth: None,
            max_depth: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn retries_backtrack_limit_from_the_original_input_with_js_flags_and_captures() {
        let fallback = QuickJsRegexFallback::new();
        let input = format!("前<OK>\n{}\n<ok>后", "a".repeat(17));
        let mut script = make_script(r"/(<ok>)|^(?:a(?=a)|a)+b/gim", "[$1]");
        script.trim_strings = vec!["<".into(), ">".into()];
        let result = run_regex_script_with_fallback(&script, &input, None, Some(&fallback))
            .expect("a late backtracking failure must not abort the whole prompt");
        assert_eq!(result, format!("前[OK]\n{}\n[ok]后", "a".repeat(17)));

        let strip = make_script(r"/^(?:a(?=a)|a)+b|<ok>/im", "");
        let input = format!("{}\n<OK><ok>后", "a".repeat(17));
        let result = run_regex_script_with_fallback(&strip, &input, None, Some(&fallback))
            .expect("non-global replacement");
        assert_eq!(result, format!("{}\n<ok>后", "a".repeat(17)));
    }

    #[test]
    fn backtrack_retry_stays_bounded_and_identifies_the_failing_script() {
        let fallback = QuickJsRegexFallback::with_timeout(Duration::from_millis(40));
        let script = make_script("/^(?:a(?=a)|a)+b/", "x");
        let input = format!("{} private message", "a".repeat(32));
        let error = run_regex_script_with_fallback(&script, &input, None, Some(&fallback))
            .expect_err("a slow retry must not silently skip the script");
        let DomainError::InvalidData(detail) = error else {
            panic!("unexpected error: {error:?}");
        };
        assert!(detail.contains("timed out"), "{detail}");
        assert!(detail.contains(&script.script_name));
        assert!(!detail.contains("private message"));
        assert!(!detail.contains(&script.find_regex));
    }

    #[test]
    fn executes_mvu_variable_length_lookbehind_regex_with_multibyte_text() {
        let fallback = QuickJsRegexFallback::new();
        let mvu_pattern = concat!(
            r#"/(?<!\x60)<(update(?:variable)?)\s*>"#,
            r#"(?<!<(?:analysis|jsonpatch)\s*>(?:(?!</(?:analysis|jsonpatch)\s*>).)*)"#,
            r#".*?"#,
            r#"(?:(?<!\x60)</\1\s*>"#,
            r#"(?<!<(?:analysis|jsonpatch)\s*>(?:(?!</(?:analysis|jsonpatch)\s*>).)*)"#,
            r#"|(?=<StatusPlaceHolderImpl\s*/>\s*$|$))/gs"#,
        );
        let script = make_script(mvu_pattern, "");

        let input = concat!(
            "你好🦀世界\n",
            "<updatevariable>\n_.set('hp', 99);\n</updatevariable>\n",
            "保留反引号示例：`<updatevariable>示例</updatevariable>`\n",
            "<analysis>分析块中的 <update>不要删</update> 保留</analysis>\n",
            "末尾未闭合：<update>待更新<StatusPlaceHolderImpl />",
        );

        let out =
            run_regex_script_with_fallback(&script, input, None, Some(&fallback)).expect("mvu");
        assert_eq!(
            out,
            concat!(
                "你好🦀世界\n",
                "\n",
                "保留反引号示例：`<updatevariable>示例</updatevariable>`\n",
                "<analysis>分析块中的 <update>不要删</update> 保留</analysis>\n",
                "末尾未闭合：<StatusPlaceHolderImpl />",
            )
        );
    }

    #[test]
    fn supports_named_and_numbered_captures_with_trim_and_emoji() {
        let fallback = QuickJsRegexFallback::new();
        // Variable-length lookbehind with nested lookahead forces QuickJS fallback.
        let mut script = make_script(
            r#"/(?<!\[skip\](?:(?!\[/skip\]).)*)<(?<tag>\w+)>([^<]+)<\/\1>/gs"#,
            "[$<tag>:$2|{{match}}]",
        );
        script.trim_strings = vec!["!".to_string()];

        let input = "前🦀 <hp>100!</hp> [skip]<hp>200!</hp>[/skip] 后✨";
        let out = run_regex_script_with_fallback(&script, input, None, Some(&fallback))
            .expect("captures");
        assert_eq!(
            out,
            "前🦀 [hp:100|<hp>100</hp>] [skip]<hp>200!</hp>[/skip] 后✨"
        );
    }

    #[test]
    fn rejects_invalid_js_regex_and_recovers_after_timeout() {
        let fallback = QuickJsRegexFallback::with_timeout(Duration::from_millis(40));

        let bad_script = make_script("/[unclosed/g", "");
        let err = run_regex_script_with_fallback(&bad_script, "abc", None, Some(&fallback))
            .expect_err("invalid regex must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));

        // ReDoS with variable-length lookbehind so it routes through QuickJS and hits timeout.
        let slow_script = make_script(
            r#"/(?<!<(?:analysis)\s*>(?:(?!</analysis>).)*)(a+)+b/g"#,
            "x",
        );
        let slow_input = format!("{}c", "a".repeat(30));
        let timeout_err =
            run_regex_script_with_fallback(&slow_script, &slow_input, None, Some(&fallback))
                .expect_err("slow regex must time out");
        assert!(
            matches!(timeout_err, DomainError::InvalidData(ref msg) if msg.contains("timed out")),
            "expected timeout error, got: {timeout_err:?}"
        );

        // Subsequent calls must recover cleanly after runtime reset.
        let ok_script = make_script(
            r#"/(?<!<(?:analysis)\s*>(?:(?!</analysis>).)*)<ok>/g"#,
            "DONE",
        );
        let recovered =
            run_regex_script_with_fallback(&ok_script, "hi <ok>", None, Some(&fallback))
                .expect("worker recovers cleanly after timeout");
        assert_eq!(recovered, "hi DONE");
    }

    #[test]
    fn zero_width_matches_do_not_split_surrogate_pairs_and_unicode_sets_keeps_escaped_slash() {
        let fallback = QuickJsRegexFallback::new();

        // Non-/u global pattern with zero-width matches across astral emoji must step by full
        // surrogate pair instead of failing UTF-16 -> UTF-8 boundary conversion.
        let zw_script = make_script(r#"/(?<!<skip>(?:(?!</skip>).)*)a*/g"#, "[{{match}}]");
        let out = run_regex_script_with_fallback(&zw_script, "🦀a", None, Some(&fallback))
            .expect("zero-width match across emoji");
        assert_eq!(out, "[]🦀[a][]");

        // ES2024 /v (unicodeSets) character class containing `\/` must remain valid in QuickJS.
        let v_script = make_script(r#"/[a\/b]/gv"#, "X");
        let v_out = run_regex_script_with_fallback(&v_script, "a/b-c", None, Some(&fallback))
            .expect("unicodeSets escaped slash");
        assert_eq!(v_out, "XXX-c");
    }
}
