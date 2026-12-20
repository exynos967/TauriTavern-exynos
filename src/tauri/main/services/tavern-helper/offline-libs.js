// @ts-check

import { OFFLINE_LODASH_BODY } from "./offline-lodash.js";
import { OFFLINE_YAML_BODY } from "./offline-yaml.js";
import { OFFLINE_ZOD_BODY } from "./offline-zod.js";
import { OFFLINE_DOM_BODY } from "./offline-dom.js";

/**
 * Self-contained offline library prelude and `<script type="importmap">` for opaque-origin
 * TavernHelper sandboxes (floor cards and headless background scripts).
 *
 * Provides offline `window._` (lodash-compatible), `window.YAML`, `window.z` / `window.zod`,
 * sandbox-local `window.$` / `window.jQuery`, and `window.DOMPurify`, plus an offline
 * `data:text/javascript` importmap so ESM scripts (`import { z } from 'zod'`,
 * `import _ from 'lodash'`, `import YAML from 'yaml'`, or common jsDelivr ESM URLs)
 * execute with zero network dependency and zero host DOM escape.
 */

const OFFLINE_IMPORTMAP_MODULES = Object.freeze({
    lodash: 'export default globalThis._;'
        + 'export const {get,set,unset,has,update,merge,mergeWith,defaults,defaultsDeep,assign,clone,cloneDeep,'
        + 'isEqual,isEmpty,isPlainObject,isObject,isNil,isNull,isUndefined,isString,isNumber,isBoolean,isArray,isFunction,'
        + 'uniq,uniqBy,compact,flatten,flattenDeep,chunk,first,head,last,tail,take,drop,range,zip,fromPairs,toPairs,'
        + 'sum,sumBy,clamp,pick,omit,pickBy,omitBy,keys,values,entries,mapValues,mapKeys,groupBy,keyBy,sortBy,orderBy,'
        + 'find,filter,map,forEach,reduce,some,every,includes,debounce,throttle,noop,identity,escape,unescape,'
        + 'kebabCase,camelCase,snakeCase,startCase,truncate,sample,shuffle,random,times}=globalThis._;',
    yaml: 'export default globalThis.YAML;'
        + 'export const parse=globalThis.YAML.parse;'
        + 'export const stringify=globalThis.YAML.stringify;',
    zod: 'export const z=globalThis.z;export const ZodError=globalThis.z.ZodError;export default globalThis.z;',
    jquery: 'export default globalThis.$;export const jQuery=globalThis.$;',
    dompurify: 'export default globalThis.DOMPurify;export const sanitize=(...a)=>globalThis.DOMPurify.sanitize(...a);',
    toastr: 'export default globalThis.toastr;',
});

/** @param {string} source */
function toDataEsmUrl(source) {
    return `data:text/javascript;charset=utf-8,${encodeURIComponent(source)}`;
}

/**
 * Builds the offline `<script type="importmap">` injected into the sandbox `<head>`
 * before any `<script type="module">`.
 */
export function buildOfflineImportMapTag() {
    const lodashUrl = toDataEsmUrl(OFFLINE_IMPORTMAP_MODULES.lodash);
    const yamlUrl = toDataEsmUrl(OFFLINE_IMPORTMAP_MODULES.yaml);
    const zodUrl = toDataEsmUrl(OFFLINE_IMPORTMAP_MODULES.zod);
    const jqueryUrl = toDataEsmUrl(OFFLINE_IMPORTMAP_MODULES.jquery);
    const dompurifyUrl = toDataEsmUrl(OFFLINE_IMPORTMAP_MODULES.dompurify);
    const toastrUrl = toDataEsmUrl(OFFLINE_IMPORTMAP_MODULES.toastr);

    const imports = {
        lodash: lodashUrl,
        'lodash-es': lodashUrl,
        'https://testingcf.jsdelivr.net/npm/lodash-es/+esm': lodashUrl,
        'https://cdn.jsdelivr.net/npm/lodash-es/+esm': lodashUrl,
        'https://esm.sh/lodash-es': lodashUrl,
        yaml: yamlUrl,
        'https://testingcf.jsdelivr.net/npm/yaml/+esm': yamlUrl,
        'https://cdn.jsdelivr.net/npm/yaml/+esm': yamlUrl,
        'https://esm.sh/yaml': yamlUrl,
        zod: zodUrl,
        'https://testingcf.jsdelivr.net/npm/zod/+esm': zodUrl,
        'https://cdn.jsdelivr.net/npm/zod/+esm': zodUrl,
        'https://esm.sh/zod': zodUrl,
        jquery: jqueryUrl,
        'https://testingcf.jsdelivr.net/npm/jquery/+esm': jqueryUrl,
        'https://cdn.jsdelivr.net/npm/jquery/+esm': jqueryUrl,
        dompurify: dompurifyUrl,
        'https://testingcf.jsdelivr.net/npm/dompurify/+esm': dompurifyUrl,
        'https://cdn.jsdelivr.net/npm/dompurify/+esm': dompurifyUrl,
        toastr: toastrUrl,
    };
    const json = JSON.stringify({ imports })
        .replace(/</g, '\\u003c')
        .replace(/>/g, '\\u003e')
        .replace(/&/g, '\\u0026');
    return `<script type="importmap">${json}</script>`;
}

/**
 * Returns the raw JS source for offline `_`, `YAML`, `z`/`zod`, sandbox-local `$`/`jQuery`,
 * and `DOMPurify` (without surrounding `<script>` tags so it can be shared cleanly).
 */
export function buildOfflineLibsSource() {
    return [
        '(function () {',
        "  'use strict';",
        OFFLINE_LODASH_BODY,
        OFFLINE_YAML_BODY,
        OFFLINE_ZOD_BODY,
        OFFLINE_DOM_BODY,
        '})();',
    ].join('\n');
}

/**
 * Wraps buildOfflineLibsSource() in a <script> tag safe for injection in <head>.
 */
export function buildOfflineLibsScriptTag() {
    const safeSource = buildOfflineLibsSource().replace(/<\/script/gi, "<\\/script");
    return `<script id="tt-th-offline-libs">\n${safeSource}\n</script>`;
}
