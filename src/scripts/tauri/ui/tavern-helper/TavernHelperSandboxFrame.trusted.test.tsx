import { waitFor } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { mountTavernHelperSandbox } from '../../../../tauri/main/services/tavern-helper/sandbox-host-controller.js';
import { buildTavernHelperSrcdoc } from '../../../../tauri/main/services/tavern-helper/sandbox-prelude.js';

type EmittedEvent = { type: string; args: unknown[] };

function createMinimalBridge() {
    const emittedEvents: EmittedEvent[] = [];
    const subscribers = new Map<string, Set<(evt: { type: TauriTavernHelperEventType; args: unknown[] }) => void>>();

    function emitEvent(type: TauriTavernHelperEventType, ...args: unknown[]) {
        emittedEvents.push({ type, args });
        for (const key of [type, '*']) {
            for (const fn of Array.from(subscribers.get(key) ?? [])) fn({ type, args });
        }
    }

    const bridge = {
        getContextSnapshot: () => Promise.resolve({
            chat: [], characters: [], characterId: null, groupId: null,
            name1: 'User', name2: 'Assistant', chatId: 'chat-1', chatMetadata: {}, variables: {},
        }),
        emitEvent,
        subscribeEvents: (type: TauriTavernHelperEventType | '*', handler: (evt: { type: TauriTavernHelperEventType; args: unknown[] }) => void) => {
            let set = subscribers.get(type);
            if (!set) { set = new Set(); subscribers.set(type, set); }
            set.add(handler);
            return () => { set.delete(handler); };
        },
    } as unknown as TauriTavernHelperApi;

    return { bridge, emittedEvents };
}

async function waitForJsonMessage<T>(emittedEvents: EmittedEvent[]): Promise<T> {
    let raw = '';
    await waitFor(() => {
        const msg = emittedEvents.find((e) => e.type === 'MESSAGE_UPDATED');
        expect(msg).toBeDefined();
        raw = typeof msg?.args[0] === 'string' ? msg.args[0] : '';
    }, { timeout: 5000 });
    return JSON.parse(raw) as T;
}

const cleanups: Array<() => void> = [];
afterEach(() => { for (const fn of cleanups.splice(0)) fn(); });

function installMockHostGlobals(overrides: Record<string, unknown>) {
    const previous = new Map(Object.keys(overrides).map(key => [key, Object.getOwnPropertyDescriptor(window, key)]));
    for (const [key, value] of Object.entries(overrides)) {
        Object.defineProperty(window, key, { configurable: true, value });
    }
    cleanups.push(() => {
        for (const key of Object.keys(overrides)) {
            const descriptor = previous.get(key);
            if (descriptor) Object.defineProperty(window, key, descriptor);
            else Reflect.deleteProperty(window, key);
        }
    });
}

test('trusted srcdoc isolates frame-local jQuery, forwards libs/i18n/async fetch, and cleans up once before port close', async () => {
    const { bridge, emittedEvents } = createMinimalBridge();
    const container = document.body.appendChild(document.createElement('div'));
    cleanups.push(() => container.remove());

    const listeners = new Map<string, Array<(...args: unknown[]) => void>>();
    const addListener = (name: string, handler: (...args: unknown[]) => void, first = false) => {
        const list = listeners.get(name) ?? [];
        const idx = list.indexOf(handler);
        if (idx !== -1) list.splice(idx, 1);
        if (first) list.unshift(handler);
        else list.push(handler);
        listeners.set(name, list);
    };
    const hostEventSource = {
        on: (name: string, handler: (...args: unknown[]) => void) => addListener(name, handler, false),
        makeFirst: (name: string, handler: (...args: unknown[]) => void) => addListener(name, handler, true),
        makeLast: (name: string, handler: (...args: unknown[]) => void) => addListener(name, handler, false),
        removeListener: (name: string, handler: (...args: unknown[]) => void) => {
            const list = listeners.get(name);
            if (!list) return;
            const idx = list.indexOf(handler);
            if (idx !== -1) list.splice(idx, 1);
        },
        emit: (name: string, ...args: unknown[]) => {
            for (const fn of (listeners.get(name) ?? []).slice()) fn(...args);
        },
    };
    const ctx = {
        event_types: { CHAT_CHANGED: 'chat' },
        eventSource: hostEventSource,
        getPresetManager: () => 'host preset',
        callGenericPopup: (node: HTMLElement) => node.tagName,
    };
    const requests: string[] = [];
    const ajaxCalls: unknown[] = [];
    const hostJqFn: Record<string, unknown> = {};
    const hostAjaxSetupCalls: unknown[] = [];
    const hostLibs = { lodash: { version: 'host-lodash' } };
    const hostI18n = { t: (s: string) => `i18n:${s}` };

    installMockHostGlobals({
        SillyTavern: { libs: hostLibs, i18n: hostI18n, getContext: () => ctx },
        fetch: (url: string) => { requests.push(url); return Promise.resolve(new Response('host')); },
        jQuery: Object.assign(
            (selector: string, root: Document = document) => root.querySelector(selector),
            {
                fn: hostJqFn,
                ajax: (opts?: unknown) => { ajaxCalls.push(opts); return 'ajax'; },
                ajaxSetup: (opts: unknown) => { hostAjaxSetupCalls.push(opts); },
            },
        ),
        toastr: { info: () => 'toast' },
    });

    const pagehideCount: number[] = [];
    (window as unknown as Record<string, unknown>).__ttTestPagehideCounter = () => pagehideCount.push(1);
    cleanups.push(() => { delete (window as unknown as Record<string, unknown>).__ttTestPagehideCounter; });

    const handle = mountTavernHelperSandbox({
        container, bridge, trustTier: 'trusted',
        html: `<div id="frame-only"></div><script>
            const ctx = SillyTavern.getContext();
            const parentDoc = TavernHelper.getParentDocument();
            const marker = parentDoc.body.appendChild(parentDoc.createElement('div'));
            marker.id = 'tt-test-widget';
            window.addEventListener('pagehide', () => {
                window.parent.__ttTestPagehideCounter();
                marker.remove();
            });
            // Verify frame-local $ does NOT leak into host body or pollute host $.fn / $.ajaxSetup.
            $('<div id="card-local-child"/>').appendTo('body');
            $.fn.cardOnlyPlugin = () => 'local-plugin';
            $.ajaxSetup({ headers: { 'X-Card': '1' } });
            let readyRan = false;
            $(document).ready(() => { readyRan = true; });
            // Verify once() followed by makeFirst() does not reuse the once wrapper.
            let comboHits = 0;
            const comboFn = () => { comboHits += 1; };
            ctx.eventSource.once('combo', comboFn);
            ctx.eventSource.makeFirst('combo', comboFn);
            ctx.eventSource.on(ctx.eventTypes.CHAT_CHANGED, () => {});
            ctx.eventSource.once('later', () => {});
            // Verify invalid URL rejects asynchronously rather than throwing synchronously.
            let syncThrew = false;
            let asyncRejected = false;
            try {
                const p = fetch('http://[invalid');
                p.catch(() => { asyncRejected = true; });
            } catch {
                syncThrew = true;
            }
            void fetch('api/test');
            // Even overwriting legacy window.__ttCleanupTrustedFrame cannot bypass host cleanup.
            window.__ttCleanupTrustedFrame = () => {};
            setTimeout(() => {
                window.__ttGetComboHits = () => comboHits;
                TavernHelper.eventEmit('MESSAGE_UPDATED', JSON.stringify({
                    preset: ctx.getPresetManager(),
                    popup: callGenericPopup(marker),
                    libsVersion: SillyTavern.libs?.lodash?.version,
                    i18nText: SillyTavern.i18n?.t('hello'),
                    frameNodeInOwnDoc: $('#frame-only')[0]?.ownerDocument === document,
                    cardChildInFrame: Boolean(document.getElementById('card-local-child')),
                    cardChildInHost: Boolean(parentDoc.getElementById('card-local-child')),
                    fnIsolated: $.fn !== parent.jQuery.fn && $('#frame-only').cardOnlyPlugin() === 'local-plugin',
                    readyRan,
                    ajax: $.ajax('api/ping'),
                    toast: toastr.info(),
                    syncThrew,
                    asyncRejected,
                    origin: window.origin,
                    base: document.baseURI,
                    parentDoc: parentDoc === parent.document,
                }));
            }, 10);
        </script>`,
    });
    cleanups.unshift(() => handle.dispose());

    expect(await waitForJsonMessage(emittedEvents)).toEqual({
        preset: 'host preset',
        popup: 'DIV',
        libsVersion: 'host-lodash',
        i18nText: 'i18n:hello',
        frameNodeInOwnDoc: true,
        cardChildInFrame: true,
        cardChildInHost: false,
        fnIsolated: true,
        readyRan: true,
        ajax: 'ajax',
        toast: 'toast',
        syncThrew: false,
        asyncRejected: true,
        origin: window.origin,
        base: window.location.origin + '/',
        parentDoc: true,
    });
    expect(hostJqFn.cardOnlyPlugin).toBeUndefined();
    expect(hostAjaxSetupCalls).toEqual([]);
    expect(ajaxCalls).toEqual([{ headers: { 'X-Card': '1' }, url: window.location.origin + '/api/ping' }]);
    expect(requests).toEqual([window.location.origin + '/api/test']);

    // Emitting 'combo' twice: 1st emit fires both once + persistent (2 hits), 2nd emit fires persistent (3 hits total).
    hostEventSource.emit('combo');
    hostEventSource.emit('combo');
    expect((handle.iframe.contentWindow as unknown as { __ttGetComboHits: () => number }).__ttGetComboHits()).toBe(3);

    expect(document.getElementById('tt-test-widget')).not.toBeNull();
    handle.dispose();
    expect(pagehideCount.length).toBe(1);
    expect(document.getElementById('tt-test-widget')).toBeNull();
    for (const list of listeners.values()) {
        expect(list.length).toBe(0);
    }
});

test('trusted cleanup removes all host listeners even after premature iframe detach and throwing removeListener', async () => {
    const { bridge, emittedEvents } = createMinimalBridge();
    const container = document.body.appendChild(document.createElement('div'));
    cleanups.push(() => container.remove());

    const active = new Map<string, Set<(...args: unknown[]) => void>>();
    let threwOnce = false;
    const hostEventSource = {
        on(name: string, fn: (...args: unknown[]) => void) {
            let set = active.get(name);
            if (!set) { set = new Set(); active.set(name, set); }
            set.add(fn);
        },
        removeListener(name: string, fn: (...args: unknown[]) => void) {
            if (name === 'first' && !threwOnce) {
                threwOnce = true;
                active.get(name)?.delete(fn);
                throw new Error('removeListener exploded');
            }
            active.get(name)?.delete(fn);
        },
    };
    installMockHostGlobals({
        SillyTavern: { getContext: () => ({ eventSource: hostEventSource, event_types: {} }) },
    });

    const handle = mountTavernHelperSandbox({
        container, bridge, trustTier: 'trusted', reportError: () => {},
        html: `<script>
            const ctx = SillyTavern.getContext();
            ctx.eventSource.on('first', () => {});
            ctx.eventSource.on('second', () => {});
            ctx.eventSource.once('third', () => {});
            TavernHelper.eventEmit('MESSAGE_UPDATED', JSON.stringify({ ready: true }));
        </script>`,
    });
    cleanups.unshift(() => handle.dispose());
    expect(await waitForJsonMessage(emittedEvents)).toEqual({ ready: true });
    expect(active.get('first')?.size).toBe(1);
    expect(active.get('second')?.size).toBe(1);
    expect(active.get('third')?.size).toBe(1);

    // Detach iframe prematurely so iframe.contentWindow becomes null before dispose().
    handle.iframe.remove();
    expect(handle.iframe.contentWindow).toBeNull();

    handle.dispose();
    expect(threwOnce).toBe(true);
    expect(active.get('first')?.size).toBe(0);
    expect(active.get('second')?.size).toBe(0);
    expect(active.get('third')?.size).toBe(0);
});

test('trusted frame blocks zombie eventSource registrations during pagehide, supports offline $ HTML props/siblings/parseHTML, and handles $.get fallback without host.jQuery', async () => {
    const { bridge, emittedEvents } = createMinimalBridge();
    const container = document.body.appendChild(document.createElement('div'));
    cleanups.push(() => container.remove());

    const active = new Map<string, Set<(...args: unknown[]) => void>>();
    const hostEventSource = {
        on(name: string, fn: (...args: unknown[]) => void) {
            let set = active.get(name);
            if (!set) { set = new Set(); active.set(name, set); }
            set.add(fn);
        },
        makeFirst(name: string, fn: (...args: unknown[]) => void) { this.on(name, fn); },
        makeLast(name: string, fn: (...args: unknown[]) => void) { this.on(name, fn); },
        removeListener(name: string, fn: (...args: unknown[]) => void) { active.get(name)?.delete(fn); },
    };
    const fetchedCalls: Array<{ url: string; method: string | undefined; hasBody: boolean }> = [];
    installMockHostGlobals({
        SillyTavern: { getContext: () => ({ eventSource: hostEventSource, event_types: {} }) },
        jQuery: undefined,
        fetch: (url: string, init?: RequestInit) => {
            fetchedCalls.push({ url, method: init?.method, hasBody: init?.body !== undefined });
            if (url.includes('/api/json-data')) {
                return Promise.resolve(new Response(JSON.stringify({ ok: true, count: 3 }), {
                    headers: { 'Content-Type': 'application/json' },
                }));
            }
            return Promise.resolve(new Response('pong-text'));
        },
    });

    const handle = mountTavernHelperSandbox({
        container, bridge, trustTier: 'trusted',
        html: `<script>
            const ctx = SillyTavern.getContext();
            const removable = () => {};
            ctx.eventSource.on('removable', removable);
            window.addEventListener('pagehide', () => {
                // removeListener stays functional while unloading; new registrations must be blocked.
                ctx.eventSource.removeListener('removable', removable);
                ctx.eventSource.on('zombie-on', () => {});
                ctx.eventSource.once('zombie-once', () => {});
                ctx.eventSource.makeFirst('zombie-first', () => {});
                ctx.eventSource.makeLast('zombie-last', () => {});
            });

            // 1. $('<div/>', props)
            let clicks = 0;
            const built = $('<div/>', {
                id: 'props-btn',
                class: 'alpha beta',
                text: 'Click me',
                'data-role': 'action',
                click: () => { clicks += 1; },
            });
            built.appendTo('body');
            built.click();

            // 2. $('<div/><span/>') produces two sibling elements instead of nesting
            const siblings = $('<div/><span/>');
            const siblingTags = siblings.toArray().map((el) => el.tagName);

            // 3. $.parseHTML strips <script> by default and keeps it when keepScripts === true
            const closeScript = '</scr' + 'ipt>';
            const strippedNodes = $.parseHTML('<p>hi</p><script>window.__nope=1' + closeScript);
            const keptNodes = $.parseHTML('<p>hi</p><script>1' + closeScript, document, true);

            // 4. Fallback $.get / $.getJSON without host.jQuery
            let getCallbackVal = null;
            Promise.all([
                $.get('/api/ping', { a: '1', b: 'two' }, (val) => { getCallbackVal = val; }),
                $.getJSON('/api/json-data', { q: 'x' }),
            ]).then(([textVal, jsonVal]) => {
                TavernHelper.eventEmit('MESSAGE_UPDATED', JSON.stringify({
                    builtId: built.attr('id'),
                    builtClasses: [built.hasClass('alpha'), built.hasClass('beta')],
                    builtText: built.text(),
                    builtDataRole: built.attr('data-role'),
                    clicks,
                    siblingTags,
                    strippedTags: strippedNodes.map((n) => n.nodeName),
                    keptTags: keptNodes.map((n) => n.nodeName),
                    getCallbackVal,
                    textVal,
                    jsonVal,
                }));
            });
        </script>`,
    });
    cleanups.unshift(() => handle.dispose());

    expect(await waitForJsonMessage(emittedEvents)).toEqual({
        builtId: 'props-btn',
        builtClasses: [true, true],
        builtText: 'Click me',
        builtDataRole: 'action',
        clicks: 1,
        siblingTags: ['DIV', 'SPAN'],
        strippedTags: ['P'],
        keptTags: ['P', 'SCRIPT'],
        getCallbackVal: 'pong-text',
        textVal: 'pong-text',
        jsonVal: { ok: true, count: 3 },
    });
    expect(fetchedCalls).toEqual([
        { url: `${window.location.origin}/api/ping?a=1&b=two`, method: 'GET', hasBody: false },
        { url: `${window.location.origin}/api/json-data?q=x`, method: 'GET', hasBody: false },
    ]);

    handle.dispose();
    for (const set of active.values()) {
        expect(set.size).toBe(0);
    }
});

test('buildTavernHelperSrcdoc handles comments, early scripts, foreign base tags, and <head><noscript> losslessly', () => {
    const malicious = '<!-- <head> --><base href="https://evil.example/"><script>window.__early=1</script><head data-x=">"><title>T</title></head><body>ok</body>';
    const srcdoc = buildTavernHelperSrcdoc({ html: malicious, sessionNonce: 'nonce-1', trustTier: 'trusted' });
    expect(srcdoc.startsWith('<!DOCTYPE html>\n')).toBe(true);
    const parsed = new DOMParser().parseFromString(srcdoc, 'text/html');
    const bases = Array.from(parsed.querySelectorAll('base'));
    expect(bases).toHaveLength(1);
    expect(bases[0]?.getAttribute('href')).toBe(`${window.location.origin}/`);
    const headChildren = Array.from(parsed.head.children);
    const preludeIdx = headChildren.findIndex(el => el.id === 'tt-th-prelude');
    const cardScriptIdx = headChildren.findIndex(el => el.textContent?.includes('window.__early=1'));
    expect(preludeIdx).toBeGreaterThan(-1);
    expect(cardScriptIdx).toBeGreaterThan(preludeIdx);
});
