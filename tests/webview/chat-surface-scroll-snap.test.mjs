import { expect, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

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
