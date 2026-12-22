// @ts-check

import { getLocalStorage } from '../../adapters/storage/safe-local-storage.js';

const prefix = 'tt.floor-script-trust.v1.';
const changes = new EventTarget();
const RAW_HASH_TAG_RE = /<\s*(?:noscript|math)\b/i;
const URL_ATTR_RE = /^(?:href|xlink:href|src|action|formaction|data)$/i;
const DANGEROUS_SCHEME_RE = /^(?:javascript|vbscript|blob):/i;
const DATA_SCHEME_RE = /^data:/i;
const SAFE_PASSIVE_IMAGE_DATA_RE = /^data:image\/(?:png|jpe?g|gif|webp|avif|bmp|x-icon|vnd\.microsoft\.icon)[;,]/i;
const SMIL_TAG_SET = new Set(['set', 'animate', 'animatemotion', 'animatetransform', 'mpath']);
const SMIL_VALUE_ATTR_RE = /^(?:to|values|from|by)$/i;
const SMIL_DANGEROUS_SCHEME_RE = /^(?:javascript|data|vbscript|blob):/i;
const SMIL_DANGEROUS_TARGET_ATTR_RE = /^(?:on[a-z]+|srcdoc|href|xlink:href|src|data|action|formaction)$/i;

/** @param {string} value */
function normalizeUrlScheme(value) {
    return value.replace(/[\u0000-\u0020]/g, '').toLowerCase();
}

/** @param {unknown} payload */
async function digestPayload(payload) {
    const bytes = new TextEncoder().encode(JSON.stringify(payload));
    const digest = await crypto.subtle.digest('SHA-256', bytes);
    return Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('');
}

/** @param {string} tag @param {string} attrName @param {string} value */
function isDangerousUrlAttr(tag, attrName, value) {
    if (!URL_ATTR_RE.test(attrName)) return false;
    const normalized = normalizeUrlScheme(value);
    if (DANGEROUS_SCHEME_RE.test(normalized)) return true;
    if (DATA_SCHEME_RE.test(normalized)) {
        if ((tag === 'img' || tag === 'source') && attrName.toLowerCase() === 'src'
            && SAFE_PASSIVE_IMAGE_DATA_RE.test(normalized)) {
            return false;
        }
        return true;
    }
    return false;
}

/** @param {string} value */
function hasDangerousSmilValue(value) {
    for (const part of value.split(';')) {
        if (SMIL_DANGEROUS_SCHEME_RE.test(normalizeUrlScheme(part))) return true;
    }
    return false;
}

/**
 * Parse inertly, preserving execution order and script boundaries. Include source
 * URLs and execution mode: changing either must invalidate an existing grant.
 * @param {string} html
 * @returns {Promise<string | null>}
 */
export async function hashFloorScripts(html) {
    const raw = String(html ?? '');
    // DOMParser parses <noscript> with scripting=off (while iframe.srcdoc uses scripting=on)
    // and MathML foreign-content transitions can confuse DOM-level inspection; fail closed by
    // hashing the entire normalized raw HTML whenever <noscript> or <math> appears.
    if (RAW_HASH_TAG_RE.test(raw)) {
        return digestPayload(['raw-html', raw.replace(/\r\n?/g, '\n')]);
    }

    const doc = new DOMParser().parseFromString(raw, 'text/html');
    /** @type {string[][]} */
    const scripts = [];
    /** @param {ParentNode} root */
    function collect(root) {
        for (const element of root.querySelectorAll('*')) {
            const tag = element.localName.toLowerCase();
            if (tag === 'script') {
                const code = element.textContent ?? '';
                const attributes = ['id', 'type', 'src', 'href', 'xlink:href', 'integrity', 'nomodule']
                    .filter(name => element.hasAttribute(name))
                    .map(name => [name, element.getAttribute(name)]);
                scripts.push(['script', JSON.stringify(attributes), code]);
            } else if (tag === 'base' && element.hasAttribute('href')) {
                scripts.push(['base', element.getAttribute('href') ?? '']);
            } else if (tag === 'object' && element.hasAttribute('data')) {
                scripts.push(['object', element.getAttribute('data') ?? '']);
            } else if (tag === 'embed' && element.hasAttribute('src')) {
                scripts.push(['embed', element.getAttribute('src') ?? '']);
            } else if ((tag === 'iframe' || tag === 'frame') && element.hasAttribute('src')) {
                scripts.push([tag, 'src', element.getAttribute('src') ?? '']);
            } else if (tag === 'meta' && /^refresh$/i.test((element.getAttribute('http-equiv') ?? '').trim())) {
                scripts.push(['meta-refresh', element.getAttribute('content') ?? '']);
            } else if (SMIL_TAG_SET.has(tag)) {
                const targetAttr = (element.getAttribute('attributeName') ?? '').trim();
                const targetDangerous = SMIL_DANGEROUS_TARGET_ATTR_RE.test(targetAttr);
                const targetRefs = ['href', 'xlink:href']
                    .filter(name => element.hasAttribute(name))
                    .map(name => [name, element.getAttribute(name)]);
                let recorded = false;
                for (const { name, value } of element.attributes) {
                    if (SMIL_VALUE_ATTR_RE.test(name) && (targetDangerous || hasDangerousSmilValue(value))) {
                        scripts.push(['smil', tag, name.toLowerCase(), targetAttr, JSON.stringify(targetRefs), value]);
                        recorded = true;
                    }
                }
                if (!recorded && tag === 'mpath' && targetRefs.length > 0) {
                    scripts.push(['smil', tag, JSON.stringify(targetRefs)]);
                }
            }
            for (const { name, value } of element.attributes) {
                const lower = name.toLowerCase();
                if (/^on[a-z]+$/i.test(lower) && value.trim()) scripts.push([lower, value]);
                if (lower === 'srcdoc' || isDangerousUrlAttr(tag, lower, value)) scripts.push([lower, value]);
            }
            if (element instanceof HTMLTemplateElement) collect(element.content);
        }
    }
    collect(doc);
    if (!scripts.length) return null;
    return digestPayload(scripts);
}

/** @param {string} hash */
export function isFloorScriptTrusted(hash) {
    try {
        return /^[a-f0-9]{64}$/.test(hash) && getLocalStorage()?.getItem(prefix + hash) === '1';
    } catch {
        return false;
    }
}

/** @param {string} hash @param {boolean} trusted */
function setTrust(hash, trusted) {
    if (!/^[a-f0-9]{64}$/.test(hash)) throw new TypeError('Invalid floor script digest');
    const storage = getLocalStorage();
    if (!storage) throw new Error('Local storage unavailable');
    if (trusted) storage.setItem(prefix + hash, '1');
    else storage.removeItem(prefix + hash);
    changes.dispatchEvent(new Event(hash));
}

/** @param {string} hash */
export function trustFloorScript(hash) { setTrust(hash, true); }

/** @param {string} hash */
export function revokeFloorScript(hash) { setTrust(hash, false); }

/** @param {string} hash @param {() => void} listener */
export function subscribeFloorScriptTrust(hash, listener) {
    /** @param {StorageEvent} event */
    const onStorage = event => {
        if (event.key === null || event.key === prefix + hash) listener();
    };
    changes.addEventListener(hash, listener);
    window.addEventListener('storage', onStorage);
    return () => {
        changes.removeEventListener(hash, listener);
        window.removeEventListener('storage', onStorage);
    };
}
