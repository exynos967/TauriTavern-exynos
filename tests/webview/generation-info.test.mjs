import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend, importFrontend } from '../helpers/frontend.mjs';

const { formatGenerationTimer, updateMessageGenerationInfo } = await importFrontend('scripts/message-generation-info.js');
const { getPromptCacheUsage } = await importFrontend('scripts/util/prompt-cache-usage.js');

test('message header uses local tokens and clears metadata when changing swipes', () => {
    const element = document.createElement('div');
    element.innerHTML = '<small class="mes_generation_ttft"></small><small class="mes_generation_rate"></small><small class="mes_generation_cache"></small>';
    const message = {
        gen_started: '2026-09-05T12:00:00Z',
        gen_finished: '2026-09-05T12:00:10Z',
        extra: { token_count: 320, time_to_first_token: 800, prompt_cache: { input_tokens: 1000, cached_tokens: 700 } },
    };
    const timing = formatGenerationTimer(message.gen_started, message.gen_finished, message.extra.token_count);
    updateMessageGenerationInfo(element, message, timing.tokenRate);
    expect(element.querySelector('.mes_generation_rate').textContent).toBe('32.0 token/s');
    expect(timing.timerTitle).toContain('32.000 t/s');
    expect(element.querySelector('.mes_generation_ttft').textContent).toBe('TTFT 0.8s');
    expect(element.querySelector('.mes_generation_cache').textContent).toBe('Cache hit 70%');

    const swipe = { extra: { prompt_cache: { input_tokens: 100, cached_tokens: 0 } } };
    updateMessageGenerationInfo(element, swipe);
    expect(element.querySelector('.mes_generation_rate').textContent).toBe('');
    expect(element.querySelector('.mes_generation_ttft').textContent).toBe('');
    expect(element.querySelector('.mes_generation_cache').textContent).toBe('Cache hit 0%');

    updateMessageGenerationInfo(element, { extra: { prompt_cache: { input_tokens: 0, cached_tokens: 0 } } });
    expect(element.querySelector('.mes_generation_cache').textContent).toBe('');

    updateMessageGenerationInfo(element, { extra: {} });
    expect(element.textContent).toBe('');
    expect(element.querySelector('.mes_generation_cache').title).toBe('');
    expect(formatGenerationTimer(message.gen_started, message.gen_started, 320).tokenRate).toBeNull();
});

test('cache usage distinguishes unknown from zero and totals input as each provider counts it', () => {
    const expected = { input_tokens: 1000, cached_tokens: 700 };
    for (const usage of [
        { prompt_tokens: 1000, prompt_tokens_details: { cached_tokens: 700 } },
        { prompt_tokens: 1000, cached_tokens: 700 },
        { prompt_tokens: 1000, prompt_cache_hit_tokens: 700 },
        { input_tokens: 100, cache_creation_input_tokens: 200, cache_read_input_tokens: 700 },
        { promptTokenCount: 1000, cachedContentTokenCount: 700 },
        { cache_n: 700, prompt_n: 300, predicted_n: 24 },
    ]) {
        expect(getPromptCacheUsage(usage)).toEqual(expected);
    }
    expect(getPromptCacheUsage({ prompt_tokens: 1000 })).toBeNull();
    expect(getPromptCacheUsage({ cache_n: 700 })).toBeNull();
    expect(getPromptCacheUsage({ cache_n: -1, prompt_n: 300 })).toBeNull();
    // #304: the provider temporarily reports cached tokens with a zero input count.
    const snapshots = [
        { prompt_tokens: 33665, prompt_tokens_details: { cached_tokens: 0 } },
        { prompt_tokens: 0, prompt_tokens_details: { cached_tokens: 64 } },
        { prompt_tokens: 33639, prompt_tokens_details: { cached_tokens: 512 } },
    ];
    expect(snapshots.map(getPromptCacheUsage)).toEqual([
        { input_tokens: 33665, cached_tokens: 0 },
        null,
        { input_tokens: 33639, cached_tokens: 512 },
    ]);
});

test('smooth streaming follows the incoming character rate and does not add pauses after a slow consumer', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const { SmoothEventSourceStream } = await load('scripts/sse-stream.js');
    window.document.hasFocus = () => true;
    let now = 0;
    window.performance.now = () => now;
    window.setTimeout = (callback, ms) => {
        now += ms;
        queueMicrotask(callback);
        return 1;
    };

    async function replay(arrival) {
        now = 0;
        const stream = new SmoothEventSourceStream();
        const reader = stream.readable.getReader();
        const writer = stream.writable.getWriter();
        const write = token => writer.write(new TextEncoder().encode(`data: ${JSON.stringify({ token })}\n\n`));
        const read = async () => JSON.parse((await reader.read()).value.data).token;
        await write('ab');
        expect(await read()).toBe('a');
        expect(await read()).toBe('b');
        now = arrival;
        await write('cdef');
        expect(await read()).toBe('c');
        const start = now;
        expect(await read()).toBe('d');
        const interval = now - start;
        now += 200;
        const resumed = now;
        expect(await read()).toBe('e');
        expect(await read()).toBe('f');
        expect(now).toBe(resumed);
        await writer.close();
        await reader.closed;
        return interval;
    }
    const fast = await replay(24);
    const slow = await replay(100);
    expect(fast).toBeGreaterThan(0);
    expect(slow).toBeGreaterThan(fast);
});

for (const signal of ['[DONE]', 'EOF', 'burst', 'cancel', 'error']) {
    test(`smooth streaming releases an active pause on ${signal}`, async () => {
        const { window, load, startHost, close } = await createFrontend();
        onTestFinished(close);
        await startHost();
        const { SmoothEventSourceStream } = await load('scripts/sse-stream.js');
        window.document.hasFocus = () => true;
        window.performance.now = () => 0;
        const schedule = window.setTimeout.bind(window);
        const clear = window.clearTimeout.bind(window);
        // Hold the first inter-character pause: progress must come from the source, not the clock.
        let paused;
        let heldTimer;
        const pause = new Promise(resolve => { paused = resolve; });
        window.setTimeout = (callback, ms, ...args) => {
            if (heldTimer !== undefined || !ms) return schedule(callback, ms, ...args);
            paused();
            heldTimer = schedule(callback, 60000, ...args);
            return heldTimer;
        };
        window.clearTimeout = id => {
            if (id === heldTimer) heldTimer = undefined;
            clear(id);
        };
        const stream = new SmoothEventSourceStream();
        const reader = stream.readable.getReader();
        const writer = stream.writable.getWriter();
        const write = data => writer.write(new TextEncoder().encode(`data: ${data}\n\n`));
        const delta = text => JSON.stringify({ choices: [{ index: 0, text }] });
        await write(delta('.A'));
        expect((await reader.read()).value.data).toBe(delta('.'));
        const next = reader.read();
        await pause;
        window.setTimeout = schedule;
        window.performance.now = () => 1000;
        if (signal === 'error') {
            const failure = new window.Error('upstream interrupted');
            const rejected = next.catch(error => error);
            await writer.abort(failure);
            expect(await rejected).toBe(failure);
            expect(heldTimer).toBeUndefined();
            return;
        }
        if (signal === 'cancel') {
            await reader.cancel();
            expect((await next).done).toBe(true);
            expect(heldTimer).toBeUndefined();
            return;
        }
        const burst = signal === 'burst' ? Array.from('bcdefghijk') : [];
        if (signal === 'EOF') await writer.close();
        if (signal === '[DONE]') await write(signal);
        const supply = Promise.all(burst.map(letter => write(delta(letter))));
        expect((await next).value.data).toBe(delta('A'));
        expect(heldTimer).toBeUndefined();
        for (const letter of burst) expect((await reader.read()).value.data).toBe(delta(letter));
        await supply;
        if (signal === '[DONE]') expect((await reader.read()).value.data).toBe(signal);
        if (signal !== 'EOF') await writer.close();
        await reader.closed;
        expect((await reader.read()).done).toBe(true);
    });
}

test('smooth streaming preserves sibling metadata and sends mixed reasoning content only once', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const { SmoothEventSourceStream } = await load('scripts/sse-stream.js');
    const stream = new SmoothEventSourceStream();
    const output = [];
    const consume = (async () => {
        for await (const event of stream.readable) output.push(JSON.parse(event.data));
    })();
    const logprobs = { content: [{ token: 'ok', bytes: [1, 2] }] };
    const mixed = (reasoning, content) => ({ choices: [{ index: 0, logprobs, delta: { reasoning_content: reasoning, content } }] });
    const nested = text => ({ choices: [{ delta: { content: [
        { thinking: [{ text, signature: 'id' }, { type: 'other' }] }, { type: 'image' },
    ] } }] });
    const gemini = parts => ({ candidates: [{ content: { role: 'model', parts }, finishReason: 'STOP' }] });
    const chunks = [mixed('分析', 'answer'), nested('ab'), gemini([{ text: 'xy' }, { text: '', thoughtSignature: 'signature' }])];
    const writer = stream.writable.getWriter();
    await writer.write(new TextEncoder().encode(chunks.map(chunk => `data: ${JSON.stringify(chunk)}\n\n`).join('')));
    await writer.close();
    await consume;
    expect(output).toEqual([
        mixed('分', ''), mixed('析', 'answer'), nested('a'), nested('b'),
        gemini([{ text: 'x' }]), gemini([{ text: 'y' }]), gemini([{ text: '', thoughtSignature: 'signature' }]),
    ]);
});

test('smooth streaming preserves Gemini usage-only terminal events and excludes secondary candidates', async () => {
    const chunks = [
        { candidates: [], usageMetadata: { promptTokenCount: 1000, cachedContentTokenCount: 700 } },
        { candidates: [{ content: { parts: [{ text: '' }] }, finishReason: 'STOP' }], usageMetadata: { promptTokenCount: 1000, cachedContentTokenCount: 700 } },
    ];
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const { SmoothEventSourceStream } = await load('scripts/sse-stream.js');
    const stream = new SmoothEventSourceStream();
    const output = [];
    const consume = (async () => {
        for await (const event of stream.readable) output.push(event.data);
    })();
    const writer = stream.writable.getWriter();
    const data = [...chunks.map(chunk => JSON.stringify(chunk)), '[DONE]'];
    await writer.write(new TextEncoder().encode(`data: ${JSON.stringify({ candidates: [{ index: 1, content: { parts: [{ text: 'other candidate' }] } }] })}\n\n`));
    await writer.write(new TextEncoder().encode(data.map(chunk => `data: ${chunk}\n\n`).join('')));
    await writer.close();
    await consume;
    expect(output).toEqual(data);
});
