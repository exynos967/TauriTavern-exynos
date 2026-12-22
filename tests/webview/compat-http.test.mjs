import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

test('host bootstrap routes real jQuery requests, including unsupported endpoints and cancellation', async () => {
    const { window, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const $ = window.jQuery;
    const trace = 'x-tauritavern-trace-id';
    const ok = $.ajax('/api/ping', { type: 'POST' });
    expect(await ok).toEqual({ result: 'ok' });
    expect(ok.getResponseHeader(trace)).toBeTruthy();

    const missing = $.ajax({ url: '/api/plugins/baibaoku/v1/list', dataType: 'json' });
    const status = await new Promise(resolve => missing.fail((_, reason) => resolve(reason)));
    expect(status).toBe('error');
    expect(missing.status).toBe(404);
    expect(missing.responseJSON).toEqual({ error: 'Unsupported endpoint: /api/plugins/baibaoku/v1/list' });
    expect(missing.getResponseHeader(trace)).toBeTruthy();

    const xhr = $.ajax('/api/settings/get', { method: 'POST', data: {} });
    const failure = new Promise(resolve => xhr.fail((_, reason) => resolve(reason)));
    xhr.abort();
    expect(await failure).toBe('abort');

    const response = await window.fetch('/version');
    expect(response.headers.get(trace)).toBeTruthy();
    expect(response.ok).toBe(true);
    const stream = await window.fetch('/api/backends/chat-completions/generate', {
        method: 'POST',
        body: JSON.stringify({ type: 'quiet', stream: true, chat_completion_source: 'openai' }),
    });
    expect(stream.headers.get('Content-Type')).toContain('text/event-stream');
    expect(stream.headers.get(trace)).toBeTruthy();
    const events = await stream.text();
    expect(events).toContain('A replayed ');
    expect(events).toContain('data: [DONE]');
    const css = await window.fetch('/css/extensions-panel.css');
    expect(css.headers.has(trace)).toBe(false);

    // fetch(url, null) must not crash on null init.
    const pingNull = await window.fetch('/api/ping', null);
    expect(pingNull.status).toBe(404);

    // $.ajax POST with plain object serializes via $.param + default form Content-Type,
    // and passing a URL object never mutates caller's URL.
    const targetUrl = new window.URL('/api/ping', window.location.origin);
    const getWithQuery = $.ajax(targetUrl, { method: 'GET', data: { foo: 'bar' } });
    await new Promise(resolve => getWithQuery.always(() => resolve()));
    expect(targetUrl.search).toBe('');

    let capturedData;
    const formPost = $.ajax('/api/ping', {
        method: 'POST',
        data: { name: 'note.txt', data: 'AQ==' },
        beforeSend(_xhr, settings) {
            capturedData = settings.data;
        },
    });
    expect(await formPost).toEqual({ result: 'ok' });
    expect(capturedData).toBe('name=note.txt&data=AQ%3D%3D');
});
