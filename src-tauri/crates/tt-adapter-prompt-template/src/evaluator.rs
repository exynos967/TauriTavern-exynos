use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use serde_json::{Map, Value as JsonValue};
use tokio::sync::watch;
use tt_adapter_quickjs::rquickjs::{self, Ctx, Exception, Function, JsLifetime, Value};
use tt_adapter_quickjs::{
    InterruptReason, QuickJsConcurrencyPool, QuickJsSandbox, SandboxInterrupt, SandboxLimits,
    format_exception,
};
use tt_contracts::prompt_template::TemplateInjectDirectiveDto;
use tt_domain::errors::DomainError;
use tt_ports::prompt_template::{
    PromptTemplateEvalOutput, PromptTemplateEvalRequest, PromptTemplateEvaluator,
    PromptTemplateHost,
};

use crate::compiler::{
    CompiledTemplateCache, DEFAULT_TEMPLATE_CACHE_CAPACITY, contains_template_syntax,
    extract_inject_directives,
};

static TEMPLATE_EVAL_JOBS: QuickJsConcurrencyPool = QuickJsConcurrencyPool::new(4);

const PRELUDE_JS: &str = r#"
function __tt_escape(v) {
    if (v === null || v === undefined) return '';
    return String(v)
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;')
        .replace(/'/g, '&#39;');
}
function __tt_raw(v) {
    if (v === null || v === undefined) return '';
    return String(v);
}
function __tt_parse_opts(opts) {
    if (typeof opts === 'string') return { scope: opts };
    if (opts && typeof opts === 'object') return opts;
    return {};
}
function getvar(key, opts) {
    const o = __tt_parse_opts(opts);
    const scope = typeof o.scope === 'string' ? o.scope : '';
    const raw = __tt_host_getvar(scope, String(key));
    if (raw === undefined) {
        return Object.prototype.hasOwnProperty.call(o, 'defaults')
            ? o.defaults
            : (Object.prototype.hasOwnProperty.call(o, 'default') ? o.default : undefined);
    }
    return JSON.parse(raw);
}
function setvar(key, val, opts) {
    const o = __tt_parse_opts(opts);
    const scope = typeof o.scope === 'string' ? o.scope : '';
    const encoded = val === undefined ? 'null' : JSON.stringify(val);
    __tt_host_setvar(scope, String(key), encoded);
    return val;
}
function delvar(key, opts) {
    const o = __tt_parse_opts(opts);
    const scope = typeof o.scope === 'string' ? o.scope : '';
    return __tt_host_delvar(scope, String(key));
}
function addvar(key, delta, opts) {
    const cur = getvar(key, opts);
    let next;
    if (Array.isArray(cur)) {
        next = cur.concat([delta]);
    } else if (typeof cur === 'number' && typeof delta === 'number') {
        next = cur + delta;
    } else if (cur === undefined || cur === null) {
        next = delta;
    } else {
        const numCur = Number(cur);
        const numDelta = Number(delta);
        if (!Number.isNaN(numCur) && !Number.isNaN(numDelta) && typeof cur !== 'boolean') {
            next = numCur + numDelta;
        } else {
            next = String(cur) + String(delta);
        }
    }
    return setvar(key, next, opts);
}
function incvar(key, opts) {
    const cur = getvar(key, opts);
    const num = (cur === undefined || cur === null || cur === '') ? 0 : Number(cur);
    return setvar(key, (Number.isNaN(num) ? 0 : num) + 1, opts);
}
function decvar(key, opts) {
    const cur = getvar(key, opts);
    const num = (cur === undefined || cur === null || cur === '') ? 0 : Number(cur);
    return setvar(key, (Number.isNaN(num) ? 0 : num) - 1, opts);
}
function getmessagevar(key, opts) {
    return getvar(key, Object.assign({}, __tt_parse_opts(opts), { scope: 'message' }));
}
function setmessagevar(key, val, opts) {
    return setvar(key, val, Object.assign({}, __tt_parse_opts(opts), { scope: 'message' }));
}
function getGlobalVar(key, opts) {
    return getvar(key, Object.assign({}, __tt_parse_opts(opts), { scope: 'global' }));
}
function setGlobalVar(key, val) {
    return setvar(key, val, { scope: 'global' });
}
function define(key, val) {
    return setvar(key, val, { scope: 'cache' });
}
function getwi(bookOrKey, maybeKey) {
    let raw;
    if (maybeKey === undefined) {
        raw = __tt_host_getwi('', String(bookOrKey));
    } else {
        raw = __tt_host_getwi(String(bookOrKey ?? ''), String(maybeKey));
    }
    if (raw === undefined) return '';
    return JSON.parse(raw);
}
function getchar(field) {
    const raw = __tt_host_getchar(field === undefined || field === null ? '' : String(field));
    return raw === undefined ? undefined : JSON.parse(raw);
}
function getchat(index) {
    const hasIndex = index !== undefined && index !== null;
    const raw = __tt_host_getchat(hasIndex, hasIndex ? Number(index) : 0);
    return raw === undefined ? undefined : JSON.parse(raw);
}
function subst(text) {
    return __tt_host_subst(text === undefined || text === null ? '' : String(text));
}
function inject(content, opts) {
    const o = __tt_parse_opts(opts);
    const payload = {
        id: typeof o.id === 'string' && o.id.length > 0 ? o.id : '',
        content: content === undefined || content === null ? '' : String(content),
        priority: typeof o.priority === 'number' ? Math.trunc(o.priority) : (typeof o.depth === 'number' ? 10000 - Math.trunc(o.depth) * 10 : 0),
        role: typeof o.role === 'string' && o.role.length > 0 ? o.role.toLowerCase() : 'system',
        staticPrefix: Boolean(o.staticPrefix || o.static || o.position === 'static' || o.position === 'before'),
        persistent: Boolean(o.persistent || o.persist),
    };
    __tt_host_inject(JSON.stringify(payload));
}
const get_var = getvar;
const set_var = setvar;
"#;

struct HostBridgeState {
    host: Arc<dyn PromptTemplateHost>,
    source_label: String,
    injects: Arc<Mutex<Vec<TemplateInjectDirectiveDto>>>,
    auto_inject_counter: Arc<Mutex<usize>>,
}

unsafe impl<'js> JsLifetime<'js> for HostBridgeState {
    type Changed<'to> = Self;
}

pub struct QuickJsPromptTemplateEvaluator {
    cache: Arc<CompiledTemplateCache>,
}

impl QuickJsPromptTemplateEvaluator {
    pub fn new() -> Self {
        Self::with_cache_capacity(DEFAULT_TEMPLATE_CACHE_CAPACITY)
    }

    pub fn with_cache_capacity(capacity: usize) -> Self {
        Self {
            cache: Arc::new(CompiledTemplateCache::new(capacity)),
        }
    }
}

impl Default for QuickJsPromptTemplateEvaluator {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PromptTemplateEvaluator for QuickJsPromptTemplateEvaluator {
    fn has_template_syntax(&self, text: &str) -> bool {
        contains_template_syntax(text)
    }

    async fn evaluate(
        &self,
        request: PromptTemplateEvalRequest,
        host: Arc<dyn PromptTemplateHost>,
        cancel: watch::Receiver<bool>,
    ) -> Result<PromptTemplateEvalOutput, DomainError> {
        if !contains_template_syntax(&request.template) {
            return Ok(PromptTemplateEvalOutput {
                rendered: request.template,
                duration_ms: 0,
                injects: Vec::new(),
            });
        }

        // Fast path when only `@INJECT` exists without EJS `<%` tags.
        if !request.template.contains("<%") {
            let started = Instant::now();
            let (cleaned, directives) =
                extract_inject_directives(&request.template, &request.source_label);
            for directive in &directives {
                host.register_inject(directive.clone())?;
            }
            return Ok(PromptTemplateEvalOutput {
                rendered: cleaned,
                duration_ms: started.elapsed().as_millis() as u64,
                injects: directives,
            });
        }

        let compiled = self.cache.get_or_compile(&request.template)?;
        let permit = TEMPLATE_EVAL_JOBS.acquire().await?;

        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            execute_compiled_ejs(&compiled, &request, host, cancel)
        })
        .await
        .map_err(|err| {
            DomainError::InternalError(format!("Prompt template worker panicked: {err}"))
        })??;

        Ok(result)
    }
}

fn execute_compiled_ejs(
    compiled_js: &str,
    request: &PromptTemplateEvalRequest,
    host: Arc<dyn PromptTemplateHost>,
    cancel: watch::Receiver<bool>,
) -> Result<PromptTemplateEvalOutput, DomainError> {
    let started = Instant::now();
    let sandbox = QuickJsSandbox::new(
        SandboxLimits::default(),
        SandboxInterrupt::new()
            .with_timeout(request.timeout)
            .with_cancel(cancel),
    )?;
    let context = sandbox.new_full_context()?;
    let js_injects = Arc::new(Mutex::new(Vec::<TemplateInjectDirectiveDto>::new()));
    let auto_inject_counter = Arc::new(Mutex::new(0usize));

    let eval_result: Result<String, rquickjs::Error> = context.with(|ctx| {
        ctx.store_userdata(HostBridgeState {
            host: Arc::clone(&host),
            source_label: request.source_label.clone(),
            injects: Arc::clone(&js_injects),
            auto_inject_counter: Arc::clone(&auto_inject_counter),
        })
        .map_err(|_| rquickjs::Error::Unknown)?;

        register_host_functions(&ctx)?;
        ctx.eval::<(), _>(PRELUDE_JS)?;
        ctx.eval::<String, _>(compiled_js)
    });

    let rendered_raw = match eval_result {
        Ok(rendered) => rendered,
        Err(error) => {
            if let Some(reason) = sandbox.interrupt_reason() {
                return match reason {
                    InterruptReason::Cancelled => Err(DomainError::Cancelled(format!(
                        "Prompt template `{}` cancelled",
                        request.source_label
                    ))),
                    other => Err(DomainError::InvalidData(format!(
                        "Prompt template `{}` failed: {}",
                        request.source_label,
                        other.into_message()
                    ))),
                };
            }
            let message = context.with(|ctx| format_exception(&ctx, &error));
            return Err(DomainError::InvalidData(format!(
                "Prompt template `{}` error: {message}",
                request.source_label
            )));
        }
    };

    let (cleaned, inline_injects) = extract_inject_directives(&rendered_raw, &request.source_label);
    for directive in &inline_injects {
        host.register_inject(directive.clone())?;
    }

    let mut all_injects = js_injects
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    all_injects.extend(inline_injects);

    Ok(PromptTemplateEvalOutput {
        rendered: cleaned,
        duration_ms: started.elapsed().as_millis() as u64,
        injects: all_injects,
    })
}

fn register_host_functions<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
    let globals = ctx.globals();

    globals.set(
        "__tt_host_getvar",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, scope: String, key: String| -> rquickjs::Result<Value<'js>> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let scope_opt = (!scope.is_empty()).then_some(scope.as_str());
                let value = state
                    .host
                    .get_var(scope_opt, &key)
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                match value {
                    Some(json_val) => {
                        let encoded = serde_json::to_string(&json_val)
                            .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                        rquickjs::String::from_str(ctx.clone(), &encoded).map(Value::from)
                    }
                    None => Ok(Value::new_undefined(ctx.clone())),
                }
            },
        )?,
    )?;

    globals.set(
        "__tt_host_setvar",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, scope: String, key: String, encoded: String| -> rquickjs::Result<()> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let scope_opt = (!scope.is_empty()).then_some(scope.as_str());
                let parsed: JsonValue = serde_json::from_str(&encoded).map_err(|err| {
                    Exception::throw_message(&ctx, &format!("Invalid JSON value: {err}"))
                })?;
                state
                    .host
                    .set_var(scope_opt, &key, parsed, Some(&state.source_label))
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))
            },
        )?,
    )?;

    globals.set(
        "__tt_host_delvar",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, scope: String, key: String| -> rquickjs::Result<bool> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let scope_opt = (!scope.is_empty()).then_some(scope.as_str());
                state
                    .host
                    .del_var(scope_opt, &key, Some(&state.source_label))
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))
            },
        )?,
    )?;

    globals.set(
        "__tt_host_getwi",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, book: String, key: String| -> rquickjs::Result<Value<'js>> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let book_opt = (!book.is_empty()).then_some(book.as_str());
                let value = state
                    .host
                    .get_wi(book_opt, &key)
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                match value {
                    Some(json_val) => {
                        let encoded = serde_json::to_string(&json_val)
                            .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                        rquickjs::String::from_str(ctx.clone(), &encoded).map(Value::from)
                    }
                    None => Ok(Value::new_undefined(ctx.clone())),
                }
            },
        )?,
    )?;

    globals.set(
        "__tt_host_getchar",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, field: String| -> rquickjs::Result<Value<'js>> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let field_opt = (!field.is_empty()).then_some(field.as_str());
                let value = state
                    .host
                    .get_char(field_opt)
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                if value.is_null() {
                    return Ok(Value::new_undefined(ctx.clone()));
                }
                let encoded = serde_json::to_string(&value)
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                rquickjs::String::from_str(ctx.clone(), &encoded).map(Value::from)
            },
        )?,
    )?;

    globals.set(
        "__tt_host_getchat",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, has_index: bool, index: f64| -> rquickjs::Result<Value<'js>> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let idx_opt = has_index.then_some(index.trunc() as i64);
                let value = state
                    .host
                    .get_chat(idx_opt)
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                let encoded = serde_json::to_string(&value)
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                rquickjs::String::from_str(ctx.clone(), &encoded).map(Value::from)
            },
        )?,
    )?;

    globals.set(
        "__tt_host_subst",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, text: String| -> rquickjs::Result<String> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                state
                    .host
                    .subst(&text)
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))
            },
        )?,
    )?;

    globals.set(
        "__tt_host_inject",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, payload_json: String| -> rquickjs::Result<()> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let parsed: Map<String, JsonValue> =
                    serde_json::from_str(&payload_json).map_err(|err| {
                        Exception::throw_message(&ctx, &format!("Invalid inject payload: {err}"))
                    })?;
                let content = parsed
                    .get("content")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                let id = parsed
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| {
                        let mut c = state
                            .auto_inject_counter
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        *c += 1;
                        format!("{}#js_inject_{}", state.source_label, *c)
                    });
                let directive = TemplateInjectDirectiveDto {
                    id,
                    content,
                    priority: parsed
                        .get("priority")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0) as i32,
                    role: parsed
                        .get("role")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("system")
                        .to_string(),
                    static_prefix: parsed
                        .get("staticPrefix")
                        .and_then(JsonValue::as_bool)
                        .unwrap_or(false),
                    persistent: parsed
                        .get("persistent")
                        .and_then(JsonValue::as_bool)
                        .unwrap_or(false),
                    source: Some(state.source_label.clone()),
                };
                state
                    .host
                    .register_inject(directive.clone())
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                state
                    .injects
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(directive);
                Ok(())
            },
        )?,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use serde_json::json;
    use tt_contracts::prompt_template::TemplateEvalMode;

    use super::*;

    #[derive(Default)]
    struct StubHost {
        vars: Mutex<HashMap<(String, String), JsonValue>>,
        injects: Mutex<Vec<TemplateInjectDirectiveDto>>,
    }

    impl PromptTemplateHost for StubHost {
        fn get_var(
            &self,
            scope: Option<&str>,
            key: &str,
        ) -> Result<Option<JsonValue>, DomainError> {
            let scope = scope.unwrap_or("local").to_string();
            Ok(self
                .vars
                .lock()
                .unwrap()
                .get(&(scope, key.to_string()))
                .cloned())
        }

        fn set_var(
            &self,
            scope: Option<&str>,
            key: &str,
            value: JsonValue,
            _source_label: Option<&str>,
        ) -> Result<(), DomainError> {
            let scope = scope.unwrap_or("local").to_string();
            self.vars
                .lock()
                .unwrap()
                .insert((scope, key.to_string()), value);
            Ok(())
        }

        fn del_var(
            &self,
            scope: Option<&str>,
            key: &str,
            _source_label: Option<&str>,
        ) -> Result<bool, DomainError> {
            let scope = scope.unwrap_or("local").to_string();
            Ok(self
                .vars
                .lock()
                .unwrap()
                .remove(&(scope, key.to_string()))
                .is_some())
        }

        fn get_wi(
            &self,
            book_name: Option<&str>,
            key_or_comment: &str,
        ) -> Result<Option<JsonValue>, DomainError> {
            if key_or_comment == "Spire" {
                Ok(Some(json!(format!(
                    "Glass Spire ({})",
                    book_name.unwrap_or("active")
                ))))
            } else {
                Ok(None)
            }
        }

        fn get_char(&self, field: Option<&str>) -> Result<JsonValue, DomainError> {
            match field {
                Some("name") => Ok(json!("Seraphina")),
                _ => Ok(json!({ "name": "Seraphina", "description": "Archivist" })),
            }
        }

        fn get_chat(&self, index: Option<i64>) -> Result<JsonValue, DomainError> {
            match index {
                Some(-1) => Ok(json!({ "mes": "Latest line" })),
                _ => Ok(json!([{ "mes": "First" }, { "mes": "Latest line" }])),
            }
        }

        fn subst(&self, text: &str) -> Result<String, DomainError> {
            Ok(text.replace("{{char}}", "Seraphina"))
        }

        fn register_inject(
            &self,
            directive: TemplateInjectDirectiveDto,
        ) -> Result<(), DomainError> {
            self.injects.lock().unwrap().push(directive);
            Ok(())
        }
    }

    #[tokio::test]
    async fn evaluates_ejs_scopes_host_functions_and_injects() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        let template = r#"<%
setvar('hp', 100);
decvar('hp');
addvar('hp', -9);
setvar('flag', true, 'global');
define('tmp', 'cached');
inject('Boss phase active', { id: 'boss', priority: 300, persistent: true });
%>Hero: <%= getchar('name') %> | HP: <%- getvar('hp') %> | WI: <%= getwi('Lore', 'Spire') %> | Chat: <%= getchat(-1).mes %> | Subst: <%= subst('Hi {{char}}') %> | Cache: <%= getvar('tmp', 'cache') %>"#;

        let out = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: template.to_string(),
                    source_label: "preset:main".to_string(),
                    mode: TemplateEvalMode::Commit,
                    timeout: Duration::from_millis(500),
                },
                host.clone(),
                rx,
            )
            .await
            .expect("eval");

        assert_eq!(
            out.rendered,
            "Hero: Seraphina | HP: 90 | WI: Glass Spire (Lore) | Chat: Latest line | Subst: Hi Seraphina | Cache: cached"
        );
        assert_eq!(out.injects.len(), 1);
        assert_eq!(out.injects[0].id, "boss");
        assert!(out.injects[0].persistent);
        assert_eq!(
            host.get_var(Some("global"), "flag").unwrap(),
            Some(json!(true))
        );
    }

    #[tokio::test]
    async fn enforces_timeout_and_reports_source_label() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        let err = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: "<% while (true) {} %>".to_string(),
                    source_label: "worldinfo:Lore#42".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(30),
                },
                host,
                rx,
            )
            .await
            .expect_err("must timeout");

        let msg = err.to_string();
        assert!(msg.contains("worldinfo:Lore#42"), "msg: {msg}");
        assert!(msg.contains("timed out"), "msg: {msg}");
    }
}
