import { hostPlatform } from './util/host-identity.js';
import { DOMPurify, Handlebars } from '../lib.js';
import { applyLocale, applyLocaleToContainer, onLocaleApplied } from './i18n.js';
import { invoke } from '../tauri-bridge.js';

/**
 * @type {Map<string, { render: (data?: Record<string, any>) => string, isStatic: boolean }>}
 * @description Cache for compiled or static templates.
 */
const TEMPLATE_CACHE = new Map();
/** @type {Map<string, Promise<{ render: (data?: Record<string, any>) => string, isStatic: boolean }>>} */
const INFLIGHT_TEMPLATES = new Map();
/** @type {Map<string, string>} */
const STATIC_RENDER_CACHE = new Map();
/** @type {Map<string, string>} */
const STATIC_SANITIZED_CACHE = new Map();
/** @type {Map<string, string>} */
const FINALIZED_TEMPLATE_CACHE = new Map();
const MAX_FINALIZED_TEMPLATE_CACHE = 128;
const MAX_FINALIZED_TEMPLATE_CACHE_ENTRY_CHARS = 64 * 1024;

/**
 * Clears cached finalized template outputs (e.g., after sanitizer/locale hook changes or in tests).
 */
export function clearFinalizedTemplateCache() {
    FINALIZED_TEMPLATE_CACHE.clear();
}

function compileTemplateEntry(templateContent) {
    if (!templateContent.includes('{{')) {
        return { render: () => templateContent, isStatic: true };
    }
    return { render: Handlebars.compile(templateContent), isStatic: false };
}

/**
 * Sanitizes and optionally localizes rendered HTML in a single DOM parse pass.
 * Caches exact finalized outputs within the per-entry size cap (preserving full DOMPurify sanitization).
 * @param {string} html
 * @param {boolean} sanitize
 * @param {boolean} localize
 * @returns {string}
 */
function finalizeRenderedTemplate(html, sanitize, localize) {
    const htmlText = typeof html === 'string' ? html : String(html ?? '');
    const cacheable = htmlText.length <= MAX_FINALIZED_TEMPLATE_CACHE_ENTRY_CHARS;
    const lang = localize ? (document.documentElement.lang || '') : '';
    const cacheKey = cacheable ? `${sanitize ? 1 : 0}|${localize ? 1 : 0}|${lang}\0${htmlText}` : '';
    if (cacheable) {
        const cached = FINALIZED_TEMPLATE_CACHE.get(cacheKey);
        if (cached !== undefined) {
            return cached;
        }
    }

    let result;
    if (sanitize && localize) {
        const fragment = DOMPurify.sanitize(htmlText, { RETURN_DOM_FRAGMENT: true });
        applyLocaleToContainer(fragment);
        const wrapper = document.createElement('div');
        wrapper.appendChild(fragment);
        result = wrapper.innerHTML;
    } else {
        result = htmlText;
        if (sanitize) {
            result = DOMPurify.sanitize(result);
        }
        if (localize) {
            result = applyLocale(result);
        }
    }

    if (cacheable && result.length <= MAX_FINALIZED_TEMPLATE_CACHE_ENTRY_CHARS) {
        if (FINALIZED_TEMPLATE_CACHE.size >= MAX_FINALIZED_TEMPLATE_CACHE) {
            FINALIZED_TEMPLATE_CACHE.clear();
        }
        FINALIZED_TEMPLATE_CACHE.set(cacheKey, result);
    }
    return result;
}

/**
 * Finalizes a static template while caching its DOMPurify-sanitized output across locale changes.
 * @param {string} templateKey
 * @param {string} rawHtml
 * @param {boolean} sanitize
 * @param {boolean} localize
 * @returns {string}
 */
function finalizeStaticTemplate(templateKey, rawHtml, sanitize, localize) {
    const lang = localize ? (document.documentElement.lang || '') : '';
    const renderKey = `${templateKey}|${lang}|${sanitize ? 1 : 0}|${localize ? 1 : 0}`;
    const cachedHtml = STATIC_RENDER_CACHE.get(renderKey);
    if (cachedHtml !== undefined) {
        return cachedHtml;
    }
    let rendered;
    if (sanitize) {
        let sanitized = STATIC_SANITIZED_CACHE.get(templateKey);
        if (sanitized === undefined) {
            const fragment = DOMPurify.sanitize(rawHtml, { RETURN_DOM_FRAGMENT: true });
            const wrapper = document.createElement('div');
            wrapper.appendChild(fragment);
            sanitized = wrapper.innerHTML;
            STATIC_SANITIZED_CACHE.set(templateKey, sanitized);
            if (localize && sanitized.includes('data-i18n')) {
                applyLocaleToContainer(wrapper);
                rendered = wrapper.innerHTML;
            } else {
                rendered = sanitized;
            }
        } else {
            rendered = localize && sanitized.includes('data-i18n') ? applyLocale(sanitized) : sanitized;
        }
    } else {
        rendered = localize && rawHtml.includes('data-i18n') ? applyLocale(rawHtml) : rawHtml;
    }
    STATIC_RENDER_CACHE.set(renderKey, rendered);
    return rendered;
}

/**
 * Tracks parsed inert template roots (from `<template>` or `<script type="text/html">`)
 * and detached imported template prototypes whose contents have already been localized.
 * @type {WeakMap<Node, string>}
 */
const LOCALIZED_TEMPLATES = new WeakMap();
/** @type {Set<Node>} */
const CAPTURED_TEMPLATES = new Set();
/** @type {WeakMap<HTMLScriptElement, HTMLTemplateElement>} */
const PARSED_SCRIPT_TEMPLATES = new WeakMap();

onLocaleApplied(() => {
    STATIC_RENDER_CACHE.clear();
    FINALIZED_TEMPLATE_CACHE.clear();
    const lang = document.documentElement.lang || '';
    for (const root of CAPTURED_TEMPLATES) {
        if (LOCALIZED_TEMPLATES.get(root) !== lang) {
            const scope = root instanceof HTMLTemplateElement ? root.content : root;
            applyLocaleToContainer(scope);
            LOCALIZED_TEMPLATES.set(root, lang);
        }
    }
});

function ensureTemplateLocalized(root) {
    CAPTURED_TEMPLATES.add(root);
    const lang = document.documentElement.lang || '';
    if (LOCALIZED_TEMPLATES.get(root) !== lang) {
        const scope = root instanceof HTMLTemplateElement ? root.content : root;
        applyLocaleToContainer(scope);
        LOCALIZED_TEMPLATES.set(root, lang);
    }
}

/**
 * Resolves a `<template>` or lazy `<script type="text/html">` element into an `HTMLTemplateElement`.
 * Script-backed templates allocate zero child DOM nodes until first access.
 * @param {Element | null} root
 * @returns {HTMLTemplateElement | null}
 */
export function resolveTemplateContainer(root) {
    if (root instanceof HTMLTemplateElement) {
        return root;
    }
    if (root instanceof HTMLScriptElement && root.type === 'text/html') {
        let parsed = PARSED_SCRIPT_TEMPLATES.get(root);
        if (!parsed) {
            parsed = document.createElement('template');
            parsed.innerHTML = root.textContent || '';
            PARSED_SCRIPT_TEMPLATES.set(root, parsed);
        }
        return parsed;
    }
    return null;
}

/**
 * Resolves a DOM template element, importing from inert `<template>.content` (or `<script type="text/html">`)
 * into `document` so `ownerDocument.defaultView` is always the live Window (required by jQuery/Select2/CodeMirror).
 * @param {string} templateSelector e.g. '#character_template' or 'character_template'
 * @param {string | null} [childSelector] Optional selector inside the template
 * @returns {JQuery<HTMLElement>}
 */
export function queryTemplateElement(templateSelector, childSelector = null) {
    const id = templateSelector.startsWith('#') ? templateSelector.slice(1) : templateSelector;
    const root = document.getElementById(id);
    if (!root) {
        return /** @type {JQuery<HTMLElement>} */ ($());
    }

    const templateRoot = resolveTemplateContainer(root);
    if (templateRoot) {
        ensureTemplateLocalized(templateRoot);
        if (!childSelector) {
            const imported = document.importNode(templateRoot.content, true);
            return /** @type {JQuery<HTMLElement>} */ ($(imported));
        }
        const match = templateRoot.content.querySelector(childSelector);
        if (!match) {
            return /** @type {JQuery<HTMLElement>} */ ($());
        }
        const imported = document.importNode(match, true);
        CAPTURED_TEMPLATES.add(imported);
        LOCALIZED_TEMPLATES.set(imported, document.documentElement.lang || '');
        return /** @type {JQuery<HTMLElement>} */ ($(imported));
    }

    if (!childSelector) {
        return /** @type {JQuery<HTMLElement>} */ ($(root));
    }

    const match = root.querySelector(childSelector);
    return /** @type {JQuery<HTMLElement>} */ (match ? $(match) : $());
}

/**
 * Clones a child element from a `<template>` / `<script type="text/html">` (or legacy container) into `document`.
 * @param {string} templateSelector e.g. '#character_template' or 'character_template'
 * @param {string} childSelector
 * @returns {JQuery<HTMLElement>}
 */
export function cloneTemplateElement(templateSelector, childSelector) {
    const id = templateSelector.startsWith('#') ? templateSelector.slice(1) : templateSelector;
    const root = document.getElementById(id);
    if (!root) {
        return /** @type {JQuery<HTMLElement>} */ ($());
    }

    const templateRoot = resolveTemplateContainer(root);
    if (templateRoot) {
        ensureTemplateLocalized(templateRoot);
        const match = templateRoot.content.querySelector(childSelector);
        return /** @type {JQuery<HTMLElement>} */ (match ? $(document.importNode(match, true)) : $());
    }

    const match = root.querySelector(childSelector);
    return /** @type {JQuery<HTMLElement>} */ (match ? $(match).clone() : $());
}

/**
 * Drop source indentation once in known flex and select containers before cloning many rows.
 * Supports inert `<template>` / `<script type="text/html">` roots (`#template_id .child`) and live template elements.
 * @param {string} selector
 * @param {string} containers
 */
export function getRowTemplate(selector, containers) {
    let template;
    const match = typeof selector === 'string' ? selector.match(/^#([^\s]+)\s+([\s\S]+)$/) : null;
    if (match) {
        const templateRoot = resolveTemplateContainer(document.getElementById(match[1]));
        if (templateRoot) {
            ensureTemplateLocalized(templateRoot);
            const target = templateRoot.content.querySelector(match[2]);
            if (target) {
                const imported = document.importNode(target, true);
                CAPTURED_TEMPLATES.add(imported);
                LOCALIZED_TEMPLATES.set(imported, document.documentElement.lang || '');
                template = $(imported);
            } else {
                template = $();
            }
        }
    }
    template ??= $(selector);
    template.find(containers).addBack(containers).contents().filter(function () {
        return this.nodeType === Node.TEXT_NODE && /^[ \t\r]*\n[ \t\r\n]*$/.test(this.nodeValue);
    }).remove();
    return template;
}

/**
 * Loads a URL content using XMLHttpRequest synchronously.
 * @param {string} url URL to load synchronously
 * @returns {string} Response text
 */
function getUrlSync(url) {
    console.debug('Loading URL synchronously', url);
    const request = new XMLHttpRequest();
    request.open('GET', url, false); // `false` makes the request synchronous
    request.send();

    if (request.status >= 200 && request.status < 300) {
        return request.responseText;
    }

    throw new Error(`Error loading ${url}: ${request.status} ${request.statusText}`);
}

/**
 * Loads a URL content using fetch asynchronously.
 * @param {string} url URL to load asynchronously
 * @returns {Promise<string>} Response text
 */
async function getUrlAsync(url) {
    const response = await fetch(url);
    if (!response.ok) {
        throw new Error(`Error loading ${url}: ${response.status} ${response.statusText}`);
    }
    return response.text();
}

/**
 * Normalizes a template path for browser fetch.
 * Relative local paths are converted to absolute paths to avoid base-URL ambiguity.
 * @param {string} path Input template path
 * @returns {string} Normalized path
 */
function normalizeTemplateFetchPath(path) {
    const value = String(path || '').trim();
    if (!value) {
        return value;
    }

    if (/^[a-z]+:\/\//i.test(value) || value.startsWith('data:')) {
        return value;
    }

    return value.startsWith('/') ? value : `/${value}`;
}

/**
 * Parses full-path extension template URLs such as:
 * scripts/extensions/regex/dropdown.html
 * @param {string} templatePath
 * @returns {{ extension: string, name: string } | null}
 */
function parseExtensionTemplatePath(templatePath) {
    const normalized = String(templatePath || '').trim().replace(/^\/+/, '');
    const match = normalized.match(/^scripts\/extensions\/([^/]+)\/([^/]+)\.html$/i);
    if (!match) {
        return null;
    }

    return {
        extension: match[1],
        name: match[2],
    };
}

/**
 * Loads bundled templates through the host, and full-path templates as resources.
 * @param {string} templateId Template ID (e.g., 'emptyBlock')
 * @param {boolean} fullPath Whether templateId is a full path
 * @returns {Promise<string>} Template HTML content
 */
async function getTemplateContent(templateId, fullPath) {
    if (!fullPath) {
        return invoke('read_frontend_template', { name: `${templateId}.html` });
    }

    const extensionTemplate = parseExtensionTemplatePath(templateId);
    if (extensionTemplate && hostPlatform() === 'android') {
        return invoke('read_frontend_extension_template', extensionTemplate);
    }

    return getUrlAsync(normalizeTemplateFetchPath(templateId));
}

/**
 * Renders a Handlebars template asynchronously.
 * @param {string} templateId ID of the template to render
 * @param {Record<string, any>} templateData The data to pass to the template
 * @param {boolean} sanitize Should the template be sanitized with DOMPurify
 * @param {boolean} localize Should the template be localized
 * @param {boolean} fullPath Should the template ID be treated as a full path or a relative path
 * @returns {Promise<string>} Rendered template
 */
export async function renderTemplateAsync(templateId, templateData = {}, sanitize = true, localize = true, fullPath = false) {
    const cacheKey = fullPath ? templateId : `tauri:${templateId}`;
    async function fetchTemplateAsync(pathOrId) {
        const cached = TEMPLATE_CACHE.get(cacheKey);
        if (cached) {
            return cached;
        }
        let inflight = INFLIGHT_TEMPLATES.get(cacheKey);
        if (!inflight) {
            inflight = getTemplateContent(pathOrId, fullPath)
                .then((templateContent) => {
                    const entry = compileTemplateEntry(templateContent);
                    TEMPLATE_CACHE.set(cacheKey, entry);
                    return entry;
                })
                .finally(() => {
                    INFLIGHT_TEMPLATES.delete(cacheKey);
                });
            INFLIGHT_TEMPLATES.set(cacheKey, inflight);
        }
        return inflight;
    }

    try {
        const entry = await fetchTemplateAsync(templateId);
        if (entry.isStatic) {
            return finalizeStaticTemplate(cacheKey, entry.render(templateData), sanitize, localize);
        }
        return finalizeRenderedTemplate(entry.render(templateData), sanitize, localize);
    } catch (err) {
        console.error('Error rendering template', templateId, templateData, err);
        toastr.error('Check the DevTools console for more information.', 'Error rendering template');
    }
}

/**
 * Renders a Handlebars template synchronously.
 * @param {string} templateId ID of the template to render
 * @param {Record<string, any>} templateData The data to pass to the template
 * @param {boolean} sanitize Should the template be sanitized with DOMPurify
 * @param {boolean} localize Should the template be localized
 * @param {boolean} fullPath Should the template ID be treated as a full path or a relative path
 * @returns {string} Rendered template
 *
 * @deprecated Use renderTemplateAsync instead.
 */
export function renderTemplate(templateId, templateData = {}, sanitize = true, localize = true, fullPath = false) {
    function fetchTemplateSync(pathToTemplate) {
        let entry = TEMPLATE_CACHE.get(pathToTemplate);
        if (!entry) {
            const templateContent = getUrlSync(pathToTemplate);
            entry = compileTemplateEntry(templateContent);
            TEMPLATE_CACHE.set(pathToTemplate, entry);
        }
        return entry;
    }

    try {
        const pathToTemplate = fullPath
            ? normalizeTemplateFetchPath(templateId)
            : `/scripts/templates/${templateId}.html`;
        const entry = fetchTemplateSync(pathToTemplate);
        if (entry.isStatic) {
            return finalizeStaticTemplate(pathToTemplate, entry.render(templateData), sanitize, localize);
        }
        return finalizeRenderedTemplate(entry.render(templateData), sanitize, localize);
    } catch (err) {
        console.error('Error rendering template', templateId, templateData, err);
        toastr.error('Check the DevTools console for more information.', 'Error rendering template');
    }
}
