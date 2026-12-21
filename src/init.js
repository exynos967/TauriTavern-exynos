// Application bootstrap.

const importMapCache = new WeakMap();

function detectPerfEnabled() {
    try {
        if (globalThis.localStorage?.getItem('tt:perf') === '1') {
            return true;
        }
    } catch {
        // Ignore storage access failures.
    }

    try {
        const search = String(globalThis.location?.search || '');
        if (!search) {
            return false;
        }
        const params = new URLSearchParams(search);
        return params.get('ttPerf') === '1' || params.get('tt_perf') === '1';
    } catch {
        return false;
    }
}

function safePerfMark(name, detail) {
    try {
        performance?.mark?.(name, detail ? { detail } : undefined);
    } catch {
        // Ignore unsupported mark calls.
    }
}

function safePerfMeasure(name, startMark, endMark) {
    try {
        performance?.measure?.(name, startMark, endMark);
    } catch {
        // Ignore unsupported measure calls.
    }
}

function isUrlLikeSpecifier(specifier) {
    if (specifier.startsWith('/') || specifier.startsWith('./') || specifier.startsWith('../')) {
        return true;
    }
    try {
        new URL(specifier);
        return true;
    } catch {
        return false;
    }
}

function getStaticImportMap(doc) {
    if (!doc || typeof doc !== 'object') {
        return null;
    }
    if (importMapCache.has(doc)) {
        return importMapCache.get(doc);
    }

    let imports = null;
    try {
        const script = typeof doc.querySelector === 'function'
            ? doc.querySelector('script[type="importmap"]')
            : null;
        const text = script?.textContent;
        if (typeof text === 'string' && text.trim()) {
            const parsed = JSON.parse(text);
            if (parsed && typeof parsed === 'object' && parsed.imports && typeof parsed.imports === 'object') {
                imports = parsed.imports;
            }
        }
    } catch {
        imports = null;
    }

    importMapCache.set(doc, imports);
    return imports;
}

function resolveFromStaticImportMap(specifier, doc, baseUrl) {
    const imports = getStaticImportMap(doc);
    if (!imports) {
        return null;
    }

    let parsedBase = null;
    let resolvedUrl = null;
    const isUrlLike = isUrlLikeSpecifier(specifier);
    if (isUrlLike) {
        try {
            parsedBase = new URL(baseUrl);
            resolvedUrl = new URL(specifier, parsedBase);
        } catch {
            parsedBase = null;
            resolvedUrl = null;
        }
    }

    const isSameOrigin = Boolean(
        resolvedUrl
        && parsedBase
        && resolvedUrl.protocol === parsedBase.protocol
        && resolvedUrl.host === parsedBase.host,
    );
    const rootRelativeKey = isSameOrigin
        ? `${resolvedUrl.pathname}${resolvedUrl.search}${resolvedUrl.hash}`
        : null;

    // Fast path for exact root-relative, raw, or full-URL import map keys.
    for (const candidate of [rootRelativeKey, specifier, resolvedUrl?.href]) {
        if (candidate && Object.prototype.hasOwnProperty.call(imports, candidate)) {
            const target = imports[candidate];
            if (typeof target === 'string' && target.length > 0) {
                return target;
            }
        }
    }

    // Fallback to normalized URL equality and longest trailing-slash prefix matching.
    let bestPrefixLength = -1;
    let bestPrefixTarget = null;

    for (const [key, value] of Object.entries(imports)) {
        if (typeof value !== 'string' || value.length === 0) {
            continue;
        }

        if (resolvedUrl && parsedBase && isUrlLikeSpecifier(key)) {
            let normalizedKeyHref;
            try {
                normalizedKeyHref = new URL(key, parsedBase).href;
            } catch {
                continue;
            }

            if (normalizedKeyHref === resolvedUrl.href) {
                return value;
            }

            if (
                key.endsWith('/')
                && value.endsWith('/')
                && normalizedKeyHref.endsWith('/')
                && resolvedUrl.href.startsWith(normalizedKeyHref)
                && normalizedKeyHref.length > bestPrefixLength
            ) {
                bestPrefixLength = normalizedKeyHref.length;
                bestPrefixTarget = `${value}${resolvedUrl.href.slice(normalizedKeyHref.length)}`;
            }
        } else if (
            !isUrlLike
            && key.endsWith('/')
            && value.endsWith('/')
            && specifier.startsWith(key)
            && key.length > bestPrefixLength
        ) {
            bestPrefixLength = key.length;
            bestPrefixTarget = `${value}${specifier.slice(key.length)}`;
        }
    }

    return bestPrefixTarget;
}

/**
 * Resolves the specifier used on each retry attempt. On retries (`attempt > 0`),
 * resolves via `import.meta.resolve` when available and falls back to the static
 * `<script type="importmap">` so cache-busting query params stay on bundled targets.
 */
export function resolveRetrySpecifier(specifier, attempt, deps) {
    if (attempt === 0) {
        return specifier;
    }

    const metaResolve = deps && 'metaResolve' in deps
        ? deps.metaResolve
        : (typeof import.meta?.resolve === 'function' ? (s) => import.meta.resolve(s) : undefined);

    let resolved = null;
    if (typeof metaResolve === 'function') {
        try {
            const candidate = metaResolve(specifier);
            if (typeof candidate === 'string' && candidate.length > 0) {
                resolved = candidate;
            }
        } catch {
            resolved = null;
        }
    }

    if (!resolved) {
        const doc = deps && 'document' in deps ? deps.document : globalThis.document;
        const loc = deps && 'location' in deps ? deps.location : globalThis.location;
        const baseUrl = deps?.baseUrl || doc?.baseURI || loc?.href || 'http://localhost/';
        resolved = resolveFromStaticImportMap(specifier, doc, baseUrl) || specifier;
    }

    const now = typeof deps?.now === 'function' ? deps.now : Date.now;
    const hashIndex = resolved.indexOf('#');
    const withoutHash = hashIndex === -1 ? resolved : resolved.slice(0, hashIndex);
    const hash = hashIndex === -1 ? '' : resolved.slice(hashIndex);
    const separator = withoutHash.includes('?') ? '&' : '?';
    return `${withoutHash}${separator}tt_retry=${attempt}&t=${now()}${hash}`;
}

/**
 * Dynamic import with retry — works around Android WebView transiently failing
 * to serve modules via the asset protocol while first-launch I/O is in progress.
 */
export async function importWithRetry(specifier, retries = 8, delay = 500, deps = undefined) {
    const importer = typeof deps?.importer === 'function'
        ? deps.importer
        : (target) => import(target);
    const warn = typeof deps?.warn === 'function' ? deps.warn : console.warn;

    for (let i = 0; i <= retries; i++) {
        try {
            return await importer(resolveRetrySpecifier(specifier, i, deps));
        } catch (error) {
            if (i === retries) throw error;
            warn(`TauriTavern: import('${specifier}') attempt ${i + 1} failed, retrying in ${delay}ms…`);
            if (delay > 0) {
                await new Promise(r => setTimeout(r, delay));
            }
        }
    }
}

async function initializeApplication(perfEnabled) {
    if (perfEnabled) {
        safePerfMark('tt:init:start');
    }

    try {
        await window.__TAURITAVERN_DEV_SW_READY__;

        if (!('structuredClone' in globalThis)) {
            await importWithRetry('./lib/structured-clone/monkey-patch.js');
        }

        // lib.js statically imports ./dist/lib.core.bundle.js, so this guarantees
        // core library exports are ready before loading the app. Heavy optional
        // libs are loaded on demand from ./dist/lib.optional.bundle.js.
        if (perfEnabled) {
            safePerfMark('tt:init:import:lib:start');
        }
        await importWithRetry('./lib.js');
        if (perfEnabled) {
            safePerfMark('tt:init:import:lib:end');
            safePerfMeasure('tt:init:import:lib', 'tt:init:import:lib:start', 'tt:init:import:lib:end');
        }

        if (perfEnabled) {
            safePerfMark('tt:init:import:tauri-main:start');
        }
        await importWithRetry('./tauri-main.js');
        if (perfEnabled) {
            safePerfMark('tt:init:import:tauri-main:end');
            safePerfMeasure('tt:init:import:tauri-main', 'tt:init:import:tauri-main:start', 'tt:init:import:tauri-main:end');
        }

        if (perfEnabled) {
            safePerfMark('tt:init:import:app:start');
        }
        await importWithRetry('./script.js');
        if (perfEnabled) {
            safePerfMark('tt:init:import:app:end');
            safePerfMeasure('tt:init:import:app', 'tt:init:import:app:start', 'tt:init:import:app:end');
        }
    } catch (error) {
        // Loading the dialog must not delay or replace the startup error.
        void importWithRetry('./scripts/tauri/startup/startup-status-overlay.js')
            .then(({ showStartupFailure }) => showStartupFailure(error));
        throw error;
    } finally {
        if (perfEnabled) {
            safePerfMark('tt:init:end');
            safePerfMeasure('tt:init:total', 'tt:init:start', 'tt:init:end');
        }
    }
}

function bootstrapBrowserApplication() {
    window.__TAURI_RUNNING__ = true;

    // In some WebKit builds, `location.href` may omit the trailing slash for origin-only
    // URLs (e.g. `tauri://localhost`). jQuery UI Tabs uses `anchor.href` vs
    // `location.href` (sans hash) to decide whether a tab is local; the mismatch can
    // cause it to treat hash tabs as remote and AJAX-load the current document into a
    // tab panel. Normalize the URL early to match `document.baseURI`.
    if (
        globalThis.location?.protocol === 'tauri:'
        && globalThis.document?.baseURI
        && globalThis.document.baseURI.endsWith('/')
        && globalThis.location.href === globalThis.document.baseURI.slice(0, -1)
    ) {
        globalThis.history.replaceState(null, '', globalThis.document.baseURI);
    }

    const perfEnabled = detectPerfEnabled();
    globalThis.__TAURITAVERN_PERF_ENABLED__ = perfEnabled;
    void initializeApplication(perfEnabled);
}

if (typeof window !== 'undefined' && typeof document !== 'undefined') {
    bootstrapBrowserApplication();
}
