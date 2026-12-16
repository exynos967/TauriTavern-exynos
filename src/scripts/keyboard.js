import { initLegacyControls } from './legacy-controls.js';
import { subscribeDocumentObserver } from '../tauri/main/services/dom-observer/document-observer-hub.js';

export {
    INTERACTABLE_CONTROL_CLASS, CUSTOM_INTERACTABLE_CONTROL_CLASS,
    NOT_FOCUSABLE_CONTROL_CLASS, DISABLED_CONTROL_CLASS,
    registerInteractableType, isKeyboardInteractable, makeKeyboardInteractable,
} from './legacy-controls.js';

const initializedDocuments = new WeakSet();
const initializedScrollResetContainers = new WeakSet();

/** @param {Element} container */
function applyScrollResetBehavior(container) {
    if (initializedScrollResetContainers.has(container)) return;
    initializedScrollResetContainers.add(container);
    container.addEventListener('focusout', () => {
        setTimeout(() => {
            if (!container.contains(container.ownerDocument.activeElement)) {
                container.scrollTop = 0;
                container.scrollLeft = 0;
            }
        }, 0);
    });
}

/** @param {Element} root */
function initializeScrollResetBehaviors(root) {
    if (root.classList.contains('scroll-reset-container')) applyScrollResetBehavior(root);
    if (root.childElementCount > 0) {
        root.querySelectorAll('.scroll-reset-container').forEach(applyScrollResetBehavior);
    }
}

export function initKeyboard() {
    initLegacyControls();
    if (initializedDocuments.has(document)) return;
    initializedDocuments.add(document);
    initializeScrollResetBehaviors(document.body);
    subscribeDocumentObserver({
        attributes: ['class'],
        bodyOnly: true,
        skipInsideChat: true,
        onAddedElements(elements) {
            for (const node of elements) {
                initializeScrollResetBehaviors(node);
            }
        },
        onAttribute(target) {
            if (target.classList.contains('scroll-reset-container')) {
                applyScrollResetBehavior(target);
            }
        },
    });
}
