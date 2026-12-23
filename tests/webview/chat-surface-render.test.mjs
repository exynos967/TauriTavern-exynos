import { expect, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

const { initializeChatVirtualization } = await importFrontend('tauri/main/services/chat-surface/chat-virtualization-state.js');
const { installChatSurfaceRuntime } = await importFrontend('tauri/main/services/chat-surface/install.js');
const { getChatSurfaceParticipantRegistry } = await importFrontend('tauri/main/services/chat-surface/runtime.js');

const nextFrame = () => new Promise(resolve => requestAnimationFrame(() => resolve()));

test('bounded redraw follows the remaining messages after deletions and respects runtime admission suspension', async () => {
    initializeChatVirtualization({ chat_virtualization_enabled: true });
    const activations = [];
    getChatSurfaceParticipantRegistry().register({
        id: 'test/render-suspension',
        protocolVersion: 1,
        prepareContent({ mesid, content }, claims) {
            const source = content.querySelector('pre');
            if (source) {
                claims.claim(source, () => {
                    activations.push(mesid);
                    return () => {};
                });
            }
        },
    });
    const messages = ['first', 'second', 'third'].map(mes => ({ mes }));
    const root = document.createElement('div');
    root.id = 'chat';
    root.style.cssText = 'width: 800px; height: 600px; overflow-y: auto';
    document.body.append(root);
    const surface = installChatSurfaceRuntime({
        root,
        getMessages: () => messages,
        async prepareMaterializeOptions({ messages, messageIds }) {
            return new Map(messageIds.map(id => [id, { text: messages[id].mes }]));
        },
        materializeMessage({ messageId, materializeOptions }) {
            const element = document.createElement('div');
            element.className = 'mes';
            element.setAttribute('mesid', String(messageId));
            element.style.height = '200px';
            element.innerHTML = '<div class="mes_text"></div>';
            element.firstElementChild.textContent = materializeOptions.text;
            const pre = document.createElement('pre');
            pre.textContent = materializeOptions.text;
            element.firstElementChild.append(pre);
            return element;
        },
        refreshMessageDetails() {},
        syncMountedViewState() {},
        onFault(error) { throw error; },
    });

    // Suspending admission before open + across resetEpoch keeps claimed runtimes pending until released,
    // and releasing runtime suspension while projectionHeld stays true must still resume once projectionHeld clears
    // even when no deferred geometry commit occurred.
    surface.setRuntimeAdmissionSuspended(true);
    surface.resetEpoch();
    await surface.render();
    await nextFrame();
    await nextFrame();
    expect(activations).toEqual([]);

    surface.setProjectionHeld(true);
    surface.setRuntimeAdmissionSuspended(false);
    await nextFrame();
    await nextFrame();
    expect(activations).toEqual([]);

    surface.setProjectionHeld(false);
    await nextFrame();
    await nextFrame();
    await nextFrame();
    expect(activations.length).toBeGreaterThan(0);

    for (const remove of [() => messages.shift(), () => messages.pop(), () => messages.pop()]) {
        remove();
        await surface.render();
        expect(surface.getMountedMessageIds()).toEqual(messages.map((_, id) => id));
        expect([...root.querySelectorAll(':scope > .mes .mes_text')].map(element => element.firstChild.textContent))
            .toEqual(messages.map(message => message.mes));
    }
    surface.resetEpoch();
});
