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
 * @property {boolean} [bodyOnly]
 */

/**
 * @typedef {object} HubState
 * @property {Document} doc
 * @property {MutationObserver} observer
 * @property {Set<DocumentObserverSubscription>} subscribers
 * @property {DocumentObserverSubscription[]} subsSnapshot
 * @property {DocumentObserverSubscription[]} childListSubs
 * @property {DocumentObserverSubscription[]} addedSubs
 * @property {DocumentObserverSubscription[]} iframeSubs
 * @property {Map<string, DocumentObserverSubscription[]>} attrSubsByName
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
 * Memoizes containment against a single ancestor using the previous element's
 * parentElement so sibling bursts under one container walk the DOM once.
 *
 * @param {Node | null} root
 * @returns {(node: Node | null) => boolean}
 */
function createContainmentChecker(root) {
    if (!root) return () => false;
    /** @type {Element | null | undefined} */
    let lastParent;
    let lastResult = false;
    return (node) => {
        if (!node || !node.isConnected) return false;
        if (node === root) return true;
        const parent = node.parentElement;
        if (parent === null) return false;
        if (parent !== lastParent) {
            lastParent = parent;
            lastResult = parent === root || root.contains(parent);
        }
        return lastResult;
    };
}

/**
 * Keeps only top-level elements added in the same batch so subscribers that scan
 * subtrees do not re-traverse elements inserted under a newly added ancestor.
 *
 * @param {Set<Element>} addedSet
 * @returns {Element[]}
 */
function collectTopLevelAddedRoots(addedSet) {
    if (addedSet.size === 1) {
        return Array.from(addedSet);
    }

    /** @type {Element[]} */
    const roots = [];
    /** @type {Element | null} */
    let safeParent = null;

    for (const el of addedSet) {
        const directParent = el.parentElement;
        if (directParent === null || directParent === safeParent) {
            roots.push(el);
            continue;
        }

        let covered = false;
        for (let ancestor = /** @type {Element | null} */ (directParent); ancestor !== null; ancestor = ancestor.parentElement) {
            if (ancestor === safeParent) {
                break;
            }
            if (addedSet.has(ancestor)) {
                covered = true;
                break;
            }
        }
        if (!covered) {
            safeParent = directParent;
            roots.push(el);
        }
    }

    return roots;
}

/**
 * @param {MutationRecord} record
 * @param {Map<string, DocumentObserverSubscription[]>} attrSubsByName
 * @param {(node: Node | null) => boolean} inBody
 * @param {(node: Node | null) => boolean} inChat
 */
function dispatchAttributeRecord(record, attrSubsByName, inBody, inChat) {
    const target = record.target;
    const attrName = record.attributeName;
    if (!(target instanceof Element) || !attrName) {
        return;
    }
    const subs = attrSubsByName.get(attrName);
    if (!subs) {
        return;
    }

    /** @type {boolean | null} */
    let insideBody = null;
    /** @type {boolean | null} */
    let insideChat = null;
    for (let i = 0; i < subs.length; i += 1) {
        const sub = subs[i];
        if (!sub || !sub.onAttribute) continue;
        if (sub.bodyOnly) {
            if (insideBody === null) insideBody = inBody(target);
            if (!insideBody) continue;
        }
        if (sub.skipInsideChat) {
            if (insideChat === null) insideChat = inChat(target);
            if (insideChat) continue;
        }
        sub.onAttribute(target, attrName, record.oldValue, record);
    }
}

/**
 * @param {HubState} hub
 * @param {MutationRecord[]} records
 */
function dispatchMutations(hub, records) {
    if (hub.subsSnapshot.length === 0 || records.length === 0) {
        return;
    }

    const { childListSubs, addedSubs, iframeSubs, attrSubsByName } = hub;
    const hasChildListSubs = childListSubs.length > 0;
    const hasAddedSubs = addedSubs.length > 0;
    const hasIframeSubs = iframeSubs.length > 0;
    const hasAttrSubs = attrSubsByName.size > 0;

    /** @type {((node: Node | null) => boolean) | null} */
    let inBodyChecker = null;
    /** @type {((node: Node | null) => boolean) | null} */
    let inChatChecker = null;
    const inBody = (/** @type {Node | null} */ node) => {
        if (!inBodyChecker) inBodyChecker = createContainmentChecker(hub.doc.body);
        return inBodyChecker(node);
    };
    const inChat = (/** @type {Node | null} */ node) => {
        if (!inChatChecker) inChatChecker = createContainmentChecker(resolveChatRoot(hub));
        return inChatChecker(node);
    };

    /** @type {Set<Element> | null} */
    let addedSet = null;
    /** @type {MutationRecord | null} */
    let firstAddedRecord = null;
    /** @type {MutationRecord[] | null} */
    let deferredAttrRecords = null;

    for (let r = 0; r < records.length; r += 1) {
        const record = records[r];
        if (!record) continue;

        if (record.type === 'childList') {
            if (hasChildListSubs) {
                const target = record.target;
                /** @type {boolean | null} */
                let insideBody = null;
                /** @type {boolean | null} */
                let insideChat = null;
                for (let i = 0; i < childListSubs.length; i += 1) {
                    const sub = childListSubs[i];
                    if (!sub || !sub.onChildList) continue;
                    if (sub.bodyOnly) {
                        if (insideBody === null) insideBody = inBody(target);
                        if (!insideBody) continue;
                    }
                    if (sub.skipInsideChat) {
                        if (insideChat === null) insideChat = inChat(target);
                        if (insideChat) continue;
                    }
                    sub.onChildList(record);
                }
            }

            if (hasAddedSubs || hasIframeSubs) {
                const addedNodes = record.addedNodes;
                for (let i = 0; i < addedNodes.length; i += 1) {
                    const node = addedNodes[i];
                    if (!node || node.nodeType !== 1) continue;
                    if (!addedSet) {
                        addedSet = new Set();
                        firstAddedRecord = record;
                    }
                    addedSet.add(/** @type {Element} */ (node));
                }
            }
            continue;
        }

        if (record.type === 'attributes' && hasAttrSubs) {
            if (addedSet) {
                if (!deferredAttrRecords) deferredAttrRecords = [];
                deferredAttrRecords.push(record);
            } else {
                dispatchAttributeRecord(record, attrSubsByName, inBody, inChat);
            }
        }
    }

    if (addedSet && firstAddedRecord) {
        const roots = collectTopLevelAddedRoots(addedSet);

        if (hasAddedSubs) {
            /** @type {Element[] | undefined} */
            let bodyRoots;
            /** @type {Element[] | undefined} */
            let outsideChatRoots;
            /** @type {Element[] | undefined} */
            let bodyOutsideChatRoots;

            const selectRoots = (/** @type {boolean} */ bodyOnly, /** @type {boolean} */ skipChat) => {
                if (!bodyOnly && !skipChat) return roots;
                if (bodyOnly && !skipChat) {
                    if (!bodyRoots) bodyRoots = roots.filter(inBody);
                    return bodyRoots;
                }
                if (!bodyOnly && skipChat) {
                    if (!outsideChatRoots) outsideChatRoots = roots.filter((el) => !inChat(el));
                    return outsideChatRoots;
                }
                if (!bodyOutsideChatRoots) {
                    const base = bodyRoots ?? (bodyRoots = roots.filter(inBody));
                    bodyOutsideChatRoots = base.filter((el) => !inChat(el));
                }
                return bodyOutsideChatRoots;
            };

            for (let i = 0; i < addedSubs.length; i += 1) {
                const sub = addedSubs[i];
                if (!sub || !sub.onAddedElements) continue;
                const matched = selectRoots(Boolean(sub.bodyOnly), Boolean(sub.skipInsideChat));
                if (matched.length > 0) {
                    sub.onAddedElements(matched, firstAddedRecord);
                }
            }
        }

        if (hasIframeSubs) {
            /** @type {HTMLIFrameElement[] | null} */
            let addedIframes = null;
            for (let i = 0; i < roots.length; i += 1) {
                const el = roots[i];
                if (!el) continue;
                if (el.localName === 'iframe') {
                    if (!addedIframes) addedIframes = [];
                    addedIframes.push(/** @type {HTMLIFrameElement} */ (el));
                } else if (el.childElementCount > 0) {
                    const iframes = el.getElementsByTagName('iframe');
                    for (let j = 0; j < iframes.length; j += 1) {
                        const iframe = iframes[j];
                        if (!iframe) continue;
                        if (!addedIframes) addedIframes = [];
                        addedIframes.push(iframe);
                    }
                }
            }
            if (addedIframes) {
                for (let i = 0; i < iframeSubs.length; i += 1) {
                    const sub = iframeSubs[i];
                    if (!sub || !sub.onIframeAdded) continue;
                    for (let j = 0; j < addedIframes.length; j += 1) {
                        const iframe = addedIframes[j];
                        if (!iframe) continue;
                        if (sub.bodyOnly && !inBody(iframe)) continue;
                        if (sub.skipInsideChat && inChat(iframe)) continue;
                        sub.onIframeAdded(iframe);
                    }
                }
            }
        }
    }

    if (deferredAttrRecords) {
        for (let i = 0; i < deferredAttrRecords.length; i += 1) {
            const record = deferredAttrRecords[i];
            if (record) {
                dispatchAttributeRecord(record, attrSubsByName, inBody, inChat);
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

    hub.subsSnapshot = Array.from(hub.subscribers);
    hub.childListSubs = [];
    hub.addedSubs = [];
    hub.iframeSubs = [];
    hub.attrSubsByName = new Map();
    hub.attrFilter.clear();
    hub.needOldValue = false;

    for (const sub of hub.subsSnapshot) {
        if (sub.onChildList) hub.childListSubs.push(sub);
        if (sub.onAddedElements) hub.addedSubs.push(sub);
        if (sub.onIframeAdded) hub.iframeSubs.push(sub);
        if (sub.attributes && sub.attributes.length > 0) {
            for (const attr of sub.attributes) {
                hub.attrFilter.add(attr);
                if (sub.onAttribute) {
                    let list = hub.attrSubsByName.get(attr);
                    if (!list) {
                        list = [];
                        hub.attrSubsByName.set(attr, list);
                    }
                    list.push(sub);
                }
            }
            if (sub.attributeOldValue) {
                hub.needOldValue = true;
            }
        }
    }

    if (hub.subsSnapshot.length === 0) {
        return;
    }

    const root = hub.doc.documentElement;
    if (!root) {
        return;
    }

    const watchChildList = hub.childListSubs.length > 0 || hub.addedSubs.length > 0 || hub.iframeSubs.length > 0;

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
        subsSnapshot: [],
        childListSubs: [],
        addedSubs: [],
        iframeSubs: [],
        attrSubsByName: new Map(),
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
