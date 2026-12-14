import { expect, test } from '@rstest/core';
import { frontendText, importFrontend } from '../helpers/frontend.mjs';

const jquerySource = await frontendText('lib/jquery-3.5.1.min.js');
const { createInterceptors } = await importFrontend('tauri/main/interceptors.js');
const { jsonResponse, ownedJsonResponse, textResponse } = await importFrontend('tauri/main/http-utils.js');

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

for (const [label, createPayload] of [
    ['ownedJsonResponse', () => ownedJsonResponse([{ name: 'Alice' }])],
    ['materialized jsonResponse', () => jsonResponse([{ name: 'Alice' }])],
    ['materialized textResponse', () => textResponse('hello')],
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

            // 3. Clone created AFTER abort also rejects via reader and convenience methods.
            {
                const ac = new AbortController();
                const res = await frame.fetch('/api/characters/all', { method: 'POST', signal: ac.signal });
                ac.abort();
                const copy = res.clone();
                await expect(copy.body.getReader().read()).rejects.toMatchObject({ name: 'AbortError' });
                await expect(res.arrayBuffer()).rejects.toMatchObject({ name: 'AbortError' });
            }

            // 4. Unaborted ownedJsonResponse preserves zero-serialization object identity on .json().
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
            }
        } finally {
            cleanup();
        }
    });
}
