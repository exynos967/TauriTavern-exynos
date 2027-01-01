import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

import {
    consumeGenerationStream,
    serveGenerationStream,
} from '../src/tauri/main/services/ai/generation-stream.js';
import { createGenerationLifecycleService } from '../src/tauri/main/services/ai/generation-lifecycle-service.js';
import {
    acceptActiveChatRevision,
    advanceActiveChatRevision,
    attachPayloadRevision,
    clearActiveChatRevision,
    getActiveChatRevision,
} from '../src/scripts/tauri/chat/commit.js';
import { shouldUnblockGenerationAfterUnhandledError } from '../src/scripts/util/generation-lifecycle.js';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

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

test('serveGenerationStream encodes multi-line SSE frames and emits a final error frame without [DONE] on stream errors', async (t) => {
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
        assert.deepEqual(finishes, [{ success: true, errorMessage: undefined, notifyFailure: false }]);
    }

    // 2. Stream error event emits a final {"error":...} frame without [DONE], closes session, and notifies failure.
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
            lifecycle,
        });

        const body = await response.text();
        await flushMicrotasks();

        const frames = body.trim().split('\n\n');
        assert.equal(frames.length, 2);
        assert.equal(frames[0], 'data: {"delta":"partial"}');
        const errorFrame = JSON.parse(frames[1].replace(/^data: /, ''));
        assert.deepEqual(errorFrame, { error: { message: 'upstream rate limit' } });
        assert.equal(body.includes('[DONE]'), false);
        assert.deepEqual(closedIds, [startedId]);
        assert.equal(finishes.length, 1);
        assert.equal(finishes[0].success, false);
        assert.equal(finishes[0].notifyFailure, true);
        assert.equal(finishes[0].errorMessage, 'upstream rate limit');
    }

    // 3. Stream sequence error also emits a final {"error":...} frame without [DONE] and closes session.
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
            lifecycle,
        });

        const body = await response.text();
        await flushMicrotasks();
        assert.equal(body.includes('[DONE]'), false);
        const errorFrame = JSON.parse(body.trim().replace(/^data: /, ''));
        assert.match(errorFrame.error.message, /Invalid generation stream sequence/);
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
            signal: controller.signal,
            lifecycle,
        });

        controller.abort();
        startGate.resolve();

        await assert.rejects(pending, { name: 'AbortError' });
        assert.deepEqual(closedIds, [startedId]);
        assert.deepEqual(finishes, []);
    }

    // 3. Abort mid-stream closes the Rust session once without emitting an error frame or failure notification.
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
        assert.deepEqual(finishes, [{ success: false, errorMessage: undefined, notifyFailure: false }]);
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
            lifecycle,
        });

        await readEntered.promise;
        await response.body.cancel('reader stopped');
        await closedDone.promise;
        readGate.resolve({ events: [], status: 'cancelled' });
        await flushMicrotasks();

        assert.deepEqual(closedIds, [startedId]);
        assert.deepEqual(finishes, [{ success: false, errorMessage: undefined, notifyFailure: false }]);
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

function createContextCompileIndicatorHarness({ translations = {} } = {}) {
    const scriptSource = fs.readFileSync(path.join(REPO_ROOT, 'src/script.js'), 'utf8');
    const startMarker = 'const CONTEXT_COMPILE_STATUS_KEY =';
    const endMarker = 'async function maybeSubmitAgentGuidanceFromComposer()';
    const startIdx = scriptSource.indexOf(startMarker);
    assert.ok(startIdx >= 0, `Missing marker in src/script.js: ${startMarker}`);
    const endIdx = scriptSource.indexOf(endMarker, startIdx);
    assert.ok(endIdx > startIdx, `Missing end marker in src/script.js: ${endMarker}`);
    const indicatorBlock = scriptSource.slice(startIdx, endIdx).replace(/\bexport\s+/g, '');

    let nowMs = 0;
    let nextTimerId = 1;
    const pendingTimers = new Map();
    const scheduledDelays = [];
    let clearTimeoutCalls = 0;

    const fakeSetTimeout = (fn, delay = 0) => {
        const id = nextTimerId++;
        const normalizedDelay = Math.max(0, Number(delay) || 0);
        scheduledDelays.push(normalizedDelay);
        pendingTimers.set(id, { id, fn, runAt: nowMs + normalizedDelay });
        return id;
    };

    const fakeClearTimeout = (id) => {
        clearTimeoutCalls += 1;
        pendingTimers.delete(id);
    };

    const advanceTimers = (ms) => {
        nowMs += ms;
        while (true) {
            let next = null;
            for (const timer of pendingTimers.values()) {
                if (timer.runAt <= nowMs && (!next || timer.runAt < next.runAt || (timer.runAt === next.runAt && timer.id < next.id))) {
                    next = timer;
                }
            }
            if (!next) {
                break;
            }
            pendingTimers.delete(next.id);
            next.fn();
        }
    };

    const statusElement = { dataset: {}, textContent: '' };
    const documentStub = {
        body: { dataset: {} },
        getElementById(id) {
            return id === 'chat_generation_status' ? statusElement : null;
        },
    };

    const sendButtonAttrs = {};
    const jQueryStub = (selector) => {
        if (selector === '#send_but') {
            return {
                attr(attrs) {
                    Object.assign(sendButtonAttrs, attrs);
                },
            };
        }
        return {
            val: () => '',
            attr: () => {},
        };
    };

    const loaderShows = [];
    const loaderHandles = [];
    const loaderStub = {
        ToastMode: {
            NONE: 'none',
            STATIC: 'static',
            STOPPABLE: 'stoppable',
        },
        show(options) {
            loaderShows.push({ ...options });
            const handle = {
                options: { ...options },
                hideCount: 0,
                hide() {
                    this.hideCount += 1;
                    return Promise.resolve();
                },
            };
            loaderHandles.push(handle);
            return handle;
        },
    };

    const listenersByEvent = new Map();
    const eventSourceStub = {
        on(event, fn) {
            if (!listenersByEvent.has(event)) listenersByEvent.set(event, new Set());
            listenersByEvent.get(event).add(fn);
        },
        removeListener(event, fn) {
            listenersByEvent.get(event)?.delete(fn);
        },
        emit(event, ...args) {
            for (const fn of Array.from(listenersByEvent.get(event) ?? [])) {
                fn(...args);
            }
        },
    };

    const eventTypesStub = {
        GENERATION_STOPPED: 'generation_stopped',
        CHAT_CHANGED: 'chat_id_changed',
    };

    const sandbox = {
        console,
        Set,
        Array,
        Math,
        Promise,
        setTimeout: fakeSetTimeout,
        clearTimeout: fakeClearTimeout,
        document: documentStub,
        $: jQueryStub,
        loader: loaderStub,
        eventSource: eventSourceStub,
        event_types: eventTypesStub,
        canSubmitAgentGuidance: () => false,
        getAgentGuidanceComposerText: () => '',
        translate: (key) => translations[key] ?? key,
    };

    vm.runInNewContext(
        `${indicatorBlock}
this.__exports = {
    CONTEXT_COMPILE_STATUS_KEY,
    CONTEXT_COMPILE_INDICATOR_DELAY_MS,
    shouldShowContextCompileIndicator,
    getChatGenerationStatusKey,
    startContextCompileIndicator,
    syncChatInputState,
    getActiveCount: () => activeContextCompileIndicators,
};`,
        sandbox,
    );

    const totalEventListeners = () => {
        let count = 0;
        for (const set of listenersByEvent.values()) {
            count += set.size;
        }
        return count;
    };

    return {
        scriptSource,
        ...sandbox.__exports,
        documentStub,
        statusElement,
        loaderShows,
        loaderHandles,
        eventSourceStub,
        eventTypesStub,
        pendingTimers,
        scheduledDelays,
        getClearTimeoutCalls: () => clearTimeoutCalls,
        totalEventListeners,
        advanceTimers,
    };
}

test('live normal compile_chat_context shows debounced non-blocking indicator and restores status on settle', async () => {
    const zhCn = JSON.parse(fs.readFileSync(path.join(REPO_ROOT, 'src/locales/zh-cn.json'), 'utf8'));
    const h = createContextCompileIndicatorHarness({ translations: zhCn });

    assert.ok(
        h.CONTEXT_COMPILE_INDICATOR_DELAY_MS >= 350 && h.CONTEXT_COMPILE_INDICATOR_DELAY_MS <= 400,
        `Expected debounce delay within 350–400ms, got ${h.CONTEXT_COMPILE_INDICATOR_DELAY_MS}`,
    );

    h.documentStub.body.dataset.generating = 'true';
    h.syncChatInputState();
    assert.equal(h.statusElement.dataset.i18n, 'Generating…');
    assert.equal(h.statusElement.textContent, '正在生成…');

    const compileGate = Promise.withResolvers();
    const compilePromise = (async () => {
        const indicator = h.startContextCompileIndicator({
            dryRun: false,
            type: 'normal',
            quietToolRequest: null,
            abortSignals: [new AbortController().signal],
        });
        try {
            return await compileGate.promise;
        } finally {
            indicator.dispose();
        }
    })();

    // Right before debounce deadline: still silent (no flicker).
    h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS - 1);
    assert.equal(h.loaderShows.length, 0);
    assert.equal(h.getActiveCount(), 0);
    assert.equal(h.statusElement.dataset.i18n, 'Generating…');

    // Crossing the debounce threshold surfaces the non-blocking static indicator + status text.
    h.advanceTimers(1);
    assert.equal(h.loaderShows.length, 1);
    assert.deepEqual(h.loaderShows[0], {
        slug: 'context-compile',
        blocking: false,
        toastMode: 'static',
        message: '正在整理上下文与世界书…',
    });
    assert.equal(h.getActiveCount(), 1);
    assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');
    assert.equal(h.statusElement.textContent, '正在整理上下文与世界书…');

    // Re-syncing composer input while still compiling keeps the preparing status intact.
    h.syncChatInputState();
    assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

    // Settling compile_chat_context hides the indicator and restores Generating… cleanly.
    compileGate.resolve({ messages: [] });
    await compilePromise;
    assert.equal(h.loaderHandles[0].hideCount, 1);
    assert.equal(h.getActiveCount(), 0);
    assert.equal(h.pendingTimers.size, 0);
    assert.equal(h.totalEventListeners(), 0);
    assert.equal(h.statusElement.dataset.i18n, 'Generating…');
    assert.equal(h.statusElement.textContent, '正在生成…');

    // Finishing generation transitions status cleanly back to Ready.
    delete h.documentStub.body.dataset.generating;
    h.syncChatInputState();
    assert.equal(h.statusElement.dataset.i18n, 'Ready');
    assert.equal(h.statusElement.textContent, '就绪');
});

test('fast compile_chat_context below debounce window never flashes the indicator', async () => {
    const h = createContextCompileIndicatorHarness();
    h.documentStub.body.dataset.generating = 'true';
    h.syncChatInputState();

    const compileGate = Promise.withResolvers();
    const compilePromise = (async () => {
        const indicator = h.startContextCompileIndicator({
            dryRun: false,
            type: 'normal',
            abortSignals: [new AbortController().signal],
        });
        try {
            return await compileGate.promise;
        } finally {
            indicator.dispose();
        }
    })();

    h.advanceTimers(100);
    compileGate.resolve({ messages: [] });
    await compilePromise;

    // Advancing far past the debounce window after settlement must never trigger a late toast.
    h.advanceTimers(2000);
    assert.equal(h.loaderShows.length, 0);
    assert.equal(h.getActiveCount(), 0);
    assert.equal(h.pendingTimers.size, 0);
    assert.equal(h.totalEventListeners(), 0);
    assert.equal(h.getClearTimeoutCalls(), 1);
    assert.equal(h.statusElement.dataset.i18n, 'Generating…');
});

test('compile_chat_context rejection cleans up pending timer and active indicator without leaks', async () => {
    const h = createContextCompileIndicatorHarness();
    h.documentStub.body.dataset.generating = 'true';
    h.syncChatInputState();

    // 1. Rejection before debounce window cancels timer so no indicator flashes.
    {
        const compileGate = Promise.withResolvers();
        const compilePromise = (async () => {
            const indicator = h.startContextCompileIndicator({
                dryRun: false,
                type: 'normal',
                abortSignals: [new AbortController().signal],
            });
            try {
                return await compileGate.promise;
            } finally {
                indicator.dispose();
            }
        })();

        h.advanceTimers(50);
        compileGate.reject(new Error('fast compile failure'));
        await assert.rejects(compilePromise, /fast compile failure/);

        h.advanceTimers(1000);
        assert.equal(h.loaderShows.length, 0);
        assert.equal(h.getActiveCount(), 0);
        assert.equal(h.pendingTimers.size, 0);
        assert.equal(h.totalEventListeners(), 0);
        assert.equal(h.statusElement.dataset.i18n, 'Generating…');
    }

    // 2. Rejection after debounce window hides active toast and restores status cleanly.
    {
        const compileGate = Promise.withResolvers();
        const compilePromise = (async () => {
            const indicator = h.startContextCompileIndicator({
                dryRun: false,
                type: 'normal',
                abortSignals: [new AbortController().signal],
            });
            try {
                return await compileGate.promise;
            } finally {
                indicator.dispose();
            }
        })();

        h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
        assert.equal(h.loaderShows.length, 1);
        assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

        compileGate.reject(new Error('slow compile failure'));
        await assert.rejects(compilePromise, /slow compile failure/);

        assert.equal(h.loaderHandles[0].hideCount, 1);
        assert.equal(h.getActiveCount(), 0);
        assert.equal(h.pendingTimers.size, 0);
        assert.equal(h.totalEventListeners(), 0);
        assert.equal(h.statusElement.dataset.i18n, 'Generating…');

        // Unblock after error transitions status cleanly back to Ready.
        delete h.documentStub.body.dataset.generating;
        h.syncChatInputState();
        assert.equal(h.statusElement.dataset.i18n, 'Ready');
    }
});

test('dryRun, quiet, and quietToolRequest compiles never arm or display the indicator', () => {
    const h = createContextCompileIndicatorHarness();
    h.documentStub.body.dataset.generating = 'true';
    h.syncChatInputState();

    const excludedCases = [
        { label: 'dryRun normal', options: { dryRun: true, type: 'normal' } },
        { label: 'quiet live', options: { dryRun: false, type: 'quiet' } },
        { label: 'quiet dryRun', options: { dryRun: true, type: 'quiet' } },
        { label: 'quietToolRequest', options: { dryRun: false, type: 'normal', quietToolRequest: { prompt: 'revise' } } },
    ];

    for (const { label, options } of excludedCases) {
        assert.equal(h.shouldShowContextCompileIndicator(options), false, label);
        const indicator = h.startContextCompileIndicator({
            ...options,
            abortSignals: [new AbortController().signal],
        });
        h.advanceTimers(5000);
        assert.equal(h.scheduledDelays.length, 0, `${label}: must not schedule debounce timer`);
        assert.equal(h.loaderShows.length, 0, `${label}: must not show toast`);
        assert.equal(h.totalEventListeners(), 0, `${label}: must not attach listeners`);
        assert.equal(h.statusElement.dataset.i18n, 'Generating…', `${label}: must not mutate status`);
        indicator.dispose();
    }

    for (const liveType of [undefined, '', 'normal', 'regenerate', 'swipe', 'continue', 'impersonate']) {
        assert.equal(
            h.shouldShowContextCompileIndicator({ dryRun: false, type: liveType, quietToolRequest: null }),
            true,
            `expected live type ${String(liveType)} to qualify`,
        );
    }
});

test('stop/abort and chat switch immediately clear context compile indicator, and script.js + locales stay wired', async () => {
    const h = createContextCompileIndicatorHarness();
    h.documentStub.body.dataset.generating = 'true';
    h.syncChatInputState();

    // 1. Pre-aborted signal never schedules a timer.
    {
        const preAborted = new AbortController();
        preAborted.abort('already stopped');
        const indicator = h.startContextCompileIndicator({
            dryRun: false,
            type: 'normal',
            abortSignals: [preAborted.signal],
        });
        h.advanceTimers(1000);
        assert.equal(h.scheduledDelays.length, 0);
        assert.equal(h.loaderShows.length, 0);
        indicator.dispose();
    }

    // 2. Stop/abort before debounce window cancels pending timer without flashing.
    {
        const controller = new AbortController();
        const indicator = h.startContextCompileIndicator({
            dryRun: false,
            type: 'normal',
            abortSignals: [controller.signal],
        });
        h.advanceTimers(100);
        controller.abort('Clicked stop button');
        h.advanceTimers(1000);
        assert.equal(h.loaderShows.length, 0);
        assert.equal(h.pendingTimers.size, 0);
        assert.equal(h.totalEventListeners(), 0);
        // Subsequent finally dispose() is a clean idempotent no-op.
        indicator.dispose();
        assert.equal(h.getActiveCount(), 0);
    }

    // 3. Stop/abort after indicator is visible hides toast immediately and finally dispose() is idempotent.
    {
        const controller = new AbortController();
        const indicator = h.startContextCompileIndicator({
            dryRun: false,
            type: 'normal',
            abortSignals: [controller.signal],
        });
        h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
        assert.equal(h.loaderShows.length, 1);
        assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

        controller.abort('Clicked stop button');
        assert.equal(h.loaderHandles[0].hideCount, 1);
        assert.equal(h.getActiveCount(), 0);
        assert.equal(h.totalEventListeners(), 0);
        assert.equal(h.statusElement.dataset.i18n, 'Generating…');

        // Settling later calls dispose() again; must not double-hide or underflow count.
        indicator.dispose();
        assert.equal(h.loaderHandles[0].hideCount, 1);
        assert.equal(h.getActiveCount(), 0);
    }

    // 4. Switching chats while compile indicator is active hides it immediately.
    {
        const indicator = h.startContextCompileIndicator({
            dryRun: false,
            type: 'normal',
            abortSignals: [new AbortController().signal],
        });
        h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
        assert.equal(h.loaderShows.length, 2);
        assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

        h.eventSourceStub.emit(h.eventTypesStub.CHAT_CHANGED);
        assert.equal(h.loaderHandles[1].hideCount, 1);
        assert.equal(h.getActiveCount(), 0);
        assert.equal(h.totalEventListeners(), 0);
        assert.equal(h.statusElement.dataset.i18n, 'Generating…');
        indicator.dispose();
    }

    // 5. Verify src/script.js compile_chat_context call site and locale entries.
    const compileCallIdx = h.scriptSource.indexOf("await invoke('compile_chat_context',");
    assert.ok(compileCallIdx > 0, 'expected compile_chat_context invoke in src/script.js');
    const indicatorInitIdx = h.scriptSource.lastIndexOf('const compileIndicator = startContextCompileIndicator({', compileCallIdx);
    assert.ok(indicatorInitIdx >= 0 && indicatorInitIdx < compileCallIdx, 'expected startContextCompileIndicator before compile_chat_context');
    const reconcileIdx = h.scriptSource.indexOf('if (!await reconcileCompiledContext(compiled))', compileCallIdx);
    assert.ok(reconcileIdx > compileCallIdx, 'expected reconcileCompiledContext after compile_chat_context');
    const compileRegion = h.scriptSource.slice(indicatorInitIdx, reconcileIdx);
    assert.match(compileRegion, /const compileIndicator = startContextCompileIndicator\(\{/);
    assert.match(compileRegion, /dryRun,\s*type,\s*quietToolRequest,/);
    assert.match(compileRegion, /finally\s*\{\s*compileIndicator\.dispose\(\);\s*\}/);
    assert.match(compileRegion, /syncCommittedCompiledContextState\(compiled\)/);
    assert.match(compileRegion, /if\s*\(!dryRun\s*&&\s*\(!sameSessionAfterCompile\s*\|\|\s*shouldStopForegroundTurn\(\)\)\)/);
    assert.match(h.scriptSource, /let activeForegroundGenerationToken = 0;/);
    assert.match(h.scriptSource, /const liveForegroundGenerationTokens = new Set\(\);/);
    assert.match(h.scriptSource, /const isSupersededForegroundTurn = \(\) => isForegroundTurnSuperseded\(foregroundTurnToken\);/);
    assert.doesNotMatch(h.scriptSource, /isSupersededForegroundTurn\s*=\s*\(\)\s*=>[^\n]*abortController/);
    assert.match(h.scriptSource, /liveForegroundGenerationTokens\.add\(foregroundTurnToken\)/);
    assert.match(h.scriptSource, /liveForegroundGenerationTokens\.delete\(foregroundTurnToken\)/);
    assert.match(h.scriptSource, /if\s*\(type\s*===\s*'quiet'\s*&&\s*\(liveForegroundGenerationTokens\.size\s*>\s*0\s*\|\|/);
    // Ensure no new Rust IPC invoke was added around compile_chat_context.
    const invokeMatches = compileRegion.match(/\binvoke\s*\(/g) ?? [];
    assert.equal(invokeMatches.length, 1, 'compile_chat_context indicator must not add extra Rust IPC calls');

    const zhCn = JSON.parse(fs.readFileSync(path.join(REPO_ROOT, 'src/locales/zh-cn.json'), 'utf8'));
    const zhTw = JSON.parse(fs.readFileSync(path.join(REPO_ROOT, 'src/locales/zh-tw.json'), 'utf8'));
    assert.equal(zhCn['Preparing context & world info…'], '正在整理上下文与世界书…');
    assert.equal(zhTw['Preparing context & world info…'], '正在整理上下文與世界書…');
});

function createCompiledContextTurnHarness(t, {
    initialChatRef = { kind: 'character', characterId: 'char-a', fileName: 'chat-a' },
    initialRevision = 5,
    initialMetadata = {},
    initialGlobalVariables = {},
    initialSettingsRevision = 10,
} = {}) {
    t.after(() => {
        clearActiveChatRevision();
    });

    const scriptSource = fs.readFileSync(path.join(REPO_ROOT, 'src/script.js'), 'utf8');

    const ownershipStartMarker = 'let activeForegroundGenerationToken = 0;';
    const ownershipEndMarker = '//css';
    const ownershipStart = scriptSource.indexOf(ownershipStartMarker);
    assert.ok(ownershipStart >= 0, `Missing marker in src/script.js: ${ownershipStartMarker}`);
    const ownershipEnd = scriptSource.indexOf(ownershipEndMarker, ownershipStart);
    assert.ok(ownershipEnd > ownershipStart, `Missing end marker in src/script.js: ${ownershipEndMarker}`);
    const ownershipBlock = scriptSource.slice(ownershipStart, ownershipEnd);

    const errorCleanupStartMarker = 'function cleanupGenerationAfterUnhandledError(';
    const errorCleanupEndMarker = '/** @param {boolean} dryRun */';
    const errorCleanupStart = scriptSource.indexOf(errorCleanupStartMarker);
    assert.ok(errorCleanupStart >= 0, `Missing marker in src/script.js: ${errorCleanupStartMarker}`);
    const errorCleanupEnd = scriptSource.indexOf(errorCleanupEndMarker, errorCleanupStart);
    assert.ok(errorCleanupEnd > errorCleanupStart, `Missing end marker in src/script.js: ${errorCleanupEndMarker}`);
    const errorCleanupBlock = scriptSource.slice(errorCleanupStart, errorCleanupEnd);

    const unblockStartMarker = 'function unblockGeneration(type) {';
    const unblockEndMarker = 'export function getNextMessageId(type)';
    const unblockStart = scriptSource.indexOf(unblockStartMarker);
    assert.ok(unblockStart >= 0, `Missing marker in src/script.js: ${unblockStartMarker}`);
    const unblockEnd = scriptSource.indexOf(unblockEndMarker, unblockStart);
    assert.ok(unblockEnd > unblockStart, `Missing end marker in src/script.js: ${unblockEndMarker}`);
    const unblockBlock = scriptSource.slice(unblockStart, unblockEnd);

    const indicatorStartMarker = 'const CONTEXT_COMPILE_STATUS_KEY =';
    const indicatorEndMarker = 'async function maybeSubmitAgentGuidanceFromComposer()';
    const indicatorStart = scriptSource.indexOf(indicatorStartMarker);
    assert.ok(indicatorStart >= 0, `Missing marker in src/script.js: ${indicatorStartMarker}`);
    const indicatorEnd = scriptSource.indexOf(indicatorEndMarker, indicatorStart);
    assert.ok(indicatorEnd > indicatorStart, `Missing end marker in src/script.js: ${indicatorEndMarker}`);
    const indicatorBlock = scriptSource.slice(indicatorStart, indicatorEnd).replace(/\bexport\s+/g, '');

    const compileStartMarker = 'const forcedWorldInfoSnapshot = !skipWIAN ? snapshotForcedWorldInfoRefs() : null;';
    const compileEndMarker = 'syncPromptManagerFromProvenance(compiled, { render: !dryRun });';
    const compileStart = scriptSource.indexOf(compileStartMarker);
    assert.ok(compileStart >= 0, `Missing marker in src/script.js: ${compileStartMarker}`);
    const compileEnd = scriptSource.indexOf(compileEndMarker, compileStart);
    assert.ok(compileEnd > compileStart, `Missing end marker in src/script.js: ${compileEndMarker}`);
    const compileBlock = scriptSource.slice(compileStart, compileEnd);

    let nowMs = 0;
    let nextTimerId = 1;
    const pendingTimers = new Map();

    const fakeSetTimeout = (fn, delay = 0) => {
        const id = nextTimerId++;
        const normalizedDelay = Math.max(0, Number(delay) || 0);
        pendingTimers.set(id, { id, fn, runAt: nowMs + normalizedDelay });
        return id;
    };

    const fakeClearTimeout = (id) => {
        pendingTimers.delete(id);
    };

    const advanceTimers = (ms) => {
        nowMs += ms;
        while (true) {
            let next = null;
            for (const timer of pendingTimers.values()) {
                if (timer.runAt <= nowMs && (!next || timer.runAt < next.runAt || (timer.runAt === next.runAt && timer.id < next.id))) {
                    next = timer;
                }
            }
            if (!next) {
                break;
            }
            pendingTimers.delete(next.id);
            next.fn();
        }
    };

    const statusElement = { dataset: {}, textContent: '' };
    const documentStub = {
        body: { dataset: {} },
        getElementById(id) {
            return id === 'chat_generation_status' ? statusElement : null;
        },
    };

    const jQueryStub = () => ({
        val: () => '',
        attr: () => {},
    });

    const loaderShows = [];
    const loaderHandles = [];
    const loaderStub = {
        ToastMode: {
            NONE: 'none',
            STATIC: 'static',
            STOPPABLE: 'stoppable',
        },
        show(options) {
            loaderShows.push({ ...options });
            const handle = {
                options: { ...options },
                hideCount: 0,
                hide() {
                    this.hideCount += 1;
                    return Promise.resolve();
                },
            };
            loaderHandles.push(handle);
            return handle;
        },
    };

    const listenersByEvent = new Map();
    const emittedEvents = [];
    const eventSourceStub = {
        on(event, fn) {
            if (!listenersByEvent.has(event)) listenersByEvent.set(event, new Set());
            listenersByEvent.get(event).add(fn);
        },
        removeListener(event, fn) {
            listenersByEvent.get(event)?.delete(fn);
        },
        async emit(event, ...args) {
            emittedEvents.push({ event, args });
            for (const fn of Array.from(listenersByEvent.get(event) ?? [])) {
                await fn(...args);
            }
        },
    };

    const eventTypesStub = {
        GENERATION_STOPPED: 'generation_stopped',
        CHAT_CHANGED: 'chat_id_changed',
        WORLDINFO_SCAN_DONE: 'worldinfo_scan_done',
        WORLD_INFO_ACTIVATED: 'world_info_activated',
    };

    // Versioned forced WorldInfo queue mirroring src/scripts/world-info.js.
    let forcedWiSeq = 0;
    const forcedWiMap = new Map();
    const queueForcedWorldInfoRef = (world, uid) => {
        const key = `${world}\0${String(uid)}`;
        forcedWiMap.set(key, { world, uid: String(uid), version: ++forcedWiSeq });
    };
    const snapshotForcedWorldInfoRefs = () => {
        const refs = [];
        const versions = new Map();
        for (const [key, entry] of forcedWiMap.entries()) {
            refs.push({ world: entry.world, uid: entry.uid });
            versions.set(key, entry.version);
        }
        return { refs, versions };
    };
    const acknowledgeForcedWorldInfoRefs = (snapshot) => {
        if (!(snapshot?.versions instanceof Map)) return;
        for (const [key, version] of snapshot.versions.entries()) {
            if (forcedWiMap.get(key)?.version === version) {
                forcedWiMap.delete(key);
            }
        }
    };
    const peekForcedWorldInfoRefs = () => Array.from(forcedWiMap.values(), ({ world, uid }) => ({ world, uid }));

    // Global variables + settings revision CAS tracker mirroring variable-projection.js semantics.
    let globalVariablesMutationEpoch = 1;
    let settingsRevision = initialSettingsRevision;
    let globalVariables = structuredClone(initialGlobalVariables);
    const globalWriteCalls = [];
    const reconcileNativeGlobalVariablesWrite = ({
        preIpcGlobalEpoch,
        preIpcGlobalVars,
        nextGlobalVariables,
        settingsRevisionTransition,
    }) => {
        globalWriteCalls.push({
            preIpcGlobalEpoch,
            preIpcGlobalVars: structuredClone(preIpcGlobalVars),
            nextGlobalVariables: structuredClone(nextGlobalVariables),
            settingsRevisionTransition: structuredClone(settingsRevisionTransition),
        });
        if (settingsRevisionTransition) {
            if (settingsRevisionTransition.fromRevision !== settingsRevision) {
                return { applied: false };
            }
            settingsRevision = settingsRevisionTransition.toRevision;
            if (nextGlobalVariables && typeof nextGlobalVariables === 'object' && !Array.isArray(nextGlobalVariables)) {
                globalVariables = structuredClone(nextGlobalVariables);
                globalVariablesMutationEpoch += 1;
            }
            return { applied: true };
        }
        if (nextGlobalVariables && globalVariablesMutationEpoch === preIpcGlobalEpoch) {
            globalVariables = structuredClone(nextGlobalVariables);
            globalVariablesMutationEpoch += 1;
        }
        return { applied: true };
    };

    const setProjectedChatStateId = (meta, stateId) => {
        if (!meta || typeof meta !== 'object') return;
        if (stateId) {
            meta.extensions ??= {};
            meta.extensions.tauritavern = {
                ...meta.extensions.tauritavern,
                projectedStateId: stateId,
            };
        } else if (meta.extensions?.tauritavern) {
            delete meta.extensions.tauritavern.projectedStateId;
        }
    };

    const projectTimedWorldInfoToMetadata = (meta, timedWorldInfo) => {
        if (!meta || typeof meta !== 'object') return;
        delete meta.timedWorldInfo;
        const sticky = timedWorldInfo?.sticky && typeof timedWorldInfo.sticky === 'object' ? timedWorldInfo.sticky : {};
        const cooldown = timedWorldInfo?.cooldown && typeof timedWorldInfo.cooldown === 'object' ? timedWorldInfo.cooldown : {};
        if (Object.keys(sticky).length === 0 && Object.keys(cooldown).length === 0) {
            delete meta.timed_world_info;
        } else {
            meta.timed_world_info = {
                sticky: structuredClone(sticky),
                cooldown: structuredClone(cooldown),
            };
        }
    };

    const isSameChatRef = (a, b) => Boolean(
        a && b
        && a.kind === b.kind
        && a.characterId === b.characterId
        && a.fileName === b.fileName
        && a.chatId === b.chatId,
    );

    const bindRevision = (target, rev) => {
        const payload = [{ mes: 'seed' }];
        attachPayloadRevision(payload, target, rev);
        acceptActiveChatRevision(target, payload);
    };
    bindRevision(initialChatRef, initialRevision);

    let compileInvokeHandler = async () => ({ messages: [], worldInfoActivation: [] });
    const compileInvocations = [];
    const writerLaunches = [];
    const unblockCalls = [];

    const sandbox = {
        console,
        Set,
        Map,
        Array,
        Object,
        Math,
        Number,
        String,
        Boolean,
        JSON,
        Promise,
        AbortController,
        structuredClone,
        setTimeout: fakeSetTimeout,
        clearTimeout: fakeClearTimeout,
        document: documentStub,
        $: jQueryStub,
        loader: loaderStub,
        eventSource: eventSourceStub,
        event_types: eventTypesStub,
        canSubmitAgentGuidance: () => false,
        getAgentGuidanceComposerText: () => '',
        translate: (key) => key,
        snapshotForcedWorldInfoRefs,
        acknowledgeForcedWorldInfoRefs,
        reconcileNativeGlobalVariablesWrite,
        advanceActiveChatRevision,
        setProjectedChatStateId,
        projectTimedWorldInfoToMetadata,
        isSameChatRef,
        getEnabledPresetToolDefinitions: () => [],
        createToolData: async () => ({ tools: [] }),
        getTokenCountAsync: async () => 0,
        getMaxContextTokens: () => 4096,
        getMaxResponseTokens: () => 512,
        isPromptTemplateDelegatedToThirdParty: () => false,
        isImageInliningSupported: () => false,
        substituteParams: (v) => v,
        oai_settings: {},
        power_user: { persona_description_position: 0, persona_description: '', reasoning: {} },
        persona_description_positions: { IN_PROMPT: 1 },
        name1: 'User',
        selected_group: null,
        __invokeCompile: (command, payload) => {
            compileInvocations.push({ command, payload });
            return compileInvokeHandler(command, payload);
        },
        __onWriterLaunch: (info) => {
            writerLaunches.push(info);
        },
        __onUnblock: (type) => {
            unblockCalls.push(type);
        },
        __getGlobalEpoch: () => globalVariablesMutationEpoch,
        __snapshotGlobals: () => structuredClone(globalVariables),
        __initialChatRef: structuredClone(initialChatRef),
        __initialMetadata: structuredClone(initialMetadata),
        shouldUnblockGenerationAfterUnhandledError,
    };

    vm.runInNewContext(
        `${ownershipBlock}
${indicatorBlock}
${errorCleanupBlock}

let activeChatSessionEpoch = 1;
let chatStateMutationEpoch = 1;
let nativeGenerationTurnSeq = 0;
let abortController = new AbortController();
let activeChatRef = __initialChatRef;
let chat = [{ mes: 'hello' }];
let chat_metadata = __initialMetadata;
let is_send_press = false;
let is_group_generating = false;
let streamingProcessor = null;
const syncAppliedReconciler = { notifyGenerationStateChanged() {} };

function setGenerationProgress() {}
function flushEphemeralStoppingStrings() {}
function flushWIInjections() {}

function bumpChatStateMutationEpoch() {
    chatStateMutationEpoch += 1;
}

function safeSnapshotVariablesJson() {
    try {
        return JSON.stringify(chat_metadata?.variables ?? null);
    } catch {
        return null;
    }
}

function tryGetActiveChatRef() {
    return activeChatRef;
}

function isSameActiveChatSession(guard) {
    if (!guard) return false;
    if (activeChatSessionEpoch !== guard.sessionEpoch || chat !== guard.chatArray) {
        return false;
    }
    const liveRef = tryGetActiveChatRef();
    if (guard.chatRef === null) {
        return liveRef === null;
    }
    return isSameChatRef(liveRef, guard.chatRef);
}

let __activeUnblockType = null;
function activateSendButtons() {
    __onUnblock(__activeUnblockType);
    is_send_press = false;
    delete document.body.dataset.generating;
    syncChatInputState();
}

${unblockBlock}

const __realUnblockGeneration = unblockGeneration;
unblockGeneration = (type) => {
    __activeUnblockType = type;
    try {
        return __realUnblockGeneration(type);
    } finally {
        __activeUnblockType = null;
    }
};

function invoke(command, payload) {
    return __invokeCompile(command, payload);
}

async function runCompileTurn({
    type = 'normal',
    dryRun = false,
    skipWIAN = false,
    quietToolRequest = null,
    signal = undefined,
    stableChatId = 'stable-a',
    finishWithUnblock = false,
} = {}) {
    const generationSessionGuard = {
        sessionEpoch: activeChatSessionEpoch,
        stateMutationEpoch: chatStateMutationEpoch,
        chatRef: activeChatRef,
        chatArray: chat,
    };
    const foregroundTurnToken = (!dryRun && type !== 'quiet')
        ? ++activeForegroundGenerationToken
        : null;
    if (foregroundTurnToken !== null) {
        liveForegroundGenerationTokens.add(foregroundTurnToken);
    }
    try {
        if (!(abortController && signal)) {
            abortController = new AbortController();
        }
        const turnAbortController = abortController;
        const generationAbortSignal = {
            get aborted() {
                return Boolean(turnAbortController?.signal?.aborted || signal?.aborted);
            },
        };
        if (!dryRun) {
            is_send_press = true;
            document.body.dataset.generating = 'true';
            syncChatInputState();
        }

        const chatRef = activeChatRef;
        const preCompileMutationEpoch = chatStateMutationEpoch;
        const preCompileVariablesJson = safeSnapshotVariablesJson();
        const preCompileGlobalEpoch = __getGlobalEpoch();
        const preCompileGlobalVarsSnapshot = __snapshotGlobals();
        const frozenActiveCharacterId = chatRef?.characterId ?? null;
        const frozenActiveCharacterName = 'Alice';
        const frozenPresetName = 'Default';
        const activeCharacterId = frozenActiveCharacterId;
        const activeCharacterName = null;
        const activeGroupObj = null;
        const activeGroupGenerationMode = null;
        const groupMemberNames = [];
        const groupMemberCharacterIds = [];
        const authoritativeGlobalWorldBooks = [];
        const extensionPrompts = [];
        const inlineMessages = null;
        const inlineHeaderMeta = null;
        const canAdvertiseToolCalls = false;
        const legacyMcpToolRound = null;
        const quietImage = null;
        const quiet_prompt = null;
        const stripOldToolCalls = false;
        const promptBias = '';
        const isUserPromptBias = false;
        let worldInfoString = '';
        let compiledTurnState = null;

        ${compileBlock}

        __onWriterLaunch({ type, dryRun, compiled, worldInfoString, compiledTurnState });
        if (!dryRun && (type === 'quiet' || finishWithUnblock)) {
            unblockGeneration(type);
        }
        return { launchedWriter: true, compiled, compiledTurnState };
    } catch (error) {
        cleanupGenerationAfterUnhandledError(type, dryRun, foregroundTurnToken);
        throw error;
    } finally {
        if (foregroundTurnToken !== null) {
            liveForegroundGenerationTokens.delete(foregroundTurnToken);
        }
    }
}

this.__harness = {
    CONTEXT_COMPILE_INDICATOR_DELAY_MS,
    startContextCompileIndicator,
    syncChatInputState,
    runCompileTurn,
    stopGeneration() {
        if (abortController) {
            abortController.abort('Clicked stop button');
        }
        eventSource.emit(event_types.GENERATION_STOPPED);
    },
    switchChat(nextRef, nextMetadata = {}) {
        activeChatSessionEpoch += 1;
        activeChatRef = nextRef;
        chat = [{ mes: 'switched' }];
        chat_metadata = nextMetadata;
        eventSource.emit(event_types.CHAT_CHANGED);
    },
    getChatMetadata: () => chat_metadata,
    getChatStateMutationEpoch: () => chatStateMutationEpoch,
    getActiveIndicatorCount: () => activeContextCompileIndicators,
    getIsSendPress: () => is_send_press,
    getAbortController: () => abortController,
    getActiveForegroundGenerationToken: () => activeForegroundGenerationToken,
    getLiveForegroundGenerationCount: () => liveForegroundGenerationTokens.size,
};`,
        sandbox,
    );

    const totalEventListeners = () => {
        let count = 0;
        for (const set of listenersByEvent.values()) {
            count += set.size;
        }
        return count;
    };

    return {
        ...sandbox.__harness,
        setCompileInvokeHandler(fn) {
            compileInvokeHandler = fn;
        },
        switchChatWithRevision(nextRef, { revision, metadata = {} }) {
            bindRevision(nextRef, revision);
            sandbox.__harness.switchChat(nextRef, metadata);
        },
        queueForcedWorldInfoRef,
        peekForcedWorldInfoRefs,
        getGlobalVariables: () => structuredClone(globalVariables),
        getSettingsRevision: () => settingsRevision,
        globalWriteCalls,
        compileInvocations,
        writerLaunches,
        unblockCalls,
        emittedEvents,
        documentStub,
        statusElement,
        loaderShows,
        loaderHandles,
        pendingTimers,
        totalEventListeners,
        advanceTimers,
    };
}

test('P1-01: stop during compile_chat_context suppresses Writer and indicator leaks while syncing committed revision, variables, timed WI, and globals on the same chat', async (t) => {
    const chatRefA = { kind: 'character', characterId: 'char-a', fileName: 'chat-a' };
    const h = createCompiledContextTurnHarness(t, {
        initialChatRef: chatRefA,
        initialRevision: 5,
        initialMetadata: {
            variables: { hp: 100 },
            extensions: { tauritavern: { projectedStateId: 'st-0' } },
        },
        initialGlobalVariables: { worldClock: 1 },
        initialSettingsRevision: 10,
    });
    h.queueForcedWorldInfoRef('Lore', '1');

    const compileEntered = Promise.withResolvers();
    const compileGate = Promise.withResolvers();
    h.setCompileInvokeHandler(async () => {
        compileEntered.resolve();
        return compileGate.promise;
    });

    const turnPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
    await compileEntered.promise;

    // Indicator surfaces after debounce while compile is in flight.
    h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
    assert.equal(h.loaderShows.length, 1);
    assert.equal(h.getActiveIndicatorCount(), 1);
    assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

    // User clicks Stop while Rust compile_chat_context is still executing.
    h.stopGeneration();
    assert.equal(h.loaderHandles[0].hideCount, 1);
    assert.equal(h.getActiveIndicatorCount(), 0);
    assert.equal(h.pendingTimers.size, 0);
    assert.equal(h.totalEventListeners(), 0);

    // Rust already committed state/scopes before returning the compiled result.
    compileGate.resolve({
        messages: [{ role: 'user', content: 'hi' }],
        worldInfoActivation: [{ world: 'Lore', uid: '1', content: 'Ancient lore' }],
        chatRevision: 6,
        stateChanged: true,
        effectiveStateId: 'st-1',
        nextVariables: { hp: 85 },
        nextGlobalVariables: { worldClock: 2 },
        settingsRevisionTransition: { fromRevision: 10, toRevision: 11 },
        nextSceneWorkingSet: {
            timedWorldInfo: {
                sticky: { 'Lore#1': { start: 1, end: 4 } },
                cooldown: {},
            },
        },
    });
    await turnPromise;

    // (a) No Writer request and no foreground WorldInfo UI activation events.
    assert.equal(h.writerLaunches.length, 0);
    assert.equal(h.emittedEvents.filter(e => e.event === 'worldinfo_scan_done').length, 0);
    assert.equal(h.emittedEvents.filter(e => e.event === 'world_info_activated').length, 0);

    // (b) No leaked loader, timer, listener, or generating status.
    assert.equal(h.loaderHandles[0].hideCount, 1);
    assert.equal(h.getActiveIndicatorCount(), 0);
    assert.equal(h.pendingTimers.size, 0);
    assert.equal(h.totalEventListeners(), 0);
    assert.deepEqual(h.unblockCalls, ['normal']);
    assert.equal(h.documentStub.body.dataset.generating, undefined);
    assert.equal(h.statusElement.dataset.i18n, 'Ready');

    // (c) Committed Rust state IS synced onto Chat A and app-global state.
    assert.equal(getActiveChatRevision(chatRefA), 6);
    assert.equal(h.globalWriteCalls.length, 1);
    assert.deepEqual(h.getGlobalVariables(), { worldClock: 2 });
    assert.equal(h.getSettingsRevision(), 11);
    assert.deepEqual(h.getChatMetadata().variables, { hp: 85 });
    assert.equal(h.getChatMetadata().extensions?.tauritavern?.projectedStateId, 'st-1');
    assert.deepEqual(h.getChatMetadata().timed_world_info, {
        sticky: { 'Lore#1': { start: 1, end: 4 } },
        cooldown: {},
    });
    assert.deepEqual(h.peekForcedWorldInfoRefs(), []);
});

test('P1-01: chat switched mid-compile protects new chat revision and metadata while safely reconciling app-global writes', async (t) => {
    const chatRefA = { kind: 'character', characterId: 'char-a', fileName: 'chat-a' };
    const chatRefB = { kind: 'character', characterId: 'char-b', fileName: 'chat-b' };

    for (const clickStop of [true, false]) {
        const h = createCompiledContextTurnHarness(t, {
            initialChatRef: chatRefA,
            initialRevision: 5,
            initialMetadata: {
                variables: { hp: 100 },
                extensions: { tauritavern: { projectedStateId: 'st-A0' } },
            },
            initialGlobalVariables: { worldClock: 10 },
            initialSettingsRevision: 20,
        });
        h.queueForcedWorldInfoRef('LoreA', '1');

        const compileEntered = Promise.withResolvers();
        const compileGate = Promise.withResolvers();
        h.setCompileInvokeHandler(async () => {
            compileEntered.resolve();
            return compileGate.promise;
        });

        const turnPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
        await compileEntered.promise;
        h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
        assert.equal(h.loaderShows.length, 1);

        // User switches from Chat A to Chat B mid-compile and queues a Chat B forced WI ref.
        const chatBMeta = {
            variables: { gold: 500 },
            extensions: { tauritavern: { projectedStateId: 'st-B0' } },
            timed_world_info: {
                sticky: { 'LoreB#9': { start: 2, end: 6 } },
                cooldown: {},
            },
        };
        h.switchChatWithRevision(chatRefB, { revision: 20, metadata: chatBMeta });
        h.queueForcedWorldInfoRef('LoreB', '2');
        if (clickStop) {
            h.stopGeneration();
        }

        // Indicator cleared immediately on chat switch.
        assert.equal(h.loaderHandles[0].hideCount, 1);
        assert.equal(h.getActiveIndicatorCount(), 0);
        assert.equal(h.totalEventListeners(), 0);

        // Old Chat A compile resolves with Chat A committed state + app-global write.
        compileGate.resolve({
            messages: [{ role: 'user', content: 'from A' }],
            worldInfoActivation: [{ world: 'LoreA', uid: '1', content: 'A lore' }],
            chatRevision: 6,
            stateChanged: true,
            effectiveStateId: 'st-A1',
            nextVariables: { hp: 42 },
            nextGlobalVariables: { worldClock: 11 },
            settingsRevisionTransition: { fromRevision: 20, toRevision: 21 },
            nextSceneWorkingSet: {
                timedWorldInfo: {
                    sticky: { 'LoreA#1': { start: 1, end: 3 } },
                    cooldown: {},
                },
            },
        });
        await turnPromise;

        // No Writer launch, no WI events, clean unblock.
        assert.equal(h.writerLaunches.length, 0, `clickStop=${clickStop}: must not launch Writer`);
        assert.equal(h.emittedEvents.filter(e => e.event === 'worldinfo_scan_done').length, 0);
        assert.equal(h.emittedEvents.filter(e => e.event === 'world_info_activated').length, 0);
        assert.equal(h.getActiveIndicatorCount(), 0);
        assert.equal(h.statusElement.dataset.i18n, 'Ready');

        // App-global variables and settings revision reconciled safely.
        assert.equal(h.globalWriteCalls.length, 1);
        assert.deepEqual(h.getGlobalVariables(), { worldClock: 11 });
        assert.equal(h.getSettingsRevision(), 21);

        // Old Chat A forced ref acked, new Chat B forced ref preserved.
        assert.deepEqual(h.peekForcedWorldInfoRefs(), [{ world: 'LoreB', uid: '2' }]);

        // Chat B's chat-scoped revision and metadata remain completely untouched.
        assert.equal(getActiveChatRevision(chatRefB), 20);
        assert.deepEqual(h.getChatMetadata().variables, { gold: 500 });
        assert.equal(h.getChatMetadata().extensions?.tauritavern?.projectedStateId, 'st-B0');
        assert.deepEqual(h.getChatMetadata().timed_world_info, {
            sticky: { 'LoreB#9': { start: 2, end: 6 } },
            cooldown: {},
        });
    }
});

test('P2: overlapping compile indicators keep preparing status until newest disposes, and chat switch within debounce never flashes loader', () => {
    const h = createContextCompileIndicatorHarness();
    h.documentStub.body.dataset.generating = 'true';
    h.syncChatInputState();

    // 1. Overlapping indicators: old disposes while newer remains active.
    {
        const oldController = new AbortController();
        const newController = new AbortController();

        const oldIndicator = h.startContextCompileIndicator({
            dryRun: false,
            type: 'normal',
            abortSignals: [oldController.signal],
        });
        h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
        assert.equal(h.loaderShows.length, 1);
        assert.equal(h.getActiveCount(), 1);
        assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

        const newIndicator = h.startContextCompileIndicator({
            dryRun: false,
            type: 'normal',
            abortSignals: [newController.signal],
        });
        h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
        assert.equal(h.loaderShows.length, 2);
        assert.equal(h.getActiveCount(), 2);
        assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

        // Disposing the older indicator keeps preparing status active for the newer one.
        oldIndicator.dispose();
        assert.equal(h.loaderHandles[0].hideCount, 1);
        assert.equal(h.loaderHandles[1].hideCount, 0);
        assert.equal(h.getActiveCount(), 1);
        assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

        h.syncChatInputState();
        assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

        // Disposing the newer indicator restores Generating… cleanly with zero leaks.
        newIndicator.dispose();
        assert.equal(h.loaderHandles[1].hideCount, 1);
        assert.equal(h.getActiveCount(), 0);
        assert.equal(h.pendingTimers.size, 0);
        assert.equal(h.totalEventListeners(), 0);
        assert.equal(h.statusElement.dataset.i18n, 'Generating…');
    }

    // 2. Chat switch within 380ms debounce window cancels pending timer so loader never flashes.
    {
        const beforeShows = h.loaderShows.length;
        const indicator = h.startContextCompileIndicator({
            dryRun: false,
            type: 'normal',
            abortSignals: [new AbortController().signal],
        });
        h.advanceTimers(150);
        assert.equal(h.loaderShows.length, beforeShows);

        h.eventSourceStub.emit(h.eventTypesStub.CHAT_CHANGED);
        assert.equal(h.pendingTimers.size, 0);
        assert.equal(h.totalEventListeners(), 0);

        h.advanceTimers(2000);
        assert.equal(h.loaderShows.length, beforeShows);
        assert.equal(h.getActiveCount(), 0);
        assert.equal(h.statusElement.dataset.i18n, 'Generating…');
        indicator.dispose();
    }
});

test('P2: stale compile settling after a newer generation on the same chat does not clobber newer chat projection or active UI', async (t) => {
    const chatRefA = { kind: 'character', characterId: 'char-a', fileName: 'chat-a' };

    // 1. Newer generation settles first; late stale compile must not regress revision, clobber projection, or unblock UI.
    {
        const h = createCompiledContextTurnHarness(t, {
            initialChatRef: chatRefA,
            initialRevision: 5,
            initialMetadata: {
                variables: { hp: 100 },
                extensions: { tauritavern: { projectedStateId: 'st-0' } },
            },
        });

        const gates = [Promise.withResolvers(), Promise.withResolvers()];
        const entered = [Promise.withResolvers(), Promise.withResolvers()];
        let callIndex = 0;
        h.setCompileInvokeHandler(async () => {
            const idx = callIndex++;
            entered[idx].resolve();
            return gates[idx].promise;
        });

        const staleTurnPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
        await entered[0].promise;

        // Stop Turn #1, then start newer Turn #2 on the same chat.
        h.stopGeneration();
        const newerTurnPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
        await entered[1].promise;

        // Newer Turn #2 resolves first with rev 7 and newer chat state.
        gates[1].resolve({
            messages: [{ role: 'user', content: 'turn 2' }],
            worldInfoActivation: [{ world: 'Lore', uid: '2', content: 'Newer lore' }],
            chatRevision: 7,
            stateChanged: true,
            effectiveStateId: 'st-2',
            nextVariables: { hp: 70 },
            nextSceneWorkingSet: {
                timedWorldInfo: {
                    sticky: { 'Lore#2': { start: 2, end: 6 } },
                    cooldown: {},
                },
            },
        });
        await newerTurnPromise;

        assert.equal(h.writerLaunches.length, 1);
        assert.equal(getActiveChatRevision(chatRefA), 7);
        assert.deepEqual(h.getChatMetadata().variables, { hp: 70 });
        assert.equal(h.getChatMetadata().extensions?.tauritavern?.projectedStateId, 'st-2');

        // Stale Turn #1 settles late with older rev 6 and stale variables/stateId/timedWI.
        gates[0].resolve({
            messages: [{ role: 'user', content: 'turn 1' }],
            worldInfoActivation: [{ world: 'Lore', uid: '1', content: 'Stale lore' }],
            chatRevision: 6,
            stateChanged: true,
            effectiveStateId: 'st-1',
            nextVariables: { hp: 90 },
            nextSceneWorkingSet: {
                timedWorldInfo: {
                    sticky: { 'Lore#1': { start: 1, end: 3 } },
                    cooldown: {},
                },
            },
        });
        await staleTurnPromise;

        // Stale Turn #1 must not launch Writer, unblock newer Turn #2, regress revision, or clobber metadata.
        assert.equal(h.writerLaunches.length, 1);
        assert.deepEqual(h.unblockCalls, []);
        assert.equal(h.documentStub.body.dataset.generating, 'true');
        assert.equal(getActiveChatRevision(chatRefA), 7);
        assert.deepEqual(h.getChatMetadata().variables, { hp: 70 });
        assert.equal(h.getChatMetadata().extensions?.tauritavern?.projectedStateId, 'st-2');
        assert.deepEqual(h.getChatMetadata().timed_world_info, {
            sticky: { 'Lore#2': { start: 2, end: 6 } },
            cooldown: {},
        });
    }

    // 2. Stale Turn #1 settles WHILE newer Turn #2 is still compiling: must not poison Turn #2's freshness or unblock UI.
    {
        const h = createCompiledContextTurnHarness(t, {
            initialChatRef: chatRefA,
            initialRevision: 5,
            initialMetadata: {
                variables: { hp: 100 },
                extensions: { tauritavern: { projectedStateId: 'st-0' } },
            },
        });

        const gates = [Promise.withResolvers(), Promise.withResolvers()];
        const entered = [Promise.withResolvers(), Promise.withResolvers()];
        let callIndex = 0;
        h.setCompileInvokeHandler(async () => {
            const idx = callIndex++;
            entered[idx].resolve();
            return gates[idx].promise;
        });

        const staleTurnPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
        await entered[0].promise;
        h.stopGeneration();

        const newerTurnPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
        await entered[1].promise;

        // Stale Turn #1 resolves while Turn #2 is still in flight.
        gates[0].resolve({
            messages: [{ role: 'user', content: 'turn 1' }],
            worldInfoActivation: [],
            chatRevision: 6,
            stateChanged: true,
            effectiveStateId: 'st-1',
            nextVariables: { hp: 90 },
            nextSceneWorkingSet: {
                timedWorldInfo: { sticky: { 'Lore#1': { start: 1, end: 2 } }, cooldown: {} },
            },
        });
        await staleTurnPromise;

        assert.equal(h.writerLaunches.length, 0);
        assert.deepEqual(h.unblockCalls, []);
        assert.equal(h.documentStub.body.dataset.generating, 'true');
        assert.equal(getActiveChatRevision(chatRefA), 6);
        assert.deepEqual(h.getChatMetadata().variables, { hp: 100 });
        assert.equal(h.getChatMetadata().extensions?.tauritavern?.projectedStateId, 'st-0');

        // Newer Turn #2 then settles and cleanly projects its state without freshness poisoning.
        gates[1].resolve({
            messages: [{ role: 'user', content: 'turn 2' }],
            worldInfoActivation: [],
            chatRevision: 8,
            stateChanged: true,
            effectiveStateId: 'st-3',
            nextVariables: { hp: 55 },
            nextSceneWorkingSet: {
                timedWorldInfo: { sticky: { 'Lore#3': { start: 2, end: 5 } }, cooldown: {} },
            },
        });
        await newerTurnPromise;

        assert.equal(h.writerLaunches.length, 1);
        assert.equal(getActiveChatRevision(chatRefA), 8);
        assert.deepEqual(h.getChatMetadata().variables, { hp: 55 });
        assert.equal(h.getChatMetadata().extensions?.tauritavern?.projectedStateId, 'st-3');
        assert.deepEqual(h.getChatMetadata().timed_world_info, {
            sticky: { 'Lore#3': { start: 2, end: 5 } },
            cooldown: {},
        });
    }
});

test('R2 P1: concurrent quiet call replacing abortController does not supersede in-flight foreground compile or drop its committed projection', async (t) => {
    const chatRefA = { kind: 'character', characterId: 'char-a', fileName: 'chat-a' };
    const h = createCompiledContextTurnHarness(t, {
        initialChatRef: chatRefA,
        initialRevision: 5,
        initialMetadata: {
            variables: { hp: 100 },
            extensions: { tauritavern: { projectedStateId: 'st-0' } },
        },
    });

    const fgEntered = Promise.withResolvers();
    const fgGate = Promise.withResolvers();
    const quietEntered = Promise.withResolvers();
    const quietGate = Promise.withResolvers();
    h.setCompileInvokeHandler(async (_cmd, { dto }) => {
        if (dto.generationType === 'quiet') {
            quietEntered.resolve();
            return quietGate.promise;
        }
        fgEntered.resolve();
        return fgGate.promise;
    });

    const fgPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
    await fgEntered.promise;
    const fgAbortController = h.getAbortController();
    const tokenBeforeQuiet = h.getActiveForegroundGenerationToken();

    // Concurrent quiet prompt without signal replaces module-level abortController (e.g. generateQuietPrompt).
    const quietPromise = h.runCompileTurn({ type: 'quiet', dryRun: false, stableChatId: 'stable-a' });
    await quietEntered.promise;
    assert.notEqual(h.getAbortController(), fgAbortController, 'quiet call without signal replaces module abortController');
    assert.equal(h.getActiveForegroundGenerationToken(), tokenBeforeQuiet, 'quiet call must not advance foreground turn token');

    quietGate.resolve({
        messages: [{ role: 'user', content: 'quiet' }],
        worldInfoActivation: [],
        stateChanged: false,
    });
    await quietPromise;

    // Foreground turn resolves with committed state and must NOT treat itself as superseded.
    fgGate.resolve({
        messages: [{ role: 'user', content: 'foreground' }],
        worldInfoActivation: [{ world: 'Lore', uid: '1', content: 'Active lore' }],
        chatRevision: 6,
        stateChanged: true,
        effectiveStateId: 'st-1',
        nextVariables: { hp: 80 },
        nextSceneWorkingSet: {
            timedWorldInfo: {
                sticky: { 'Lore#1': { start: 1, end: 4 } },
                cooldown: {},
            },
        },
    });
    await fgPromise;

    const fgWriterLaunches = h.writerLaunches.filter(entry => entry.type === 'normal' && !entry.dryRun);
    assert.equal(fgWriterLaunches.length, 1);
    assert.equal(getActiveChatRevision(chatRefA), 6);
    assert.deepEqual(h.getChatMetadata().variables, { hp: 80 });
    assert.equal(h.getChatMetadata().extensions?.tauritavern?.projectedStateId, 'st-1');
    assert.deepEqual(h.getChatMetadata().timed_world_info, {
        sticky: { 'Lore#1': { start: 1, end: 4 } },
        cooldown: {},
    });
});

test('R2 P1: concurrent dryRun call replacing abortController does not supersede in-flight foreground compile or drop its committed projection', async (t) => {
    const chatRefA = { kind: 'character', characterId: 'char-a', fileName: 'chat-a' };
    const h = createCompiledContextTurnHarness(t, {
        initialChatRef: chatRefA,
        initialRevision: 5,
        initialMetadata: {
            variables: { hp: 100 },
            extensions: { tauritavern: { projectedStateId: 'st-0' } },
        },
    });

    const fgEntered = Promise.withResolvers();
    const fgGate = Promise.withResolvers();
    const dryRunEntered = Promise.withResolvers();
    const dryRunGate = Promise.withResolvers();
    h.setCompileInvokeHandler(async (_cmd, { dto }) => {
        if (dto.readOnlyPreview) {
            dryRunEntered.resolve();
            return dryRunGate.promise;
        }
        fgEntered.resolve();
        return fgGate.promise;
    });

    const fgPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
    await fgEntered.promise;
    const fgAbortController = h.getAbortController();
    const tokenBeforeDryRun = h.getActiveForegroundGenerationToken();

    // Concurrent dryRun without signal replaces module-level abortController.
    const dryRunPromise = h.runCompileTurn({ type: 'normal', dryRun: true, stableChatId: 'stable-a' });
    await dryRunEntered.promise;
    assert.notEqual(h.getAbortController(), fgAbortController, 'dryRun without signal replaces module abortController');
    assert.equal(h.getActiveForegroundGenerationToken(), tokenBeforeDryRun, 'dryRun must not advance foreground turn token');

    dryRunGate.resolve({
        messages: [{ role: 'user', content: 'preview' }],
        worldInfoActivation: [],
        stateChanged: false,
    });
    await dryRunPromise;

    // Foreground turn resolves with committed state and syncs cleanly without drift.
    fgGate.resolve({
        messages: [{ role: 'user', content: 'foreground' }],
        worldInfoActivation: [{ world: 'Lore', uid: '2', content: 'Preview-safe lore' }],
        chatRevision: 6,
        stateChanged: true,
        effectiveStateId: 'st-1',
        nextVariables: { hp: 75 },
        nextSceneWorkingSet: {
            timedWorldInfo: {
                sticky: { 'Lore#2': { start: 1, end: 3 } },
                cooldown: {},
            },
        },
    });
    await fgPromise;

    const fgWriterLaunches = h.writerLaunches.filter(entry => entry.type === 'normal' && !entry.dryRun);
    assert.equal(fgWriterLaunches.length, 1);
    assert.equal(getActiveChatRevision(chatRefA), 6);
    assert.deepEqual(h.getChatMetadata().variables, { hp: 75 });
    assert.equal(h.getChatMetadata().extensions?.tauritavern?.projectedStateId, 'st-1');
    assert.deepEqual(h.getChatMetadata().timed_world_info, {
        sticky: { 'Lore#2': { start: 1, end: 3 } },
        cooldown: {},
    });
});

test('R2 P1: superseded foreground turn rejecting late does not unlock newer foreground turn UI, while active turn error still cleans up', async (t) => {
    const chatRefA = { kind: 'character', characterId: 'char-a', fileName: 'chat-a' };
    const h = createCompiledContextTurnHarness(t, {
        initialChatRef: chatRefA,
        initialRevision: 5,
        initialMetadata: { variables: { hp: 100 } },
    });

    const gates = [Promise.withResolvers(), Promise.withResolvers()];
    const entered = [Promise.withResolvers(), Promise.withResolvers()];
    let callIndex = 0;
    h.setCompileInvokeHandler(async () => {
        const idx = callIndex++;
        entered[idx].resolve();
        return gates[idx].promise;
    });

    const oldTurnPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
    await entered[0].promise;
    h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
    assert.equal(h.getActiveIndicatorCount(), 1);
    assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

    // Start newer foreground turn before the old turn rejects.
    const newerTurnPromise = h.runCompileTurn({ type: 'normal', dryRun: false, stableChatId: 'stable-a' });
    await entered[1].promise;
    h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
    assert.equal(h.getActiveIndicatorCount(), 2);
    assert.equal(h.getIsSendPress(), true);
    assert.equal(h.documentStub.body.dataset.generating, 'true');

    // Old superseded foreground turn throws: its error cleanup must NOT unlock newer turn's active UI.
    gates[0].reject(new Error('old compile failed'));
    await assert.rejects(oldTurnPromise, /old compile failed/);

    assert.deepEqual(h.unblockCalls, []);
    assert.equal(h.getIsSendPress(), true);
    assert.equal(h.documentStub.body.dataset.generating, 'true');
    assert.equal(h.getActiveIndicatorCount(), 1);
    assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

    // When the current active foreground turn itself rejects, error cleanup unlocks the UI cleanly.
    gates[1].reject(new Error('active compile failed'));
    await assert.rejects(newerTurnPromise, /active compile failed/);

    assert.deepEqual(h.unblockCalls, ['normal']);
    assert.equal(h.getIsSendPress(), false);
    assert.equal(h.documentStub.body.dataset.generating, undefined);
    assert.equal(h.getActiveIndicatorCount(), 0);
    assert.equal(h.statusElement.dataset.i18n, 'Ready');
    assert.equal(h.getLiveForegroundGenerationCount(), 0);
});

test('R3 P1: concurrent quiet completion and quiet failure during foreground compile_chat_context do not clear foreground send lock or preparing status', async (t) => {
    const chatRefA = { kind: 'character', characterId: 'char-a', fileName: 'chat-a' };
    const h = createCompiledContextTurnHarness(t, {
        initialChatRef: chatRefA,
        initialRevision: 5,
        initialMetadata: { variables: { hp: 100 } },
    });

    const fgEntered = Promise.withResolvers();
    const fgGate = Promise.withResolvers();
    let quietCallCount = 0;
    const quietEntered = [Promise.withResolvers(), Promise.withResolvers(), Promise.withResolvers()];
    const quietGates = [Promise.withResolvers(), Promise.withResolvers(), Promise.withResolvers()];

    h.setCompileInvokeHandler(async (_cmd, { dto }) => {
        if (dto.generationType === 'quiet') {
            const idx = quietCallCount++;
            quietEntered[idx].resolve();
            return quietGates[idx].promise;
        }
        fgEntered.resolve();
        return fgGate.promise;
    });

    // Foreground turn A enters compile_chat_context (no streamingProcessor yet) and surfaces preparing status.
    const fgPromise = h.runCompileTurn({
        type: 'normal',
        dryRun: false,
        stableChatId: 'stable-a',
        finishWithUnblock: true,
    });
    await fgEntered.promise;
    h.advanceTimers(h.CONTEXT_COMPILE_INDICATOR_DELAY_MS);
    assert.equal(h.getLiveForegroundGenerationCount(), 1);
    assert.equal(h.getIsSendPress(), true);
    assert.equal(h.documentStub.body.dataset.generating, 'true');
    assert.equal(h.getActiveIndicatorCount(), 1);
    assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

    // 1. Concurrent quiet turn B1 completes normally and invokes real unblockGeneration('quiet').
    const quietOkPromise = h.runCompileTurn({ type: 'quiet', dryRun: false, stableChatId: 'stable-a' });
    await quietEntered[0].promise;
    quietGates[0].resolve({
        messages: [{ role: 'user', content: 'quiet ok' }],
        worldInfoActivation: [],
        stateChanged: false,
    });
    await quietOkPromise;

    assert.deepEqual(h.unblockCalls, [], 'quiet completion must not unlock active foreground turn');
    assert.equal(h.getLiveForegroundGenerationCount(), 1);
    assert.equal(h.getIsSendPress(), true);
    assert.equal(h.documentStub.body.dataset.generating, 'true');
    assert.equal(h.getActiveIndicatorCount(), 1);
    assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

    // 2. Concurrent quiet turn B2 throws and triggers cleanupGenerationAfterUnhandledError -> unblockGeneration('quiet').
    const quietErrPromise = h.runCompileTurn({ type: 'quiet', dryRun: false, stableChatId: 'stable-a' });
    await quietEntered[1].promise;
    quietGates[1].reject(new Error('background quiet failure'));
    await assert.rejects(quietErrPromise, /background quiet failure/);

    assert.deepEqual(h.unblockCalls, [], 'quiet error cleanup must not unlock active foreground turn');
    assert.equal(h.getLiveForegroundGenerationCount(), 1);
    assert.equal(h.getIsSendPress(), true);
    assert.equal(h.documentStub.body.dataset.generating, 'true');
    assert.equal(h.getActiveIndicatorCount(), 1);
    assert.equal(h.statusElement.dataset.i18n, 'Preparing context & world info…');

    // 3. Foreground turn A completes normally -> removes its live token in finally and unlocks UI cleanly to Ready.
    fgGate.resolve({
        messages: [{ role: 'user', content: 'foreground ok' }],
        worldInfoActivation: [],
        chatRevision: 6,
        stateChanged: true,
        effectiveStateId: 'st-1',
        nextVariables: { hp: 90 },
    });
    await fgPromise;

    assert.equal(h.getLiveForegroundGenerationCount(), 0);
    assert.deepEqual(h.unblockCalls, ['normal']);
    assert.equal(h.getIsSendPress(), false);
    assert.equal(h.documentStub.body.dataset.generating, undefined);
    assert.equal(h.getActiveIndicatorCount(), 0);
    assert.equal(h.statusElement.dataset.i18n, 'Ready');

    // 4. Subsequent standalone quiet turn C (with no live foreground turn) still unblocks normally.
    const standaloneQuietPromise = h.runCompileTurn({ type: 'quiet', dryRun: false, stableChatId: 'stable-a' });
    await quietEntered[2].promise;
    assert.equal(h.getIsSendPress(), true);
    assert.equal(h.documentStub.body.dataset.generating, 'true');
    quietGates[2].resolve({
        messages: [{ role: 'user', content: 'standalone quiet' }],
        worldInfoActivation: [],
        stateChanged: false,
    });
    await standaloneQuietPromise;

    assert.deepEqual(h.unblockCalls, ['normal', 'quiet']);
    assert.equal(h.getIsSendPress(), false);
    assert.equal(h.documentStub.body.dataset.generating, undefined);
    assert.equal(h.statusElement.dataset.i18n, 'Ready');
    assert.equal(h.getLiveForegroundGenerationCount(), 0);
});
