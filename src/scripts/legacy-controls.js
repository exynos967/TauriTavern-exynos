/** DOM-only compatibility for the old controls shared by login and the main app. */
import { isElement, isHTMLElement } from './util/dom-types.js';
import { subscribeDocumentObserver } from '../tauri/main/services/dom-observer/document-observer-hub.js';

export const INTERACTABLE_CONTROL_CLASS = 'interactable';
export const CONTROL_SHELL_CLASS = 'tt-control-shell';
export const CUSTOM_INTERACTABLE_CONTROL_CLASS = 'custom_interactable';
export const NOT_FOCUSABLE_CONTROL_CLASS = 'not_focusable';
export const DISABLED_CONTROL_CLASS = 'disabled';

// These rows retain their existing Enter action without claiming that their whole
// contents, including independent child controls, form one button.
const rowSelectors = [
    '.bg_example',
    '#userList .userSelect',
].join(',');

let interactableSelectors = [
    '.interactable', '.custom_interactable', '.menu_button', '.right_menu_button',
    '.drawer-icon', '.inline-drawer-icon', '.paginationjs-pages li:not(.paginationjs-ellipsis) a',
    rowSelectors, '.tag .tag_remove', '.jg-menu .jg-button',
    '.bg_example .mobile-only-menu-toggle', '#options a', '.mes_button',
    '.extraMesButtons>div:not(.mes_button)', '.swipe_left', '.swipe_right',
    '.stscript_btn',
    '.select2_choice_clickable+span.select2-container .select2-selection__choice__display',
    '.avatar_load_preview', '#show_more_messages',
    '#extensionsMenu .list-group-item',
].join(',');

// Only concrete collection structures supply list semantics. Generic styling
// such as .list-group, and jQuery UI's tabs, do not belong to this adapter.
const structuralRoles = [
    [[
        '.tag_view_list_tags', '.secretKeyManagerList',
        '.dataMaidCategoryContent', '#userList', '.bg_list',
    ].join(','), 'list'],
    [[
        '.tag_view_list_tags .tag_view_item',
        '.secretKeyManagerList .secretKeyManagerItem',
        '.dataMaidCategoryContent .dataMaidItem', '#userList .userSelect',
        '.bg_list .bg_example',
    ].join(','), 'listitem'],
    ['.jg-menu', 'toolbar'],
    ['#toast-container .toast', 'status'],
];
const structuralSelectors = structuralRoles.map(([selector]) => selector).join(',');
let allManagedSelectors = `${interactableSelectors},${structuralSelectors}`;
// Narrow selector used when initializing freshly mounted `.mes` subtrees if no third-party
// custom interactable selectors have been registered. Avoids scanning rich `.mes_text` HTML
// against unrelated global selectors (`#options`, `#extensionsMenu`, `#userList`, etc.).
const mesSubtreeSelectors = [
    '.interactable', '.custom_interactable', '.menu_button', '.right_menu_button',
    '.drawer-icon', '.inline-drawer-icon', '.mes_button',
    '.extraMesButtons>div:not(.mes_button)', '.swipe_left', '.swipe_right',
    '.stscript_btn', '.avatar_load_preview', '.tag .tag_remove',
    '.jg-menu', '.jg-menu .jg-button',
].join(',');
const SIMPLE_NATIVE_TAGS = new Set(['button', 'input', 'select', 'textarea', 'summary', 'iframe', 'object', 'embed']);
const FORM_DISABLEABLE_TAGS = new Set(['button', 'fieldset', 'input', 'optgroup', 'option', 'select', 'textarea']);
const INTERACTABLE_MARKER_CLASSES = new Set([
    'interactable', 'custom_interactable', 'menu_button', 'right_menu_button',
    'drawer-icon', 'inline-drawer-icon', 'bg_example', 'userSelect',
    'tag_remove', 'jg-button', 'mobile-only-menu-toggle', 'mes_button',
    'swipe_left', 'swipe_right', 'stscript_btn', 'select2-selection__choice__display',
    'avatar_load_preview', 'list-group-item',
]);
const SPECIAL_FALLBACK_CLASSES = new Set([
    'extension_container', 'bg_example', 'userSelect', 'jg-menu', 'toast',
    'tag_view_list_tags', 'secretKeyManagerList', 'dataMaidCategoryContent', 'bg_list',
    'tag_view_item', 'secretKeyManagerItem', 'dataMaidItem',
]);
let hasCustomInteractableSelectors = false;
const initializedDocuments = new WeakSet();
const inferredRoles = new WeakMap();
const addedTabIndices = new WeakSet();
/** @type {WeakMap<Element, { role?: string | null; className?: string | null }>} */
const selfWrittenAttrs = new WeakMap();

/** @param {Element} control @param {Set<string>} classSet */
function hasAnyClass(control, classSet) {
    const cl = control.classList;
    for (let i = 0; i < cl.length; i += 1) {
        if (classSet.has(cl[i])) return true;
    }
    return false;
}

/**
 * O(1) gate matching every rightmost class/id/tag branch of the built-in `interactableSelectors`
 * so unrelated third-party script DOM skips the 22-branch `Element.matches` call.
 * @param {Element} control
 */
function mayBeKeyboardInteractable(control) {
    if (control.id === 'show_more_messages') return true;
    const tag = control.localName;
    if (tag === 'a') return true;
    if (tag === 'div' && control.parentElement?.classList.contains('extraMesButtons')) return true;
    return hasAnyClass(control, INTERACTABLE_MARKER_CLASSES);
}

/** @param {Element} control */
export function isKeyboardInteractable(control) {
    if (!hasCustomInteractableSelectors && !mayBeKeyboardInteractable(control)) return false;
    return control.matches(interactableSelectors);
}

/**
 * Unavailability belongs to the control, not arbitrary business-state ancestors.
 * Native :disabled also preserves the browser's disabled fieldset semantics.
 * @param {Element} control
 * @returns {boolean}
 */
export function isControlDisabled(control) {
    if (control.classList.contains(DISABLED_CONTROL_CLASS)
        || control.getAttribute('aria-disabled') === 'true'
        || (FORM_DISABLEABLE_TAGS.has(control.localName) && control.matches(':disabled'))) {
        return true;
    }
    const associatedControl = control.localName === 'label'
        ? /** @type {HTMLLabelElement} */ (control).control : null;
    return Boolean(associatedControl && isControlDisabled(associatedControl));
}

/** @param {Element} control */
function isNativeControl(control) {
    const tag = control.localName;
    if (SIMPLE_NATIVE_TAGS.has(tag)) return true;
    if ((tag === 'a' || tag === 'area') && control.hasAttribute('href')) return true;
    if ((tag === 'audio' || tag === 'video') && control.hasAttribute('controls')) return true;
    return false;
}

/**
 * Single ancestor walk computing editable, native-action wrapper, and `.not_focusable` flags
 * without invoking three separate CSS selector engine `closest()` passes per control.
 * @param {Element} control
 */
function inspectAncestors(control) {
    let editable = false;
    let editableResolved = false;
    let inNativeAction = false;
    let notFocusable = false;
    const checkNativeAction = control.localName !== 'label';

    for (let el = control; el !== null; el = el.parentElement) {
        if (!editableResolved && el.hasAttribute('contenteditable')) {
            editableResolved = true;
            editable = el.getAttribute('contenteditable') !== 'false';
        }
        if (!notFocusable && el.classList.contains(NOT_FOCUSABLE_CONTROL_CLASS)) {
            notFocusable = true;
        }
        if (checkNativeAction && !inNativeAction && el !== control) {
            const tag = el.localName;
            if (tag === 'button' || tag === 'summary' || (tag === 'a' && el.hasAttribute('href'))) {
                inNativeAction = true;
            }
        }
        if (editableResolved && notFocusable && (!checkNativeAction || inNativeAction)) {
            break;
        }
    }
    return { editable, inNativeAction, notFocusable };
}

/** @param {Element} control */
function allowsLegacySemantics(control, ancestors = inspectAncestors(control)) {
    return !isNativeControl(control)
        && !control.classList.contains(CONTROL_SHELL_CLASS)
        && !ancestors.editable
        && !ancestors.inNativeAction;
}

/** @param {Element} control */
function needsLegacyActivation(control) {
    return isKeyboardInteractable(control) && allowsLegacySemantics(control);
}

/** @param {Element} control */
function hasSpecialFallbackMarker(control) {
    return control.id === 'userList' || hasAnyClass(control, SPECIAL_FALLBACK_CLASSES);
}

/**
 * @param {Element} control
 * @param {boolean} interactable
 */
function getFallbackRole(control, interactable) {
    // Add semantics only to the neutral elements used by the old markup. This
    // leaves labels, headings, images and native controls with their own meaning.
    const tag = control.localName;
    if (tag !== 'div' && tag !== 'span' && tag !== 'i' && tag !== 'a') return null;
    if (!hasSpecialFallbackMarker(control)) {
        return interactable ? 'button' : null;
    }
    // Menu groups are layout, even when an extension opts the wrapper into focus.
    if (control.matches('#extensionsMenu .extension_container')) return null;
    for (const [selector, role] of structuralRoles) {
        if (control.matches(selector)) return role;
    }
    return interactable && !control.matches(rowSelectors) ? 'button' : null;
}

/** @param {Element} control @param {'role' | 'className'} key @param {string | null} value */
function recordSelfWrite(control, key, value) {
    let entry = selfWrittenAttrs.get(control);
    if (!entry) {
        entry = {};
        selfWrittenAttrs.set(control, entry);
    }
    entry[key] = value;
}

/** @param {Element} control */
function syncControl(control) {
    const interactable = isKeyboardInteractable(control);
    const previousRole = inferredRoles.get(control);
    if (!interactable && previousRole === undefined && !hasSpecialFallbackMarker(control)) {
        return;
    }
    const currentRole = control.getAttribute('role');
    const infer = currentRole === null || currentRole === previousRole;
    const isStructural = !interactable && infer && hasSpecialFallbackMarker(control) && control.matches(structuralSelectors);
    const ancestors = (interactable || isStructural) ? inspectAncestors(control) : null;
    // Both role and keyboard activation depend on the same editable/native ancestors.
    const eligible = Boolean(ancestors) && allowsLegacySemantics(control, ancestors);
    if (infer) {
        const fallbackRole = eligible ? getFallbackRole(control, interactable) : null;
        if (fallbackRole) {
            if (currentRole !== fallbackRole) {
                control.setAttribute('role', fallbackRole);
                recordSelfWrite(control, 'role', fallbackRole);
            }
            inferredRoles.set(control, fallbackRole);
        } else if (previousRole) {
            control.removeAttribute('role');
            recordSelfWrite(control, 'role', null);
            inferredRoles.delete(control);
        }
    } else {
        inferredRoles.delete(control);
    }

    if (!interactable) return;
    if (!control.classList.contains(INTERACTABLE_CONTROL_CLASS)) {
        control.classList.add(INTERACTABLE_CONTROL_CLASS);
        recordSelfWrite(control, 'className', control.getAttribute('class'));
    }
    if (!eligible) {
        if (addedTabIndices.has(control) && control.getAttribute('tabindex') === '0') {
            control.removeAttribute('tabindex');
        }
        addedTabIndices.delete(control);
        return;
    }

    if (isControlDisabled(control) || ancestors.notFocusable) {
        if (control.hasAttribute('tabindex')) {
            control.setAttribute('data-original-tabindex', control.getAttribute('tabindex'));
            control.removeAttribute('tabindex');
        }
    } else if (!control.hasAttribute('tabindex')) {
        const original = control.getAttribute('data-original-tabindex');
        control.setAttribute('tabindex', original ?? '0');
        if (original === null) addedTabIndices.add(control);
    }
}

/** @param {Element|Document} root */
function initializeSubtree(root) {
    if (isElement(root)) {
        const isMes = root.classList.contains('mes');
        if (!isMes) {
            syncControl(root);
        }
        if (root.childElementCount === 0) return;
        if (isMes && !hasCustomInteractableSelectors) {
            if (isHTMLElement(root) && root.dataset.ttLegacyChromeReady === '1') {
                const mesText = root.querySelector('.mes_text');
                if (mesText && mesText.childElementCount > 0) {
                    mesText.querySelectorAll(mesSubtreeSelectors).forEach(syncControl);
                }
                const mediaWrapper = root.querySelector('.mes_media_wrapper');
                if (mediaWrapper && mediaWrapper.childElementCount > 0) {
                    mediaWrapper.querySelectorAll(mesSubtreeSelectors).forEach(syncControl);
                }
                return;
            }
            root.querySelectorAll(mesSubtreeSelectors).forEach(syncControl);
            return;
        }
    }
    root.querySelectorAll(allManagedSelectors).forEach(syncControl);
}

/**
 * Pre-stamps static legacy control attributes on a detached template subtree (such as `#message_template`)
 * so cloned elements enter the document already conforming and avoid per-clone attribute mutations.
 * @param {Element | null | undefined} root
 */
export function preinitializeLegacyControlsSubtree(root) {
    if (isElement(root)) {
        initializeSubtree(root);
        if (isHTMLElement(root) && root.classList.contains('mes')) {
            root.dataset.ttLegacyChromeReady = '1';
        }
    }
}

/**
 * Keeps the existing extension API: defaults apply to controls present at registration.
 * @param {string} selector
 * @param {{disabledByDefault?: boolean, notFocusableByDefault?: boolean}} [options]
 */
export function registerInteractableType(selector, { disabledByDefault = false, notFocusableByDefault = false } = {}) {
    // Validate before changing the shared selector, so a bad registration cannot
    // break every later scan.
    const controls = document.querySelectorAll(selector);
    interactableSelectors += `,${selector}`;
    allManagedSelectors = `${interactableSelectors},${structuralSelectors}`;
    hasCustomInteractableSelectors = true;
    for (const control of controls) {
        if (disabledByDefault) control.classList.add(DISABLED_CONTROL_CLASS);
        if (notFocusableByDefault) control.classList.add(NOT_FOCUSABLE_CONTROL_CLASS);
        syncControl(control);
    }
}

/** @param {Element[]} controls */
export function makeKeyboardInteractable(...controls) {
    for (const control of controls) {
        if (!isKeyboardInteractable(control)) control.classList.add(CUSTOM_INTERACTABLE_CONTROL_CLASS);
        syncControl(control);
    }
}

/** @param {KeyboardEvent} event */
function isUnmodifiedActivation(event) {
    return !event.defaultPrevented && !event.isComposing
        && !event.altKey && !event.ctrlKey && !event.shiftKey && !event.metaKey;
}

/** Install once for both the login and main-app entry points. */
export function initLegacyControls() {
    const doc = document;
    if (initializedDocuments.has(doc)) return;
    initializedDocuments.add(doc);
    initializeSubtree(doc.body);

    subscribeDocumentObserver({
        attributes: ['class', 'role', 'disabled', 'aria-disabled', 'href', 'contenteditable', 'for'],
        attributeOldValue: true,
        bodyOnly: true,
        onAddedElements(elements) {
            for (const node of elements) {
                initializeSubtree(node);
            }
        },
        onAttribute(control, attrName, oldValue) {
            const selfWritten = selfWrittenAttrs.get(control);
            if (selfWritten) {
                if (attrName === 'role' && 'role' in selfWritten) {
                    const expected = selfWritten.role;
                    delete selfWritten.role;
                    if (control.getAttribute('role') === expected) return;
                } else if (attrName === 'class' && 'className' in selfWritten) {
                    const expected = selfWritten.className;
                    delete selfWritten.className;
                    if (control.getAttribute('class') === expected) return;
                }
            }
            if (attrName === 'class') {
                const nextClass = control.getAttribute('class');
                if (nextClass === oldValue) return;
                const wasNotFocusable = Boolean(oldValue && oldValue.includes(NOT_FOCUSABLE_CONTROL_CLASS))
                    && oldValue.split(/\s+/).includes(NOT_FOCUSABLE_CONTROL_CLASS);
                if (wasNotFocusable !== control.classList.contains(NOT_FOCUSABLE_CONTROL_CLASS) && control.childElementCount > 0) {
                    control.querySelectorAll(interactableSelectors).forEach(syncControl);
                }
            }
            if (attrName === 'href' && control.localName === 'a') {
                initializeSubtree(control);
            } else {
                syncControl(control);
            }
            if (!('labels' in control)) return;
            // Reading .labels can walk the entire document after a chat mutation.
            // Built-in label proxies depend only on disabled state. Extension selectors
            // may depend on other attributes (e.g. label:has(input.active)).
            if (!hasCustomInteractableSelectors) {
                if (attrName === 'class') {
                    const wasDisabled = oldValue?.split(/[\t\n\f\r ]+/).includes(DISABLED_CONTROL_CLASS) ?? false;
                    if (wasDisabled === control.classList.contains(DISABLED_CONTROL_CLASS)) return;
                } else if (attrName !== 'disabled' && attrName !== 'aria-disabled') {
                    return;
                }
            }
            for (const label of /** @type {HTMLInputElement} */ (control).labels ?? []) syncControl(label);
        },
    }, doc);

    /** @type {HTMLElement|null} */
    let spaceTarget = null;
    doc.addEventListener('keydown', event => {
        if (event.key !== 'Enter' && event.key !== ' ') return;
        const target = event.target;
        if (!isUnmodifiedActivation(event) || !isHTMLElement(target) || !needsLegacyActivation(target)) return;
        if (isControlDisabled(target)) {
            event.preventDefault();
            return;
        }
        if (event.key === 'Enter') {
            event.preventDefault();
            target.click();
        } else if (target.localName === 'label' || (target.getAttribute('role') ?? getFallbackRole(target, true)) === 'button') {
            event.preventDefault();
            if (!event.repeat) spaceTarget = target;
        }
    });
    doc.addEventListener('keyup', event => {
        if (event.key !== ' ') return;
        const target = spaceTarget;
        spaceTarget = null;
        if (target && isUnmodifiedActivation(event) && event.target === target && doc.activeElement === target
            && needsLegacyActivation(target) && !isControlDisabled(target)) {
            event.preventDefault();
            target.click();
        }
    });
    doc.addEventListener('focusout', event => {
        if (event.target === spaceTarget) spaceTarget = null;
    });
}
