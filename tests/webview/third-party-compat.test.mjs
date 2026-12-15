import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

const { window, load, startHost } = await createFrontend();

test('third-party compatibility layer exposes globals, ABI v2, SillyTavern.getContext, eventSource, and lazy /api/* routes', async () => {
    await startHost();
    await load('script.js');

    // 1. Host ABI v2 contract
    expect(window.__TAURITAVERN__?.abiVersion).toBe(2);
    expect(window.__TAURITAVERN__?.traceHeader).toBe('x-tauritavern-trace-id');
    expect(typeof window.__TAURITAVERN__?.invoke?.safeInvoke).toBe('function');
    expect(typeof window.__TAURITAVERN__?.invoke?.flushAll).toBe('function');
    expect(typeof window.__TAURITAVERN__?.assets?.thumbnailUrl).toBe('function');
    expect(typeof window.__TAURITAVERN__?.assets?.backgroundPath).toBe('function');
    expect(window.__TAURITAVERN__?.api && typeof window.__TAURITAVERN__.api).toBe('object');

    // 2. Global third-party extension shims (jQuery, lodash, toastr, Handlebars, on-demand hljs)
    const { initLibraryShims, getHljs } = await load('lib.js');
    initLibraryShims();
    expect(typeof window.$).toBe('function');
    expect(window.jQuery).toBe(window.$);
    expect(typeof window._?.merge).toBe('function');
    expect(typeof window.toastr?.info).toBe('function');
    expect(typeof window.Handlebars?.compile).toBe('function');

    const hljs = await getHljs();
    expect(typeof hljs?.highlight).toBe('function');
    expect(window.hljs).toBe(hljs);

    // 3. SillyTavern.getContext() + eventSource lifecycle
    const ctx = window.SillyTavern?.getContext?.();
    expect(ctx).toBeTruthy();
    expect(typeof ctx.getRequestHeaders).toBe('function');
    expect(typeof ctx.sendSystemMessage).toBe('function');
    expect(Array.isArray(ctx.chat)).toBe(true);
    expect(Array.isArray(ctx.characters)).toBe(true);

    const eventsSeen = [];
    ctx.eventSource.once('tt_third_party_smoke', payload => eventsSeen.push(payload));
    await ctx.eventSource.emit('tt_third_party_smoke', { ok: true });
    expect(eventsSeen).toEqual([{ ok: true }]);

    // 4. `/api/*` thin shim & lazy cold-route registration
    const unknownResp = await window.fetch('/api/nonexistent-endpoint-check', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}',
    });
    expect(unknownResp.status).toBe(404);
    const unknownBody = await unknownResp.json();
    expect(typeof unknownBody.error).toBe('string');

    const vectorUnknown = await window.fetch('/api/vector/unsupported-probe', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}',
    });
    expect(vectorUnknown.status).toBe(404);
    expect(await vectorUnknown.json()).toMatchObject({ error: expect.stringContaining('Unsupported vector endpoint') });

    const spritesBad = await window.fetch('/api/sprites/get', { method: 'GET' });
    expect(spritesBad.status).toBe(400);

    const translateMissing = await window.fetch('/api/translate/', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}',
    });
    expect(translateMissing.status).toBe(404);

    // 5. jQuery $.ajax routes through the same shim
    const ajaxResult = await new Promise((resolve, reject) => {
        window.jQuery.ajax({
            url: '/api/vector/unsupported-probe',
            method: 'POST',
            contentType: 'application/json',
            data: '{}',
            success: data => reject(new Error(`Unexpected success: ${JSON.stringify(data)}`)),
            error: xhr => resolve({ status: xhr.status, responseText: xhr.responseText }),
        });
    });
    expect(ajaxResult.status).toBe(404);
});
