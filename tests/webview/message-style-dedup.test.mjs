import { expect, onTestFinished, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

const {
    createMessageStyleDedupParticipant,
    getTrackedMessageStyleOwnerCount,
    resetMessageStyleRegistry,
    syncConnectedMessageStyles,
} = await importFrontend('scripts/tauri/message/style-dedup.js');
const { createChatSurfaceController } = await importFrontend('tauri/main/services/chat-surface/chat-surface-controller.js');
const { createChatDomAdapter } = await importFrontend('tauri/main/adapters/chat-surface/chat-dom-adapter.js');
const { createChatScrollAdapter } = await importFrontend('tauri/main/adapters/chat-surface/chat-scroll-adapter.js');
const { createChatSurfaceParticipantRegistry } = await importFrontend('tauri/main/services/chat-surface/participant-registry.js');

function createMessageElement(messageId, html) {
    const mes = document.createElement('div');
    mes.className = 'mes';
    mes.setAttribute('mesid', String(messageId));
    const mesText = document.createElement('div');
    mesText.className = 'mes_text';
    mesText.innerHTML = html;
    mes.appendChild(mesText);
    return { mes, mesText };
}

function createSurfaceHarness(messages) {
    const root = document.createElement('div');
    root.id = 'chat';
    const target = document.createElement('div');
    target.className = 'dedup-cascade-target';
    document.body.append(root, target);

    const participantRegistry = createChatSurfaceParticipantRegistry();
    participantRegistry.register(createMessageStyleDedupParticipant());

    let controller = null;
    const domAdapter = createChatDomAdapter({
        root,
        guardUnauthorizedMutations: false,
        onUnauthorizedMutation: error => controller?.fault(error),
        onExternalRemoval: elements => controller?.reconcileExternalRemovals(elements),
    });
    const scrollAdapter = createChatScrollAdapter(root, {
        animateTop(top) {
            root.scrollTop = top;
        },
    });
    controller = createChatSurfaceController({
        getMessages: () => messages,
        materializeMessage: ({ message, messageId }) => createMessageElement(messageId, message.html).mes,
        domAdapter,
        scrollAdapter,
        participantRegistry,
    });

    const cleanup = () => {
        controller.dispose();
        resetMessageStyleRegistry();
        root.remove();
        target.remove();
    };

    return { root, target, controller, cleanup };
}

test('equal-specificity interleaved styles preserve DOM cascade order across mount, delete, and remount', async () => {
    const styleA = '<style>.dedup-cascade-target { color: rgb(255, 0, 0); }</style>';
    const styleB = '<style>.dedup-cascade-target { color: rgb(0, 0, 255); }</style>';
    const messages = [
        { html: `${styleA}<p>one</p>` },
        { html: `${styleB}<p>two</p>` },
        { html: `${styleA}<p>three</p>` },
    ];
    const { root, target, controller, cleanup } = createSurfaceHarness(messages);
    onTestFinished(cleanup);

    controller.reconcile({ indices: [0, 1, 2] });
    // Only the last occurrence of styleA remains as a live <style>, preserving A -> B -> A = red.
    expect(getComputedStyle(target).color).toBe('rgb(255, 0, 0)');
    expect(root.querySelectorAll('style').length).toBe(2);
    expect(document.head.querySelectorAll('style[data-tt-mes-style-shared]').length).toBe(0);

    // Unmounting message 2 (rolling past tail or deleting last A) restores message 0's styleA in place before B -> blue.
    controller.project({ indices: [0, 1] });
    expect(getComputedStyle(target).color).toBe('rgb(0, 0, 255)');
    expect(root.querySelectorAll('style').length).toBe(2);
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(2);

    // Remounting message 2 restores A -> B -> A = red and parks message 0's duplicate again.
    controller.project({ indices: [0, 1, 2] });
    expect(getComputedStyle(target).color).toBe('rgb(255, 0, 0)');
    expect(root.querySelectorAll('style').length).toBe(2);

    // Unmounting message 0 (first host) keeps message 2's live style intact and releases message 0.
    controller.project({ indices: [1, 2] });
    expect(getComputedStyle(target).color).toBe('rgb(255, 0, 0)');
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(2);

    // Unmounting all messages leaves zero tracked detached references.
    controller.project({ indices: [] });
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(0);
});

test('removing either shared host directly from DOM restores the surviving host and retains no detached nodes', async () => {
    const container = document.createElement('div');
    const target = document.createElement('div');
    target.className = 'shared-host-target';
    document.body.append(container, target);
    onTestFinished(() => {
        resetMessageStyleRegistry();
        container.remove();
        target.remove();
    });

    const css = '.shared-host-target { color: rgb(0, 128, 0); }';
    const first = createMessageElement(0, `<style>${css}</style><p>first</p>`);
    const second = createMessageElement(1, `<style>${css}</style><p>second</p>`);
    container.append(first.mes, second.mes);
    syncConnectedMessageStyles(first.mesText);
    syncConnectedMessageStyles(second.mesText);

    expect(container.querySelectorAll('style').length).toBe(1);
    expect(getComputedStyle(target).color).toBe('rgb(0, 128, 0)');
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(2);

    // Direct DOM removal of the second (active) host restores the first host's <style> on microtask delivery.
    second.mes.remove();
    await Promise.resolve();
    expect(first.mesText.querySelectorAll('style').length).toBe(1);
    expect(getComputedStyle(target).color).toBe('rgb(0, 128, 0)');
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(1);

    // Direct DOM removal of the remaining host releases all references cleanly.
    first.mes.remove();
    await Promise.resolve();
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(0);
});

test('styles with @layer or attributes are never deduplicated when cascade equivalence cannot be proven', () => {
    const container = document.createElement('div');
    document.body.append(container);
    onTestFinished(() => {
        resetMessageStyleRegistry();
        container.remove();
    });

    const layerCss = '@layer a, b; @layer a { .x { color: red; } }';
    const first = createMessageElement(0, `<style>${layerCss}</style><style media="all">.m{color:blue}</style>`);
    const second = createMessageElement(1, `<style>${layerCss}</style><style media="all">.m{color:blue}</style>`);
    container.append(first.mes, second.mes);
    syncConnectedMessageStyles(first.mesText);
    syncConnectedMessageStyles(second.mesText);

    expect(container.querySelectorAll('style').length).toBe(4);
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(0);
});
