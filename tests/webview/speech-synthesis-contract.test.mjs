import { expect, rs, test } from '@rstest/core';
import { frontendText } from '../helpers/frontend.mjs';

const script = await frontendText('tauri/main/compat/android-speech-synthesis.js');

// As on Android WebView, the shim installs into a top window without the Web Speech API.
function installShim(invoke) {
    rs.stubGlobal('speechSynthesis', undefined);
    rs.stubGlobal('SpeechSynthesisUtterance', undefined);
    rs.stubGlobal('__TAURI__', undefined);
    window.eval(script);
    let nextCbId = 1;
    const callbacks = new Map();
    rs.stubGlobal('__TAURI_INTERNALS__', {
        invoke,
        transformCallback(cb) {
            const id = nextCbId++;
            callbacks.set(id, cb);
            return id;
        },
        unregisterCallback(id) {
            callbacks.delete(id);
        },
        runCallback(id, data) {
            callbacks.get(id)?.(data);
        },
    });
}

function installFrameShim(frame) {
    for (const name of ['speechSynthesis', 'SpeechSynthesisUtterance']) {
        Object.defineProperty(frame, name, { configurable: true, writable: true, value: undefined });
    }
    frame.eval(script);
}

test('Web Speech shares the native queue with same-origin frames and isolates late callbacks after cancellation', async () => {
    const submitted = [];
    const nativeQueue = new Set();
    let events;
    let onSpeak;
    installShim(async (command, args) => {
        if (command.endsWith('|initialize')) {
            events = args.events;
            return { voices: [{ voiceURI: 'test-voice', name: 'Test voice', lang: 'en-US' }] };
        }
        if (command.endsWith('|speak')) {
            nativeQueue.add(args.id);
            submitted.push(args);
            onSpeak?.(args);
        }
        if (command.endsWith('|cancel')) nativeQueue.clear();
    });
    const synth = window.speechSynthesis;
    const observed = [];
    const utterance = text => {
        const value = new window.SpeechSynthesisUtterance(text);
        value.onstart = () => observed.push([text, 'start']);
        value.onend = () => observed.push([text, 'end']);
        value.addEventListener('error', event => observed.push([text, event.error]));
        return value;
    };
    const voicesChanged = new Promise(resolve => { synth.onvoiceschanged = resolve; });
    expect(window.__TAURI__).toBeUndefined();
    expect(synth.getVoices().length).toBe(0);
    await voicesChanged;
    expect(synth.getVoices().length).toBe(1);
    expect(events.__TAURI_TO_IPC_KEY__()).toBe(`__CHANNEL__:${events.id}`);
    expect(events.toJSON()).toBe(`__CHANNEL__:${events.id}`);

    const iframe = window.document.createElement('iframe');
    window.document.body.append(iframe);
    installFrameShim(iframe.contentWindow);
    const a = utterance('first');
    const b = new iframe.contentWindow.SpeechSynthesisUtterance('second');
    b.onerror = event => observed.push(['second', event.error]);
    const bothSubmitted = new Promise(resolve => {
        onSpeak = args => { if (args.text === 'second') resolve(); };
    });
    synth.speak(a);
    iframe.contentWindow.speechSynthesis.speak(b);
    await bothSubmitted;
    expect(synth.pending).toBe(true);
    window.__TAURI_INTERNALS__.runCallback(events.id, { index: 0, message: { id: submitted[0].id, type: 'start' } });
    expect(synth.speaking).toBe(true);

    synth.cancel();
    const replacementSubmitted = new Promise(resolve => { onSpeak = resolve; });
    synth.speak(utterance('replacement'));
    const replacement = await replacementSubmitted;
    expect([...nativeQueue]).toEqual([replacement.id]);
    window.__TAURI_INTERNALS__.runCallback(events.id, { index: 1, message: { id: submitted[0].id, type: 'end' } });
    window.__TAURI_INTERNALS__.runCallback(events.id, { index: 2, message: { id: submitted[1].id, type: 'error', error: 'canceled' } });
    window.__TAURI_INTERNALS__.runCallback(events.id, { index: 3, message: { id: replacement.id, type: 'start' } });
    window.__TAURI_INTERNALS__.runCallback(events.id, { index: 4, message: { id: replacement.id, type: 'end' } });
    expect(observed).toEqual([
        ['first', 'start'], ['first', 'interrupted'], ['second', 'canceled'],
        ['replacement', 'start'], ['replacement', 'end'],
    ]);
    expect(synth.pending).toBe(false);
    expect(synth.speaking).toBe(false);
});

test('cancellation during initialization discards the utterance, and an unavailable engine can be retried', async () => {
    const initialization = Promise.withResolvers();
    const initializing = Promise.withResolvers();
    const stopped = Promise.withResolvers();
    const spoken = Promise.withResolvers();
    let attempts = 0;
    installShim(async (command, args) => {
        if (command.endsWith('|initialize')) {
            if (++attempts === 1) throw { code: 'synthesis-unavailable', message: 'No TTS engine' };
            initializing.resolve();
            return initialization.promise;
        }
        if (command.endsWith('|cancel')) stopped.resolve();
        if (command.endsWith('|speak')) spoken.resolve(args.text);
    });
    const synth = window.speechSynthesis;
    const failed = new window.SpeechSynthesisUtterance('unavailable');
    const failure = new Promise(resolve => { failed.onerror = event => resolve(event.error); });
    synth.speak(failed);
    expect(await failure).toBe('synthesis-unavailable');
    const first = new window.SpeechSynthesisUtterance('discarded');
    const cancelled = new Promise(resolve => { first.onerror = event => resolve(event.error); });
    synth.speak(first);
    await initializing.promise;
    synth.cancel();
    initialization.resolve({ voices: [] });
    expect(await cancelled).toBe('canceled');
    await stopped.promise;
    synth.speak(new window.SpeechSynthesisUtterance('retry'));
    expect(await spoken.promise).toBe('retry');
});
