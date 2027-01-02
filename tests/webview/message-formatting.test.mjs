import { expect, onTestFinished, test } from '@rstest/core';
import { computeAccessibleDescription, computeAccessibleName } from 'dom-accessibility-api';
import { createFrontend, importFrontend } from '../helpers/frontend.mjs';

const { applyV8RegexTasks } = await importFrontend('scripts/tauri/regex/v8-regex-worker.js');

async function openFrontend() {
    const frontend = await createFrontend();
    const { window, load, startHost, close } = frontend;
    onTestFinished(close);
    // Run the real regex evaluator; only the worker transport is replaced.
    window.Worker = class {
        postMessage({ tasks }) {
            const result = applyV8RegexTasks(tasks, script => this.onmessage({ data: { type: 'script-start', ...script } }));
            queueMicrotask(() => this.onmessage({ data: { type: 'result', tasks: result } }));
        }
        terminate() {}
    };
    await window.__TAURI_INTERNALS__.invoke('update_tauritavern_settings', { dto: { chat_virtualization_enabled: false } });
    await startHost();
    const script = (await load('script.js'));
    script.reloadMarkdownProcessor();
    (await load('scripts/chats.js')).addDOMPurifyHooks();
    const { power_user } = (await load('scripts/power-user.js'));
    const { extension_settings } = (await load('scripts/extensions.js'));
    const formatter = (await load('scripts/st-context.js')).getContext().messageFormatter;
    return { ...frontend, script, power_user, extension_settings, formatter };
}

const message = (mes, extra = {}) => ({
    name: 'Alice', mes, is_user: false, is_system: false,
    send_date: '2026-01-01T12:00:00Z', extra,
});

test('legacy attachment aliases follow each message without duplicating saved data or overriding extensions', async () => {
    const { script } = await openFrontend();
    const first = message('A', { image: 'one.png', file: { name: 'file.txt' }, video: 'one.webm' });
    const second = message('B', { media: [{ type: 'image', url: 'two.png' }] });
    Object.defineProperty(second.extra, 'video', { get: () => 'extension.webm' });
    for (const item of [first, second, first]) script.ensureMessageMediaIsArray(item);
    expect(first.extra.file.name).toBe('file.txt');
    expect(first.extra.video).toBe('one.webm');
    expect(second.extra.video).toBe('extension.webm');
    first.extra.media = [{ type: 'image', url: 'replacement.png' }];
    first.extra.image = 'ignored.png';
    expect(first.extra.image).toBe('replacement.png');
    expect(second.extra.image).toBe('two.png');
    expect(JSON.parse(JSON.stringify(first.extra))).toEqual({
        files: [{ name: 'file.txt' }], media: [{ type: 'image', url: 'replacement.png' }],
    });
});

test('display refresh retains a live HTML card only while its formatted source and renderer stay unchanged', async () => {
    const { script, window, extension_settings, load } = await openFrontend();
    extension_settings.disabledExtensions = extension_settings.disabledExtensions.filter(name => name !== 'code-render');
    extension_settings.code_render = { enabled: true, replace_last_message_by_default: false };
    script.chat.push(message('```html\n<html><body>ORIGINAL</body></html>\n```'));
    await script.printMessages();
    const frame = () => window.document.querySelector('#chat .mes-code-preview iframe');
    await expect.poll(() => Boolean(frame())).toBe(true);
    const original = frame();
    await script.refreshChatContent();
    expect(frame()).toBe(original);
    const { regex_placement } = await load('scripts/extensions/regex/engine.js');
    extension_settings.regex = [{
        id: 'card', scriptName: 'card', findRegex: '/ORIGINAL/g', replaceString: 'REWRITTEN',
        placement: [regex_placement.AI_OUTPUT], markdownOnly: true, trimStrings: [], substituteRegex: 0,
    }];
    await script.refreshChatContent();
    await expect.poll(() => Boolean(frame())).toBe(true);
    expect(frame()).not.toBe(original);
    expect(original.isConnected).toBe(false);
    expect(window.document.querySelector('#chat pre code').textContent).toContain('REWRITTEN');
    extension_settings.code_render.enabled = false;
    await script.refreshChatContent();
    expect(frame()).toBeNull();
});

test('images load lazily in the history, but not in the last three messages or against their author', async () => {
    const { window, script, waitUntilComplete } = await openFrontend();
    const image = '/img/ai4.png';
    const body = `<img src="${image}"> <img src="${image}" loading="eager">`;
    script.chat.push(...Array.from({ length: 5 }, () => message(body, { media: [{ type: 'image', url: image }] })));
    await script.printMessages();
    await waitUntilComplete();
    const lazy = [...window.document.querySelectorAll('#chat > .mes')]
        .map(element => Array.from(element.querySelectorAll('.mes_text img, .mes_img'), img => img.loading === 'lazy'));
    const history = [true, false, true];
    const end = [false, false, false];
    expect(lazy).toEqual([history, history, end, end, end]);
});

test('media auto-scroll follows each settled attachment and stops on user input or chat reset', async () => {
    const { window, script, power_user } = await openFrontend();
    power_user.auto_scroll_chat_to_bottom = true;
    power_user.waifuMode = false;
    const root = window.document.getElementById('chat');
    root.style.cssText = 'height: 80px; display: block; overflow: auto; scroll-behavior: auto';
    const frame = () => new Promise(resolve => window.requestAnimationFrame(resolve));
    const mount = () => {
        root.innerHTML = '<div class="mes_block" style="height:600px"><video></video><video></video></div>';
        root.scrollTop = 0;
        return root.querySelectorAll('video');
    };
    const [first, second] = mount();
    script.scrollOnMediaLoad();
    first.dispatchEvent(new window.Event('loadeddata'));
    await frame();
    expect(root.scrollTop).toBeGreaterThan(0);

    root.dispatchEvent(new window.WheelEvent('wheel', { deltaY: -1, bubbles: true }));
    root.scrollTop = 0;
    second.dispatchEvent(new window.Event('error'));
    await frame();
    expect(root.scrollTop).toBe(0);

    script.scrollOnMediaLoad();
    script.resetChatSurfaceView({ includeAuxiliary: true });
    const [nextFirst, nextSecond] = mount();
    for (const media of [nextFirst, nextSecond]) media.dispatchEvent(new window.Event('loadeddata'));
    await frame();
    expect(root.scrollTop).toBe(0);
});

test('a pending batch cannot mount old content after the chat is reset', async () => {
    const { window, script } = await openFrontend();
    script.chat.push(message('Old body', { reasoning: 'Old thought' }));
    const pending = script.printMessages();
    script.resetChatSurfaceView({ includeAuxiliary: true });
    script.chat.splice(0, 1, message('New body', { reasoning: 'New thought' }));
    await pending;
    expect(window.document.querySelector('#chat > .mes')).toBeNull();
    await script.printMessages();
    expect(window.document.querySelector('#chat .mes_text').textContent).toBe('New body');
    expect(window.document.querySelector('#chat .mes_reasoning').textContent).toBe('New thought');
});

for (const withReply of [false, true]) {
    test(`Show More reaches past the pending page ${withReply ? 'after a new reply mounts' : 'before any rows mount'}`, async () => {
        const { window, script, power_user } = await openFrontend();
        power_user.chat_truncation = 2;
        script.chat.push(...['A', 'B', 'C', 'D', 'E'].map(text => message(text)));
        const opening = script.printMessages();
        const root = window.document.querySelector('#chat');
        const rowIds = () => [...root.querySelectorAll(':scope > .mes')].map(row => Number(row.getAttribute('mesid')));
        let tail;
        if (withReply) {
            const reply = message('Reply');
            script.chat.push(reply);
            tail = script.addOneMessage(reply, { scroll: false })[0];
        }
        await Promise.all([opening, script.showMoreMessages()]);
        expect(rowIds()).toEqual(withReply ? [1, 2, 3, 4, 5] : [1, 2, 3, 4]);
        if (withReply) expect(root.querySelector('.last_mes')).toBe(tail);
        const more = root.querySelector('#show_more_messages');
        expect(more).not.toBeNull();
        await script.printMessages();
        expect(root.querySelectorAll('#show_more_messages')).toHaveLength(1);
        expect(root.querySelector('#show_more_messages')).toBe(more);
        await script.showMoreMessages();
        expect(rowIds()).toEqual(withReply ? [0, 1, 2, 3, 4, 5] : [0, 1, 2, 3, 4]);
        expect(root.querySelector('#show_more_messages')).toBeNull();
    });
}

test('Show More during the initial render keeps the expanded prefix and its mounted rows', async () => {
    const { window, script, power_user } = await openFrontend();
    power_user.chat_truncation = 2;
    script.chat.push(message('First'), message('Second'), message('Third'), message('Fourth'));
    const opening = script.printMessages();
    const root = window.document.querySelector('#chat');
    expect(root.querySelector('#show_more_messages')).not.toBeNull();
    const expand = script.showMoreMessages(4);
    const expanded = [...root.querySelectorAll(':scope > .mes')];
    expect(expanded).toHaveLength(4);
    await Promise.all([opening, expand]);
    expect(root.querySelector('#show_more_messages')).toBeNull();
    expect([...root.querySelectorAll(':scope > .mes .mes_text')].map(node => node.textContent))
        .toEqual(['First', 'Second', 'Third', 'Fourth']);
    expanded.forEach((element, index) => expect(root.querySelector(`.mes[mesid="${index}"]`)).toBe(element));
});

test('a redraw finishing after new messages or deletions does not roll back the committed chat', async () => {
    const { window, script } = await openFrontend();
    const rows = () => [...window.document.querySelectorAll('#chat > .mes .mes_text')].map(node => node.textContent);
    script.chat.push(message('First'), message('Second'));
    await script.printMessages();

    const redraw = script.redisplayChat();
    const reply = message('Reply');
    script.chat.push(reply);
    const tail = script.addOneMessage(reply, { scroll: false })[0];
    await redraw;
    expect(rows()).toEqual(['First', 'Second', 'Reply']);
    expect(window.document.querySelector('#chat > .last_mes')).toBe(tail);

    const rerender = script.redisplayChat();
    script.chat.shift();
    script.updateViewMessageIds();
    await rerender;
    expect(rows()).toEqual(['Second', 'Reply']);
});

async function installTailRegex(extension_settings, load) {
    const { regex_placement } = await load('scripts/extensions/regex/engine.js');
    extension_settings.regex = [{
        id: 'tail', scriptName: 'tail', findRegex: '/TOKEN/g', replaceString: 'last', trimStrings: [],
        placement: [regex_placement.AI_OUTPUT, regex_placement.REASONING], maxDepth: 0,
        markdownOnly: true, substituteRegex: 0,
    }];
}

test('a late thought translation refreshes an early-mounted row without replacing its body or another active draft', async () => {
    const { window, script, power_user, load } = await openFrontend();
    (await load('scripts/reasoning.js')).initReasoning();
    power_user.reasoning.auto_expand = true;
    power_user.chat_truncation = 2;
    const item = message('**Original body**', { reasoning: 'Untranslated' });
    const earlier = message('**Earlier**', { reasoning: 'History thought' });
    script.chat.push(earlier, message('Editing', { reasoning: 'Keep me' }), item);
    const opening = script.printMessages();
    const expand = script.showMoreMessages();
    const root = window.document.querySelector('#chat');
    const tail = root.querySelector('.last_mes');
    const body = tail.querySelector('.mes_text strong');
    expect(body.textContent).toBe('Original body');
    expect(tail.querySelector('.mes_reasoning').textContent).toBe('Untranslated');
    const prefix = root.querySelector('.mes[mesid="0"]');
    const prefixBody = prefix.querySelector('.mes_text strong');
    expect(prefix.querySelector('.mes_reasoning').textContent).toBe('History thought');
    const editing = root.querySelector('.mes[mesid="1"]');
    window.jQuery(editing).find('.mes_reasoning_edit').trigger('click');
    const draft = editing.querySelector('.reasoning_edit_textarea');
    draft.value = 'private draft';

    item.extra.reasoning_display_text = '**Translated thought**';
    earlier.extra.reasoning_display_text = '**Translated history**';
    await Promise.all([opening, expand]);
    expect(prefix.querySelector('.mes_reasoning strong')?.textContent).toBe('Translated history');
    expect(prefix.querySelector('.mes_text strong')).toBe(prefixBody);
    expect(tail.querySelector('.mes_reasoning strong')?.textContent).toBe('Translated thought');
    expect(root.querySelector('.last_mes')).toBe(tail);
    expect(tail.querySelector('.mes_text strong')).toBe(body);
    expect(editing.querySelector('.reasoning_edit_textarea')).toBe(draft);
    expect(draft.value).toBe('private draft');
});

test('a reply during first-page expansion updates the old tail in place without replacing the new one', async () => {
    const { window, script, power_user, extension_settings, load } = await openFrontend();
    await installTailRegex(extension_settings, load);
    power_user.reasoning.auto_expand = true;
    power_user.chat_truncation = 2;
    script.chat.push(message('First'), message('Second'), message('Third'), message('TOKEN body', { reasoning: 'TOKEN thought' }));
    const opening = script.printMessages();
    const expand = script.showMoreMessages(4);
    const root = window.document.querySelector('#chat');
    const expanded = [...root.querySelectorAll(':scope > .mes')];
    expect(expanded[3].querySelector('.mes_text').textContent).toBe('last body');
    const editing = script.messageEdit(0);
    const draft = expanded[0].querySelector('.edit_textarea');
    draft.value = 'unsaved text';

    const reply = message('TOKEN reply', { reasoning: 'TOKEN next' });
    script.chat.push(reply);
    const tail = script.addOneMessage(reply, { scroll: false })[0];
    await Promise.all([opening, expand, editing]);
    expect(root.querySelector('#show_more_messages')).toBeNull();
    expect(root.querySelectorAll(':scope > .mes')).toHaveLength(5);
    expect(expanded[0].querySelector('.edit_textarea')).toBe(draft);
    expect(draft.value).toBe('unsaved text');
    expanded.forEach((element, index) => expect(root.querySelector(`.mes[mesid="${index}"]`)).toBe(element));
    expect(expanded[3].querySelector('.mes_text').textContent).toBe('TOKEN body');
    expect(expanded[3].querySelector('.mes_reasoning').textContent).toBe('TOKEN thought');
    expect(root.querySelector('.last_mes')).toBe(tail);
    expect(tail.querySelector('.mes_text').textContent).toBe('last reply');
    expect(tail.querySelector('.mes_reasoning').textContent).toBe('last next');
});

test('a reply arriving during redraw changes the regex depth for both body and reasoning', async () => {
    const { window, script, power_user, extension_settings, load } = await openFrontend();
    power_user.reasoning.auto_expand = true;
    await installTailRegex(extension_settings, load);
    const first = message('TOKEN body', { reasoning: 'TOKEN thought' });
    script.chat.push(first);
    await script.printMessages();
    const read = () => [...window.document.querySelectorAll('#chat > .mes')].map(row => [
        row.querySelector('.mes_text').textContent, row.querySelector('.mes_reasoning').textContent,
    ]);
    expect(read()).toEqual([['last body', 'last thought']]);
    const pending = script.redisplayChat();
    const reply = message('TOKEN reply', { reasoning: 'TOKEN next' });
    script.chat.push(reply);
    script.addOneMessage(reply, { scroll: false });
    await pending;
    expect(read()).toEqual([['TOKEN body', 'TOKEN thought'], ['last reply', 'last next']]);

    const refresh = script.refreshChatContent();
    reply.is_system = true;
    script.updateViewMessageIds();
    await refresh;
    expect(read()[0]).toEqual(['last body', 'last thought']);

    script.resetChatSurfaceView({ includeAuxiliary: true });
    script.replaceChatContents([message('TOKEN again'), message('last')]);
    await script.printMessages();
    expect(read()[0][0]).toBe('TOKEN again');
});

test('sync and batch formatting produce the same sanitized HTML, including empty regex results', async () => {
    const { window, script, extension_settings, formatter, load } = await openFrontend();
    const { regex_placement } = (await load('scripts/extensions/regex/engine.js'));
    extension_settings.regex = [
        ['before', '/BEFORE/g', '**REGEX**'], ['erase', '/ERASE/g', ''],
    ].map(([id, findRegex, replaceString]) => ({
        id, scriptName: id, findRegex, replaceString, trimStrings: [],
        placement: [regex_placement.AI_OUTPUT], markdownOnly: true, substituteRegex: 0,
    }));
    formatter.addHook(text => text.replace('RAW', 'BEFORE'), { stage: formatter.stage.BEFORE_REGEX });
    formatter.addHook(text => text.replace('REGEX', 'DISPLAY') || '**restored**', { stage: formatter.stage.AFTER_REGEX });
    formatter.addHook(html => html + '<span onclick="bad()">formatted</span><script>bad()</script>');
    script.chat.push(message('RAW\n\n<style>\n.a { content: "</style ><b onclick=\\"bad()\\">x</b>"; }\n</style>'), message('ERASE'));
    const expected = script.chat.map((item, id) => formatter.format(item.mes, item.name, false, false, id));
    await script.printMessages();
    const bodies = [...window.document.querySelectorAll('#chat > .mes .mes_text')];
    expect(bodies.map(body => body.innerHTML)).toEqual(Array.from(expected));
    expect(bodies.map(body => body.querySelector('strong')?.textContent)).toEqual(['DISPLAY', 'restored']);
    expect(bodies[0].querySelector('span')?.textContent).toBe('formatted');
    expect(bodies.every(body => !body.querySelector('script, [onclick]'))).toBeTruthy();
});

test('streaming formats each version by blocks into the HTML of the whole message', async () => {
    const { window, script, power_user, load } = await openFrontend();
    power_user.auto_fix_generated_markdown = true;
    script.chat.push(message(''));
    // Showdown numbers repeated heading ids within each block; nothing else may differ.
    const normalize = html => {
        const root = window.document.createElement('div');
        root.innerHTML = html;
        root.querySelectorAll('h1, h2, h3').forEach(heading => heading.removeAttribute('id'));
        [...root.childNodes].filter(node => node.nodeType === 3 && !node.data.trim()).forEach(node => node.remove());
        return root.innerHTML;
    };
    const replies = [
        'He nods.\n\n* first\n\n* second\n\nShe "smiles".\n\n> quoted\n\n> still quoted\n\n# Title\n\nAfter.\n\n# Title',
        'Code:\n\n```js\nconst a = 1;\n\nconst b = "x";\n```\n\nDone with `one\n\ntwo` ticks.',
        '<details><summary>Status</summary>\n\n**HP** 10\n\n</details>\n\n<div>\nopen\n\nstill open',
        '<content>\nFirst part.\n\nSecond *part\n\ncontinues* here.\n</content>\n\n<b>bold\n\nstill bold</b>\n\nx < y\n\n"q" > z',
        'Thinking aloud\n</think>\nAnswer.\n\n<!-- note\n\n-->\n\n<style>\n.a {}\n\n.b {}\n</style>\n\nAfter.',
        'See [it][ref].\n\nMore.\n\n[ref]: https://example.com',
        '「「未完 “完整”\n\n「新段落」\n\nA < B < C\n\n"quoted" > D\n\n<> < incomplete',
    ];
    for (const reply of replies) {
        const format = script.createStreamingMessageFormatter();
        for (let end = reply.indexOf('\n'); ; end = reply.indexOf('\n', end + 1)) {
            const text = end === -1 ? reply : reply.slice(0, end);
            expect(normalize(format(text, 'Alice', false, false, 0).join('\n')), text).toBe(normalize(script.messageFormatting(text, 'Alice', false, false, 0)));
            if (end === -1) break;
        }
    }
});

test('streaming writes keep unchanged blocks and restore content someone else changed', async () => {
    const { window, load } = await openFrontend();
    const { createBlockContent } = (await load('scripts/tauri/message/block-content.js'));
    const element = window.document.createElement('div');
    window.document.body.append(element);
    const content = createBlockContent();
    const write = blocks => content.prepare(element, blocks)?.commit();
    write(['<p>One</p>', '<p>Two</p>']);
    const first = element.firstChild;
    write(['<p>One</p>', '<p>Two three</p>']);
    expect(element.firstChild).toBe(first);
    expect(element.innerHTML).toBe('<p>One</p>\n<p>Two three</p>');
    expect(content.prepare(element, ['<p>One</p>', '<p>Two three</p>'])).toBeNull();
    first.textContent = 'Changed';
    await Promise.resolve();
    write(['<p>One</p>', '<p>Two three four</p>']);
    expect(element.innerHTML).toBe('<p>One</p>\n<p>Two three four</p>');
});

test('formatter hooks preserve tie order and defer registrations made during a stage', async () => {
    const { formatter } = await openFrontend();
    const stage = formatter.stage.BEFORE_REGEX;
    let registered = false;
    formatter.addHook(text => text + 'Z', { stage, order: formatter.order.LATE });
    formatter.addHook(text => {
        if (!registered) {
            registered = true;
            formatter.addHook(value => value + 'A', { stage, order: formatter.order.EARLY });
        }
        return text + 'B';
    }, { stage });
    formatter.addHook(text => text + 'C', { stage });
    const format = () => formatter.format('start', 'Alice', false, false, 1);
    expect(format()).toContain('startBCZ');
    expect(format()).toContain('startABCZ');
});

test('refresh applies a late formatter hook to already displayed body and reasoning', async () => {
    const { window, script, power_user, formatter } = await openFrontend();
    power_user.reasoning.auto_expand = true;
    script.chat.push(message('Answer', { reasoning: 'Thought' }));
    await script.printMessages();
    formatter.addHook(html => html + '<b>late hook</b>');
    await script.refreshChatContent();
    expect(window.document.querySelector('#chat .mes_text').textContent).toMatch(/late hook/);
    expect(window.document.querySelector('#chat .mes_reasoning').textContent).toMatch(/late hook/);
});

test('a translation arriving during batch preparation replaces both the old body and thought', async () => {
    const { window, script, power_user, formatter } = await openFrontend();
    power_user.reasoning.auto_expand = true;
    const item = message('Answer', { reasoning: 'Original' });
    script.chat.push(item);
    formatter.addHook((html, context) => {
        if (context.isReasoning && html.includes('Original')) {
            window.queueMicrotask(() => {
                item.extra.display_text = '**Translated answer**';
                item.extra.reasoning_display_text = '**Translated**';
            });
        }
        return html + '<script>bad()</script>';
    });
    await script.printMessages();
    const thought = window.document.querySelector('#chat .mes_reasoning');
    expect(window.document.querySelector('#chat .mes_text strong')?.textContent).toBe('Translated answer');
    expect(thought.querySelector('strong')?.textContent).toBe('Translated');
    expect(thought.querySelector('script')).toBeNull();
    expect(item.extra.reasoning).toBe('Original');
});

test('reasoning opens when content arrives and respects manual collapse during streaming', async () => {
    const { window, script, power_user, load } = await openFrontend();
    const { ReasoningHandler } = (await load('scripts/reasoning.js'));
    power_user.reasoning.auto_expand = true;
    power_user.trim_spaces = false;
    script.chat.push(message('Answer', { reasoning: '  \n ', reasoning_duration: 1000 }));
    await script.printMessages();
    const root = window.document.querySelector('#chat > .mes');
    const details = root.querySelector('.mes_reasoning_details');
    expect(details.open).toBe(false);
    const handler = new ReasoningHandler();
    handler.initHandleMessage(root);
    handler.reasoning = 'First thought';
    handler.updateDom(0);
    expect(details.open).toBe(true);
    details.open = false;
    handler.reasoning += ' continued';
    handler.updateDom(0);
    expect(details.open).toBe(false);
});

test('cancelling an empty reasoning edit discards the draft and collapses the block', async () => {
    const { window, script, load } = await openFrontend();
    (await load('scripts/reasoning.js')).initReasoning();
    script.chat.push(message('Answer', { reasoning: '' }));
    await script.printMessages();
    const root = window.document.querySelector('#chat > .mes');
    window.jQuery(root).find('.mes_reasoning_edit').trigger('click');
    root.querySelector('.reasoning_edit_textarea').value = 'unsaved thought';
    window.jQuery(root).find('.mes_reasoning_edit_cancel').trigger('click');
    expect(root.querySelector('.reasoning_edit_textarea')).toBeNull();
    expect(root.querySelector('.mes_reasoning_details').open).toBe(false);
    expect(script.chat[0].extra.reasoning).toBe('');
});

test('message context stays distinct across clones and follows message renumbering', async () => {
    const { window, script, load } = await openFrontend();
    script.chat.push(message('First'), message('Second'));
    await script.printMessages();
    const roots = [...window.document.querySelectorAll('#chat > .mes')];
    expect(roots.map(root => computeAccessibleName(root))).toEqual(['Alice #0', 'Alice #1']);
    script.chat.shift();
    script.updateViewMessageIds();
    const remaining = window.document.querySelector('#chat > .mes');
    expect(computeAccessibleName(remaining)).toBe('Alice #0');
    await script.messageEdit(0);
    const editor = remaining.querySelector('#curEditTextarea');
    expect(computeAccessibleDescription(editor)).toBe('Alice #0');
    expect(editor.value).toBe('Second');
});

test('closed reasoning blocks stay lazily deferred until expanded and re-hydrate fresh after updates', async () => {
    const { window, script, power_user, formatter } = await openFrontend();
    power_user.reasoning.auto_expand = false;
    let reasoningHookCalls = 0;
    formatter.addHook((html, context) => {
        if (context.isReasoning) {
            reasoningHookCalls += 1;
            return html + '<em>hooked</em><script>bad()</script>';
        }
        return html;
    });
    const item = message('Answer', { reasoning: '1. **First step**\n\n2. **Second step**' });
    script.chat.push(item);
    await script.printMessages();

    const details = window.document.querySelector('#chat .mes_reasoning_details');
    const content = details.querySelector('.mes_reasoning');
    expect(details.open).toBe(false);
    expect(details.dataset.ttReasoningLazy).toBe('true');
    expect(reasoningHookCalls).toBe(0);
    expect(content.children).toHaveLength(0);
    expect(content.textContent.trim().length).toBeGreaterThan(0);

    // Updating while still closed keeps the block deferred until opened.
    item.extra.reasoning_display_text = '1. **Updated thought**';
    await script.refreshChatContent();
    expect(details.dataset.ttReasoningLazy).toBe('true');
    expect(reasoningHookCalls).toBe(0);

    // Expanding triggers lazy hydration via the native toggle event with sanitized HTML and hooks.
    details.open = true;
    await new Promise(resolve => window.setTimeout(resolve, 20));
    expect(details.dataset.ttReasoningLazy).toBeUndefined();
    expect(reasoningHookCalls).toBe(1);
    expect(content.querySelector('strong')?.textContent).toBe('Updated thought');
    expect(content.querySelector('em')?.textContent).toBe('hooked');
    expect(content.querySelector('script')).toBeNull();
});

test('code copying uses the shared click activation once for keyboard and direct clicks', async () => {
    const { window, script, load } = await openFrontend();
    const root = window.document.createElement('div');
    root.innerHTML = '<pre><code class="hljs">a &amp; b</code></pre>';
    window.document.body.append(root);
    const copied = [];
    window.navigator.clipboard.writeText = async text => { copied.push(text); };
    script.addCopyToCodeBlocks(root);
    script.addCopyToCodeBlocks(root);
    (await load('scripts/keyboard.js')).initKeyboard();
    const copy = root.querySelector('.code-copy');
    copy.focus();
    copy.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
    await Promise.resolve();
    copy.click();
    await Promise.resolve();
    expect(copied).toEqual(['a & b', 'a & b']);
});

test('batch formatting keeps BEFORE_REGEX hooks synchronous per message and retries hooks added mid-batch', async () => {
    const { window, script, extension_settings, formatter, load } = await openFrontend();
    const { regex_placement } = await load('scripts/extensions/regex/engine.js');
    extension_settings.regex = [{
        id: 'strip-thought', scriptName: 'strip-thought', findRegex: '/<thought>[\\s\\S]*?<\\/thought>/g', replaceString: '',
        trimStrings: [], placement: [regex_placement.AI_OUTPUT], markdownOnly: true, substituteRegex: 0,
    }];

    // Install a microtask-scoped BEFORE_REGEX/AFTER_REGEX/AFTER_MARKDOWN hook pair (matching
    // preset scripts like Izumi's thinking renderer) while printMessages is awaiting the regex worker.
    const installThinkingHooks = () => {
        const order = [];
        let frames = new Map();
        let sweepScheduled = false;
        const scheduleSweep = () => {
            if (sweepScheduled) return;
            sweepScheduled = true;
            window.queueMicrotask(() => {
                sweepScheduled = false;
                frames = new Map();
            });
        };
        formatter.addHook((text, ctx) => {
            order.push(`${ctx.messageId}:before`);
            const match = text.match(/<thought>([\s\S]*?)<\/thought>/);
            if (!match) return text;
            const marker = `THOUGHTMARKER${ctx.messageId}END`;
            frames.set(marker, match[1]);
            scheduleSweep();
            return text.replace(match[0], `\n\n${marker}\n\n`);
        }, { stage: formatter.stage.BEFORE_REGEX });
        formatter.addHook((text, ctx) => {
            order.push(`${ctx.messageId}:afterRegex`);
            return text.replace(/THOUGHTMARKER\d+END/g, marker => (frames.has(marker) ? marker : ''));
        }, { stage: formatter.stage.AFTER_REGEX });
        formatter.addHook((html, ctx) => {
            order.push(`${ctx.messageId}:afterMarkdown`);
            return html.replace(/<p>(THOUGHTMARKER\d+END)<\/p>/g, (_full, marker) => {
                const body = frames.get(marker);
                return body === undefined ? '' : `<details><summary>Thought</summary>${body}</details>`;
            });
        }, { stage: formatter.stage.AFTER_MARKDOWN });
        return order;
    };

    const BaseWorker = window.Worker;
    let hookOrder = null;
    window.Worker = class extends BaseWorker {
        postMessage(payload) {
            super.postMessage(payload);
            if (!hookOrder) hookOrder = installThinkingHooks();
        }
    };

    script.chat.push(
        message('<thought>First plan</thought>\n\nBody 0'),
        message('<thought>Second plan</thought>\n\nBody 1'),
    );
    await script.printMessages();
    const printOrder = hookOrder.slice();
    const read = () => [...window.document.querySelectorAll('#chat > .mes .mes_text')].map(node => node.innerHTML);
    const expected = script.chat.map((item, id) => formatter.format(item.mes, item.name, false, false, id));
    expect(read()).toEqual(expected);
    expect(read()[0]).toContain('<details><summary>Thought</summary>First plan</details>');
    expect(printOrder).toEqual(['0:before', '0:afterRegex', '0:afterMarkdown', '1:before', '1:afterRegex', '1:afterMarkdown']);

    // Subsequent refreshChatContent() and fresh printMessages() must keep the same synchronous order.
    hookOrder.length = 0;
    await script.refreshChatContent();
    expect(read()).toEqual(expected);
    expect(hookOrder).toEqual(['0:before', '0:afterRegex', '0:afterMarkdown', '1:before', '1:afterRegex', '1:afterMarkdown']);
});

test('whole-message hooks can rewrite earlier paragraphs without rebuilding unchanged streaming DOM', async () => {
    const { window, script, load, formatter } = await openFrontend();
    const { createBlockContent } = await load('scripts/tauri/message/block-content.js');
    const content = createBlockContent();
    const plan = script.createStreamingBlockPlanFormatter();
    const target = window.document.createElement('div');
    const calls = [];
    formatter.addHook(text => {
        calls.push(['regex', text]);
        return text.replace('Start', '**Start**');
    }, { stage: formatter.stage.AFTER_REGEX });
    formatter.addHook(html => {
        calls.push(['markdown', html]);
        return html.includes('finish') ? html.replace('Start', 'Done') : html;
    });
    const render = tail => {
        const text = 'Start\n\nStable\n\n' + tail;
        const transaction = content.preparePlan(target, plan(text, 'Alice', false, false, 1));
        const changed = transaction.content.querySelectorAll('p').length;
        transaction.commit();
        return changed;
    };
    expect(render('partial')).toBe(3);
    const stable = target.children[1];
    expect(render('partial text')).toBe(1);
    expect(render('finish')).toBe(2);
    expect(target.children[1]).toBe(stable);
    expect(target.innerHTML).toBe('<p><strong>Done</strong></p>\n<p>Stable</p>\n<p>finish</p>');
    expect(calls.map(([stage]) => stage)).toEqual(['regex', 'markdown', 'regex', 'markdown', 'regex', 'markdown']);
    expect(calls[4][1]).toBe('Start\n\nStable\n\nfinish');
    expect(calls[5][1]).toBe('<p><strong>Start</strong></p>\n<p>Stable</p>\n<p>finish</p>');
});

test('a late whole-message hook invalidates identical input and rich output remains sanitized on remount', async () => {
    const { window, script, load, formatter } = await openFrontend();
    const { createBlockContent } = await load('scripts/tauri/message/block-content.js');
    const content = createBlockContent();
    const plan = script.createStreamingBlockPlanFormatter();
    const format = script.createStreamingMessageFormatter();
    const target = window.document.createElement('div');
    const args = ['same', 'Alice', false, false, 1];
    content.preparePlan(target, plan(...args)).commit();
    expect(format(...args).join('')).toBe('<p>same</p>');
    formatter.addHook(html => '<section onclick="bad()">' + html + '<script>bad()</script></section>');
    const updated = plan(...args);
    for (const element of [target, window.document.createElement('div')]) {
        content.preparePlan(element, updated).commit();
        expect(element.innerHTML).toBe('<section><p>same</p></section>');
    }
    expect(format(...args).join('')).toBe(target.innerHTML);
});

test('streaming block plan re-renders identical text when target body or reasoning DOM is recreated or altered', async () => {
    const { window, script, power_user, load } = await openFrontend();
    const { createBlockContent } = await load('scripts/tauri/message/block-content.js');
    const { ReasoningHandler, ReasoningState } = await load('scripts/reasoning.js');
    power_user.reasoning.auto_expand = true;

    script.chat.push(message('**Hello** world', { reasoning: '' }));
    await script.printMessages();

    // 1. Body block plan formatter: unchanged owned node short-circuits, recreated/altered node re-renders.
    const formatPlan = script.createStreamingBlockPlanFormatter();
    const content = createBlockContent();
    const firstEl = window.document.createElement('div');
    window.document.body.append(firstEl);

    const firstPlan = formatPlan('Hello **world**', 'Alice', false, false, 0);
    expect(firstPlan).not.toBeNull();
    content.preparePlan(firstEl, firstPlan)?.commit();
    expect(firstEl.querySelector('strong')?.textContent).toBe('world');

    // Same text on the untouched owned node must still short-circuit cleanly.
    const repeatPlan = formatPlan('Hello **world**', 'Alice', false, false, 0);
    expect(repeatPlan).toBe(firstPlan);
    expect(content.preparePlan(firstEl, repeatPlan)).toBeNull();

    // Same text after external DOM tampering must restore the full formatted content.
    firstEl.textContent = 'corrupted';
    await Promise.resolve();
    const restoredTx = content.preparePlan(firstEl, formatPlan('Hello **world**', 'Alice', false, false, 0));
    expect(restoredTx).not.toBeNull();
    restoredTx.commit();
    expect(firstEl.querySelector('strong')?.textContent).toBe('world');

    // Same text after the target node is recreated (e.g. virtualized remount) must render into the new node.
    const recreatedEl = window.document.createElement('div');
    window.document.body.append(recreatedEl);
    const recreatedTx = content.preparePlan(recreatedEl, formatPlan('Hello **world**', 'Alice', false, false, 0));
    expect(recreatedTx).not.toBeNull();
    recreatedTx.commit();
    expect(recreatedEl.querySelector('strong')?.textContent).toBe('world');
    firstEl.remove();
    recreatedEl.remove();

    // 2. ReasoningHandler streaming: identical reasoning text re-renders if the reasoning content node is replaced.
    const mesRoot = window.document.querySelector('#chat > .mes');
    const handler = new ReasoningHandler();
    handler.initHandleMessage(mesRoot);
    handler.state = ReasoningState.Thinking;
    handler.reasoning = 'Step **one**';
    handler.updateDom(0);
    expect(mesRoot.querySelector('.mes_reasoning strong')?.textContent).toBe('one');

    const oldReasoningContent = mesRoot.querySelector('.mes_reasoning');
    const replacedReasoningContent = window.document.createElement('div');
    replacedReasoningContent.className = 'mes_reasoning';
    oldReasoningContent.replaceWith(replacedReasoningContent);
    handler.updateDom(0);
    expect(mesRoot.querySelector('.mes_reasoning strong')?.textContent).toBe('one');
});

test('streaming follows row growth but not same-height edits, locked chat or a stopped generation', async () => {
    const { window, script, load, power_user } = await openFrontend();
    const { StreamingProcessor } = await load('scripts/core/streaming-processor.js');
    const { PromptReasoning } = await load('scripts/reasoning.js');
    const { getScriptRuntime, registerScriptRuntime } = await load('scripts/core/script-runtime.js');
    const runtime = Object.create(getScriptRuntime(), { scrollLock: { value: false, writable: true } });
    registerScriptRuntime(runtime);
    power_user.auto_scroll_chat_to_bottom = true;
    power_user.waifuMode = false;
    const root = window.document.getElementById('chat');
    root.style.cssText = 'height: 80px; display: block; overflow: auto; scroll-behavior: auto';
    const settle = () => new Promise(resolve => window.requestAnimationFrame(() => window.requestAnimationFrame(resolve)));
    const msg = message('...');
    script.chat.push(msg);
    await script.printMessages();
    const row = root.querySelector('.mes');
    row.style.height = '300px';
    const processor = new StreamingProcessor('normal', false, new Date(), '', new PromptReasoning());
    processor.messageId = 0;
    processor.targetMessage = msg;
    await processor.onProgressStreaming(0, 'A');
    await settle();
    expect(root.scrollTop).toBeGreaterThan(0);
    root.scrollTop = 0;
    await processor.onProgressStreaming(0, 'AB');
    await settle();
    expect(root.scrollTop).toBe(0);
    row.style.height = '450px';
    await settle();
    expect(root.scrollTop).toBe(root.scrollHeight - root.clientHeight);
    root.scrollTop = 0;
    row.style.height = '500px';
    runtime.scrollLock = true;
    await settle();
    expect(root.scrollTop).toBe(0);
    runtime.scrollLock = false;
    processor.onStopStreaming();
    row.style.height = '600px';
    await settle();
    expect(root.scrollTop).toBe(0);
});

test('StreamingProcessor deep-clones swipe_info.extra on error and abort paths to prevent shared mutations', async () => {
    const { script, load } = await openFrontend();
    const { StreamingProcessor } = await load('scripts/core/streaming-processor.js');
    const { PromptReasoning } = await load('scripts/reasoning.js');

    for (const type of ['normal', 'swipe']) {
        script.chat.length = 0;
        const msg = {
            ...message('...', { nested: { tag: 'v1' }, flags: ['initial'] }),
            swipes: ['...'],
            swipe_id: 0,
            swipe_info: [{}],
        };
        script.chat.push(msg);
        await script.printMessages();

        const processor = new StreamingProcessor(type, false, new Date(), '', new PromptReasoning());
        processor.messageId = 0;
        processor.targetMessage = msg;
        await processor.onProgressStreaming(0, 'partial token', false);
        await processor.onErrorStreaming();

        msg.extra.nested.tag = 'mutated-after-error';
        msg.extra.flags.push('mutated');
        expect(msg.swipe_info[0].extra.nested.tag).toBe('v1');
        expect(msg.swipe_info[0].extra.flags).toEqual(['initial']);
    }
});

test('containerFallback keeps subsequent streaming frames incremental and avoids repeated full reformatting', async () => {
    const { window, script, load } = await openFrontend();
    const { createBlockContent } = await load('scripts/tauri/message/block-content.js');
    const { DOMPurify } = await load('lib.js');

    script.chat.push(message(''));
    const formatPlan = script.createStreamingBlockPlanFormatter();
    const content = createBlockContent();
    const target = window.document.createElement('div');
    window.document.body.append(target);

    try {
        // 1. Trigger containerFallback by supplying an openContainer whose headHtml does not match openTags.
        const resolveCounts = new Map();
        const makeTrackedEntry = (key, html) => ({
            key,
            html: null,
            resolve() {
                resolveCounts.set(key, (resolveCounts.get(key) ?? 0) + 1);
                const fragment = window.document.createDocumentFragment();
                const holder = window.document.createElement('div');
                holder.innerHTML = html;
                fragment.append(...holder.childNodes);
                return { html: null, fragment };
            },
        });

        content.preparePlan(target, {
            blocks: [makeTrackedEntry('top-0', '<p>Top 0</p>'), makeTrackedEntry('top-1', '<p>Top 1</p>')],
            openContainer: {
                headKey: 'mismatch-head',
                headHtml: '<div class="wrapper-head">Head</div>',
                openTags: ['section'],
                children: [makeTrackedEntry('child-0', '<p>Child 0</p>')],
            },
        })?.commit();

        expect(resolveCounts.get('top-0')).toBe(1);
        expect(resolveCounts.get('top-1')).toBe(1);
        expect(resolveCounts.get('child-0')).toBe(1);
        expect(content.owns(target)).toBe(true);
        expect(target.querySelectorAll('p')).toHaveLength(3);

        // Next streaming frame appends a new child: existing top blocks & child-0 must NOT re-resolve.
        content.preparePlan(target, {
            blocks: [makeTrackedEntry('top-0', '<p>Top 0</p>'), makeTrackedEntry('top-1', '<p>Top 1</p>')],
            openContainer: {
                headKey: 'mismatch-head',
                headHtml: '<div class="wrapper-head">Head</div>',
                openTags: ['section'],
                children: [
                    makeTrackedEntry('child-0', '<p>Child 0</p>'),
                    makeTrackedEntry('child-1', '<p>Child 1</p>'),
                ],
            },
        })?.commit();

        expect(resolveCounts.get('top-0')).toBe(1);
        expect(resolveCounts.get('top-1')).toBe(1);
        expect(resolveCounts.get('child-0')).toBe(1);
        expect(resolveCounts.get('child-1')).toBe(1);
        expect([...target.querySelectorAll('p')].map(node => node.textContent)).toEqual(['Top 0', 'Top 1', 'Child 0', 'Child 1']);
        expect(target.querySelectorAll('.wrapper-head')).toHaveLength(1);

        // Closing the fallback container must remove both head and flat fallback children with no leftovers.
        content.preparePlan(target, {
            blocks: [
                makeTrackedEntry('top-0', '<p>Top 0</p>'),
                makeTrackedEntry('top-1', '<p>Top 1</p>'),
                makeTrackedEntry('final-2', '<p>Final</p>'),
            ],
            openContainer: null,
        })?.commit();

        expect(resolveCounts.get('top-0')).toBe(1);
        expect(resolveCounts.get('top-1')).toBe(1);
        expect(target.querySelectorAll('.wrapper-head')).toHaveLength(0);
        expect([...target.querySelectorAll('p')].map(node => node.textContent)).toEqual(['Top 0', 'Top 1', 'Final']);

        // 2. Fragment-path blocks in createStreamingBlockPlanFormatter promote to cached HTML after tampering,
        //    so repeated external mutations do not re-run full DOMPurify formatting on unchanged blocks.
        const tamperTarget = window.document.createElement('div');
        window.document.body.append(tamperTarget);
        const tamperContent = createBlockContent();
        let sanitizeCalls = 0;
        const origSanitize = DOMPurify.sanitize;
        DOMPurify.sanitize = function (...args) {
            sanitizeCalls += 1;
            return origSanitize.apply(this, args);
        };
        try {
            const stableBlock = '<span class="tag" onclick="bad()">Alpha</span><script>bad()</script>';
            tamperContent.preparePlan(tamperTarget, formatPlan(`${stableBlock}\n\nTail 1`, 'Alice', false, false, 0))?.commit();
            expect(tamperTarget.querySelector('script, [onclick]')).toBeNull();
            expect(tamperTarget.querySelector('span')?.textContent).toBe('Alpha');
            const afterFirst = sanitizeCalls;

            // First external tamper forces re-materialization and promotes stableBlock into HTML cache.
            tamperTarget.textContent = 'tampered-1';
            await Promise.resolve();
            tamperContent.preparePlan(tamperTarget, formatPlan(`${stableBlock}\n\nTail 2`, 'Alice', false, false, 0))?.commit();
            expect(tamperTarget.querySelector('script, [onclick]')).toBeNull();
            expect(tamperTarget.querySelector('span')?.textContent).toBe('Alpha');
            const afterSecond = sanitizeCalls;
            expect(afterSecond).toBeGreaterThanOrEqual(afterFirst);

            // Second external tamper reuses cached sanitized HTML for stableBlock (0 extra DOMPurify calls;
            // plain prose Tail 3 uses plain-safe fast path).
            tamperTarget.textContent = 'tampered-2';
            await Promise.resolve();
            tamperContent.preparePlan(tamperTarget, formatPlan(`${stableBlock}\n\nTail 3`, 'Alice', false, false, 0))?.commit();
            expect(sanitizeCalls).toBe(afterSecond);
            expect(tamperTarget.querySelector('script, [onclick]')).toBeNull();
            expect(tamperTarget.querySelector('span')?.textContent).toBe('Alpha');
            expect(tamperTarget.textContent).toContain('Tail 3');
        } finally {
            DOMPurify.sanitize = origSanitize;
            tamperTarget.remove();
        }
    } finally {
        target.remove();
    }
});

test('ReasoningHandler rebinds when a mounted .mes is detached and remounted while preserving offscreen materializeMessage nodes', async () => {
    const { window, script, power_user, load } = await openFrontend();
    const { ReasoningHandler, ReasoningState } = await load('scripts/reasoning.js');
    power_user.reasoning.auto_expand = true;

    script.chat.push(message('Body', { reasoning: 'Initial **thought**' }));
    await script.printMessages();

    const mountedMes = window.document.querySelector('#chat > .mes[mesid="0"]');
    expect(mountedMes).not.toBeNull();

    // 1. Offscreen materializeMessage node (never connected yet) must be updated directly
    //    without being overwritten by the existing connected `#chat .mes[mesid="0"]`.
    const offscreenMes = mountedMes.cloneNode(true);
    offscreenMes.querySelector('.mes_reasoning').innerHTML = '';
    expect(offscreenMes.isConnected).toBe(false);
    const offscreenHandler = new ReasoningHandler();
    offscreenHandler.initHandleMessage(offscreenMes);
    expect(offscreenHandler.messageDom).toBe(offscreenMes);
    expect(offscreenMes.querySelector('.mes_reasoning strong')?.textContent).toBe('thought');

    // 2. Mounted .mes detached and replaced by a new .mes[mesid="0"] (e.g. virtualized remount):
    //    handler must detect detachment after mount and rebind to the new live node.
    const streamHandler = new ReasoningHandler();
    streamHandler.initHandleMessage(mountedMes);
    streamHandler.state = ReasoningState.Thinking;
    streamHandler.reasoning = 'Stream **v1**';
    streamHandler.updateDom(0);
    expect(mountedMes.querySelector('.mes_reasoning strong')?.textContent).toBe('v1');

    const replacementMes = mountedMes.cloneNode(true);
    replacementMes.querySelector('.mes_reasoning').innerHTML = '';
    mountedMes.replaceWith(replacementMes);
    expect(mountedMes.isConnected).toBe(false);
    expect(replacementMes.isConnected).toBe(true);

    // Same text during Thinking must rebind and render into replacementMes.
    streamHandler.updateDom(0);
    expect(streamHandler.messageDom).toBe(replacementMes);
    expect(replacementMes.querySelector('.mes_reasoning strong')?.textContent).toBe('v1');

    // Also verify Done state re-renders unchanged text when the node is remounted again.
    streamHandler.state = ReasoningState.Done;
    streamHandler.reasoning = 'Final **thought**';
    streamHandler.updateDom(0, { final: true });
    expect(replacementMes.querySelector('.mes_reasoning strong')?.textContent).toBe('thought');

    const secondReplacement = replacementMes.cloneNode(true);
    secondReplacement.querySelector('.mes_reasoning').innerHTML = '';
    replacementMes.replaceWith(secondReplacement);
    streamHandler.updateDom(0);
    expect(streamHandler.messageDom).toBe(secondReplacement);
    expect(secondReplacement.querySelector('.mes_reasoning strong')?.textContent).toBe('thought');
});

test('StreamingProcessor does not touch new chat messages when session is invalidated without targetMessage', async () => {
    const { script, load } = await openFrontend();
    const { StreamingProcessor } = await load('scripts/core/streaming-processor.js');
    const { PromptReasoning } = await load('scripts/reasoning.js');

    const oldMsg = {
        ...message('Old chat msg', { marker: 'old' }),
        swipes: ['Old chat msg'],
        swipe_id: 0,
        swipe_info: [{ extra: { marker: 'old-swipe' } }],
    };
    script.chat.push(oldMsg);
    await script.printMessages();

    const processor = new StreamingProcessor('normal', false, new Date(), '', new PromptReasoning());
    processor.messageId = 0;
    processor.targetMessage = null;

    // Simulate switching to a new chat session where index 0 belongs to a completely different message.
    const untouchedExtra = { origin: 'new-chat-sentinel' };
    const newChatMsg = {
        ...message('New chat msg', { origin: 'new-chat-live-extra' }),
        swipes: ['New chat msg'],
        swipe_id: 0,
        swipe_info: [{ extra: untouchedExtra }],
    };
    processor.sessionGuard = { ...processor.sessionGuard, sessionEpoch: processor.sessionGuard.sessionEpoch - 1 };
    script.chat.splice(0, script.chat.length, newChatMsg);

    expect(processor.abortIfSessionInvalidated()).toBe(true);
    expect(newChatMsg.swipe_info[0].extra).toBe(untouchedExtra);
    expect(newChatMsg.swipe_info[0].extra).toEqual({ origin: 'new-chat-sentinel' });

    // Error cleanup after session invalidation must also leave the new chat untouched.
    await processor.onErrorStreaming();
    expect(newChatMsg.swipe_info[0].extra).toBe(untouchedExtra);
    expect(newChatMsg.swipe_info[0].extra).toEqual({ origin: 'new-chat-sentinel' });
});
