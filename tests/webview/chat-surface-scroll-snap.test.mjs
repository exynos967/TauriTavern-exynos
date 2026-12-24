import { expect, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

const libs = (await importFrontend('lib.js')).default;
const { createChatDomAdapter } = await importFrontend('tauri/main/adapters/chat-surface/chat-dom-adapter.js');
const { createChatScrollAdapter } = await importFrontend('tauri/main/adapters/chat-surface/chat-scroll-adapter.js');
const { createTanStackVirtualAdapter } = await importFrontend('tauri/main/adapters/chat-surface/tanstack-virtual-adapter.js');
const { createBoundedChatSurface } = await importFrontend('tauri/main/services/chat-surface/bounded-chat-surface.js');
const { createChatSurfaceController } = await importFrontend('tauri/main/services/chat-surface/chat-surface-controller.js');
const { createChatSurfaceParticipantRegistry } = await importFrontend('tauri/main/services/chat-surface/participant-registry.js');
const { initializeChatVirtualization } = await importFrontend('tauri/main/services/chat-surface/chat-virtualization-state.js');
const { installChatSurfaceRuntime } = await importFrontend('tauri/main/services/chat-surface/install.js');

const nextFrame = () => new Promise(resolve => requestAnimationFrame(() => resolve()));

test('bounded chat does not snap back on upward scroll when max scrollTop is subpixel-clamped or scroll-behavior is smooth', async () => {
    initializeChatVirtualization({ chat_virtualization_enabled: true });
    const messages = Array.from({ length: 5 }, (_, id) => ({ mes: `msg-${id}` }));
    const root = document.createElement('div');
    root.id = 'chat';
    root.style.cssText = 'width: 800px; height: 700px; overflow-y: scroll; scroll-behavior: smooth';
    document.body.append(root);
    const nativeScrollTo = root.scrollTo.bind(root);
    // Simulate fractional-DPI (e.g. 125%/150%) physical-pixel clamping where
    // `scrollHeight - clientHeight` exceeds the maximum reachable `scrollTop` by >1.01px.
    const clampGap = 1.4;
    const scrollToCalls = [];
    root.scrollTo = (options) => {
        scrollToCalls.push(options);
        const maxReachable = Math.max(0, root.scrollHeight - root.clientHeight - clampGap);
        const top = typeof options === 'object' && options !== null ? Math.min(options.top, maxReachable) : options;
        return nativeScrollTo(typeof options === 'object' && options !== null ? { ...options, top } : top);
    };

    const surface = installChatSurfaceRuntime({
        root,
        getMessages: () => messages,
        async prepareMaterializeOptions({ messages: list, messageIds }) {
            return new Map(messageIds.map(id => [id, { text: list[id].mes }]));
        },
        materializeMessage({ messageId, materializeOptions }) {
            const element = document.createElement('div');
            element.className = 'mes';
            element.setAttribute('mesid', String(messageId));
            element.style.height = messageId === 4 ? '1400px' : '250px';
            element.innerHTML = '<div class="mes_text"></div>';
            element.firstElementChild.textContent = materializeOptions.text;
            return element;
        },
        refreshMessageDetails() {},
        syncMountedViewState() {},
        onFault(error) { throw error; },
    });
    try {
        await surface.render();
        await nextFrame();
        await nextFrame();

        expect(scrollToCalls.some(call => call?.behavior === 'instant')).toBe(true);
        const bottom = root.scrollTop;
        expect((root.scrollHeight - root.clientHeight) - bottom).toBeGreaterThanOrEqual(1);

        // Two consecutive upward user scrolls must stick rather than snapping back to bottom.
        const firstTarget = Math.max(0, bottom - 300);
        nativeScrollTo({ top: firstTarget, behavior: 'instant' });
        root.dispatchEvent(new Event('scroll'));
        await nextFrame();
        expect(Math.abs(root.scrollTop - firstTarget)).toBeLessThan(2);
        root.dispatchEvent(new Event('scrollend'));
        await nextFrame();
        await nextFrame();
        expect(Math.abs(root.scrollTop - firstTarget)).toBeLessThan(2);

        const secondTarget = Math.max(0, firstTarget - 300);
        nativeScrollTo({ top: secondTarget, behavior: 'instant' });
        root.dispatchEvent(new Event('scroll'));
        root.dispatchEvent(new Event('scrollend'));
        await nextFrame();
        await nextFrame();
        expect(Math.abs(root.scrollTop - secondTarget)).toBeLessThan(2);
    } finally {
        surface.resetEpoch();
        root.remove();
    }
});

test('bounded chat keeps followingTail and stays pinned to bottom when above-viewport or tail items grow by 300px', async () => {
    const messages = Array.from({ length: 12 }, (_, id) => ({ mes: `msg-${id}`, height: 250 }));
    const style = document.createElement('style');
    style.textContent = '#chat[data-tt-chat-surface="bounded"] > tt-chat-spacer { display: block; flex-shrink: 0; }';
    document.head.append(style);
    const root = document.createElement('div');
    root.id = 'chat';
    root.style.cssText = 'width: 800px; height: 700px; overflow-y: scroll';
    document.body.append(root);

    const domAdapter = createChatDomAdapter({
        root,
        guardUnauthorizedMutations: false,
        onUnauthorizedMutation(error) { throw error; },
    });
    const scrollAdapter = createChatScrollAdapter(root);
    const controller = createChatSurfaceController({
        getMessages: () => messages,
        materializeMessage({ message, messageId }) {
            const element = document.createElement('div');
            element.className = 'mes';
            element.setAttribute('mesid', String(messageId));
            element.style.height = `${message.height}px`;
            element.innerHTML = '<div class="mes_text"></div>';
            element.firstElementChild.textContent = message.mes;
            return element;
        },
        domAdapter,
        scrollAdapter,
        participantRegistry: createChatSurfaceParticipantRegistry(),
    });
    /** @type {any} */
    let activeVirtualizer = null;
    const bounded = createBoundedChatSurface({
        controller,
        domAdapter,
        getMessages: () => messages,
        createVirtualAdapter: options => createTanStackVirtualAdapter({
            ...options,
            virtualCore: {
                ...libs,
                Virtualizer: class extends libs.Virtualizer {
                    constructor(opts) {
                        super(opts);
                        activeVirtualizer = this;
                    }
                },
            },
        }),
        onProjectionCommitted() {},
        onFault(error) { throw error; },
    });

    const distanceFromBottom = () => (root.scrollHeight - root.clientHeight) - root.scrollTop;
    const settleFrames = async () => {
        for (let i = 0; i < 4; i++) await nextFrame();
    };

    try {
        controller.configureRuntimeAdmission({ mode: 'managed' });
        bounded.open({ messages });
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);

        // 1. An above-viewport mounted message grows by +300px (e.g. image decode / disclosure expand).
        const mountedIds = controller.getMountedMessageIds();
        const aboveId = mountedIds[0];
        expect(aboveId).toBeLessThan(messages.length - 1);
        const aboveEl = controller.getMessageElement(aboveId);
        aboveEl.style.height = '550px';
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);

        // 2. The tail message grows by +300px while parked at the bottom.
        const tailId = messages.length - 1;
        const tailEl = controller.getMessageElement(tailId);
        tailEl.style.height = '550px';
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);

        // 3. Stale virtualizer.scrollOffset before async scroll arrives after a programmatic scroll:
        //    tail grows +300px, programmatic scroll moves root.scrollTop to the new end while
        //    virtualizer.scrollOffset still holds the pre-growth offset, and a non-sync onChange
        //    checks virtual.isAtEnd() before the async scroll event settles.
        const preGrowthOffset = activeVirtualizer.scrollOffset;
        tailEl.style.height = '850px';
        activeVirtualizer.itemSizeCache.set(activeVirtualizer.options.getItemKey(tailId), 850);
        activeVirtualizer.itemSizeCacheVersion += 1;
        const newEnd = Math.max(0, root.scrollHeight - root.clientHeight);
        // Simulate TanStack _scrollToOffset (sets pendingProgrammaticOffset via trackedScrollToFn
        // while virtualizer.scrollOffset remains stale until the async scroll event fires).
        activeVirtualizer._scrollToOffset(newEnd, { adjustments: undefined, behavior: 'auto' });
        expect(activeVirtualizer.scrollOffset).toBe(preGrowthOffset);
        // Non-sync geometry change arrives before the async scroll event.
        activeVirtualizer.notify(false);
        expect(bounded.snapshot().followingTail).toBe(true);
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);

        // 4. Subsequent appended message still auto-follows to the new bottom.
        messages.push({ mes: 'msg-12', height: 300 });
        bounded.reconcile({ messages });
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);
    } finally {
        bounded.dispose();
        domAdapter.dispose();
        root.remove();
        style.remove();
    }
});

test('upward scroll within the same visible range after a programmatic scroll during active scrolling clears followingTail and does not snap back', async () => {
    const messages = Array.from({ length: 12 }, (_, id) => ({ mes: `msg-${id}`, height: id === 11 ? 900 : 250 }));
    const style = document.createElement('style');
    style.textContent = '#chat[data-tt-chat-surface="bounded"] > tt-chat-spacer { display: block; flex-shrink: 0; }';
    document.head.append(style);
    const root = document.createElement('div');
    root.id = 'chat';
    root.style.cssText = 'width: 800px; height: 700px; overflow-y: scroll';
    document.body.append(root);

    const domAdapter = createChatDomAdapter({
        root,
        guardUnauthorizedMutations: false,
        onUnauthorizedMutation(error) { throw error; },
    });
    const scrollAdapter = createChatScrollAdapter(root);
    const controller = createChatSurfaceController({
        getMessages: () => messages,
        materializeMessage({ message, messageId }) {
            const element = document.createElement('div');
            element.className = 'mes';
            element.setAttribute('mesid', String(messageId));
            element.style.height = `${message.height}px`;
            element.innerHTML = '<div class="mes_text"></div>';
            element.firstElementChild.textContent = message.mes;
            return element;
        },
        domAdapter,
        scrollAdapter,
        participantRegistry: createChatSurfaceParticipantRegistry(),
    });
    /** @type {any} */
    let activeVirtualizer = null;
    const bounded = createBoundedChatSurface({
        controller,
        domAdapter,
        getMessages: () => messages,
        createVirtualAdapter: options => createTanStackVirtualAdapter({
            ...options,
            virtualCore: {
                ...libs,
                Virtualizer: class extends libs.Virtualizer {
                    constructor(opts) {
                        super(opts);
                        activeVirtualizer = this;
                    }
                },
            },
        }),
        onProjectionCommitted() {},
        onFault(error) { throw error; },
    });

    const settleFrames = async () => {
        for (let i = 0; i < 4; i++) await nextFrame();
    };

    try {
        controller.configureRuntimeAdmission({ mode: 'managed' });
        bounded.open({ messages });
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);

        const bottom = Math.max(0, root.scrollHeight - root.clientHeight);
        expect(Math.abs(root.scrollTop - bottom)).toBeLessThanOrEqual(5);

        // Start an active scroll near the bottom so `isScrolling` is already true while staying at end.
        root.scrollTop = Math.max(0, bottom - 4);
        root.dispatchEvent(new Event('scroll'));
        expect(activeVirtualizer.isScrolling).toBe(true);
        const rangeBefore = { ...activeVirtualizer.range };

        // Trigger a programmatic scroll back to the bottom while `isScrolling` is already true
        // and the visible range does not change (so TanStack maybeNotify skips onChange(sync=true)).
        activeVirtualizer._scrollToOffset(bottom, { adjustments: undefined, behavior: 'auto' });
        root.dispatchEvent(new Event('scroll'));
        expect(activeVirtualizer.isScrolling).toBe(true);
        expect(activeVirtualizer.range).toEqual(rangeBefore);

        // User scrolls upward beyond the end threshold while remaining within the exact same visible range.
        const upwardTarget = Math.max(0, bottom - 150);
        root.scrollTop = upwardTarget;
        root.dispatchEvent(new Event('scroll'));
        expect(activeVirtualizer.range).toEqual(rangeBefore);

        // Scroll ends: pendingProgrammaticOffset must already be cleared so followingTail turns false
        // and the user stays at upwardTarget instead of snapping back to bottom.
        root.dispatchEvent(new Event('scrollend'));
        expect(bounded.snapshot().followingTail).toBe(false);
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(false);
        expect(Math.abs(root.scrollTop - upwardTarget)).toBeLessThan(2);
    } finally {
        bounded.dispose();
        domAdapter.dispose();
        root.remove();
        style.remove();
    }
});
