// @ts-check

import { t } from '../../i18n.js';
import { POPUP_RESULT, POPUP_TYPE, Popup } from '../../popup.js';
import { extractErrorText } from '../../util/command-error-utils.js';
import { buildSkillImportReminderKey } from './reminders.js';

/**
 * @param {unknown} value
 * @param {string} label
 * @returns {Record<string, any>}
 */
export function requirePlainObject(value, label) {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
        throw new Error(`${label} must be an object`);
    }
    return /** @type {Record<string, any>} */ (value);
}

/**
 * @param {unknown} value
 * @param {string} label
 */
export function requireNonEmptyString(value, label) {
    const resolved = String(value || '').trim();
    if (!resolved) {
        throw new Error(`${label} is required`);
    }

    return resolved;
}

/**
 * @param {unknown} value
 * @returns {string}
 */
export function stableStringify(value) {
    if (value === null || typeof value !== 'object') {
        const primitive = JSON.stringify(value);
        return primitive === undefined ? 'undefined' : primitive;
    }

    if (Array.isArray(value)) {
        return `[${value.map(stableStringify).join(',')}]`;
    }

    const object = /** @type {Record<string, unknown>} */ (value);
    return `{${Object.keys(object).sort().map(key => `${JSON.stringify(key)}:${stableStringify(object[key])}`).join(',')}}`;
}

/**
 * @param {string} text
 */
export function fnv1aHex(text) {
    let hash = 0x811c9dc5;
    for (let i = 0; i < text.length; i++) {
        hash ^= text.charCodeAt(i);
        hash = Math.imul(hash, 0x01000193);
    }

    return (hash >>> 0).toString(16).padStart(8, '0');
}

/**
 * @returns {any}
 */
export function getToastr() {
    return /** @type {any} */ (toastr);
}

/**
 * @param {HTMLElement} parent
 * @param {string} tagName
 * @param {string} text
 */
export function appendText(parent, tagName, text) {
    const element = document.createElement(tagName);
    element.textContent = text;
    parent.append(element);
    return element;
}

/**
 * @param {{
 *   rootClass: string;
 *   titleText: string;
 *   sourceLabel: string;
 * }} options
 */
export function createEmbeddedImportShell({ rootClass, titleText, sourceLabel }) {
    const root = document.createElement('div');
    root.classList.add(rootClass);
    appendText(root, 'h3', titleText);
    appendText(root, 'p', t`Source: ${sourceLabel}`);

    const list = document.createElement('div');
    list.style.display = 'flex';
    list.style.flexDirection = 'column';
    list.style.gap = '0.75rem';
    root.append(list);
    return { root, list };
}

/**
 * @returns {HTMLElement}
 */
export function createEmbeddedImportSection() {
    const section = document.createElement('section');
    section.style.border = '1px solid var(--SmartThemeBorderColor)';
    section.style.borderRadius = '6px';
    section.style.padding = '0.75rem';
    section.style.display = 'flex';
    section.style.flexDirection = 'column';
    section.style.gap = '0.45rem';
    return section;
}

/**
 * @param {{
 *   parent: HTMLElement;
 *   conflictKind: string;
 *   itemIndex: number;
 *   importDataAttr: string;
 *   conflictDataAttr: string;
 *   unchangedText: string;
 * }} options
 */
export function appendConflictActionRow({
    parent,
    conflictKind,
    itemIndex,
    importDataAttr,
    conflictDataAttr,
    unchangedText,
}) {
    const action = document.createElement('div');
    action.style.display = 'flex';
    action.style.justifyContent = 'flex-end';
    action.style.alignItems = 'center';
    action.style.gap = '0.5rem';
    parent.append(action);

    if (conflictKind === 'new') {
        const label = document.createElement('label');
        label.classList.add('checkbox_label');
        const checkbox = document.createElement('input');
        checkbox.type = 'checkbox';
        checkbox.checked = true;
        checkbox.dataset[importDataAttr] = String(itemIndex);
        label.append(checkbox);
        appendText(label, 'span', t`Import`);
        action.append(label);
    } else if (conflictKind === 'different') {
        const select = document.createElement('select');
        select.classList.add('text_pole');
        select.dataset[conflictDataAttr] = String(itemIndex);

        const skip = document.createElement('option');
        skip.value = 'skip';
        skip.textContent = t`Skip`;
        select.append(skip);

        const replace = document.createElement('option');
        replace.value = 'replace';
        replace.textContent = t`Replace`;
        select.append(replace);

        action.append(select);
    } else {
        appendText(action, 'span', unchangedText);
    }
}

/**
 * @template T
 * @param {{
 *   root: HTMLElement;
 *   popupClass: string;
 *   hasImportable: boolean;
 *   confirmButtonText: string;
 *   collectDecisions: () => T[];
 * }} options
 * @returns {Promise<T[] | null>}
 */
export async function showEmbeddedImportPopup({
    root,
    popupClass,
    hasImportable,
    confirmButtonText,
    collectDecisions,
}) {
    const popup = new Popup(root, hasImportable ? POPUP_TYPE.CONFIRM : POPUP_TYPE.TEXT, '', {
        okButton: hasImportable ? confirmButtonText : t`OK`,
        cancelButton: hasImportable ? t`Not now` : false,
        wide: true,
        allowVerticalScrolling: true,
        leftAlign: true,
    });
    popup.dlg.classList.add(popupClass);

    const result = await popup.show();
    if (result !== POPUP_RESULT.AFFIRMATIVE) {
        return null;
    }
    if (!hasImportable) {
        return [];
    }
    return collectDecisions();
}

/**
 * @param {unknown} embedded
 * @param {{ label: string; version: number; allowNullItems?: boolean }} options
 * @returns {unknown[]}
 */
export function extractEmbeddedImportItems(embedded, { label, version, allowNullItems = false }) {
    if (embedded === null || embedded === undefined) {
        return [];
    }
    const payload = requirePlainObject(embedded, `Embedded ${label} payload`);
    if (Number(payload.version) !== version) {
        throw new Error(`Unsupported embedded ${label} schema version: ${payload.version}`);
    }
    if (allowNullItems && (payload.items === null || payload.items === undefined)) {
        return [];
    }
    if (!Array.isArray(payload.items)) {
        throw new Error(`Embedded ${label} items must be an array`);
    }
    return payload.items;
}

/**
 * @template {object} T
 * @param {{ select: (hostAbi: TauriTavernHostAbi) => T | null | undefined; label: string; requiredMethods: readonly string[] }} options
 * @returns {T | null}
 */
export function getEmbeddedImportApi({ select, label, requiredMethods }) {
    const hostAbi = window.__TAURITAVERN__;
    if (!hostAbi) {
        return null;
    }
    const api = select(hostAbi);
    if (!api || typeof api !== 'object') {
        throw new Error(`TauriTavern ${label} API is not available`);
    }
    const record = /** @type {Record<string, unknown>} */ (/** @type {unknown} */ (api));
    if (requiredMethods.some(method => typeof record[method] !== 'function')) {
        throw new Error(`TauriTavern ${label} API is incomplete`);
    }
    return api;
}

/**
 * @param {string} kind
 * @param {{ newLabel: string; unknownLabel?: string }} options
 * @returns {string}
 */
export function getEmbeddedImportConflictLabel(kind, { newLabel, unknownLabel }) {
    if (kind === 'new') return newLabel;
    if (kind === 'same') return t`Already installed`;
    if (kind === 'different') return t`Different installed version`;
    return unknownLabel !== undefined ? (kind || unknownLabel) : kind;
}

/**
 * @param {{ parent: HTMLElement; titleText: string; statusText: string; gap?: string; alignItems?: string; statusFontSize?: string }} options
 */
export function appendEmbeddedImportHeader({ parent, titleText, statusText, gap = '0.75rem', alignItems, statusFontSize }) {
    const header = document.createElement('div');
    header.style.display = 'flex';
    header.style.justifyContent = 'space-between';
    header.style.gap = gap;
    if (alignItems !== undefined) {
        header.style.alignItems = alignItems;
    }
    parent.append(header);

    const title = appendText(header, 'strong', titleText);
    title.style.overflowWrap = 'anywhere';

    const status = appendText(header, 'span', statusText);
    if (statusFontSize !== undefined) {
        status.style.fontSize = statusFontSize;
    }
    status.style.opacity = '0.8';
    return header;
}

/**
 * @template TEntry
 * @param {TEntry[]} previews
 * @param {{ getConflictKind: (entry: TEntry) => string; includeSame?: boolean }} options
 * @returns {boolean}
 */
export function hasImportablePreviews(previews, { getConflictKind, includeSame = false }) {
    return previews.some(entry => {
        const kind = getConflictKind(entry);
        return kind === 'new' || kind === 'different' || (includeSame && kind === 'same');
    });
}

/**
 * @template {{ item: { index: number } }} TEntry
 * @template TDecision
 * @typedef {{
 *   previews: TEntry[];
 *   getConflictKind: (entry: TEntry) => string;
 *   importAttr: string;
 *   conflictAttr: string;
 *   includeSame?: boolean;
 *   mapDecision: (entry: TEntry, action: 'new' | 'replace' | 'same') => TDecision;
 * }} CollectImportDecisionOptions
 */

/**
 * @template {{ item: { index: number } }} TEntry
 * @template TDecision
 * @param {CollectImportDecisionOptions<TEntry, TDecision> & { root: HTMLElement }} options
 * @returns {TDecision[]}
 */
export function collectImportDecisions({ root, previews, getConflictKind, importAttr, conflictAttr, includeSame = false, mapDecision }) {
    /** @type {TDecision[]} */
    const decisions = [];
    for (const entry of previews) {
        const conflictKind = getConflictKind(entry);
        if (conflictKind === 'new') {
            const checkbox = root.querySelector(`[${importAttr}="${entry.item.index}"]`);
            if (checkbox instanceof HTMLInputElement && checkbox.checked) {
                decisions.push(mapDecision(entry, 'new'));
            }
            continue;
        }
        if (conflictKind === 'different') {
            const select = root.querySelector(`[${conflictAttr}="${entry.item.index}"]`);
            if (select instanceof HTMLSelectElement && select.value === 'replace') {
                decisions.push(mapDecision(entry, 'replace'));
            }
            continue;
        }
        if (includeSame && conflictKind === 'same') {
            decisions.push(mapDecision(entry, 'same'));
        }
    }
    return decisions;
}

/**
 * @template {{ item: { index: number } }} TEntry
 * @template TDecision
 * @param {CollectImportDecisionOptions<TEntry, TDecision> & {
 *   sourceLabel: string;
 *   buildContent: (previews: TEntry[], sourceLabel: string) => HTMLElement;
 *   popupClass: string;
 *   confirmButtonText: string;
 * }} options
 * @returns {Promise<TDecision[] | null>}
 */
export async function showImportPopup({
    previews, sourceLabel, buildContent, popupClass, confirmButtonText,
    getConflictKind, importAttr, conflictAttr, includeSame = false, mapDecision,
}) {
    const root = buildContent(previews, sourceLabel);
    return showEmbeddedImportPopup({
        root,
        popupClass,
        hasImportable: hasImportablePreviews(previews, { getConflictKind, includeSame }),
        confirmButtonText,
        collectDecisions: () => collectImportDecisions({
            root, previews, getConflictKind, importAttr, conflictAttr, includeSame, mapDecision,
        }),
    });
}

/**
 * @param {unknown} error
 * @param {{ logMessage: string; title: string }} options
 */
export function reportEmbeddedImportError(error, { logMessage, title }) {
    console.error(logMessage, error);
    const message = extractErrorText(error) || t`Unknown error`;
    getToastr().error(message, title);
}

/**
 * @template TItem
 * @typedef {{
 *   getApi: () => unknown;
 *   reportError: (error: unknown) => void;
 *   extensionKey: string;
 *   reminderPrefix: string;
 *   prompt: (options: { items: TItem[]; sourceLabel: string; storageKey: string }) => Promise<void>;
 * }} EmbeddedImportPromptBase
 */

/**
 * @template TItem
 * @typedef {{ embedded: unknown; items: TItem[]; reminderParts: unknown[]; sourceLabel: string }} ResolvedEmbeddedImport
 */

/**
 * @template TItem
 * @param {Pick<EmbeddedImportPromptBase<TItem>, 'getApi' | 'reportError' | 'prompt'>} base
 * @param {() => ResolvedEmbeddedImport<TItem> | Promise<ResolvedEmbeddedImport<TItem>>} resolve
 */
async function runEmbeddedImportPrompt({ getApi, reportError, prompt }, resolve) {
    try {
        if (!getApi()) {
            return;
        }
        const { embedded, items, reminderParts, sourceLabel } = await resolve();
        if (items.length === 0) {
            return;
        }
        const storageKey = buildSkillImportReminderKey([...reminderParts, fnv1aHex(stableStringify(embedded))]);
        await prompt({ items, sourceLabel, storageKey });
    } catch (error) {
        reportError(error);
    }
}

/**
 * @template TItem
 * @param {EmbeddedImportPromptBase<TItem> & { apiId: string; name: string; preset: any; extractItems: () => TItem[] }} options
 */
export async function maybePromptForPresetEmbeddedImport({
    getApi, reportError, apiId, name, preset, extensionKey, reminderPrefix, extractItems, prompt,
}) {
    return runEmbeddedImportPrompt({ getApi, reportError, prompt }, () => ({
        embedded: preset?.extensions?.tauritavern?.[extensionKey],
        items: extractItems(),
        reminderParts: [reminderPrefix, apiId, name],
        sourceLabel: String(name || t`Imported preset`),
    }));
}

/**
 * @template TItem
 * @param {EmbeddedImportPromptBase<TItem> & { avatarFileName: string; label: string; loadCharacter: () => Promise<any>; extractItems: (character: any) => TItem[] }} options
 */
export async function maybePromptForCharacterEmbeddedImport({
    getApi, reportError, avatarFileName, label, loadCharacter, extensionKey, reminderPrefix, extractItems, prompt,
}) {
    return runEmbeddedImportPrompt({ getApi, reportError, prompt }, async () => {
        if (typeof loadCharacter !== 'function') {
            throw new Error('loadCharacter is required');
        }
        const character = await loadCharacter();
        return {
            embedded: character?.data?.extensions?.tauritavern?.[extensionKey]
                ?? character?.extensions?.tauritavern?.[extensionKey],
            items: extractItems(character),
            reminderParts: [reminderPrefix, avatarFileName],
            sourceLabel: String(label || character?.name || character?.data?.name || t`Imported character`),
        };
    });
}
