use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use serde_json::{Map, Value as JsonValue};
use tokio::sync::{oneshot, watch};
use tt_adapter_quickjs::rquickjs::{self, Ctx, Exception, Function, JsLifetime, Promise, Value};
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

/// Maximum nested recursion depth across `evalTemplate()` and recursive EJS `getwi()`.
pub const MAX_TEMPLATE_RECURSION_DEPTH: usize = 8;

/// Dedicated OS thread stack size for QuickJS prompt-template execution (4 MiB) so
/// `TEMPLATE_JS_MAX_STACK_BYTES` always retains >= 2 MiB of native stack headroom across
/// debug and release builds on Windows, macOS, and Linux.
const TEMPLATE_WORKER_STACK_BYTES: usize = 4 * 1024 * 1024;
/// QuickJS call-stack limit allowing up to `MAX_TEMPLATE_RECURSION_DEPTH` (8) nested
/// Rust<->QuickJS `evalTemplate` / `getwi` frames even in unoptimized MSVC debug builds.
const TEMPLATE_JS_MAX_STACK_BYTES: usize = 2 * 1024 * 1024;

const PRELUDE_JS: &str = r#"
let __tt_volatile_js = false;
(() => {
    const __tt_orig_random = Math.random;
    Math.random = function random() {
        __tt_volatile_js = true;
        return __tt_orig_random.apply(this, arguments);
    };

    const __tt_orig_Date = Date;
    const __tt_orig_date_now = __tt_orig_Date.now;

    function TrackedDate(...args) {
        if (!new.target) {
            __tt_volatile_js = true;
            return __tt_orig_Date();
        }
        if (args.length === 0) {
            __tt_volatile_js = true;
        }
        const target = new.target === TrackedDate ? __tt_orig_Date : new.target;
        return Reflect.construct(__tt_orig_Date, args, target);
    }

    Object.setPrototypeOf(TrackedDate, __tt_orig_Date);
    Object.defineProperty(TrackedDate, 'prototype', {
        value: __tt_orig_Date.prototype,
        writable: false,
        enumerable: false,
        configurable: false,
    });
    Object.defineProperty(__tt_orig_Date.prototype, 'constructor', {
        value: TrackedDate,
        writable: true,
        enumerable: false,
        configurable: true,
    });
    Object.defineProperty(TrackedDate, 'name', {
        value: 'Date',
        configurable: true,
    });
    Object.defineProperty(TrackedDate, 'length', {
        value: __tt_orig_Date.length,
        configurable: true,
    });
    const __tt_tracked_date_now = function now() {
        __tt_volatile_js = true;
        return __tt_orig_date_now.call(__tt_orig_Date);
    };
    __tt_orig_Date.now = __tt_tracked_date_now;
    TrackedDate.now = __tt_tracked_date_now;
    TrackedDate.parse = __tt_orig_Date.parse;
    TrackedDate.UTC = __tt_orig_Date.UTC;

    globalThis.Date = TrackedDate;
})();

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
function __tt_is_plain_object(v) {
    return Boolean(v && typeof v === 'object' && !Array.isArray(v) && !(v instanceof RegExp) && !(v instanceof Date));
}
function __tt_to_path(path) {
    if (Array.isArray(path)) return path.map(String);
    if (path === null || path === undefined) return [];
    const str = String(path);
    if (str === '') return [];
    const out = [];
    const re = /[^.[\]]+|\[(?:(-?\d+(?:\.\d+)?)|(["'])((?:(?!\2)[^\\]|\\.)*?)\2)\]/g;
    let m;
    while ((m = re.exec(str)) !== null) {
        if (m[3] !== undefined) out.push(m[3].replace(/\\(.)/g, '$1'));
        else if (m[1] !== undefined) out.push(m[1]);
        else out.push(m[0]);
    }
    return out;
}
function __tt_clone_deep(v) {
    if (v === null || typeof v !== 'object') return v;
    if (v instanceof Date) return new Date(v.getTime());
    if (v instanceof RegExp) return new RegExp(v.source, v.flags);
    if (Array.isArray(v)) return v.map(__tt_clone_deep);
    const out = {};
    for (const k of Object.keys(v)) out[k] = __tt_clone_deep(v[k]);
    return out;
}
function __tt_deep_equal(a, b) {
    if (Object.is(a, b)) return true;
    if (!a || !b || typeof a !== 'object' || typeof b !== 'object') return false;
    if (Array.isArray(a) !== Array.isArray(b)) return false;
    if (Array.isArray(a)) {
        if (a.length !== b.length) return false;
        for (let i = 0; i < a.length; i++) if (!__tt_deep_equal(a[i], b[i])) return false;
        return true;
    }
    const ka = Object.keys(a), kb = Object.keys(b);
    if (ka.length !== kb.length) return false;
    for (const k of ka) {
        if (!Object.prototype.hasOwnProperty.call(b, k) || !__tt_deep_equal(a[k], b[k])) return false;
    }
    return true;
}
function __tt_deep_merge(target, ...sources) {
    if (!__tt_is_plain_object(target)) target = {};
    for (const src of sources) {
        if (!__tt_is_plain_object(src)) continue;
        for (const k of Object.keys(src)) {
            if (k === '__proto__' || k === 'constructor' || k === 'prototype') continue;
            const sv = src[k];
            const tv = target[k];
            if (__tt_is_plain_object(tv) && __tt_is_plain_object(sv)) {
                target[k] = __tt_deep_merge(tv, sv);
            } else {
                target[k] = __tt_clone_deep(sv);
            }
        }
    }
    return target;
}

const _ = {
    get(obj, path, defaultValue) {
        if (obj === null || obj === undefined) return defaultValue;
        const keyStr = typeof path === 'string' ? path : null;
        if (keyStr !== null && typeof obj === 'object' && Object.prototype.hasOwnProperty.call(obj, keyStr)) {
            const direct = obj[keyStr];
            return direct === undefined ? defaultValue : direct;
        }
        const parts = __tt_to_path(path);
        let cur = obj;
        for (let i = 0; i < parts.length; i++) {
            if (cur === null || cur === undefined) return defaultValue;
            cur = cur[parts[i]];
        }
        return cur === undefined ? defaultValue : cur;
    },
    set(obj, path, value) {
        if (obj === null || typeof obj !== 'object') return obj;
        const parts = __tt_to_path(path);
        if (!parts.length) return obj;
        let cur = obj;
        for (let i = 0; i < parts.length - 1; i++) {
            const k = parts[i];
            if (k === '__proto__' || k === 'constructor' || k === 'prototype') return obj;
            const nextKey = parts[i + 1];
            const nextIsIndex = /^\d+$/.test(nextKey);
            if (cur[k] === null || typeof cur[k] !== 'object') {
                cur[k] = nextIsIndex ? [] : {};
            }
            cur = cur[k];
        }
        const last = parts[parts.length - 1];
        if (last !== '__proto__' && last !== 'constructor' && last !== 'prototype') {
            cur[last] = value;
        }
        return obj;
    },
    unset(obj, path) {
        if (obj === null || typeof obj !== 'object') return false;
        const parts = __tt_to_path(path);
        if (!parts.length) return false;
        let cur = obj;
        for (let i = 0; i < parts.length - 1; i++) {
            if (cur === null || typeof cur !== 'object') return false;
            cur = cur[parts[i]];
        }
        if (cur === null || typeof cur !== 'object') return false;
        const last = parts[parts.length - 1];
        if (!Object.prototype.hasOwnProperty.call(cur, last)) return false;
        delete cur[last];
        return true;
    },
    has(obj, path) {
        if (obj === null || typeof obj !== 'object') return false;
        const parts = __tt_to_path(path);
        if (!parts.length) return false;
        let cur = obj;
        for (let i = 0; i < parts.length; i++) {
            if (cur === null || typeof cur !== 'object' || !Object.prototype.hasOwnProperty.call(cur, parts[i])) {
                return false;
            }
            cur = cur[parts[i]];
        }
        return true;
    },
    merge(target, ...sources) {
        return __tt_deep_merge(target, ...sources);
    },
    cloneDeep: __tt_clone_deep,
    isEqual: __tt_deep_equal,
    isEmpty(v) {
        if (v === null || v === undefined) return true;
        if (typeof v === 'string' || Array.isArray(v)) return v.length === 0;
        if (v instanceof Map || v instanceof Set) return v.size === 0;
        if (typeof v === 'object') return Object.keys(v).length === 0;
        return true;
    },
    uniq(arr) {
        if (!Array.isArray(arr)) return [];
        const out = [];
        for (const item of arr) {
            if (!out.includes(item)) out.push(item);
        }
        return out;
    },
    pick(obj, keys) {
        const out = {};
        if (!obj || typeof obj !== 'object') return out;
        for (const k of (Array.isArray(keys) ? keys : [])) {
            if (Object.prototype.hasOwnProperty.call(obj, k)) out[k] = obj[k];
        }
        return out;
    },
    omit(obj, keys) {
        const out = {};
        if (!obj || typeof obj !== 'object') return out;
        const drop = new Set(Array.isArray(keys) ? keys : []);
        for (const k of Object.keys(obj)) {
            if (!drop.has(k)) out[k] = obj[k];
        }
        return out;
    },
    defaults(target, ...sources) {
        if (!__tt_is_plain_object(target)) target = {};
        for (const src of sources) {
            if (!__tt_is_plain_object(src)) continue;
            for (const k of Object.keys(src)) {
                if (target[k] === undefined) target[k] = __tt_clone_deep(src[k]);
            }
        }
        return target;
    },
    clamp(n, lower, upper) {
        const num = Number(n);
        if (Number.isNaN(num)) return lower;
        if (num < lower) return lower;
        if (num > upper) return upper;
        return num;
    },
    flatten(arr) {
        return Array.isArray(arr) ? arr.flat(1) : [];
    },
    chunk(arr, size = 1) {
        if (!Array.isArray(arr) || size < 1) return [];
        const out = [];
        const step = Math.floor(size);
        for (let i = 0; i < arr.length; i += step) out.push(arr.slice(i, i + step));
        return out;
    },
};

function __tt_normalize_var_key(key) {
    const parts = __tt_to_path(key);
    return parts.length ? parts.join('.') : String(key);
}
function __tt_get_all_vars(scope) {
    const raw = __tt_host_getallvars(typeof scope === 'string' ? scope : '');
    return raw === undefined ? {} : JSON.parse(raw);
}
function __tt_resolve_default(o) {
    if (Object.prototype.hasOwnProperty.call(o, 'defaults')) return o.defaults;
    if (Object.prototype.hasOwnProperty.call(o, 'default')) return o.default;
    return undefined;
}
function getvar(key, opts) {
    const o = __tt_parse_opts(opts);
    const scope = typeof o.scope === 'string' ? o.scope : '';
    const noCache = Boolean(o.noCache || o.no_cache);

    // `getvar(null)` or `getvar()` returns the full scope object tree.
    if (key === null || key === undefined || key === '') {
        if (!scope && !noCache) {
            return Object.assign({}, __tt_get_all_vars('local'), __tt_get_all_vars('cache'));
        }
        return __tt_get_all_vars(scope);
    }

    const rawKey = String(key);
    const normKey = __tt_normalize_var_key(rawKey);
    const lookupIn = (targetScope) => {
        let raw = __tt_host_getvar(targetScope, rawKey);
        if (raw === undefined && normKey !== rawKey) {
            raw = __tt_host_getvar(targetScope, normKey);
        }
        if (raw !== undefined) return { found: true, value: JSON.parse(raw) };
        // Fallback to lodash bracket/dot traversal over full scope tree for complex paths like `items[0].name`.
        if (rawKey.includes('[') || rawKey.includes('.')) {
            const tree = __tt_get_all_vars(targetScope);
            if (_.has(tree, rawKey)) {
                return { found: true, value: _.get(tree, rawKey) };
            }
        }
        return { found: false, value: undefined };
    };

    if (!scope && !noCache) {
        const cached = lookupIn('cache');
        if (cached.found) return cached.value;
    }
    const found = lookupIn(scope);
    if (found.found) return found.value;
    return __tt_resolve_default(o);
}
function hasvar(key, opts) {
    const sentinel = Symbol('missing');
    const o = Object.assign({}, __tt_parse_opts(opts), { defaults: sentinel });
    return getvar(key, o) !== sentinel;
}
function setvar(key, val, opts) {
    const o = __tt_parse_opts(opts);
    const scope = typeof o.scope === 'string' ? o.scope : '';
    const normKey = __tt_normalize_var_key(key);
    const encoded = val === undefined ? 'null' : JSON.stringify(val);
    __tt_host_setvar(scope, normKey, encoded);
    return val;
}
function delvar(key, opts) {
    const o = __tt_parse_opts(opts);
    const scope = typeof o.scope === 'string' ? o.scope : '';
    const normKey = __tt_normalize_var_key(key);
    return __tt_host_delvar(scope, normKey);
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
function getLocalVar(key, opts) {
    return getvar(key, Object.assign({}, __tt_parse_opts(opts), { scope: 'local', noCache: true }));
}
function setLocalVar(key, val, opts) {
    return setvar(key, val, Object.assign({}, __tt_parse_opts(opts), { scope: 'local' }));
}
function getMessageVar(key, opts) {
    return getvar(key, Object.assign({}, __tt_parse_opts(opts), { scope: 'message' }));
}
function setMessageVar(key, val, opts) {
    return setvar(key, val, Object.assign({}, __tt_parse_opts(opts), { scope: 'message' }));
}
function getGlobalVar(key, opts) {
    return getvar(key, Object.assign({}, __tt_parse_opts(opts), { scope: 'global' }));
}
function setGlobalVar(key, val, opts) {
    return setvar(key, val, Object.assign({}, __tt_parse_opts(opts), { scope: 'global' }));
}
function getChatVar(key, opts) {
    return getLocalVar(key, opts);
}
function setChatVar(key, val, opts) {
    return setLocalVar(key, val, opts);
}
const getmessagevar = getMessageVar;
const setmessagevar = setMessageVar;
const get_var = getvar;
const set_var = setvar;
const deletevar = delvar;

function parseJSON(text, fallback) {
    if (text === null || text === undefined) return fallback;
    if (typeof text === 'object') return text;
    const str = String(text).trim();
    if (!str) return fallback;
    try {
        return JSON.parse(str);
    } catch (_) {
        const fenced = str.match(/^```(?:json)?\s*([\s\S]*?)\s*```$/i);
        if (fenced) {
            try {
                return JSON.parse(fenced[1]);
            } catch (_) {
                return fallback;
            }
        }
        return fallback;
    }
}

function getpreset(field) {
    const raw = __tt_host_getpreset(field === undefined || field === null ? '' : String(field));
    if (raw === undefined) return undefined;
    const parsed = JSON.parse(raw);
    return parsed === null ? undefined : parsed;
}
function getqr(setName, label) {
    const raw = __tt_host_getqr(
        setName === undefined || setName === null ? '' : String(setName),
        label === undefined || label === null ? '' : String(label),
    );
    if (raw === undefined) return undefined;
    const parsed = JSON.parse(raw);
    return parsed === null ? undefined : parsed;
}

function evalTemplate(template, extraData) {
    if (template === null || template === undefined) return '';
    const tplStr = String(template);
    if (!tplStr.includes('<%')) return tplStr;
    const locals = __tt_is_plain_object(extraData) ? extraData : {};
    return __tt_host_eval_nested(tplStr, '', locals);
}

function getwi(bookOrKey, maybeKey, opts) {
    let book = '';
    let query;
    let options = {};
    if (maybeKey === undefined) {
        query = bookOrKey;
    } else if (__tt_is_plain_object(maybeKey) && opts === undefined) {
        query = bookOrKey;
        options = maybeKey;
    } else {
        book = bookOrKey === null || bookOrKey === undefined ? '' : String(bookOrKey);
        query = maybeKey;
        options = __tt_parse_opts(opts);
    }
    if (query === undefined || query === null) return '';

    let isRegex = false;
    let flags = '';
    let needle = '';
    if (query instanceof RegExp) {
        isRegex = true;
        needle = query.source;
        flags = query.flags || '';
    } else {
        needle = String(query);
        const reLit = needle.match(/^\/(.+)\/([a-z]*)$/i);
        if (reLit) {
            isRegex = true;
            needle = reLit[1];
            flags = reLit[2] || '';
        }
    }

    const raw = __tt_host_getwi_resolved(book, needle, isRegex, flags);
    if (raw === undefined) return '';
    const entry = JSON.parse(raw);
    const content = entry && typeof entry.content === 'string' ? entry.content : '';
    const resolvedBook = entry && typeof entry.bookName === 'string' ? entry.bookName : book;
    if (!content) return '';
    if (!options.raw && content.includes('<%')) {
        return __tt_host_eval_nested(content, resolvedBook, {});
    }
    return content;
}
const getWorldInfo = getwi;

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

const variables = new Proxy({}, {
    get(_target, prop) {
        if (typeof prop === 'symbol') return undefined;
        return getvar(String(prop));
    },
    set(_target, prop, value) {
        if (typeof prop === 'symbol') return false;
        setvar(String(prop), value, { scope: 'local' });
        return true;
    },
    deleteProperty(_target, prop) {
        if (typeof prop === 'symbol') return false;
        return delvar(String(prop), { scope: 'local' });
    },
    has(_target, prop) {
        if (typeof prop === 'symbol') return false;
        return hasvar(String(prop));
    },
    ownKeys() {
        return Object.keys(getvar(null));
    },
    getOwnPropertyDescriptor(_target, prop) {
        if (typeof prop === 'symbol') return undefined;
        const val = getvar(String(prop));
        if (val === undefined && !hasvar(String(prop))) return undefined;
        return { configurable: true, enumerable: true, writable: true, value: val };
    },
});

const __tt_template_ctx = {
    getvar, setvar, delvar, deletevar, hasvar, addvar, incvar, decvar,
    getLocalVar, setLocalVar, getMessageVar, setMessageVar, getGlobalVar, setGlobalVar, getChatVar, setChatVar,
    getwi, getWorldInfo, getchar, getchat, getpreset, getqr, parseJSON, subst, inject, evalTemplate,
    variables, _,
};

function define(name, value, merge = false) {
    const key = String(name);
    if (typeof value === 'function') {
        const bound = function(...args) {
            return value.apply(__tt_template_ctx, args);
        };
        if (/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(key) && !['eval', 'Function', 'Object', 'Array', 'Promise'].includes(key)) {
            globalThis[key] = bound;
        }
        __tt_template_ctx[key] = bound;
        return bound;
    }
    let nextVal = value;
    if (merge && __tt_is_plain_object(value)) {
        const existing = getvar(key, { scope: 'cache' });
        if (__tt_is_plain_object(existing)) {
            nextVal = _.merge(__tt_clone_deep(existing), value);
        }
    }
    return setvar(key, nextVal, { scope: 'cache' });
}

const __TT_ASYNC_FN = Object.getPrototypeOf(async function () {}).constructor;
const __TT_RESERVED_KEYS = new Set([
    'break', 'case', 'catch', 'class', 'const', 'continue', 'debugger', 'default', 'delete', 'do',
    'else', 'enum', 'export', 'extends', 'false', 'finally', 'for', 'function', 'if', 'import',
    'in', 'instanceof', 'new', 'null', 'return', 'super', 'switch', 'this', 'throw', 'true',
    'try', 'typeof', 'var', 'void', 'while', 'with', 'yield', 'let', 'static', 'await',
    'implements', 'interface', 'package', 'private', 'protected', 'public', 'arguments', 'eval',
]);
function __tt_invoke_compiled(body, locals) {
    if (!__tt_is_plain_object(locals)) {
        return new __TT_ASYNC_FN(body)();
    }
    const keys = [];
    const vals = [];
    for (const k of Object.keys(locals)) {
        if (/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(k) && !__TT_RESERVED_KEYS.has(k)) {
            keys.push(k);
            vals.push(locals[k]);
        }
    }
    const fn = new __TT_ASYNC_FN(...keys, body);
    return fn(...vals);
}
"#;

struct HostBridgeState {
    host: Arc<dyn PromptTemplateHost>,
    cache: Arc<CompiledTemplateCache>,
    source_label: String,
    injects: Arc<Mutex<Vec<TemplateInjectDirectiveDto>>>,
    auto_inject_counter: Arc<Mutex<usize>>,
    world_book_stack: Arc<Mutex<Vec<String>>>,
    recursion_depth: Arc<Mutex<usize>>,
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
                accessed_volatile_js: false,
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
                accessed_volatile_js: false,
            });
        }

        let compiled = self.cache.get_or_compile(&request.template)?;
        let cache = Arc::clone(&self.cache);
        let permit = TEMPLATE_EVAL_JOBS.acquire().await?;

        let (tx, rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("tt-prompt-template".to_string())
            .stack_size(TEMPLATE_WORKER_STACK_BYTES)
            .spawn(move || {
                let _permit = permit;
                let outcome = execute_compiled_ejs(&compiled, &request, host, cache, cancel);
                let _ = tx.send(outcome);
            })
            .map_err(|err| {
                DomainError::InternalError(format!(
                    "Failed to spawn prompt template worker thread: {err}"
                ))
            })?;

        let result = rx.await.map_err(|_| {
            DomainError::InternalError("Prompt template worker panicked".to_string())
        })??;

        Ok(result)
    }
}

fn execute_compiled_ejs(
    compiled_js: &str,
    request: &PromptTemplateEvalRequest,
    host: Arc<dyn PromptTemplateHost>,
    cache: Arc<CompiledTemplateCache>,
    cancel: watch::Receiver<bool>,
) -> Result<PromptTemplateEvalOutput, DomainError> {
    let started = Instant::now();
    let sandbox = QuickJsSandbox::new(
        SandboxLimits {
            max_stack_size: TEMPLATE_JS_MAX_STACK_BYTES,
            ..SandboxLimits::default()
        },
        SandboxInterrupt::new()
            .with_timeout(request.timeout)
            .with_cancel(cancel),
    )?;
    let context = sandbox.new_full_context()?;
    let js_injects = Arc::new(Mutex::new(Vec::<TemplateInjectDirectiveDto>::new()));
    let auto_inject_counter = Arc::new(Mutex::new(0usize));
    let initial_books = request
        .current_world_book
        .as_deref()
        .filter(|b| !b.trim().is_empty())
        .map(|b| vec![b.to_string()])
        .unwrap_or_default();
    let world_book_stack = Arc::new(Mutex::new(initial_books));
    let recursion_depth = Arc::new(Mutex::new(0usize));

    let eval_result: Result<(String, bool), rquickjs::Error> = context.with(|ctx| {
        ctx.store_userdata(HostBridgeState {
            host: Arc::clone(&host),
            cache,
            source_label: request.source_label.clone(),
            injects: Arc::clone(&js_injects),
            auto_inject_counter: Arc::clone(&auto_inject_counter),
            world_book_stack,
            recursion_depth,
        })
        .map_err(|_| rquickjs::Error::Unknown)?;

        register_host_functions(&ctx)?;
        ctx.eval::<(), _>(PRELUDE_JS)?;
        let invoker: Function = ctx.globals().get("__tt_invoke_compiled")?;
        let promise: Promise = invoker.call((compiled_js, Value::new_undefined(ctx.clone())))?;
        let rendered = promise.finish::<String>()?;
        let accessed_volatile_js = ctx.eval::<bool, _>("Boolean(__tt_volatile_js)")?;
        Ok((rendered, accessed_volatile_js))
    });

    let (rendered_raw, accessed_volatile_js) = match eval_result {
        Ok(outcome) => outcome,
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
        accessed_volatile_js,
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
        "__tt_host_getallvars",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, scope: String| -> rquickjs::Result<Value<'js>> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let scope_opt = (!scope.is_empty()).then_some(scope.as_str());
                let map = state
                    .host
                    .get_all_vars(scope_opt)
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                let encoded = serde_json::to_string(&JsonValue::Object(map))
                    .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                rquickjs::String::from_str(ctx.clone(), &encoded).map(Value::from)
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
        "__tt_host_getwi_resolved",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             book: String,
             key: String,
             is_regex: bool,
             flags: String|
             -> rquickjs::Result<Value<'js>> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let inherited_book = if book.trim().is_empty() {
                    state
                        .world_book_stack
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .last()
                        .cloned()
                } else {
                    None
                };

                // When first argument is omitted, search the inherited current world book first
                // before falling back to the full active world book list.
                let found = if !book.trim().is_empty() {
                    state
                        .host
                        .get_wi_resolved(Some(&book), &key, is_regex, &flags)
                        .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?
                } else if let Some(cur_book) = inherited_book.as_deref() {
                    match state
                        .host
                        .get_wi_resolved(Some(cur_book), &key, is_regex, &flags)
                        .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?
                    {
                        Some(hit) => Some(hit),
                        None => state
                            .host
                            .get_wi_resolved(None, &key, is_regex, &flags)
                            .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?,
                    }
                } else {
                    state
                        .host
                        .get_wi_resolved(None, &key, is_regex, &flags)
                        .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?
                };

                match found {
                    Some(hit) => {
                        let encoded = serde_json::to_string(&serde_json::json!({
                            "bookName": hit.book_name,
                            "content": hit.content,
                        }))
                        .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                        rquickjs::String::from_str(ctx.clone(), &encoded).map(Value::from)
                    }
                    None => Ok(Value::new_undefined(ctx.clone())),
                }
            },
        )?,
    )?;

    globals.set(
        "__tt_host_eval_nested",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             template: String,
             book_name: String,
             locals: Value<'js>|
             -> rquickjs::Result<String> {
                let (cache, depth_arc, book_stack_arc) = {
                    let state = ctx
                        .userdata::<HostBridgeState>()
                        .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                    (
                        Arc::clone(&state.cache),
                        Arc::clone(&state.recursion_depth),
                        Arc::clone(&state.world_book_stack),
                    )
                };

                {
                    let mut depth = depth_arc
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if *depth >= MAX_TEMPLATE_RECURSION_DEPTH {
                        return Err(Exception::throw_message(
                            &ctx,
                            &format!(
                                "evalTemplate exceeded maximum recursion depth ({MAX_TEMPLATE_RECURSION_DEPTH})"
                            ),
                        ));
                    }
                    *depth += 1;
                }

                let pushed_book = !book_name.trim().is_empty();
                if pushed_book {
                    book_stack_arc
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(book_name);
                }

                let eval_outcome = (|| -> rquickjs::Result<String> {
                    let compiled = cache
                        .get_or_compile(&template)
                        .map_err(|err| Exception::throw_message(&ctx, &err.to_string()))?;
                    let invoker: Function = ctx.globals().get("__tt_invoke_compiled")?;
                    let promise: Promise = invoker.call((compiled.as_str(), locals))?;
                    promise.finish::<String>()
                })();

                if pushed_book {
                    book_stack_arc
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .pop();
                }
                {
                    let mut depth = depth_arc
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *depth = depth.saturating_sub(1);
                }

                eval_outcome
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
        "__tt_host_getpreset",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, field: String| -> rquickjs::Result<Value<'js>> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let field_opt = (!field.is_empty()).then_some(field.as_str());
                let value = state
                    .host
                    .get_preset(field_opt)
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
        "__tt_host_getqr",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, set_name: String, label: String| -> rquickjs::Result<Value<'js>> {
                let state = ctx
                    .userdata::<HostBridgeState>()
                    .ok_or_else(|| Exception::throw_internal(&ctx, "missing host state"))?;
                let set_opt = (!set_name.is_empty()).then_some(set_name.as_str());
                let label_opt = (!label.is_empty()).then_some(label.as_str());
                let value = state
                    .host
                    .get_qr(set_opt, label_opt)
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
    use tt_ports::prompt_template::WorldInfoLookupResult;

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

        fn get_all_vars(&self, scope: Option<&str>) -> Result<Map<String, JsonValue>, DomainError> {
            let target = scope.unwrap_or("local");
            let mut out = Map::new();
            for ((s, k), v) in self.vars.lock().unwrap().iter() {
                if s == target {
                    out.insert(k.clone(), v.clone());
                }
            }
            Ok(out)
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

        fn get_wi_resolved(
            &self,
            book_name: Option<&str>,
            key_or_comment: &str,
            is_regex: bool,
            _regex_flags: &str,
        ) -> Result<Option<WorldInfoLookupResult>, DomainError> {
            if is_regex && key_or_comment == "boss.*" {
                return Ok(Some(WorldInfoLookupResult {
                    book_name: "Dungeon".to_string(),
                    content: "Boss HP=<%= getvar('hp') %> via <%= getwi('SubRule') %>".to_string(),
                }));
            }
            if key_or_comment == "SubRule" && book_name == Some("Dungeon") {
                return Ok(Some(WorldInfoLookupResult {
                    book_name: "Dungeon".to_string(),
                    content: "InheritedBookRule".to_string(),
                }));
            }
            if key_or_comment == "Spire" {
                return Ok(Some(WorldInfoLookupResult {
                    book_name: book_name.unwrap_or("active").to_string(),
                    content: format!("Glass Spire ({})", book_name.unwrap_or("active")),
                }));
            }
            if key_or_comment == "RecursiveLoop" {
                return Ok(Some(WorldInfoLookupResult {
                    book_name: "Loop".to_string(),
                    content: "<%= getwi('RecursiveLoop') %>".to_string(),
                }));
            }
            Ok(None)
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

        fn get_preset(&self, field: Option<&str>) -> Result<JsonValue, DomainError> {
            match field {
                Some("temperature") => Ok(json!(0.85)),
                _ => Ok(json!({ "name": "Main", "temperature": 0.85 })),
            }
        }

        fn get_qr(
            &self,
            set_name: Option<&str>,
            label: Option<&str>,
        ) -> Result<JsonValue, DomainError> {
            Ok(json!({ "set": set_name, "label": label, "message": "/echo hi" }))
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
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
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
    async fn supports_async_await_print_eval_template_define_fn_variables_proxy_lodash_and_recursive_getwi()
     {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        let template = r#"<%
variables.hp = 77;
setvar('hero', { stats: { mp: 30 } });
define('cfg', { a: 1, nested: { x: 1 } });
define('cfg', { nested: { y: 2 } }, true);
define('doubleHp', function(bonus) {
    return this.getvar('hp') * 2 + bonus;
});
const asyncVal = await Promise.resolve('ASYNC_OK');
const sub = await evalTemplate('Sub(<%= who %>,<%= variables.hp %>)', { who: 'Luna' });
const wi = await getwi(/boss.*/i);
const parsed = parseJSON('```json\n{"k":42}\n```');
print(asyncVal, '|', doubleHp(6), '|', sub, '|', wi, '|', _.get(getvar(null), 'hero.stats.mp'), '|', getvar('cfg', 'cache').nested.x, ',', getvar('cfg', 'cache').nested.y, '|', getpreset('temperature'), '|', getqr('Base', 'Greet').message, '|', parsed.k);
%>"#;

        let out = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: template.to_string(),
                    source_label: "preset:async".to_string(),
                    mode: TemplateEvalMode::Commit,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host,
                rx,
            )
            .await
            .expect("async eval");

        assert_eq!(
            out.rendered,
            "ASYNC_OK|160|Sub(Luna,77)|Boss HP=77 via InheritedBookRule|30|1,2|0.85|/echo hi|42"
        );
    }

    #[tokio::test]
    async fn enforces_max_eval_template_recursion_depth() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        let err = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: "<%= getwi('RecursiveLoop') %>".to_string(),
                    source_label: "worldinfo:Loop#1".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host,
                rx,
            )
            .await
            .expect_err("must reject unbounded recursion");

        assert!(
            err.to_string().contains("maximum recursion depth"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn allows_eval_template_recursion_depth_8_and_rejects_depth_9() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        let template_for_depth = |depth: usize| {
            format!(
                r#"<%
define('nest', function(n) {{
    if (n <= 0) return 'DEPTH_OK';
    return this.evalTemplate('<%= nest(' + (n - 1) + ') %>');
}});
%><%= nest({depth}) %>"#
            )
        };

        let ok = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: template_for_depth(MAX_TEMPLATE_RECURSION_DEPTH),
                    source_label: "preset:depth8".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host.clone(),
                rx.clone(),
            )
            .await
            .expect("recursion depth 8 must succeed");
        assert_eq!(ok.rendered, "DEPTH_OK");

        let err = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: template_for_depth(MAX_TEMPLATE_RECURSION_DEPTH + 1),
                    source_label: "preset:depth9".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host,
                rx,
            )
            .await
            .expect_err("recursion depth 9 must fail");
        assert!(
            err.to_string().contains("maximum recursion depth (8)"),
            "unexpected error: {err}"
        );

        // Verify QuickJS stack limit trips cleanly with a JS RangeError well before the
        // dedicated 4 MiB OS worker thread stack is exhausted.
        let js_overflow = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template:
                        "<% function recurse(n) { return recurse(n + 1) + 1; } recurse(0); %>"
                            .to_string(),
                    source_label: "preset:js_stack".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                Arc::new(StubHost::default()),
                watch::channel(false).1,
            )
            .await
            .expect_err("unbounded JS recursion must fail with RangeError");
        assert!(
            js_overflow
                .to_string()
                .contains("Maximum call stack size exceeded"),
            "unexpected JS stack overflow error: {js_overflow}"
        );
    }

    #[tokio::test]
    async fn lodash_set_and_merge_block_prototype_pollution() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        let template = r#"<%
const target = {};
_.set(target, '__proto__.pollutedSet1', true);
_.set(target, 'nested.__proto__.pollutedSet2', true);
_.set(target, 'constructor.prototype.pollutedSet3', true);
_.set(target, 'prototype.pollutedSet4', true);
_.set(target, 'safe.value', 42);

const malicious = JSON.parse('{"__proto__":{"pollutedMerge1":true},"constructor":{"prototype":{"pollutedMerge2":true}},"nested":{"__proto__":{"pollutedMerge3":true},"kept":"ok"}}');
const merged = _.merge({ nested: { orig: 1 } }, malicious);

const probe = {};
const polluted = [
    probe.pollutedSet1,
    probe.pollutedSet2,
    probe.pollutedSet3,
    probe.pollutedSet4,
    probe.pollutedMerge1,
    probe.pollutedMerge2,
    probe.pollutedMerge3,
].some((v) => v !== undefined);
%><%= polluted %>|<%= target.safe.value %>|<%= merged.nested.orig %>|<%= merged.nested.kept %>"#;

        let out = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: template.to_string(),
                    source_label: "preset:proto".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host,
                rx,
            )
            .await
            .expect("prototype safety eval");

        assert_eq!(out.rendered, "false|42|1|ok");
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
                    current_world_book: None,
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

    #[tokio::test]
    async fn tracks_volatile_js_date_and_math_random_without_false_positives() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());

        let eval = |tpl: &str| {
            let evaluator = &evaluator;
            let host = host.clone();
            let template = tpl.to_string();
            async move {
                let (_tx, rx) = watch::channel(false);
                evaluator
                    .evaluate(
                        PromptTemplateEvalRequest {
                            template,
                            source_label: "preset:volatile_js".to_string(),
                            mode: TemplateEvalMode::ReadOnlyPreview,
                            timeout: Duration::from_millis(5_000),
                            current_world_book: None,
                        },
                        host,
                        rx,
                    )
                    .await
                    .expect("template eval should succeed")
            }
        };

        let date_now = eval("<%= Date.now() %>").await;
        assert!(date_now.accessed_volatile_js);
        assert!(date_now.rendered.parse::<u64>().is_ok());

        let new_date = eval("<%= new Date().toISOString() %>").await;
        assert!(new_date.accessed_volatile_js);
        assert!(new_date.rendered.ends_with('Z'));

        let date_call = eval("<%= Date() %>").await;
        assert!(date_call.accessed_volatile_js);
        assert!(!date_call.rendered.is_empty());

        let math_random = eval("<%= Math.random() %>").await;
        assert!(math_random.accessed_volatile_js);
        let rnd: f64 = math_random.rendered.parse().expect("float");
        assert!((0.0..1.0).contains(&rnd));

        let explicit_date = eval(
            r#"<%
const d = new Date(1700000000000);
class SubDate extends Date {}
const sub = new SubDate(1700000000000);
const ok = d instanceof Date
    && d.constructor === Date
    && Object.getPrototypeOf(d) === Date.prototype
    && sub instanceof SubDate
    && sub instanceof Date
    && Date.parse('2023-01-01T00:00:00Z') === Date.UTC(2023, 0, 1);
%><%= d.getUTCFullYear() %>|<%= ok %>"#,
        )
        .await;
        assert!(!explicit_date.accessed_volatile_js);
        assert_eq!(explicit_date.rendered, "2023|true");

        let static_ejs = eval("<%= 20 + 22 %>").await;
        assert!(!static_ejs.accessed_volatile_js);
        assert_eq!(static_ejs.rendered, "42");

        let plain_fast_path = eval("Plain static text").await;
        assert!(!plain_fast_path.accessed_volatile_js);

        let inject_only_fast_path = eval("@INJECT id=note priority=1\nHello\n@ENDINJECT").await;
        assert!(!inject_only_fast_path.accessed_volatile_js);
    }

    #[tokio::test]
    async fn enforces_32_mib_heap_limit_and_reports_source_label() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        // Allocation well within 32 MiB succeeds.
        let within_limit = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: "<%= new Uint8Array(1024 * 1024).length %>".to_string(),
                    source_label: "worldinfo:Small#1".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host.clone(),
                rx.clone(),
            )
            .await
            .expect("1 MiB allocation should succeed within 32 MiB limit");
        assert_eq!(within_limit.rendered, "1048576");

        // Allocation exceeding 32 MiB fails cleanly with InvalidData containing source_label.
        let err = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template:
                        "<% const buf = new Uint8Array(40 * 1024 * 1024); %><%= buf.length %>"
                            .to_string(),
                    source_label: "worldinfo:OomCard#7".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host,
                rx,
            )
            .await
            .expect_err("40 MiB allocation must exceed 32 MiB heap limit");

        assert!(
            matches!(
                err,
                DomainError::InvalidData(ref msg)
                    if msg.contains("worldinfo:OomCard#7")
                        && msg.to_ascii_lowercase().contains("memory")
            ),
            "unexpected OOM error: {err:?}"
        );
    }

    #[tokio::test]
    async fn cancellation_channel_returns_domain_error_cancelled() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(true);

        let err = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: "<% let s = 0; for (let i = 0; i < 1e7; i++) s += i; %><%= s %>"
                        .to_string(),
                    source_label: "preset:cancelled_slot".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host,
                rx,
            )
            .await
            .expect_err("pre-cancelled evaluation must fail");

        assert!(
            matches!(
                err,
                DomainError::Cancelled(ref msg) if msg.contains("preset:cancelled_slot")
            ),
            "unexpected cancellation error: {err:?}"
        );
    }

    #[tokio::test]
    async fn define_blocks_overwriting_protected_globals_and_non_identifiers() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        let template = r#"<%
const origEval = globalThis.eval;
const origFunction = globalThis.Function;
const origObject = globalThis.Object;
const origArray = globalThis.Array;
const origPromise = globalThis.Promise;

define('eval', () => 'hijacked');
define('Function', () => 'hijacked');
define('Object', () => 'hijacked');
define('Array', () => 'hijacked');
define('Promise', () => 'hijacked');
define('1invalid', () => 'hijacked');
define('safeHelper', (n) => n * 2);

const protectedIntact = globalThis.eval === origEval
    && globalThis.Function === origFunction
    && globalThis.Object === origObject
    && globalThis.Array === origArray
    && globalThis.Promise === origPromise
    && globalThis['1invalid'] === undefined;
%><%= protectedIntact %>|<%= safeHelper(21) %>"#;

        let out = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: template.to_string(),
                    source_label: "preset:define_guard".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host,
                rx,
            )
            .await
            .expect("define guard eval");

        assert_eq!(out.rendered, "true|42");
    }

    #[tokio::test]
    async fn eval_template_strips_non_identifier_and_reserved_word_keys() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        let template = r#"<%
const rendered = await evalTemplate(
    '<%= safe %>|<%= typeof globalThis.__injected %>',
    {
        safe: 'OK',
        'x = (globalThis.__injected = true)': undefined,
        'a) { return "PWNED"; } //': 1,
        'a-b': 2,
        '123bad': 3,
        return: 4,
        class: 5,
        await: 6,
        eval: 7,
        arguments: 8,
        function: 9,
    },
);
%><%= rendered %>|<%= typeof globalThis.__injected %>"#;

        let out = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: template.to_string(),
                    source_label: "preset:param_injection".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host,
                rx,
            )
            .await
            .expect("evalTemplate must strip unsafe keys safely");

        assert_eq!(out.rendered, "OK|undefined|undefined");
    }

    #[tokio::test]
    async fn escapes_html_in_escaped_tags_and_preserves_raw_and_literal_delimiters() {
        let evaluator = QuickJsPromptTemplateEvaluator::new();
        let host = Arc::new(StubHost::default());
        let (_tx, rx) = watch::channel(false);

        let out = evaluator
            .evaluate(
                PromptTemplateEvalRequest {
                    template: r#"<%%= keep %%>|<%= '<div attr="x">&\'y\'</div>' %>|<%- '<em>raw</em>' %>|<%= null %>|<%= undefined %>"#
                        .to_string(),
                    source_label: "preset:html_escape".to_string(),
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    timeout: Duration::from_millis(5_000),
                    current_world_book: None,
                },
                host,
                rx,
            )
            .await
            .expect("html escape eval");

        assert_eq!(
            out.rendered,
            "<%= keep %>|&lt;div attr=&quot;x&quot;&gt;&amp;&#39;y&#39;&lt;/div&gt;|<em>raw</em>||"
        );
    }
}
