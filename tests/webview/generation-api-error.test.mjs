import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

async function bootApp({ onInvoke } = {}) {
    const app = await createFrontend();
    onTestFinished(() => {
        app.close();
    });

    const { window, fixture, load, startHost } = app;
    await startHost();

    if (onInvoke) {
        const previousInvoke = window.__TAURI_INTERNALS__.invoke;
        window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
            return await onInvoke(command, args, options, previousInvoke);
        };
    }

    const script = await load('script.js');
    const openai = await load('scripts/openai.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const { GenerationError } = await load('scripts/util/generation-error.js');

    const started = [
        event_types.APP_READY,
        event_types.SETTINGS_UPDATED,
        event_types.EXTENSION_SETTINGS_LOADED,
        event_types.CHAT_CHANGED,
        event_types.CHAT_LOADED,
    ].map(event => new Promise(resolve => eventSource.once(event, resolve)));

    window.jQuery.holdReady(false);
    await Promise.all(started);

    onTestFinished(() => {
        script.cancelPendingSettingsSave();
    });

    return {
        app,
        window,
        fixture,
        $: window.jQuery,
        script,
        openai,
        eventSource,
        event_types,
        GenerationError,
    };
}

test('API errors write marked replies, isolate swipes, clear on success, and fail for callers without duplicate toasts', async () => {
    /** @type {'none' | 'unauthorized' | 'partial-stream-error'} */
    let mode = 'none';
    /** @type {Set<string>} */
    const customStreams = new Set();

    const { window, fixture, $, script, openai, eventSource, event_types, GenerationError } = await bootApp({
        async onInvoke(command, args, options, fallback) {
            if (command === 'generate_chat_completion' && mode === 'unauthorized') {
                throw { Unauthorized: 'invalid key' };
            }
            if (command === 'start_chat_completion_stream') {
                if (mode === 'unauthorized') {
                    throw { Unauthorized: 'invalid key' };
                }
                if (mode === 'partial-stream-error') {
                    customStreams.add(args.streamId);
                    return null;
                }
            }
            if (command === 'read_generation_stream' && customStreams.has(args.streamId)) {
                if (args.afterSeq === 0) {
                    return {
                        events: [{ type: 'chunk', seq: 1, data: JSON.stringify({ choices: [{ delta: { content: 'Partial' }, index: 0 }] }) }],
                        status: 'running',
                    };
                }
                return {
                    events: [{
                        type: 'error',
                        seq: 2,
                        message: 'connection lost',
                        details: {
                            code: 'network.body_interrupted',
                            category: 'network',
                            message_key: 'tauritavern.error.network.body_interrupted',
                        },
                    }],
                    status: 'error',
                };
            }
            if (command === 'close_generation_stream' && customStreams.has(args.streamId)) {
                customStreams.delete(args.streamId);
                return null;
            }
            return fallback(command, args, options);
        },
    });

    const { translate } = window.SillyTavern.i18n;
    const apiError = translate('API Error');
    const interrupted = translate('The response was interrupted while it was being read.', 'tauritavern.error.network.body_interrupted');
    const toasts = [];
    const prevToastrError = window.toastr.error;
    window.toastr.error = (message, title) => toasts.push({ message, title });
    onTestFinished(() => {
        window.toastr.error = prevToastrError;
    });

    script.setOnlineStatus('connected');

    const received = [];
    eventSource.on(event_types.MESSAGE_RECEIVED, id => {
        received.push(structuredClone(script.chat[id]?.extra?.api_error));
    });
    const reply = () => script.chat.at(-1);

    // 1. Non-stream 401 writes `[API Error]` + `extra.api_error`, sets it before MESSAGE_RECEIVED,
    //    persists it, rejects with GenerationError, and suppresses duplicate generateFromChatInput toast.
    openai.oai_settings.stream_openai = false;
    mode = 'unauthorized';
    $('#send_textarea').val('Hello');
    let caughtError = null;
    try {
        await script.sendTextareaMessage();
    } catch (error) {
        caughtError = error;
    }
    expect(caughtError).toBeInstanceOf(GenerationError);
    expect(caughtError.message).toBe('invalid key');
    await script.waitForGenerationIdle();

    expect(reply().mes).toBe(`[${apiError}]\ninvalid key`);
    expect(reply().extra.api_error).toEqual({ message: 'invalid key' });
    expect(received).toEqual([{ message: 'invalid key' }]);
    expect(fixture.chatFiles.get('review-chat')).toContain('"api_error"');
    expect(toasts).toEqual([]);

    // 2. Mid-stream partial + error on swipe preserves partial text + structured `api_error`
    //    and isolates swipe_info entries per swipe.
    openai.oai_settings.stream_openai = true;
    mode = 'partial-stream-error';
    await script.swipe_right();
    await script.waitForGenerationIdle();

    expect(reply().swipes).toHaveLength(2);
    expect(reply().mes.startsWith(`Partial\n\n[${apiError}]\n${interrupted}`)).toBe(true);
    expect(reply().extra.api_error).toEqual({
        message: expect.stringContaining(interrupted),
        code: 'network.body_interrupted',
        category: 'network',
    });
    expect(reply().swipe_info[0].extra.api_error).toEqual({ message: 'invalid key' });
    expect(reply().swipe_info[1].extra.api_error).toEqual(reply().extra.api_error);
    expect(toasts).toEqual([]);

    // 3. Next successful swipe clears `extra.api_error` on the active swipe while preserving earlier swipe errors.
    mode = 'none';
    await script.swipe_right();
    await script.waitForGenerationIdle();

    expect(reply().swipes).toHaveLength(3);
    expect(reply().mes).toBe('A replayed reply.');
    expect(reply().extra.api_error).toBeUndefined();
    expect(Object.hasOwn(reply().extra, 'api_error')).toBe(false);
    expect(reply().swipe_info[2].extra.api_error).toBeUndefined();
    expect(reply().swipe_info[0].extra.api_error).toEqual({ message: 'invalid key' });
    expect(reply().swipe_info[1].extra.api_error.code).toBe('network.body_interrupted');

    // 4. Failed `continue` preserves existing reply text and appends `[API Error]` + `extra.api_error`.
    mode = 'unauthorized';
    await expect(script.Generate('continue')).rejects.toThrow('invalid key');
    await script.waitForGenerationIdle();
    expect(reply().mes).toBe(`A replayed reply.\n\n[${apiError}]\ninvalid key`);
    expect(reply().extra.api_error).toEqual({ message: 'invalid key' });
    expect(toasts).toEqual([]);

    // 5. Failed `impersonate` leaves chat untouched, preserves textarea draft, and shows an API Error toast.
    $('#send_textarea').val('My draft');
    const chatCountBeforeImpersonate = script.chat.length;
    await expect(script.Generate('impersonate')).rejects.toThrow('invalid key');
    await script.waitForGenerationIdle();
    expect(script.chat).toHaveLength(chatCountBeforeImpersonate);
    expect($('#send_textarea').val()).toBe('My draft');
    expect(toasts).toEqual([{ message: 'invalid key', title: apiError }]);
});

test('Moonshot isVideoInliningSupported follows supports_video_in from the connected model list', async () => {
    const { app, $, script, openai } = await bootApp({
        async onInvoke(command, args, options, fallback) {
            if (command === 'secret_handle') {
                if (args?.request?.action === 'write') {
                    return { id: 'moonshot-1' };
                }
                if (args?.request?.action === 'read_state') {
                    return {
                        api_key_moonshot: [{ id: 'moonshot-1', label: 'test', value: 'sk-moonshot', active: true }],
                    };
                }
            }
            if (command === 'get_chat_completions_status') {
                return {
                    data: [
                        { id: 'kimi-k3-video', supports_video_in: true },
                        { id: 'kimi-k3-text', supports_video_in: false },
                        { id: 'kimi-k3-plain' },
                    ],
                };
            }
            return fallback(command, args, options);
        },
    });

    const { ensureDrawerHydrated } = await app.load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
    await ensureDrawerHydrated('rm_api_block');

    script.changeMainAPI('openai');
    $('#chat_completion_source').val(openai.chat_completion_sources.MOONSHOT).trigger('change');
    $('#api_key_moonshot').val('sk-moonshot');
    openai.oai_settings.media_inlining = true;

    $('#api_button_openai').trigger('click');
    await expect.poll(() => openai.model_list.map(model => model.id)).toEqual([
        'kimi-k3-plain',
        'kimi-k3-text',
        'kimi-k3-video',
    ]);

    expect(openai.isVideoInliningSupported({
        ...openai.oai_settings,
        chat_completion_source: openai.chat_completion_sources.MOONSHOT,
        media_inlining: true,
        moonshot_model: 'kimi-k3-video',
    })).toBe(true);

    expect(openai.isVideoInliningSupported({
        ...openai.oai_settings,
        chat_completion_source: openai.chat_completion_sources.MOONSHOT,
        media_inlining: true,
        moonshot_model: 'kimi-k3-text',
    })).toBe(false);

    expect(openai.isVideoInliningSupported({
        ...openai.oai_settings,
        chat_completion_source: openai.chat_completion_sources.MOONSHOT,
        media_inlining: true,
        moonshot_model: 'kimi-k3-plain',
    })).toBe(false);

    expect(openai.isVideoInliningSupported({
        ...openai.oai_settings,
        chat_completion_source: openai.chat_completion_sources.MOONSHOT,
        media_inlining: true,
        moonshot_model: 'kimi-missing',
    })).toBe(false);

    expect(openai.isVideoInliningSupported({
        ...openai.oai_settings,
        chat_completion_source: openai.chat_completion_sources.MOONSHOT,
        media_inlining: false,
        moonshot_model: 'kimi-k3-video',
    })).toBe(false);
});
