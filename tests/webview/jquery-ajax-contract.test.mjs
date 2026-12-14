import { expect, test } from '@rstest/core';
import { frontendText, importFrontend } from '../helpers/frontend.mjs';

const jquerySource = await frontendText('lib/jquery-3.5.1.min.js');
const { createInterceptors } = await importFrontend('tauri/main/interceptors.js');
const { createRouteRegistry } = await importFrontend('tauri/main/router.js');
const { jsonResponse, ownedJsonResponse, textResponse } = await importFrontend('tauri/main/http-utils.js');
const { registerTextCompletionRoutes } = await importFrontend('tauri/main/routes/text-completion-routes.js');
const { registerCharacterRoutes } = await importFrontend('tauri/main/routes/character-routes.js');

function installInterceptors(routeRequest) {
    const iframe = document.createElement('iframe');
    document.body.append(iframe);
    const frame = iframe.contentWindow;
    frame.eval(jquerySource);
    const interceptors = createInterceptors({
        originalFetch: frame.fetch.bind(frame),
        canHandleRequest: () => true,
        toUrl: (input, base) => new URL(String(input), base),
        routeRequest,
    });
    interceptors.patchFetch(frame);
    interceptors.patchJQueryAjax(frame);
    return {
        frame,
        cleanup: () => iframe.remove(),
    };
}

function installAjax(routeRequest, options = { dataType: 'json' }) {
    const { frame } = installInterceptors(routeRequest);
    return frame.jQuery.ajax({ url: '/api/test', ...options });
}

function completed(xhr) {
    return new Promise((resolve, reject) => xhr.done(resolve).fail((_, status, error) => reject(error)));
}

test('jQuery abort cancels an active response body', async () => {
    const reading = Promise.withResolvers();
    const cancelled = Promise.withResolvers();
    const xhr = installAjax(async () => new Response(new ReadableStream({
        pull() { reading.resolve(); },
        cancel() { cancelled.resolve(); },
    })));
    const outcome = completed(xhr);
    await reading.promise;
    xhr.abort();
    await expect(outcome).rejects.toMatchObject({ name: 'AbortError' });
    await cancelled.promise;
});

test('jQuery accepts text responses when dataType is omitted', async () => {
    const xhr = installAjax(async () => textResponse('OK'), {});
    expect(await completed(xhr)).toBe('OK');
});

for (const [label, createPayload, expectedText] of [
    ['ownedJsonResponse', () => ownedJsonResponse([{ name: 'Alice' }]), '[{"name":"Alice"}]'],
    ['materialized jsonResponse', () => jsonResponse([{ name: 'Alice' }]), '[{"name":"Alice"}]'],
    ['materialized textResponse', () => textResponse('sample'), 'sample'],
    ['raw streamed Response', () => new Response(new ReadableStream({
        start(controller) {
            controller.enqueue(new TextEncoder().encode('streamed'));
            controller.close();
        },
    })), 'streamed'],
]) {
    test(`${label} rejects body reader, clones, and convenience readers consistently after abort`, async () => {
        const { frame, cleanup } = installInterceptors(async () => createPayload());
        try {
            // 1. Direct body.getReader().read() rejects after abort.
            {
                const ac = new AbortController();
                const res = await frame.fetch('/api/characters/all', { method: 'POST', signal: ac.signal });
                ac.abort();
                const reader = res.body.getReader();
                await expect(reader.read()).rejects.toMatchObject({ name: 'AbortError' });
            }

            // 2. Clone created BEFORE abort rejects via both reader and convenience methods.
            {
                const ac = new AbortController();
                const res = await frame.fetch('/api/characters/all', { method: 'POST', signal: ac.signal });
                const copyForReader = res.clone();
                const copyForText = res.clone();
                ac.abort();
                await expect(res.text()).rejects.toMatchObject({ name: 'AbortError' });
                await expect(copyForReader.body.getReader().read()).rejects.toMatchObject({ name: 'AbortError' });
                await expect(copyForText.text()).rejects.toMatchObject({ name: 'AbortError' });
            }

            // 3. Consuming one branch BEFORE abort still leaves unconsumed clones abortable via reader AND convenience methods.
            {
                const ac = new AbortController();
                const res = await frame.fetch('/api/characters/all', { method: 'POST', signal: ac.signal });
                const branchReader = res.clone();
                const branchText = res.clone();
                const branchNested = branchText.clone();
                expect(await res.text()).toBe(expectedText);
                ac.abort();
                await expect(branchReader.body.getReader().read()).rejects.toMatchObject({ name: 'AbortError' });
                await expect(branchText.text()).rejects.toMatchObject({ name: 'AbortError' });
                await expect(branchNested.arrayBuffer()).rejects.toMatchObject({ name: 'AbortError' });
            }

            // 4. Clone created AFTER abort also rejects via reader and convenience methods.
            {
                const ac = new AbortController();
                const res = await frame.fetch('/api/characters/all', { method: 'POST', signal: ac.signal });
                ac.abort();
                const copy = res.clone();
                await expect(copy.body.getReader().read()).rejects.toMatchObject({ name: 'AbortError' });
                await expect(res.arrayBuffer()).rejects.toMatchObject({ name: 'AbortError' });
            }

            // 5. Post-construction mutated headers are inherited by clones and nested clones,
            //    while header mutations after cloning remain isolated per branch.
            {
                const ac = new AbortController();
                const res = await frame.fetch('/api/characters/all', { method: 'POST', signal: ac.signal });
                res.headers.set('x-supports-tokenization', 'true');
                res.headers.set('x-tauritavern-trace-id', 'trace-r4');

                const copy = res.clone();
                expect(copy.status).toBe(res.status);
                expect(copy.headers.get('x-supports-tokenization')).toBe('true');
                expect(copy.headers.get('x-tauritavern-trace-id')).toBe('trace-r4');

                copy.headers.set('x-branch-only', 'copy-value');
                const nested = copy.clone();
                expect(nested.headers.get('x-supports-tokenization')).toBe('true');
                expect(nested.headers.get('x-tauritavern-trace-id')).toBe('trace-r4');
                expect(nested.headers.get('x-branch-only')).toBe('copy-value');

                // Mutating original or clone headers afterward must not leak across branches.
                res.headers.set('x-tauritavern-trace-id', 'mutated-origin');
                copy.headers.delete('x-supports-tokenization');
                nested.headers.set('x-nested-only', 'nested-value');

                expect(copy.headers.get('x-tauritavern-trace-id')).toBe('trace-r4');
                expect(nested.headers.get('x-tauritavern-trace-id')).toBe('trace-r4');
                expect(res.headers.get('x-supports-tokenization')).toBe('true');
                expect(nested.headers.get('x-supports-tokenization')).toBe('true');
                expect(res.headers.get('x-branch-only')).toBeNull();
                expect(copy.headers.get('x-nested-only')).toBeNull();

                // Independent abort semantics still apply after cloning with post-construction headers.
                expect(await res.text()).toBe(expectedText);
                ac.abort();
                await expect(copy.body.getReader().read()).rejects.toMatchObject({ name: 'AbortError' });
                await expect(nested.text()).rejects.toMatchObject({ name: 'AbortError' });
            }

            // 6. Unaborted ownedJsonResponse preserves zero-serialization object identity on .json(),
            //    and cloned ownedJsonResponse lets both branches read independently without sharing mutations.
            if (label === 'ownedJsonResponse') {
                const payload = [{ name: 'Direct' }];
                const ownedHarness = installInterceptors(async () => ownedJsonResponse(payload));
                try {
                    const ac = new AbortController();
                    const res = await ownedHarness.frame.fetch('/api/characters/all', { method: 'POST', signal: ac.signal });
                    expect(await res.json()).toBe(payload);
                } finally {
                    ownedHarness.cleanup();
                }

                const cloneHarness = installInterceptors(async () => ownedJsonResponse([{ name: 'Cloned' }]));
                try {
                    const ac = new AbortController();
                    const res = await cloneHarness.frame.fetch('/api/characters/all', { method: 'POST', signal: ac.signal });
                    const copy = res.clone();
                    expect(await res.json()).toEqual([{ name: 'Cloned' }]);
                    expect(await copy.json()).toEqual([{ name: 'Cloned' }]);
                } finally {
                    cloneHarness.cleanup();
                }
            }
        } finally {
            cleanup();
        }
    });
}

test('cloning responses from real host routes preserves post-construction headers and branch isolation', async () => {
    const router = createRouteRegistry();
    registerTextCompletionRoutes(
        router,
        {
            safeInvoke: async (cmd) => {
                if (cmd === 'get_text_completions_status') {
                    return { result: 'ok', data: { model: 'demo' }, supports_tokenization: true };
                }
                throw new Error(`Unexpected command ${cmd}`);
            },
        },
        { jsonResponse },
        {},
    );
    registerCharacterRoutes(
        router,
        {
            createCharacterFromPayload: async () => ({
                character: { avatar: 'Warned.png' },
                warnings: [{ code: 'avatar-import-failed' }],
            }),
            invalidateCharacterCache: () => {},
            getAllCharacters: async () => [{ name: 'Alice' }],
        },
        { jsonResponse, ownedJsonResponse, textResponse },
    );

    const { frame, cleanup } = installInterceptors(async (url, input, init) => {
        const body = init?.body ? JSON.parse(String(init.body)) : {};
        const response = await router.handle({
            url,
            path: url.pathname,
            method: (init?.method || 'GET').toUpperCase(),
            body,
            input,
            init,
            traceId: 'trace-real-route',
        });
        response.headers.set('x-tauritavern-trace-id', 'trace-real-route');
        return response;
    });

    try {
        // 1. /api/backends/text-completions/status sets x-supports-tokenization after jsonResponse()
        {
            const ac = new AbortController();
            const res = await frame.fetch('/api/backends/text-completions/status', {
                method: 'POST',
                body: JSON.stringify({ api_server: 'http://localhost' }),
                signal: ac.signal,
            });
            const copy = res.clone();
            const nested = copy.clone();
            expect(copy.headers.get('x-supports-tokenization')).toBe('true');
            expect(copy.headers.get('x-tauritavern-trace-id')).toBe('trace-real-route');
            expect(nested.headers.get('x-supports-tokenization')).toBe('true');
            expect(nested.headers.get('x-tauritavern-trace-id')).toBe('trace-real-route');
            expect(await copy.json()).toEqual({ result: 'ok', data: { model: 'demo' } });
            ac.abort();
            await expect(nested.text()).rejects.toMatchObject({ name: 'AbortError' });
        }

        // 2. /api/characters/create sets x-tauritavern-warning after textResponse()
        {
            const res = await frame.fetch('/api/characters/create', {
                method: 'POST',
                body: JSON.stringify({ name: 'Warned' }),
            });
            const copy = res.clone();
            const nested = copy.clone();
            expect(copy.headers.get('x-tauritavern-warning')).toBe('avatar-import-failed');
            expect(copy.headers.get('x-tauritavern-trace-id')).toBe('trace-real-route');
            expect(nested.headers.get('x-tauritavern-warning')).toBe('avatar-import-failed');
            expect(nested.headers.get('x-tauritavern-trace-id')).toBe('trace-real-route');
            expect(await copy.text()).toBe('Warned.png');
            expect(await nested.text()).toBe('Warned.png');
        }

        // 3. /api/characters/all sets x-tauritavern-trace-id after ownedJsonResponse()
        {
            const res = await frame.fetch('/api/characters/all', { method: 'POST' });
            const copy = res.clone();
            expect(copy.headers.get('x-tauritavern-trace-id')).toBe('trace-real-route');
            expect(await res.json()).toEqual([{ name: 'Alice' }]);
            expect(await copy.json()).toEqual([{ name: 'Alice' }]);
        }
    } finally {
        cleanup();
    }
});
