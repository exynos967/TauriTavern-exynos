import assert from 'node:assert/strict';
import test from 'node:test';

import { installCompatHttp } from '../src/tauri/main/routes/install-compat-http.js';
import { fetchChatCompletion, takeFetchRewrite } from '../src/tauri/main/services/ai/fetch-rewrite-observer.js';

test('moving a message preserves the intervening chat and key order is immaterial', async t => {
    const before = {
        messages: ['A', 'B', 'C', 'D'].map(content => ({ role: 'user', content })),
        custom_include_body: 'api_key: private123',
    };
    const after = {
        messages: ['B', 'C', 'D', 'A'].map(content => ({ content, role: 'user' })),
        model: 'private123',
        private123: 'value',
    };
    const callerHeaders = { 'Content-Type': 'application/json' };
    t.mock.method(globalThis, 'fetch', (_, init) => {
        const trace = takeFetchRewrite(init.headers, JSON.stringify(after), after);
        assert.deepEqual(trace.changedFields, ['messages', 'custom_include_body', 'model']);
        assert.equal(trace.messagesModified, 0);
        assert.equal(trace.messagesAdded, 1);
        assert.equal(trace.messagesRemoved, 1);
        assert.ok(!JSON.stringify(trace).includes('private123'));
        return Promise.resolve(new Response());
    });
    await fetchChatCompletion({ headers: callerHeaders, body: JSON.stringify(before) });
    assert.deepEqual(callerHeaders, { 'Content-Type': 'application/json' });
});

test('concurrent fetches use their own original body and release it on failure', async t => {
    const pending = [];
    t.mock.method(globalThis, 'fetch', (_, init) => new Promise((resolve, reject) => {
        pending.push({ headers: init.headers, resolve, reject });
    }));
    const send = model => fetchChatCompletion({ headers: new Headers({ 'Content-Type': 'application/json' }), body: JSON.stringify({ model, api_key: 'private' }) });
    const first = send('one');
    const second = send('two');
    const changed = { model: 'private' };
    const read = index => takeFetchRewrite(pending[index].headers, JSON.stringify(changed), changed);
    const trace = read(1);
    assert.equal(trace.modelBefore, 'two');
    assert.ok(!JSON.stringify(trace).includes('private'));
    pending[1].resolve(new Response());
    await second;
    pending[0].reject(new Error('aborted'));
    await assert.rejects(first, /aborted/);
    assert.equal(read(0), undefined);
});

test('installCompatHttp keeps outer third-party fetch/ajax wrappers on re-patch and forwards fetch rewrites to Rust IPC', async t => {
    const prevWindow = globalThis.window;
    const prevDocument = globalThis.document;
    const prevLocalStorage = globalThis.localStorage;
    globalThis.window ??= /** @type {any} */ ({});
    globalThis.document ??= /** @type {any} */ ({ visibilityState: 'visible' });
    globalThis.localStorage ??= /** @type {any} */ ({
        getItem: () => null,
        setItem: () => {},
        removeItem: () => {},
    });
    t.after(() => {
        if (prevWindow === undefined) delete globalThis.window;
        else globalThis.window = prevWindow;
        if (prevDocument === undefined) delete globalThis.document;
        else globalThis.document = prevDocument;
        if (prevLocalStorage === undefined) delete globalThis.localStorage;
        else globalThis.localStorage = prevLocalStorage;
    });

    const invoked = [];
    const context = {
        safeInvoke: async (command, args) => {
            if (command === 'get_generation_notification_state') {
                return { enabled: false };
            }
            invoked.push({ command, args });
            return {
                id: 'chatcmpl-test',
                object: 'chat.completion',
                created: 1,
                model: args?.dto?.model || 'gpt-4o',
                choices: [{ index: 0, message: { role: 'assistant', content: 'raw-reply' }, finish_reason: 'stop' }],
            };
        },
    };

    const fakeJQuery = {
        Deferred: () => ({
            done() { return this; },
            fail() { return this; },
            resolveWith() {},
            rejectWith() {},
            promise() { return {}; },
        }),
        ajax: () => 'native-ajax',
    };
    const targetWin = {
        location: new URL('http://tauri.localhost/'),
        fetch: async () => new Response('native-fetch'),
        jQuery: fakeJQuery,
    };

    const patchCompatHttp = installCompatHttp(/** @type {any} */ (context), /** @type {any} */ (targetWin));

    // Simulate a third-party plugin (e.g. Twintail / SPreset) wrapping fetch and $.ajax after bootstrap.
    let pluginFetchCalls = 0;
    const hostPatchedFetch = targetWin.fetch;
    const pluginFetch = async function pluginFetch(input, init = {}) {
        pluginFetchCalls += 1;
        const body = JSON.parse(String(init.body));
        body.messages = [...body.messages, { role: 'system', content: 'plugin-injected' }];
        body.tools = [{ type: 'function', function: { name: 'submit_story_output' } }];
        body._tauritavern_fetch_rewrite = { spoofed: true };
        const res = await hostPatchedFetch.call(this, input, {
            ...init,
            body: JSON.stringify(body),
        });
        const data = await res.json();
        data.choices[0].message.content = 'unwrapped:' + data.choices[0].message.content;
        return new Response(JSON.stringify(data), {
            status: res.status,
            headers: { 'Content-Type': 'application/json' },
        });
    };
    targetWin.fetch = pluginFetch;

    const hostPatchedAjax = fakeJQuery.ajax;
    const pluginAjax = function pluginAjax(...args) {
        return hostPatchedAjax.apply(this, args);
    };
    fakeJQuery.ajax = pluginAjax;

    // Re-running patchCompatHttp (as initializeTauriIntegration does after backend ready) must not bury plugin wrappers.
    patchCompatHttp();
    assert.equal(targetWin.fetch, pluginFetch);
    assert.equal(fakeJQuery.ajax, pluginAjax);

    // Route fetchChatCompletion through targetWin.fetch (same flow as sendOpenAIRequest / ChatCompletionService.sendRequest).
    t.mock.method(globalThis, 'fetch', (input, init) => targetWin.fetch(input, init));
    const response = await fetchChatCompletion({
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
            chat_completion_source: 'openai',
            model: 'gpt-4o',
            stream: false,
            messages: [{ role: 'user', content: 'hello' }],
        }),
    });

    assert.equal(pluginFetchCalls, 1);
    assert.equal(invoked.length, 1);
    assert.equal(invoked[0].command, 'generate_chat_completion');
    const sentPayload = invoked[0].args.dto;
    assert.equal(sentPayload.messages.length, 2);
    assert.equal(sentPayload.tools[0].function.name, 'submit_story_output');
    assert.equal(sentPayload._tauritavern_fetch_rewrite.messagesAdded, 1);
    assert.deepEqual(sentPayload._tauritavern_fetch_rewrite.changedFields.sort(), ['messages', 'tools']);
    assert.equal(sentPayload._tauritavern_fetch_rewrite.spoofed, undefined);

    const finalJson = await response.json();
    assert.equal(finalJson.choices[0].message.content, 'unwrapped:raw-reply');
});

test('streaming continuations reusing fetch ID remain observable, non-ISO headers/undefined secrets do not throw, key-order-only reformat is ignored, and Request.signal propagates', async t => {
    const prevWindow = globalThis.window;
    const prevDocument = globalThis.document;
    const prevLocalStorage = globalThis.localStorage;
    globalThis.window ??= /** @type {any} */ ({});
    globalThis.document ??= /** @type {any} */ ({ visibilityState: 'visible' });
    globalThis.localStorage ??= /** @type {any} */ ({
        getItem: () => null,
        setItem: () => {},
        removeItem: () => {},
    });
    t.after(() => {
        if (prevWindow === undefined) delete globalThis.window;
        else globalThis.window = prevWindow;
        if (prevDocument === undefined) delete globalThis.document;
        else globalThis.document = prevDocument;
        if (prevLocalStorage === undefined) delete globalThis.localStorage;
        else globalThis.localStorage = prevLocalStorage;
    });

    // 1. Streaming continuation reusing the same fetch ID keeps rewrite trace on subsequent pulls until abort.
    let capturedHeaders;
    const controller = new AbortController();
    t.mock.method(globalThis, 'fetch', (_, init) => {
        capturedHeaders = init.headers;
        return Promise.resolve(new Response(new ReadableStream({
            start(streamController) {
                streamController.enqueue(new TextEncoder().encode('data: [DONE]\n\n'));
                streamController.close();
            },
        }), { status: 200 }));
    });
    const before = { model: 'gpt-4o', api_key: undefined, messages: [{ role: 'user', content: 'hi' }] };
    await fetchChatCompletion({ headers: {}, body: JSON.stringify(before), signal: controller.signal });

    // Key-order-only reformat returns undefined.
    const reformatted = { messages: [{ content: 'hi', role: 'user' }], model: 'gpt-4o' };
    assert.equal(takeFetchRewrite(capturedHeaders, JSON.stringify(reformatted), reformatted), undefined);

    // Non-ISO-8859-1 custom header + undefined secret never throws, and repeat continuation stays visible.
    const withWeirdHeader = { ...capturedHeaders, 'X-Plugin-Note': '中文备注' };
    const firstRewrite = { model: 'gpt-4o', api_key: undefined, messages: [{ role: 'user', content: 'hi' }, { role: 'assistant', content: 'part1' }] };
    const secondRewrite = { model: 'gpt-4o', messages: [{ role: 'user', content: 'hi' }, { role: 'assistant', content: 'part1' }, { role: 'user', content: 'continue' }] };
    assert.equal(takeFetchRewrite(withWeirdHeader, JSON.stringify(firstRewrite), firstRewrite)?.messagesAdded, 1);
    assert.equal(takeFetchRewrite(withWeirdHeader, JSON.stringify(secondRewrite), secondRewrite)?.messagesAdded, 2);

    // Aborting releases the retained stream entry.
    controller.abort();
    assert.equal(takeFetchRewrite(withWeirdHeader, JSON.stringify(secondRewrite), secondRewrite), undefined);

    // 2. Request-instance forwarding preserves AbortSignal into ai-routes -> cancel_generation.
    const cancelledIds = [];
    const started = Promise.withResolvers();
    const context = {
        safeInvoke: async (command, args) => {
            if (command === 'get_generation_notification_state') return { enabled: false };
            if (command === 'cancel_generation') {
                cancelledIds.push(args?.requestId);
                return null;
            }
            if (command === 'generate_chat_completion') {
                started.resolve();
                return new Promise(() => {});
            }
            return null;
        },
    };
    const targetWin = {
        location: new URL('http://tauri.localhost/'),
        fetch: async () => new Response('native'),
    };
    installCompatHttp(/** @type {any} */ (context), /** @type {any} */ (targetWin));

    const abortController = new AbortController();
    const req = new Request('http://tauri.localhost/api/backends/chat-completions/generate', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ chat_completion_source: 'openai', model: 'gpt-4o', stream: false, messages: [] }),
        signal: abortController.signal,
    });
    const pendingReq = targetWin.fetch(req);
    await started.promise;
    abortController.abort();
    await assert.rejects(pendingReq, { name: 'AbortError' });
    assert.equal(cancelledIds.length, 1);
});
