// @ts-check

import { t } from '../../i18n.js';
import { POPUP_RESULT, POPUP_TYPE, Popup } from '../../popup.js';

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
