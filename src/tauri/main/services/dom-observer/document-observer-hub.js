// @ts-check

/**
 * @typedef {object} DocumentObserverSubscription
 * @property {(elements: Element[], mutation: MutationRecord) => void} [onAddedElements]
 * @property {(mutation: MutationRecord) => void} [onChildList]
 * @property {(iframe: HTMLIFrameElement) => void} [onIframeAdded]
 * @property {string[]} [attributes]
 * @property {boolean} [attributeOldValue]
 * @property {(target: Element, attrName: string, oldValue: string | null, mutation: MutationRecord) => void} [onAttribute]
 * @property {boolean} [skipInsideChat]
 */

/**
 * @typedef {object} HubState
 * @property {Document} doc
 * @property {MutationObserver} observer
 * @property {Set<DocumentObserverSubscription>} subscribers
 * @property {Set<string>} attrFilter
 * @property {boolean} needOldValue
 * @property {boolean} active
 * @property {HTMLElement | null} chatRoot
 */

/** @type {WeakMap<Document, HubState>} */
const hubsByDocument = new WeakMap();

/**
 * @param {HubState} hub
 * @returns {HTMLElement | null}
 */
function resolveChatRoot(hub) {
    if (hub.chatRoot && hub.chatRoot.isConnected) {
        return hub.chatRoot;
    }
    const el = hub.doc.getElementById('chat');
    hub.chatRoot = el instanceof HTMLElement ? el : null;
    return hub.chatRoot;
}

/**
 * @param {HubState} hub
 * @param {Node | null} node
 * @returns {boolean}
 */
function isNodeInsideChat(hub, node) {
    if (!node) return false;
    const chatRoot = resolveChatRoot(hub);
    if (!chatRoot) return false;
    return node === chatRoot || chatRoot.contains(node);
}

/**
 * @param {HubState} hub
 * @param {MutationRecord[]} records
 */
function dispatchMutations(hub, records) {
    if (hub.subscribers.size === 0 || records.length === 0) {
        return;
    }

    const subs = Array.from(hub.subscribers);
    let hasIframeSubs = false;
    for (const sub of subs) {
        if (sub.onIframeAdded) {
            hasIframeSubs = true;
            break;
        }
    }

    for (const record of records) {
        const target = record.target;

        if (record.type === 'childList') {
            /** @type {Element[] | null} */
            let addedElements = null;
            /** @type {HTMLIFrameElement[] | null} */
            let addedIframes = null;

            for (const node of record.addedNodes) {
                if (node.nodeType !== 1) continue;
                const el = /** @type {Element} */ (node);
                if (!addedElements) addedElements = [];
                addedElements.push(el);

                if (hasIframeSubs) {
                    if (el.localName === 'iframe') {
                        if (!addedIframes) addedIframes = [];
                        addedIframes.push(/** @type {HTMLIFrameElement} */ (el));
                    } else if (el.childElementCount > 0) {
                        for (const iframe of el.getElementsByTagName('iframe')) {
                            if (!addedIframes) addedIframes = [];
                            addedIframes.push(iframe);
                        }
                    }
                }
            }

            /** @type {boolean | null} */
            let insideChat = null;
            for (const sub of subs) {
                if (sub.skipInsideChat) {
                    if (insideChat === null) {
                        insideChat = isNodeInsideChat(hub, target);
                    }
                    if (insideChat) continue;
                }
                if (sub.onChildList) {
                    sub.onChildList(record);
                }
                if (addedElements && sub.onAddedElements) {
                    sub.onAddedElements(addedElements, record);
                }
                if (addedIframes && sub.onIframeAdded) {
                    for (const iframe of addedIframes) {
                        sub.onIframeAdded(iframe);
                    }
                }
            }
            continue;
        }

        if (record.type === 'attributes' && target instanceof Element) {
            const attrName = record.attributeName;
            if (!attrName) continue;
            /** @type {boolean | null} */
            let insideChat = null;
            for (const sub of subs) {
                if (!sub.onAttribute || !sub.attributes || !sub.attributes.includes(attrName)) {
                    continue;
                }
                if (sub.skipInsideChat) {
                    if (insideChat === null) {
                        insideChat = isNodeInsideChat(hub, target);
                    }
                    if (insideChat) continue;
                }
                sub.onAttribute(target, attrName, record.oldValue, record);
            }
        }
    }
}

/**
 * @param {HubState} hub
 */
function syncObserverConfig(hub) {
    if (hub.active) {
        hub.observer.disconnect();
        hub.active = false;
    }

    if (hub.subscribers.size === 0) {
        return;
    }

    const root = hub.doc.documentElement;
    if (!root) {
        return;
    }

    hub.attrFilter.clear();
    hub.needOldValue = false;
    let watchChildList = false;

    for (const sub of hub.subscribers) {
        if (sub.onAddedElements || sub.onChildList || sub.onIframeAdded) {
            watchChildList = true;
        }
        if (sub.attributes && sub.attributes.length > 0) {
            for (const attr of sub.attributes) {
                hub.attrFilter.add(attr);
            }
            if (sub.attributeOldValue) {
                hub.needOldValue = true;
            }
        }
    }

    /** @type {MutationObserverInit} */
    const config = {
        subtree: true,
        childList: watchChildList,
    };
    if (hub.attrFilter.size > 0) {
        config.attributes = true;
        config.attributeFilter = Array.from(hub.attrFilter);
        if (hub.needOldValue) {
            config.attributeOldValue = true;
        }
    }

    hub.observer.observe(root, config);
    hub.active = true;
}

/**
 * @param {Document} doc
 * @returns {HubState}
 */
function getOrCreateHub(doc) {
    const existing = hubsByDocument.get(doc);
    if (existing) {
        return existing;
    }

    /** @type {HubState} */
    const hub = {
        doc,
        observer: new MutationObserver((records) => dispatchMutations(hub, records)),
        subscribers: new Set(),
        attrFilter: new Set(),
        needOldValue: false,
        active: false,
        chatRoot: null,
    };
    hubsByDocument.set(doc, hub);
    return hub;
}

/**
 * Registers a subscriber on the shared document-wide MutationObserver hub.
 * Returns an unsubscribe function that reconfigures or disconnects the root observer.
 *
 * @param {DocumentObserverSubscription} subscription
 * @param {Document} [doc]
 * @returns {() => void}
 */
export function subscribeDocumentObserver(subscription, doc = document) {
    const hub = getOrCreateHub(doc);
    hub.subscribers.add(subscription);
    syncObserverConfig(hub);

    return () => {
        if (!hub.subscribers.delete(subscription)) {
            return;
        }
        syncObserverConfig(hub);
    };
}
