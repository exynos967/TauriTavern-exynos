// @ts-check

/** @type {Map<string, Promise<void>>} */
const inflightScripts = new Map();
/** @type {Map<string, Promise<void>>} */
const inflightStylesheets = new Map();

/**
 * Resolves a root-relative frontend asset path against the current document base.
 * @param {string} href
 * @returns {string}
 */
function normalizeAssetHref(href) {
    const clean = String(href || '').replace(/^\/+/, '');
    return new URL(`/${clean}`, globalThis.location?.href || document.baseURI).href;
}

/**
 * @returns {any}
 */
function getJQuery() {
    const root = /** @type {any} */ (globalThis);
    return root.jQuery ?? root.$ ?? null;
}

/**
 * Loads a classic `<script>` once and deduplicates concurrent callers.
 * @param {string} src
 * @returns {Promise<void>}
 */
export function ensureScriptLoaded(src) {
    const absoluteHref = normalizeAssetHref(src);
    const existingPromise = inflightScripts.get(absoluteHref);
    if (existingPromise) {
        return existingPromise;
    }

    for (const script of Array.from(document.scripts)) {
        if (script.src === absoluteHref && script.dataset.ttLazyState !== 'loading') {
            const resolved = Promise.resolve();
            inflightScripts.set(absoluteHref, resolved);
            return resolved;
        }
    }

    /** @type {Promise<void>} */
    const promise = new Promise((resolve, reject) => {
        const script = document.createElement('script');
        script.src = absoluteHref;
        script.async = false;
        script.dataset.ttLazyState = 'loading';
        script.addEventListener('load', () => {
            script.dataset.ttLazyState = 'loaded';
            resolve();
        }, { once: true });
        script.addEventListener('error', () => {
            inflightScripts.delete(absoluteHref);
            script.remove();
            reject(new Error(`LazyAssetLoader: failed to load script ${src}`));
        }, { once: true });
        (document.head || document.documentElement).appendChild(script);
    });

    inflightScripts.set(absoluteHref, promise);
    return promise;
}

/**
 * Finds the core application stylesheet so lazy vendor base sheets insert before it,
 * preserving the cascade order: vendor base CSS < app styles & overrides < user/extension CSS.
 * @returns {HTMLLinkElement | null}
 */
function findAppStylesAnchor() {
    const head = document.head;
    if (!head) {
        return null;
    }

    for (const link of Array.from(head.querySelectorAll('link[rel="stylesheet"]'))) {
        if (!(link instanceof HTMLLinkElement)) {
            continue;
        }
        try {
            const pathname = new URL(link.href, document.baseURI).pathname;
            if (pathname.endsWith('/dist/app-styles.bundle.css')) {
                return link;
            }
        } catch {
            // Ignore malformed stylesheet URLs while scanning for the app-styles anchor.
        }
    }
    return null;
}

/**
 * Loads a `<link rel="stylesheet">` once and deduplicates concurrent callers.
 * @param {string} href
 * @returns {Promise<void>}
 */
export function ensureStylesheetLoaded(href) {
    const absoluteHref = normalizeAssetHref(href);
    const existingPromise = inflightStylesheets.get(absoluteHref);
    if (existingPromise) {
        return existingPromise;
    }

    for (const link of Array.from(document.querySelectorAll('link[rel="stylesheet"]'))) {
        if (link instanceof HTMLLinkElement && link.href === absoluteHref) {
            const resolved = Promise.resolve();
            inflightStylesheets.set(absoluteHref, resolved);
            return resolved;
        }
    }

    const anchor = findAppStylesAnchor();
    const parent = anchor?.parentNode ?? null;
    if (!anchor || !parent) {
        return Promise.reject(new Error(`LazyAssetLoader: missing /dist/app-styles.bundle.css stylesheet anchor before loading ${href}`));
    }

    /** @type {Promise<void>} */
    const promise = new Promise((resolve, reject) => {
        const link = document.createElement('link');
        link.rel = 'stylesheet';
        link.href = absoluteHref;
        link.addEventListener('load', () => resolve(), { once: true });
        link.addEventListener('error', () => {
            inflightStylesheets.delete(absoluteHref);
            link.remove();
            reject(new Error(`LazyAssetLoader: failed to load stylesheet ${href}`));
        }, { once: true });
        parent.insertBefore(link, anchor);
    });

    inflightStylesheets.set(absoluteHref, promise);
    return promise;
}

/** @type {Promise<void> | null} */
let jqueryUiPromise = null;
/** @type {Promise<void> | null} */
let select2Promise = null;
/** @type {Promise<void> | null} */
let cropperPromise = null;

/**
 * Ensures jQuery UI + Touch Punch + stylesheet are loaded once.
 * @returns {Promise<void>}
 */
export function ensureJQueryUiLoaded() {
    const jq = getJQuery();
    if (typeof jq?.fn?.sortable === 'function' && typeof jq?.fn?.autocomplete === 'function') {
        return Promise.resolve();
    }
    if (jqueryUiPromise) {
        return jqueryUiPromise;
    }

    jqueryUiPromise = (async () => {
        const cssPromise = ensureStylesheetLoaded('css/jquery-ui.min.css');
        await ensureScriptLoaded('lib/jquery-ui.min.js');
        await ensureScriptLoaded('lib/jquery.ui.touch-punch.min.js');
        await cssPromise;
    })().catch((error) => {
        jqueryUiPromise = null;
        throw error;
    });
    return jqueryUiPromise;
}

/**
 * Ensures Select2 + search placeholder + accessibility patch + stylesheet are loaded once.
 * @returns {Promise<void>}
 */
export function ensureSelect2Loaded() {
    const jq = getJQuery();
    if (typeof jq?.fn?.select2 === 'function') {
        return Promise.resolve();
    }
    if (select2Promise) {
        return select2Promise;
    }

    select2Promise = (async () => {
        const cssPromise = ensureStylesheetLoaded('css/select2.min.css');
        await ensureScriptLoaded('lib/select2.min.js');
        await Promise.all([
            ensureScriptLoaded('lib/select2-search-placeholder.js'),
            ensureScriptLoaded('scripts/select2-accessibility.js'),
            cssPromise,
        ]);
    })().catch((error) => {
        select2Promise = null;
        throw error;
    });
    return select2Promise;
}

/**
 * Ensures Cropper.js + jQuery wrapper + stylesheet are loaded once.
 * @returns {Promise<void>}
 */
export function ensureCropperLoaded() {
    const jq = getJQuery();
    if (typeof jq?.fn?.cropper === 'function') {
        return Promise.resolve();
    }
    if (cropperPromise) {
        return cropperPromise;
    }

    cropperPromise = (async () => {
        const cssPromise = ensureStylesheetLoaded('css/cropper.min.css');
        await ensureScriptLoaded('lib/cropper.min.js');
        await ensureScriptLoaded('lib/jquery-cropper.min.js');
        await cssPromise;
    })().catch((error) => {
        cropperPromise = null;
        throw error;
    });
    return cropperPromise;
}

/**
 * Ensures `<toolcool-color-picker>` custom element script is loaded once.
 * @returns {Promise<void>}
 */
export function ensureColorPickerLoaded() {
    if (globalThis.customElements?.get('toolcool-color-picker')) {
        return Promise.resolve();
    }
    return ensureScriptLoaded('lib/toolcool-color-picker.js');
}

/**
 * Ensures jQuery izoomify plugin is loaded once.
 * @returns {Promise<void>}
 */
export function ensureIzoomifyLoaded() {
    const jq = getJQuery();
    if (typeof jq?.fn?.izoomify === 'function') {
        return Promise.resolve();
    }
    return ensureScriptLoaded('lib/jquery.izoomify.js');
}
