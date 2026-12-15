import { hostPlatform } from './util/host-identity.js';
import { DOMPurify, Handlebars } from '../lib.js';
import { applyLocale, applyLocaleToContainer, onLocaleApplied } from './i18n.js';
import { invoke } from '../tauri-bridge.js';

/**
 * @type {Map<string, function>}
 * @description Cache for Handlebars templates.
 */
const TEMPLATE_CACHE = new Map();
/** @type {Map<string, Promise<function>>} */
const INFLIGHT_TEMPLATES = new Map();

/**
 * Sanitizes and optionally localizes rendered HTML in a single DOM parse pass.
 * @param {string} html
 * @param {boolean} sanitize
 * @param {boolean} localize
 * @returns {string}
 */
function finalizeRenderedTemplate(html, sanitize, localize) {
    if (sanitize && localize) {
        const fragment = DOMPurify.sanitize(html, { RETURN_DOM_FRAGMENT: true });
        applyLocaleToContainer(fragment);
        const wrapper = document.createElement('div');
        wrapper.appendChild(fragment);
        return wrapper.innerHTML;
    }

    let result = html;
    if (sanitize) {
        result = DOMPurify.sanitize(result);
    }
    if (localize) {
        result = applyLocale(result);
    }
    return result;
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
    async function fetchTemplateAsync(pathOrId) {
        const cacheKey = fullPath ? pathOrId : `tauri:${pathOrId}`;
        const cached = TEMPLATE_CACHE.get(cacheKey);
        if (cached) {
            return cached;
        }
        let inflight = INFLIGHT_TEMPLATES.get(cacheKey);
        if (!inflight) {
            inflight = getTemplateContent(pathOrId, fullPath)
                .then((templateContent) => {
                    const compiled = Handlebars.compile(templateContent);
                    TEMPLATE_CACHE.set(cacheKey, compiled);
                    return compiled;
                })
                .finally(() => {
                    INFLIGHT_TEMPLATES.delete(cacheKey);
                });
            INFLIGHT_TEMPLATES.set(cacheKey, inflight);
        }
        return inflight;
    }

    try {
        const template = await fetchTemplateAsync(templateId);
        return finalizeRenderedTemplate(template(templateData), sanitize, localize);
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
        let template = TEMPLATE_CACHE.get(pathToTemplate);
        if (!template) {
            const templateContent = getUrlSync(pathToTemplate);
            template = Handlebars.compile(templateContent);
            TEMPLATE_CACHE.set(pathToTemplate, template);
        }
        return template;
    }

    try {
        const pathToTemplate = fullPath
            ? normalizeTemplateFetchPath(templateId)
            : `/scripts/templates/${templateId}.html`;
        const template = fetchTemplateSync(pathToTemplate);
        let result = template(templateData);

        if (sanitize) {
            result = DOMPurify.sanitize(result);
        }

        if (localize) {
            result = applyLocale(result);
        }

        return result;
    } catch (err) {
        console.error('Error rendering template', templateId, templateData, err);
        toastr.error('Check the DevTools console for more information.', 'Error rendering template');
    }
}
