import { expect, onTestFinished, test } from '@rstest/core';
import { captureBrowserErrors, createFrontend } from '../helpers/frontend.mjs';

const { window, load, startHost } = await createFrontend();
const { errors, failed } = captureBrowserErrors(window);
const queueTimers = new Set();
const origSetInterval = window.setInterval.bind(window);
const origClearInterval = window.clearInterval.bind(window);
window.setInterval = (callback, delay, ...args) => {
    const handle = origSetInterval(callback, delay, ...args);
    if (delay === 1000) queueTimers.add(handle);
    return handle;
};
window.clearInterval = handle => {
    queueTimers.delete(handle);
    origClearInterval(handle);
};
await startHost();
await load('script.js');
const { eventSource, event_types } = await load('scripts/events.js');
const { extension_settings } = await load('scripts/extensions.js');
const tts = await load('scripts/extensions/tts/index.js');
const started = [event_types.APP_READY, event_types.SETTINGS_UPDATED, event_types.EXTENSION_SETTINGS_LOADED, event_types.CHAT_CHANGED]
    .map(event => new Promise(resolve => eventSource.once(event, resolve)));
window.jQuery.holdReady(false);
await Promise.race([Promise.all(started), failed]);

let synthesize;
tts.registerTtsProvider('Test', class {
    settingsHtml = '';
    async loadSettings(settings) { this.settings = settings; }
    async checkReady() {}
    async fetchTtsVoiceObjects() { return [{ name: 'Voice', voice_id: 'voice', lang: 'en' }]; }
    async getVoice() { return { voice_id: 'voice' }; }
    generateTts() { return synthesize(); }
});
extension_settings.tts = { enabled: true, currentProvider: 'Test', auto_generation: false, playback_rate: 1, Test: { voiceMap: { Review: 'Voice' } } };
await tts.init();

const { document } = window;
const player = document.getElementById('tts_audio');
const narrate = () => document.querySelector('#chat .mes[mesid="0"] .mes_narrate').click();
const stop = () => document.getElementById('ttsExtensionMenuItem').click();
const flushTasks = async () => {
    await Promise.resolve();
    await new Promise(resolve => setTimeout(resolve, 0));
    await Promise.resolve();
};
const readTtsState = () => {
    let snapshot = null;
    const origLog = window.console.log;
    window.console.log = (...args) => {
        if (typeof args[0] === 'string' && args[0].startsWith('{')) {
            snapshot = JSON.parse(args[0]);
        }
    };
    try {
        window.debugTtsPlayback();
    } finally {
        window.console.log = origLog;
    }
    return snapshot;
};
const selectProvider = async name => {
    window.jQuery('#tts_provider').val(name).trigger('change');
    await expect.poll(() => readTtsState()?.ttsProviderName).toBe(name);
    await expect.poll(() => readTtsState()?.voiceMap?.Review).toBe('Voice');
};

const SILENT_WAV = 'UklGRnQAAABXQVZFZm10IBAAAAABAAEAQB8AAEAfAAABAAgAZGF0YVAAAACAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgA==';
const clip = name => `data:audio/wav;name=${name};base64,${SILENT_WAV}`;

test('audio that is ready plays while the provider still synthesizes the rest', async () => {
    const [first, second] = [clip('first'), clip('second')];
    const rest = Promise.withResolvers();
    synthesize = async function* () {
        yield first;
        await rest.promise;
        yield second;
    };
    narrate();
    await expect.poll(() => player.src).toBe(first);
    rest.resolve();
    await expect.poll(() => player.src).toBe(second);
    expect(errors).toEqual([]);
});

test('audio that arrives after narration was stopped is dropped', async () => {
    const ready = [];
    const onReady = ({ audio }) => ready.push(audio);
    eventSource.on(event_types.TTS_AUDIO_READY, onReady);
    onTestFinished(() => eventSource.removeListener(event_types.TTS_AUDIO_READY, onReady));
    const requested = Promise.withResolvers();
    const response = Promise.withResolvers();
    synthesize = () => { requested.resolve(); return response.promise; };
    const completed = new Promise(resolve => eventSource.once(event_types.TTS_JOB_COMPLETE, resolve));
    narrate();
    await requested.promise;
    stop();
    response.resolve(clip('late'));
    await completed;
    expect(ready).toEqual([]);
    expect(errors).toEqual([]);
});

let asyncProcessText;
let asyncGetVoice;
let asyncGenerateTts;
tts.registerTtsProvider('AsyncCancelTest', class {
    settingsHtml = '';
    async loadSettings(settings) { this.settings = settings; }
    async checkReady() {}
    async fetchTtsVoiceObjects() { return [{ name: 'Voice', voice_id: 'voice', lang: 'en' }]; }
    processText(text) { return asyncProcessText(text); }
    getVoice(voiceName) { return asyncGetVoice(voiceName); }
    generateTts(...args) { return asyncGenerateTts(...args); }
});
extension_settings.tts.AsyncCancelTest = { voiceMap: { Review: 'Voice' } };

test('cancelling during async processText leaves queue empty, skips synthesis/playback, and keeps queue timer idle', async () => {
    if (queueTimers.size > 0) stop();
    await selectProvider('AsyncCancelTest');
    onTestFinished(() => selectProvider('Test'));

    const startedEvents = [];
    const readyEvents = [];
    const onStarted = payload => startedEvents.push(payload);
    const onReady = payload => readyEvents.push(payload);
    eventSource.on(event_types.TTS_JOB_STARTED, onStarted);
    eventSource.on(event_types.TTS_AUDIO_READY, onReady);
    onTestFinished(() => {
        eventSource.removeListener(event_types.TTS_JOB_STARTED, onStarted);
        eventSource.removeListener(event_types.TTS_AUDIO_READY, onReady);
    });

    let getVoiceCalls = 0;
    let generateTtsCalls = 0;
    asyncGetVoice = async () => {
        getVoiceCalls++;
        return { voice_id: 'voice' };
    };
    asyncGenerateTts = async () => {
        generateTtsCalls++;
        return clip('should-not-play');
    };

    for (const cancel of [() => stop(), () => eventSource.emit(event_types.CHAT_CHANGED)]) {
        const entered = Promise.withResolvers();
        const processed = Promise.withResolvers();
        asyncProcessText = () => {
            entered.resolve();
            return processed.promise;
        };

        narrate();
        await entered.promise;
        expect(queueTimers.size).toBe(1);

        await cancel();
        expect(queueTimers.size).toBe(0);

        processed.resolve('Text processed after cancellation');
        await flushTasks();

        const state = readTtsState();
        expect(state.ttsJobQueue).toEqual([]);
        expect(state.currentTtsJob).toBeNull();
        expect(state.audioJobQueue).toEqual([]);
        expect(state.currentAudioJob).toBeNull();
        expect(getVoiceCalls).toBe(0);
        expect(generateTtsCalls).toBe(0);
        expect(startedEvents).toEqual([]);
        expect(readyEvents).toEqual([]);
        expect(player.getAttribute('src')).toBe('');
        expect(queueTimers.size).toBe(0);
    }

    expect(errors).toEqual([]);
});

test('cancelling during async getVoice skips synthesis/playback and keeps queue timer idle', async () => {
    if (queueTimers.size > 0) stop();
    await selectProvider('AsyncCancelTest');
    onTestFinished(() => selectProvider('Test'));

    const startedEvents = [];
    const readyEvents = [];
    const onStarted = payload => startedEvents.push(payload);
    const onReady = payload => readyEvents.push(payload);
    eventSource.on(event_types.TTS_JOB_STARTED, onStarted);
    eventSource.on(event_types.TTS_AUDIO_READY, onReady);
    onTestFinished(() => {
        eventSource.removeListener(event_types.TTS_JOB_STARTED, onStarted);
        eventSource.removeListener(event_types.TTS_AUDIO_READY, onReady);
    });

    const enteredVoice = Promise.withResolvers();
    const resolvedVoice = Promise.withResolvers();
    let generateTtsCalls = 0;
    asyncProcessText = text => text;
    asyncGetVoice = () => {
        enteredVoice.resolve();
        return resolvedVoice.promise;
    };
    asyncGenerateTts = async () => {
        generateTtsCalls++;
        return clip('should-not-play');
    };

    narrate();
    await enteredVoice.promise;
    expect(queueTimers.size).toBe(1);

    stop();
    expect(queueTimers.size).toBe(0);

    resolvedVoice.resolve({ voice_id: 'voice' });
    await flushTasks();

    const state = readTtsState();
    expect(state.ttsJobQueue).toEqual([]);
    expect(state.currentTtsJob).toBeNull();
    expect(state.audioJobQueue).toEqual([]);
    expect(state.currentAudioJob).toBeNull();
    expect(generateTtsCalls).toBe(0);
    expect(startedEvents).toEqual([]);
    expect(readyEvents).toEqual([]);
    expect(player.getAttribute('src')).toBe('');
    expect(queueTimers.size).toBe(0);
    expect(errors).toEqual([]);
});
