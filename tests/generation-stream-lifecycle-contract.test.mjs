import assert from 'node:assert/strict';
import test from 'node:test';

import {
    consumeGenerationStream,
    serveGenerationStream,
} from '../src/tauri/main/services/ai/generation-stream.js';
import { createGenerationLifecycleService } from '../src/tauri/main/services/ai/generation-lifecycle-service.js';

function installWindowShim(t) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, 'window');
    if (!previous) {
        globalThis.window = {};
    }
    t.after(() => {
        if (previous) {
            Object.defineProperty(globalThis, 'window', previous);
        } else {
            delete globalThis.window;
        }
    });
}

function createFakeClock(t, initialNow = 10_000) {
    let now = initialNow;
    const originalDateNow = Date.now;
    Date.now = () => now;
    t.after(() => {
        Date.now = originalDateNow;
    });
    return {
        advance(ms) {
            now += ms;
        },
    };
}

function createMockLifecycle() {
    const chunks = [];
    const finishes = [];
    return {
        chunks,
        finishes,
        lifecycle: {
            reportStreamChunk(data) {
                chunks.push(data);
            },
            finish(params) {
                finishes.push(params);
            },
        },
    };
}

async function flushMicrotasks(rounds = 8) {
    for (let i = 0; i < rounds; i += 1) {
        await Promise.resolve();
    }
}

test('consumeGenerationStream rejects skipped, duplicate, out-of-order, and non-integer sequences without delivering invalid events', async () => {
    const invalidBatches = [
        { label: 'skipped initial seq', batches: [[{ type: 'chunk', seq: 2, data: 'x' }]] },
        {
            label: 'gap after valid seq',
            batches: [
                [{ type: 'chunk', seq: 1, data: 'ok' }],
                [{ type: 'chunk', seq: 3, data: 'gap' }],
            ],
        },
        {
            label: 'duplicate seq',
            batches: [
                [{ type: 'chunk', seq: 1, data: 'ok' }],
                [{ type: 'chunk', seq: 1, data: 'dup' }],
            ],
        },
        {
            label: 'regressing seq',
            batches: [
                [{ type: 'chunk', seq: 1, data: 'ok' }, { type: 'chunk', seq: 2, data: 'ok2' }],
                [{ type: 'chunk', seq: 1, data: 'old' }],
            ],
        },
        { label: 'non-integer seq', batches: [[{ type: 'chunk', seq: 1.5, data: 'bad' }]] },
        { label: 'missing seq', batches: [[{ type: 'chunk', data: 'missing' }]] },
    ];

    for (const { label, batches } of invalidBatches) {
        const delivered = [];
        let readIndex = 0;
        await assert.rejects(
            consumeGenerationStream({
                streamId: `seq-${label}`,
                isClosed: () => false,
                onEvent: (event) => delivered.push(event),
                safeInvoke: async () => ({
                    events: batches[readIndex++] ?? [],
                    status: 'running',
                }),
            }),
            /Invalid generation stream sequence/,
            label,
        );
        // Only valid contiguous prefix events before the bad sequence may be delivered.
        assert.equal(delivered.every((event, index) => event.seq === index + 1), true, label);
    }

    await assert.rejects(
        consumeGenerationStream({
            streamId: 'seq-no-terminal',
            isClosed: () => false,
            onEvent: () => {},
            safeInvoke: async () => ({ events: [], status: 'error' }),
        }),
        /ended without a terminal event/,
    );
});

test('serveGenerationStream encodes multi-line SSE frames and emits errorChunk + [DONE] on non-silent stream errors', async (t) => {
    installWindowShim(t);

    // 1. Multi-line chunk encoding across \n, \r\n, and \r separators.
    {
        const closedIds = [];
        const { lifecycle, chunks, finishes } = createMockLifecycle();
        let startedId = null;

        const response = await serveGenerationStream({
            safeInvoke: async (command, args) => {
                if (command === 'read_generation_stream') {
                    return {
                        events: [
                            { type: 'chunk', seq: 1, data: 'first\nsecond\r\nthird\rfourth' },
                            { type: 'done', seq: 2 },
                        ],
                        status: 'done',
                    };
                }
                if (command === 'close_generation_stream') {
                    closedIds.push(args.streamId);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            start: async (streamId) => { startedId = streamId; },
            errorChunk: (text) => ({ error_text: text }),
            quiet: false,
            lifecycle,
        });

        assert.equal(response.status, 200);
        assert.equal(
            await response.text(),
            'data: first\ndata: second\ndata: third\ndata: fourth\n\ndata: [DONE]\n\n',
        );
        await flushMicrotasks();
        assert.deepEqual(closedIds, [startedId]);
        assert.deepEqual(chunks, ['first\nsecond\r\nthird\rfourth']);
        assert.deepEqual(finishes, [{ success: true, errorMessage: '', notifyFailure: false }]);
    }

    // 2. Non-silent stream error event emits errorChunk + [DONE], closes session, and notifies failure.
    {
        const closedIds = [];
        const { lifecycle, finishes } = createMockLifecycle();
        let startedId = null;
        let readCalls = 0;

        const response = await serveGenerationStream({
            safeInvoke: async (command, args) => {
                if (command === 'read_generation_stream') {
                    readCalls += 1;
                    if (readCalls === 1) {
                        return {
                            events: [{ type: 'chunk', seq: 1, data: '{"delta":"partial"}' }],
                            status: 'running',
                        };
                    }
                    return {
                        events: [{ type: 'error', seq: 2, message: 'upstream rate limit' }],
                        status: 'error',
                    };
                }
                if (command === 'close_generation_stream') {
                    closedIds.push(args.streamId);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            start: async (streamId) => { startedId = streamId; },
            errorChunk: (assistantText) => ({ choices: [{ delta: { content: assistantText } }] }),
            quiet: false,
            lifecycle,
        });

        const body = await response.text();
        await flushMicrotasks();

        const frames = body.trim().split('\n\n');
        assert.equal(frames.length, 3);
        assert.equal(frames[0], 'data: {"delta":"partial"}');
        const errorFrame = JSON.parse(frames[1].replace(/^data: /, ''));
        assert.match(errorFrame.choices[0].delta.content, /upstream rate limit/);
        assert.equal(frames[2], 'data: [DONE]');
        assert.deepEqual(closedIds, [startedId]);
        assert.equal(finishes.length, 1);
        assert.equal(finishes[0].success, false);
        assert.equal(finishes[0].notifyFailure, true);
        assert.match(finishes[0].errorMessage, /upstream rate limit/);
    }

    // 3. Non-silent stream sequence error also emits errorChunk + [DONE] and closes session.
    {
        const closedIds = [];
        const { lifecycle, finishes } = createMockLifecycle();
        let startedId = null;

        const response = await serveGenerationStream({
            safeInvoke: async (command, args) => {
                if (command === 'read_generation_stream') {
                    return {
                        events: [{ type: 'chunk', seq: 4, data: 'out-of-order' }],
                        status: 'running',
                    };
                }
                if (command === 'close_generation_stream') {
                    closedIds.push(args.streamId);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            start: async (streamId) => { startedId = streamId; },
            errorChunk: (assistantText) => ({ error: assistantText }),
            quiet: false,
            lifecycle,
        });

        const body = await response.text();
        await flushMicrotasks();
        assert.match(body, /Invalid generation stream sequence/);
        assert.match(body, /data: \[DONE\]\n\n$/);
        assert.deepEqual(closedIds, [startedId]);
        assert.equal(finishes[0].success, false);
        assert.equal(finishes[0].notifyFailure, true);
    }
});

test('serveGenerationStream closes the Rust session without spurious failure notifications on startup abort, mid-stream abort, and ReadableStream.cancel()', async (t) => {
    installWindowShim(t);

    // 1. Pre-aborted signal rejects before starting or closing a session.
    {
        const preAborted = new AbortController();
        preAborted.abort();
        let started = false;
        let closed = false;
        const { lifecycle, finishes } = createMockLifecycle();

        await assert.rejects(
            serveGenerationStream({
                safeInvoke: async () => { closed = true; },
                start: async () => { started = true; },
                errorChunk: (text) => ({ text }),
                quiet: false,
                signal: preAborted.signal,
                lifecycle,
            }),
            { name: 'AbortError' },
        );
        assert.equal(started, false);
        assert.equal(closed, false);
        assert.deepEqual(finishes, []);
    }

    // 2. Abort during start() closes the started Rust session and throws AbortError without notifying failure.
    {
        const controller = new AbortController();
        const startGate = Promise.withResolvers();
        const closedIds = [];
        const { lifecycle, finishes } = createMockLifecycle();
        let startedId = null;

        const pending = serveGenerationStream({
            safeInvoke: async (command, args) => {
                if (command === 'close_generation_stream') {
                    closedIds.push(args.streamId);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            start: async (streamId) => {
                startedId = streamId;
                await startGate.promise;
            },
            errorChunk: (text) => ({ text }),
            quiet: false,
            signal: controller.signal,
            lifecycle,
        });

        controller.abort();
        startGate.resolve();

        await assert.rejects(pending, { name: 'AbortError' });
        assert.deepEqual(closedIds, [startedId]);
        assert.deepEqual(finishes, []);
    }

    // 3. Abort mid-stream closes the Rust session once without emitting errorChunk or failure notification.
    {
        const controller = new AbortController();
        const readEntered = Promise.withResolvers();
        const readGate = Promise.withResolvers();
        const closedDone = Promise.withResolvers();
        const closedIds = [];
        const { lifecycle, finishes } = createMockLifecycle();
        let startedId = null;

        const response = await serveGenerationStream({
            safeInvoke: async (command, args) => {
                if (command === 'read_generation_stream') {
                    readEntered.resolve();
                    return readGate.promise;
                }
                if (command === 'close_generation_stream') {
                    closedIds.push(args.streamId);
                    closedDone.resolve();
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            start: async (streamId) => { startedId = streamId; },
            errorChunk: (text) => ({ error: text }),
            quiet: false,
            signal: controller.signal,
            lifecycle,
        });

        await readEntered.promise;
        controller.abort();
        await closedDone.promise;

        // Even if the in-flight read rejects after abort, it must not emit a failure notification.
        readGate.reject(new Error('stream aborted on host'));
        const body = await response.text();
        await flushMicrotasks();

        assert.equal(body, '');
        assert.deepEqual(closedIds, [startedId]);
        assert.deepEqual(finishes, [{ success: false, errorMessage: '', notifyFailure: false }]);
    }

    // 4. ReadableStream.cancel() closes the Rust session without failure notification.
    {
        const readEntered = Promise.withResolvers();
        const readGate = Promise.withResolvers();
        const closedDone = Promise.withResolvers();
        const closedIds = [];
        const { lifecycle, finishes } = createMockLifecycle();
        let startedId = null;

        const response = await serveGenerationStream({
            safeInvoke: async (command, args) => {
                if (command === 'read_generation_stream') {
                    readEntered.resolve();
                    return readGate.promise;
                }
                if (command === 'close_generation_stream') {
                    closedIds.push(args.streamId);
                    closedDone.resolve();
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            start: async (streamId) => { startedId = streamId; },
            errorChunk: (text) => ({ error: text }),
            quiet: false,
            lifecycle,
        });

        await readEntered.promise;
        await response.body.cancel('reader stopped');
        await closedDone.promise;
        readGate.resolve({ events: [], status: 'cancelled' });
        await flushMicrotasks();

        assert.deepEqual(closedIds, [startedId]);
        assert.deepEqual(finishes, [{ success: false, errorMessage: '', notifyFailure: false }]);
    }
});

test('createGenerationLifecycleService throttles stream progress updates by time, char delta, and token deduplication', async (t) => {
    const clock = createFakeClock(t, 10_000);
    const prepareGate = Promise.withResolvers();
    const reportedTokens = [];
    const estimatedSnapshots = [];
    let notifyAllowed = true;

    const service = createGenerationLifecycleService({
        notificationService: {
            prepareForGeneration: () => prepareGate.promise,
            notifyIfAllowed: async () => {},
        },
        statusBridge: {
            supportsProgressUpdates: () => true,
            reportProgress: (tokens) => {
                reportedTokens.push(tokens);
                return true;
            },
            handlesCompletion: () => true,
        },
        shouldNotifyCompletion: () => notifyAllowed,
        getNotificationTexts: () => ({
            successTitle: 'Done',
            successBody: 'Finished',
            failureTitle: 'Failed',
            failureBody: 'Error',
        }),
        normalizeFailureNotificationBody: (message) => message,
        estimateTokenCount: (text) => {
            estimatedSnapshots.push(text);
            return Math.floor(text.length / 4);
        },
        progressThrottleMs: 500,
        progressMinCharsDelta: 8,
    });

    const lifecycle = service.createLifecycle({
        quiet: false,
        chunkText: (data) => JSON.parse(data).text ?? '',
    });

    lifecycle.begin();

    // Before prepareForGeneration resolves, chunks are ignored.
    lifecycle.reportStreamChunk(JSON.stringify({ text: '0123456789' }));
    assert.deepEqual(reportedTokens, []);

    prepareGate.resolve(true);
    await flushMicrotasks();

    // Malformed / keep-alive chunks are silently ignored without breaking later chunks.
    lifecycle.reportStreamChunk('not-json-keepalive');

    // Below min char delta (4 < 8): no report yet.
    lifecycle.reportStreamChunk(JSON.stringify({ text: 'abcd' }));
    assert.deepEqual(reportedTokens, []);

    // Reaches 8 chars and elapsed >= 500ms: reports first token count (8 / 4 = 2).
    lifecycle.reportStreamChunk(JSON.stringify({ text: 'efgh' }));
    assert.deepEqual(reportedTokens, [2]);
    assert.deepEqual(estimatedSnapshots, ['abcdefgh']);

    // Within throttle window (+499ms), even a large char delta must not trigger estimation or reporting.
    clock.advance(499);
    lifecycle.reportStreamChunk(JSON.stringify({ text: 'ijklmnop' }));
    assert.deepEqual(reportedTokens, [2]);
    assert.equal(estimatedSnapshots.length, 1);

    // Once throttle window passes (+1ms -> 500ms total) and delta >= 8 (16 - 8 = 8), next non-empty chunk reports (17 / 4 = 4).
    clock.advance(1);
    lifecycle.reportStreamChunk(JSON.stringify({ text: 'q' }));
    assert.deepEqual(reportedTokens, [2, 4]);
    assert.deepEqual(estimatedSnapshots, ['abcdefgh', 'abcdefghijklmnopq']);

    // When throttle window passes again but char delta < 8 (4 < 8), do not report.
    clock.advance(500);
    lifecycle.reportStreamChunk(JSON.stringify({ text: 'rstu' }));
    assert.deepEqual(reportedTokens, [2, 4]);

    // When shouldNotifyCompletion() is false (e.g. foreground focused), progress reporting pauses.
    notifyAllowed = false;
    clock.advance(500);
    lifecycle.reportStreamChunk(JSON.stringify({ text: 'vwxyz01234' }));
    assert.deepEqual(reportedTokens, [2, 4]);

    // Duplicate token count suppression: estimate returns same value -> reportProgress is not called again.
    notifyAllowed = true;
    const dedupReported = [];
    const dedupService = createGenerationLifecycleService({
        notificationService: {
            prepareForGeneration: async () => true,
            notifyIfAllowed: async () => {},
        },
        statusBridge: {
            supportsProgressUpdates: () => true,
            reportProgress: (tokens) => {
                dedupReported.push(tokens);
                return true;
            },
            handlesCompletion: () => true,
        },
        shouldNotifyCompletion: () => true,
        getNotificationTexts: () => ({
            successTitle: 'Done',
            successBody: 'Finished',
            failureTitle: 'Failed',
            failureBody: 'Error',
        }),
        normalizeFailureNotificationBody: (message) => message,
        estimateTokenCount: () => 5,
        progressThrottleMs: 100,
        progressMinCharsDelta: 4,
    });
    const dedupLifecycle = dedupService.createLifecycle({ quiet: false, chunkText: (d) => d });
    dedupLifecycle.begin();
    await flushMicrotasks();
    dedupLifecycle.reportStreamChunk('aaaa');
    clock.advance(200);
    dedupLifecycle.reportStreamChunk('bbbb');
    assert.deepEqual(dedupReported, [5]);
});

test('createGenerationLifecycleService reference-counts concurrent active generations and respects idempotent begin/finish and suppression flags', async () => {
    const notifications = [];
    let handlesCompletion = false;
    let shouldNotify = true;

    const service = createGenerationLifecycleService({
        notificationService: {
            prepareForGeneration: async () => true,
            notifyIfAllowed: async (payload) => {
                notifications.push(payload);
            },
        },
        statusBridge: {
            supportsProgressUpdates: () => false,
            reportProgress: () => false,
            handlesCompletion: () => handlesCompletion,
        },
        shouldNotifyCompletion: () => shouldNotify,
        getNotificationTexts: () => ({
            successTitle: 'Generation complete',
            successBody: 'Reply ready',
            failureTitle: 'Generation failed',
            failureBody: 'Fallback failure',
        }),
        normalizeFailureNotificationBody: (msg) => msg.trim(),
        estimateTokenCount: (text) => text.length,
        progressThrottleMs: 100,
        progressMinCharsDelta: 4,
    });

    const first = service.createLifecycle({ quiet: false, chunkText: (d) => d });
    const second = service.createLifecycle({ quiet: false, chunkText: (d) => d });

    // Duplicate begin() on the same lifecycle must not inflate activeCount.
    first.begin();
    first.begin();
    second.begin();

    // Finishing only the first concurrent generation must NOT notify while the second is still active.
    first.finish({ success: true });
    // Duplicate finish() on the same lifecycle must not decrement activeCount twice.
    first.finish({ success: true });
    await flushMicrotasks();
    assert.deepEqual(notifications, []);

    // Finishing the final active generation triggers exactly one notification.
    second.finish({ success: true });
    await flushMicrotasks();
    assert.deepEqual(notifications, [{ title: 'Generation complete', body: 'Reply ready' }]);

    // Cancelled failure (notifyFailure: false) must not notify even when activeCount returns to 0.
    const cancelled = service.createLifecycle({ quiet: false, chunkText: (d) => d });
    cancelled.begin();
    cancelled.finish({ success: false, errorMessage: 'aborted', notifyFailure: false });
    await flushMicrotasks();
    assert.equal(notifications.length, 1);

    // Explicit failure notifies using normalized error message, or fallback text when blank.
    const failedWithMessage = service.createLifecycle({ quiet: false, chunkText: (d) => d });
    failedWithMessage.begin();
    failedWithMessage.finish({ success: false, errorMessage: '  503 overloaded  ', notifyFailure: true });
    await flushMicrotasks();
    assert.deepEqual(notifications.at(-1), { title: 'Generation failed', body: '503 overloaded' });

    const failedBlank = service.createLifecycle({ quiet: false, chunkText: (d) => d });
    failedBlank.begin();
    failedBlank.finish({ success: false, errorMessage: '   ', notifyFailure: true });
    await flushMicrotasks();
    assert.deepEqual(notifications.at(-1), { title: 'Generation failed', body: 'Fallback failure' });

    // Native completion handling suppresses JS notification.
    handlesCompletion = true;
    const nativeHandled = service.createLifecycle({ quiet: false, chunkText: (d) => d });
    nativeHandled.begin();
    nativeHandled.finish({ success: true });
    await flushMicrotasks();
    assert.equal(notifications.length, 3);

    // Quiet lifecycle never notifies even when native handler does not handle completion.
    handlesCompletion = false;
    const quietLifecycle = service.createLifecycle({ quiet: true, chunkText: (d) => d });
    quietLifecycle.begin();
    quietLifecycle.finish({ success: true });
    await flushMicrotasks();
    assert.equal(notifications.length, 3);
});
