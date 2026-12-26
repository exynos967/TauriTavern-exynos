import { expect, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

const { createChatDomAdapter } = await importFrontend('tauri/main/adapters/chat-surface/chat-dom-adapter.js');
const { createChatScrollAdapter } = await importFrontend('tauri/main/adapters/chat-surface/chat-scroll-adapter.js');
const { createChatSurfaceController } = await importFrontend('tauri/main/services/chat-surface/chat-surface-controller.js');
const { createChatSurfaceParticipantRegistry } = await importFrontend('tauri/main/services/chat-surface/participant-registry.js');

const nextTask = () => new Promise(resolve => setTimeout(resolve, 0));

function createMessageElement(messageId, message) {
    const element = document.createElement('div');
    element.classList.add('mes');
    element.setAttribute('mesid', String(messageId));

    const idDisplay = document.createElement('span');
    idDisplay.classList.add('mesIDDisplay');
    element.append(idDisplay);

    const content = document.createElement('div');
    content.classList.add('mes_text');
    const text = document.createElement('span');
    text.textContent = message.mes;
    content.append(text);
    if (message.runtime) {
        const pre = document.createElement('pre');
        const code = document.createElement('code');
        code.textContent = '<html>runtime</html>';
        pre.append(code);
        content.append(pre);
    }
    element.append(content);
    return element;
}

function createFixture({ messages, registry, guardUnauthorizedMutations = false }) {
    const root = document.createElement('div');
    root.id = 'chat';
    document.body.append(root);
    const faults = [];
    let controller;
    const adapter = createChatDomAdapter({
        root,
        guardUnauthorizedMutations,
        onUnauthorizedMutation(error) {
            faults.push(error);
            controller?.fault(error);
        },
    });
    let materializeCount = 0;
    controller = createChatSurfaceController({
        getMessages: () => messages,
        materializeMessage({ message, messageId }) {
            materializeCount += 1;
            return createMessageElement(messageId, message);
        },
        domAdapter: adapter,
        scrollAdapter: createChatScrollAdapter(root),
        participantRegistry: registry,
    });
    return { root, adapter, controller, faults, materializeCount: () => materializeCount };
}

function reconcile(controller, indices) {
    return controller.reconcile({ indices });
}

function project(controller, indices) {
    return controller.project({ indices });
}

test('managed runtime grants skip distant cards within one long row and release them with that row', async () => {
    const registry = createChatSurfaceParticipantRegistry();
    const live = new Set();
    registry.register({
        id: 'cards', protocolVersion: 1,
        prepareContent({ content }, claims) {
            content.innerHTML = '<div style="height:40px">top</div><p style="height:3000px"></p><div style="height:40px">bottom</div>';
            for (const card of content.querySelectorAll('div')) {
                claims.claim(card, () => {
                    live.add(card.textContent);
                    return () => { live.delete(card.textContent); };
                });
            }
        },
    });
    const { root, adapter, controller } = createFixture({ messages: [{ mes: 'long' }], registry });
    root.style.cssText = 'height:250px;overflow:auto;width:300px';
    try {
        controller.configureRuntimeAdmission({ mode: 'managed' });
        reconcile(controller, [0]);
        root.scrollTop = root.scrollHeight;
        controller.setRuntimeDemand({ messageIds: [0] });
        await expect.poll(() => [...live]).toEqual(['bottom']);
        root.scrollTop = 0;
        await expect.poll(() => [...live]).toEqual(['bottom', 'top']);
        project(controller, []);
        expect(live.size).toBe(0);
    } finally {
        controller.dispose();
        adapter.dispose();
        root.remove();
    }
});

test('managed HTML previews use each hidden source’s own placeholder for admission', async () => {
    const { createHtmlCodePreviewParticipant } = await importFrontend('scripts/html-code-preview.js');
    const registry = createChatSurfaceParticipantRegistry();
    registry.register({
        id: 'long-message', protocolVersion: 1,
        prepareContent({ content }) {
            const card = '<pre><code>&lt;html&gt;card&lt;/html&gt;</code></pre>';
            content.innerHTML = card + '<p style="height:3000px"></p>' + card;
        },
    });
    registry.register(createHtmlCodePreviewParticipant({
        decorateCodeBlocks() {}, releaseCodeBlocks() {}, isEnabled: () => true,
        isSuppressed: () => false, shouldReplaceLastMessageByDefault: () => false,
    }));
    const { root, adapter, controller } = createFixture({ messages: [{ mes: 'long' }], registry });
    root.style.cssText = 'height:250px;overflow:auto;width:300px';
    root.dataset.ttChatSurface = 'bounded';
    try {
        controller.configureRuntimeAdmission({ mode: 'managed' });
        reconcile(controller, [0]);
        root.scrollTop = root.scrollHeight;
        controller.setRuntimeDemand({ messageIds: [0] });
        const previews = () => [...root.querySelectorAll('pre')].map(pre => Boolean(pre.previousElementSibling?.querySelector('iframe')));
        await expect.poll(previews).toEqual([false, true]);
        root.scrollTop = 0;
        await expect.poll(previews).toEqual([true, true]);
        project(controller, []);
        expect(root.querySelector('iframe')).toBeNull();
    } finally {
        controller.dispose();
        adapter.dispose();
        root.remove();
    }
});

function createStagedContent(text, runtime = false) {
    const content = document.createElement('div');
    content.classList.add('mes_text');
    const span = document.createElement('span');
    span.textContent = text;
    content.append(span);
    if (runtime) {
        content.append(document.createElement('pre'));
    }
    return content;
}

test('projection owns mount, content and runtime lifetimes across cold remounts', () => {
    const messages = Array.from({ length: 5 }, (_value, index) => ({
        mes: `message-${index}`,
        runtime: index === 1 || index === 2,
    }));
    const registry = createChatSurfaceParticipantRegistry();
    const calls = [];
    const mountSignals = new Map();
    const contentSignals = new Map();
    registry.register({
        id: 'test/lifetimes',
        protocolVersion: 1,
        prepareContent({ mesid, content }, claims) {
            calls.push(`prepare:${mesid}`);
            const source = content.querySelector('pre');
            if (source) {
                claims.claim(source, ({ signal }) => {
                    calls.push(`activate:${mesid}`);
                    return () => calls.push(`runtime-cleanup:${mesid}:${signal.aborted}`);
                });
            }
        },
        didMount({ mesid, signal }) {
            mountSignals.set(mesid, signal);
            calls.push(`mount:${mesid}`);
            return () => calls.push(`mount-cleanup:${mesid}:${signal.aborted}`);
        },
        didCommitContent({ mesid, signal }) {
            contentSignals.set(mesid, signal);
            calls.push(`content:${mesid}`);
            return () => calls.push(`content-cleanup:${mesid}:${signal.aborted}`);
        },
    });

    const fixture = createFixture({ messages, registry });
    reconcile(fixture.controller, [0, 1, 4]);
    expect(fixture.controller.getMountedMessageIds()).toEqual([0, 1, 4]);
    expect(fixture.root.querySelector('.mes.last_mes')?.getAttribute('mesid')).toBe('4');
    expect(fixture.materializeCount()).toBe(3);
    const elementOne = fixture.controller.getMessageElement(1);
    const mountOne = mountSignals.get(1);
    const contentOne = contentSignals.get(1);

    project(fixture.controller, [1, 2, 4]);
    expect(fixture.controller.getMessageElement(1)).toBe(elementOne);
    expect(calls.some(call => call.startsWith('mount-cleanup:0:true'))).toBe(true);

    const liveContent = elementOne.querySelector('.mes_text');
    const staged = createStagedContent('updated', true);
    fixture.controller.updateContent(elementOne, {
        content: staged,
        commit() {
            liveContent.replaceChildren(...staged.childNodes);
            return liveContent;
        },
    });
    expect(mountOne.aborted).toBe(false);
    expect(contentOne.aborted).toBe(true);
    expect(calls.some(call => call.startsWith('content-cleanup:1:true'))).toBe(true);
    expect(calls.some(call => call.startsWith('runtime-cleanup:1:true'))).toBe(true);

    project(fixture.controller, [2, 4]);
    expect(mountOne.aborted).toBe(true);
    project(fixture.controller, [1, 2, 4]);
    expect(fixture.controller.getMessageElement(1)).not.toBe(elementOne);
    fixture.controller.resetEpoch();
    expect(fixture.controller.getMountedMessageIds()).toEqual([]);
});

test('connected hook failure faults the epoch and reset releases the committed root', () => {
    const messages = [{ mes: 'zero' }];
    const registry = createChatSurfaceParticipantRegistry();
    registry.register({
        id: 'test/failing-hook',
        protocolVersion: 1,
        didMount() {
            throw new Error('mount failed');
        },
    });
    const fixture = createFixture({ messages, registry });
    expect(() => reconcile(fixture.controller, [0])).toThrow(/mount failed/);
    expect(fixture.controller.snapshot().fault).toBeInstanceOf(Error);
    fixture.controller.resetEpoch();
    expect(fixture.root.querySelector('.mes')).toBeNull();
    expect(fixture.controller.snapshot().fault).toBeNull();
});

test('cleanup failure stays visible and prevents destructive reset progress', () => {
    const messages = [{ mes: 'zero' }];
    const registry = createChatSurfaceParticipantRegistry();
    registry.register({
        id: 'test/failing-cleanup',
        protocolVersion: 1,
        didMount() {
            return () => { throw new Error('cleanup failed'); };
        },
    });
    const fixture = createFixture({ messages, registry });
    reconcile(fixture.controller, [0]);
    const element = fixture.controller.getMessageElement(0);
    expect(() => fixture.controller.resetEpoch()).toThrow(/cleanup failed/);
    expect(element.parentElement).toBe(fixture.root);
    expect(fixture.controller.snapshot().fault).toBeInstanceOf(Error);
    expect(() => fixture.controller.resetEpoch()).toThrow(/cleanup failed/);
});

test('committed projection validation catches root, mesid and content drift', () => {
    for (const corruption of ['root', 'mesid', 'content']) {
        const messages = [{ mes: 'zero' }];
        const fixture = createFixture({ messages, registry: createChatSurfaceParticipantRegistry() });
        reconcile(fixture.controller, [0]);
        const element = fixture.controller.getMessageElement(0);
        if (corruption === 'root') {
            fixture.controller.setMutationGuardEnabled(true);
            element.remove();
        } else if (corruption === 'mesid') {
            element.removeAttribute('mesid');
        } else {
            const replacement = createStagedContent('zero');
            element.querySelector('.mes_text').replaceWith(replacement);
        }
        expect(() => project(fixture.controller, [0])).toThrow();
        expect(fixture.controller.snapshot().fault).toBeInstanceOf(Error);
    }
});

test('DOM adapter batches projection writes and rejects unauthorized root mutations', async () => {
    const root = document.createElement('div');
    document.body.append(root);
    const faults = [];
    const adapter = createChatDomAdapter({
        root,
        guardUnauthorizedMutations: true,
        onUnauthorizedMutation: error => faults.push(error),
    });
    const entries = Array.from({ length: 20 }, (_value, messageId) => ({
        messageId,
        element: createMessageElement(messageId, { mes: String(messageId) }),
    }));
    const nativeAppend = root.append.bind(root);
    let appendCount = 0;
    root.append = (...nodes) => {
        appendCount += 1;
        nativeAppend(...nodes);
    };
    adapter.commit({ removed: [], desired: entries });
    expect(appendCount).toBe(1);

    await nextTask();
    expect(faults).toEqual([]);
    root.append(createMessageElement(21, { mes: 'external' }));
    await nextTask();
    expect(faults[0].message).toMatch(/committed DOM projection is inconsistent/);
    adapter.dispose();
});

test('bounded remeasurement preserves retained labels and spacers but still detects noncanonical message IDs', () => {
    const root = document.createElement('div');
    document.body.append(root);
    const adapter = createChatDomAdapter({ root, onUnauthorizedMutation: error => { throw error; } });
    const entries = [3, 10].map(messageId => ({
        messageId, element: createMessageElement(messageId, { mes: String(messageId) }),
    }));
    const layout = {
        projection: { indices: [3, 10] }, viewportMessageIds: [3], tailMessageId: 10,
        topSpacer: { present: true, height: 120 }, middleSpacer: { present: true, height: 360 },
    };
    adapter.enableBoundedLayout();
    adapter.commit({ removed: [], desired: entries });
    adapter.commitBoundedLayout(layout);
    const observer = new MutationObserver(() => {});
    observer.observe(root, { subtree: true, childList: true, attributes: true, attributeFilter: ['mesid', 'data-tt-virtual-index'] });
    adapter.commit({ removed: [], desired: entries });
    adapter.commitBoundedLayout({ ...layout, topSpacer: { present: true, height: 135 } });
    expect(observer.takeRecords()).toHaveLength(0);
    expect(root.firstElementChild.style.height).toBe('135px');
    observer.disconnect();

    entries[0].element.setAttribute('mesid', '03');
    expect(() => adapter.commitBoundedLayout(layout)).toThrow(/inconsistent/);
    entries[0].element.querySelector('.mesIDDisplay').textContent = '#99';
    adapter.commit({ removed: [], desired: entries });
    expect(entries[0].element.getAttribute('mesid')).toBe('3');
    expect(entries[0].element.querySelector('.mesIDDisplay').textContent).toBe('#3');
    adapter.dispose();
});
