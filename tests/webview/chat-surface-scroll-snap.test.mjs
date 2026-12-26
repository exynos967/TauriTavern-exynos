import { afterAll, beforeAll, expect, test } from '@rstest/core';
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

// Virtual rows leaving the DOM must retain their height, just as in style.css.
const style = document.createElement('style');
style.textContent = '#chat[data-tt-chat-surface="bounded"] > tt-chat-spacer { display: block; flex-shrink: 0; }';
beforeAll(() => { document.head.append(style); });
afterAll(() => { style.remove(); });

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

        // A late theme changes the content box, then a renderer resizes the last row.
        // A scrollend echo between those changes must not be treated as an upward gesture.
        root.style.boxSizing = 'border-box';
        root.style.paddingBottom = '64px';
        root.dispatchEvent(new Event('scrollend'));
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);
        controller.getMessageElement(12).style.height = '1000px';
        await settleFrames();
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);

        const theme = document.createElement('style');
        document.head.append(theme);
        try {
            root.style.display = 'flex';
            root.style.flexDirection = 'column';
            for (const row of domAdapter.directMessages()) row.style.flexShrink = '0';
            await settleFrames();
            theme.textContent = '#chat { row-gap: 24px; } #chat > * { flex-shrink: 0; }';
            await settleFrames();
            expect(bounded.snapshot().geometry.metrics.gap).toBe(24);
            expect(distanceFromBottom()).toBeLessThanOrEqual(5);
        } finally {
            theme.remove();
        }
        await settleFrames();
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);
        scrollAdapter.setTop(root.scrollTop - 300);
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(false);
        expect(distanceFromBottom()).toBeGreaterThan(250);
    } finally {
        bounded.dispose();
        domAdapter.dispose();
        root.remove();
    }
});

test('upward scroll within the same visible range after a programmatic scroll during active scrolling clears followingTail and does not snap back', async () => {
    const messages = Array.from({ length: 12 }, (_, id) => ({ mes: `msg-${id}`, height: id === 11 ? 900 : 250 }));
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
    }
});

test('bounded chat stops tail snapping immediately on upward wheel or touch swipe during streaming growth and resumes at bottom', async () => {
    const messages = Array.from({ length: 12 }, (_, id) => ({ mes: `msg-${id}`, height: id === 11 ? 900 : 250 }));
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
    const bounded = createBoundedChatSurface({
        controller,
        domAdapter,
        getMessages: () => messages,
        createVirtualAdapter: options => createTanStackVirtualAdapter({
            ...options,
            virtualCore: libs,
        }),
        onProjectionCommitted() {},
        onFault(error) { throw error; },
    });

    const settleFrames = async () => {
        for (let i = 0; i < 4; i++) await nextFrame();
    };
    const distanceFromBottom = () => (root.scrollHeight - root.clientHeight) - root.scrollTop;
    const dispatchTouch = (type, clientY, activeCount) => {
        const event = new Event(type, { bubbles: true, cancelable: true });
        Object.defineProperty(event, 'touches', {
            value: activeCount > 0 ? [{ clientY }] : [],
        });
        root.dispatchEvent(event);
    };

    try {
        controller.configureRuntimeAdmission({ mode: 'managed' });
        bounded.open({ messages });
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        const tailEl = controller.getMessageElement(11);
        const initialBottom = root.scrollTop;

        // WebKit scrolls on synthetic wheel events. This test drives native movement separately.
        root.addEventListener('wheel', event => event.preventDefault());
        // 1. Upward wheel BEFORE native scroll event arrives: streaming tail growth must NOT pull viewport down.
        root.dispatchEvent(new WheelEvent('wheel', { deltaY: -40, bubbles: true, cancelable: true }));
        expect(bounded.snapshot().followingTail).toBe(false);
        tailEl.style.height = '1200px';
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(false);
        expect(Math.abs(root.scrollTop - initialBottom)).toBeLessThan(2);

        // User scrolls upward 200px; continued tail growth keeps scrollTop pinned to reading position.
        const readingPos = Math.max(0, initialBottom - 200);
        root.scrollTop = readingPos;
        root.dispatchEvent(new Event('scroll'));
        tailEl.style.height = '1500px';
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(false);
        expect(Math.abs(root.scrollTop - readingPos)).toBeLessThan(2);

        // 2. User scrolls back down to the bottom: followingTail resumes cleanly.
        root.scrollTop = root.scrollHeight - root.clientHeight;
        root.dispatchEvent(new Event('scroll'));
        root.dispatchEvent(new Event('scrollend'));
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);

        // 3. Touch hold + downward finger drag (scrolling chat UP) during streaming growth must NOT snap back.
        const beforeTouchTop = root.scrollTop;
        dispatchTouch('touchstart', 400, 1);
        // Even before moving finger, streaming growth during touch hold must not hijack scrollTop.
        tailEl.style.height = '1700px';
        await settleFrames();
        expect(Math.abs(root.scrollTop - beforeTouchTop)).toBeLessThan(2);

        // Finger drags downward by +20px (scrolling chat upward), even with tiny <5px scrollTop movement.
        dispatchTouch('touchmove', 420, 1);
        const tinyUpPos = Math.max(0, beforeTouchTop - 3);
        root.scrollTop = tinyUpPos;
        root.dispatchEvent(new Event('scroll'));
        tailEl.style.height = '1950px';
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(false);
        expect(Math.abs(root.scrollTop - tinyUpPos)).toBeLessThan(2);

        // Lifting finger after upward drag keeps followingTail disengaged during further streaming growth.
        dispatchTouch('touchend', 420, 0);
        tailEl.style.height = '2200px';
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(false);
        expect(Math.abs(root.scrollTop - tinyUpPos)).toBeLessThan(2);

        // 4. Touch swipe back down to bottom and release resumes followingTail.
        dispatchTouch('touchstart', 420, 1);
        dispatchTouch('touchmove', 300, 1);
        root.scrollTop = root.scrollHeight - root.clientHeight;
        root.dispatchEvent(new Event('scroll'));
        dispatchTouch('touchend', 300, 0);
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);

        // 5. Programmatic setTop write followed by upward wheel before async scroll event fires
        //    must NOT resurrect followingTail, and programmatic writes keep state settled.
        tailEl.style.height = '2400px';
        scrollAdapter.setTop(root.scrollHeight);
        root.dispatchEvent(new WheelEvent('wheel', { deltaY: -40, bubbles: true, cancelable: true }));
        root.dispatchEvent(new Event('scroll'));
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(false);
        expect(bounded.snapshot().state).toBe('settled');

        // 6. Plain tap at bottom does NOT unlock auto-follow, while wheeling down at bottom resumes it,
        //    and tail shrink clamping scrollTop upward keeps followingTail=true.
        dispatchTouch('touchstart', 300, 1);
        dispatchTouch('touchend', 300, 0);
        expect(bounded.snapshot().followingTail).toBe(false);

        root.dispatchEvent(new WheelEvent('wheel', { deltaY: 40, bubbles: true, cancelable: true }));
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);

        // Shrink tail (reasoning auto-collapse / MVU strip) and dispatch scroll BEFORE ResizeObserver.
        tailEl.style.height = '900px';
        root.dispatchEvent(new Event('scroll'));
        expect(bounded.snapshot().followingTail).toBe(true);
        await settleFrames();
        expect(bounded.snapshot().followingTail).toBe(true);
        expect(distanceFromBottom()).toBeLessThanOrEqual(5);

        // Upward wheel inside a scrollable nested code block does NOT disengage chat followingTail.
        const nestedScroller = document.createElement('div');
        nestedScroller.style.cssText = 'height: 80px; overflow-y: auto;';
        nestedScroller.innerHTML = '<div style="height: 300px;">code</div>';
        tailEl.appendChild(nestedScroller);
        nestedScroller.scrollTop = 100;
        nestedScroller.dispatchEvent(new WheelEvent('wheel', { deltaY: -30, bubbles: true, cancelable: true }));
        expect(bounded.snapshot().followingTail).toBe(true);
        nestedScroller.remove();
    } finally {
        bounded.dispose();
        domAdapter.dispose();
        root.remove();
    }
});
