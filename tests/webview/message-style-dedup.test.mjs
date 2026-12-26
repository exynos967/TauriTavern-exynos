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

function countEnabledStyles(root) {
    return Array.from(root.querySelectorAll('style')).filter(
        style => !style.disabled && !style.sheet?.disabled,
    ).length;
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
    // Only the last occurrence of styleA remains enabled, preserving A -> B -> A = red while keeping DOM elements intact.
    expect(getComputedStyle(target).color).toBe('rgb(255, 0, 0)');
    expect(root.querySelectorAll('style').length).toBe(3);
    expect(countEnabledStyles(root)).toBe(2);
    expect(document.head.querySelectorAll('style[data-tt-mes-style-shared]').length).toBe(0);

    // Unmounting message 2 re-enables message 0's styleA in place before B -> blue.
    controller.project({ indices: [0, 1] });
    expect(getComputedStyle(target).color).toBe('rgb(0, 0, 255)');
    expect(countEnabledStyles(root)).toBe(2);
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(2);

    // Remounting message 2 restores A -> B -> A = red and disables message 0's duplicate in place again.
    controller.project({ indices: [0, 1, 2] });
    expect(getComputedStyle(target).color).toBe('rgb(255, 0, 0)');
    expect(countEnabledStyles(root)).toBe(2);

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

    expect(container.querySelectorAll('style').length).toBe(2);
    expect(countEnabledStyles(container)).toBe(1);
    expect(getComputedStyle(target).color).toBe('rgb(0, 128, 0)');
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(2);

    // Direct DOM removal of the second (active) host re-enables the first host's <style> on microtask delivery.
    second.mes.remove();
    await Promise.resolve();
    expect(countEnabledStyles(first.mesText)).toBe(1);
    expect(getComputedStyle(target).color).toBe('rgb(0, 128, 0)');
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(1);

    // Direct DOM removal of the remaining host releases all references cleanly.
    first.mes.remove();
    await Promise.resolve();
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(0);
});

test('batch subtree removal and plugin edits preserve live style owners and the last matching sheet', async () => {
    const root = document.createElement('div');
    document.body.append(root);
    onTestFinished(() => {
        resetMessageStyleRegistry();
        root.remove();
    });
    const css = '<style>.batch { color: red }</style>';
    const first = createMessageElement(0, css);
    const last = createMessageElement(1, css);
    const plugin = document.createElement('div');
    const wrapper = document.createElement('div');
    wrapper.append(last.mesText);
    last.mes.append(wrapper);
    plugin.innerHTML = '<b>one</b><i>two</i>';
    root.append(first.mes, last.mes, plugin);
    syncConnectedMessageStyles(first.mesText);
    syncConnectedMessageStyles(last.mesText);
    syncConnectedMessageStyles(first.mesText);
    expect(countEnabledStyles(first.mesText)).toBe(0);
    first.mesText.querySelector('style').textContent = '.batch { color: blue }';
    syncConnectedMessageStyles(first.mesText);
    expect(countEnabledStyles(root)).toBe(2);
    plugin.replaceChildren();
    wrapper.remove();
    await Promise.resolve();
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(1);
    expect(countEnabledStyles(first.mesText)).toBe(1);
});

test('in-place deduplication preserves :last-child and structural sibling selectors across mount and unmount', async () => {
    const hostStyle = document.createElement('style');
    hostStyle.textContent = '.mes_text p { margin-bottom: 10px; } .mes_text p:last-child { margin-bottom: 0px; }';
    document.head.append(hostStyle);

    const container = document.createElement('div');
    const badge = document.createElement('div');
    badge.className = 'structural-badge';
    document.body.append(container, badge);
    onTestFinished(() => {
        resetMessageStyleRegistry();
        container.remove();
        badge.remove();
        hostStyle.remove();
    });

    const css = '.structural-badge { color: rgb(12, 34, 56); }';
    // Both messages end with `<p>Body</p><style>...</style>`: `<p>` is NOT :last-child and must keep 10px margin-bottom.
    const first = createMessageElement(0, `<p>Body one</p><style>${css}</style>`);
    const second = createMessageElement(1, `<p>Body two</p><style>${css}</style>`);
    container.append(first.mes, second.mes);
    syncConnectedMessageStyles(first.mesText);
    syncConnectedMessageStyles(second.mesText);

    const firstParagraph = first.mesText.querySelector('p');
    expect(first.mesText.children.length).toBe(2);
    expect(first.mesText.lastElementChild?.tagName).toBe('STYLE');
    expect(getComputedStyle(firstParagraph).marginBottom).toBe('10px');
    expect(countEnabledStyles(container)).toBe(1);
    expect(getComputedStyle(badge).color).toBe('rgb(12, 34, 56)');

    // Unmounting second message leaves first message's `<p>` margin unchanged and re-enables first `<style>`.
    second.mes.remove();
    await Promise.resolve();
    expect(getComputedStyle(firstParagraph).marginBottom).toBe('10px');
    expect(countEnabledStyles(first.mesText)).toBe(1);
    expect(getComputedStyle(badge).color).toBe('rgb(12, 34, 56)');
});

test('consecutive register and reset cycles clean up the root registry on every reset', () => {
    const container = document.createElement('div');
    document.body.append(container);
    onTestFinished(() => {
        resetMessageStyleRegistry();
        container.remove();
    });

    const css = '.reset-cycle-target { opacity: 0.5; }';

    // Cycle 1: register two shared hosts, park first, reset -> restores and clears count to 0.
    const a1 = createMessageElement(0, `<style>${css}</style><p>a1</p>`);
    const a2 = createMessageElement(1, `<style>${css}</style><p>a2</p>`);
    container.append(a1.mes, a2.mes);
    syncConnectedMessageStyles(a1.mesText);
    syncConnectedMessageStyles(a2.mesText);
    expect(countEnabledStyles(container)).toBe(1);
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(2);

    resetMessageStyleRegistry();
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(0);
    expect(countEnabledStyles(container)).toBe(2);
    a1.mes.remove();
    a2.mes.remove();

    // Cycle 2 on the SAME document: must re-register root map in activeRootMaps so the second reset also clears it.
    const b1 = createMessageElement(2, `<style>${css}</style><p>b1</p>`);
    const b2 = createMessageElement(3, `<style>${css}</style><p>b2</p>`);
    container.append(b1.mes, b2.mes);
    syncConnectedMessageStyles(b1.mesText);
    syncConnectedMessageStyles(b2.mesText);
    expect(countEnabledStyles(container)).toBe(1);
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(2);

    resetMessageStyleRegistry();
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(0);
    expect(countEnabledStyles(container)).toBe(2);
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

    expect(countEnabledStyles(container)).toBe(4);
    expect(getTrackedMessageStyleOwnerCount(document)).toBe(0);
});
