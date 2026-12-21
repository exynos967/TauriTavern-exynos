import { afterEach, expect, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

const { subscribeDocumentObserver } = await importFrontend('tauri/main/services/dom-observer/document-observer-hub.js');

const unsubscribers = [];
const nextMicrotask = () => new Promise(resolve => queueMicrotask(() => queueMicrotask(resolve)));

afterEach(() => {
    while (unsubscribers.length > 0) {
        unsubscribers.pop()();
    }
    document.body.innerHTML = '';
    document.head.querySelectorAll('[data-hub-test]').forEach(el => el.remove());
});

test('deduplicates nested batch additions while retaining moved children and single iframe notifications', async () => {
    const addedBatches = [];
    const iframes = [];

    unsubscribers.push(subscribeDocumentObserver({
        bodyOnly: true,
        onAddedElements(elements) {
            addedBatches.push(elements.map(el => el.id));
        },
        onIframeAdded(iframe) {
            iframes.push(iframe.id);
        },
    }));

    const parent = document.createElement('div');
    parent.id = 'parent';
    document.body.append(parent);

    const child = document.createElement('div');
    child.id = 'child';
    parent.append(child);

    const iframe = document.createElement('iframe');
    iframe.id = 'nested-frame';
    child.append(iframe);

    const moved = document.createElement('div');
    moved.id = 'moved-out';
    parent.append(moved);
    document.body.append(moved);

    await nextMicrotask();
    expect(addedBatches).toEqual([['parent', 'moved-out']]);
    expect(iframes).toEqual(['nested-frame']);
});

test('filters bodyOnly and skipInsideChat independently and delivers additions before later attributes in a batch', async () => {
    document.body.innerHTML = '<div id="chat"></div>';
    const chat = document.getElementById('chat');
    const seen = [];

    unsubscribers.push(subscribeDocumentObserver({
        attributes: ['data-hub-flag'],
        bodyOnly: true,
        skipInsideChat: true,
        onAddedElements(elements) {
            seen.push(`add:${elements.map(el => el.id).join(',')}`);
        },
        onAttribute(target) {
            seen.push(`attr:${target.id}`);
        },
    }));

    const headMeta = document.createElement('meta');
    headMeta.id = 'head-meta';
    headMeta.setAttribute('data-hub-test', '1');
    document.head.append(headMeta);
    headMeta.setAttribute('data-hub-flag', '1');

    const chatItem = document.createElement('div');
    chatItem.id = 'chat-item';
    chat.append(chatItem);
    chatItem.setAttribute('data-hub-flag', '1');

    const outside = document.createElement('div');
    outside.id = 'outside';
    document.body.append(outside);
    outside.setAttribute('data-hub-flag', '1');

    await nextMicrotask();
    expect(seen).toEqual(['add:outside', 'attr:outside']);
});
