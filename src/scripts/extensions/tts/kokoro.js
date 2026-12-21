import { debounce_timeout } from '../../constants.js';
import { debounceAsync, splitRecursive } from '../../utils.js';
import { getPreviewString } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export class KokoroTtsProvider extends BaseTtsProvider {
    constructor() {
        super();
        this.defaultSettings = {
            modelId: 'onnx-community/Kokoro-82M-v1.0-ONNX',
            dtype: 'q8',
            device: 'wasm',
            voiceMap: {},
            defaultVoice: 'af_heart',
            speakingRate: 1.0,
        };
        this.settings = { ...this.defaultSettings };
        this.ready = false;
        this.voices = [
            'af_heart', 'af_alloy', 'af_aoede', 'af_bella', 'af_jessica', 'af_kore', 'af_nicole',
            'af_nova', 'af_river', 'af_sarah', 'af_sky', 'am_adam', 'am_echo', 'am_eric',
            'am_fenrir', 'am_liam', 'am_michael', 'am_onyx', 'am_puck', 'am_santa',
            'bf_emma', 'bf_isabella', 'bm_george', 'bm_lewis', 'bf_alice', 'bf_lily', 'bm_daniel', 'bm_fable',
        ];
        this.worker = null;
        this.separator = ' ... ... ... ';
        this.pendingRequests = new Map();
        this.nextRequestId = 1;
        this.initTtsDebounced = debounceAsync(this.initializeWorker.bind(this), debounce_timeout.relaxed);
    }

    processText(text) {
        return text.replace(/~/g, '.');
    }

    get fieldsSchema() {
        return [{
            type: 'section',
            className: 'kokoro_tts_settings',
            fields: [
                { type: 'text', id: 'kokoro_model_id', key: 'modelId', label: 'Model ID:', wrap: false },
                {
                    type: 'select',
                    id: 'kokoro_dtype',
                    key: 'dtype',
                    label: 'Data Type:',
                    inputClass: 'text_pole',
                    wrap: false,
                    options: [
                        ['q8', 'q8 (Recommended)'], ['fp32', 'fp32 (High Precision)'],
                        ['fp16', 'fp16'], ['q4', 'q4 (Low Memory)'], ['q4f16', 'q4f16'],
                    ],
                },
                {
                    type: 'select',
                    id: 'kokoro_device',
                    key: 'device',
                    label: 'Device:',
                    inputClass: 'text_pole',
                    wrap: false,
                    options: [['wasm', 'WebAssembly (CPU)'], ['webgpu', 'WebGPU (GPU Acceleration)']],
                },
                {
                    type: 'range',
                    id: 'kokoro_speaking_rate',
                    key: 'speakingRate',
                    label: 'Speaking Rate:',
                    min: 0.5,
                    max: 2.0,
                    step: 0.1,
                    parse: parseFloat,
                    outputFormat: v => `${v}x`,
                    wrap: false,
                },
                '<hr><div>Status: <span id="kokoro_status_text">Initializing...</span></div>',
            ],
        }];
    }

    async loadSettings(settings) {
        this.mergeSettings(settings, { strict: false });
        this.bindSchemaFields();
    }

    initializeWorker() {
        return new Promise((resolve, reject) => {
            try {
                if (this.worker) {
                    this.worker.terminate();
                    $('#kokoro_status_text').text('Initializing...').removeAttr('style');
                }
                this.worker = new Worker(new URL('./kokoro-worker.js', import.meta.url), { type: 'module' });
                this.worker.onmessage = this.handleWorkerMessage.bind(this);
                this.worker.postMessage({
                    action: 'initialize',
                    data: { modelId: this.settings.modelId, dtype: this.settings.dtype, device: this.settings.device },
                });

                const initPromise = new Promise((initResolve, initReject) => {
                    const timeoutId = setTimeout(() => initReject(new Error('Worker initialization timed out')), 600000);
                    this.pendingRequests.set('initialization', {
                        resolve: (result) => { clearTimeout(timeoutId); initResolve(result); },
                        reject: (error) => { clearTimeout(timeoutId); initReject(error); },
                    });
                });

                initPromise.then(success => {
                    this.ready = success;
                    this.updateStatusDisplay();
                    resolve(success);
                }).catch(error => {
                    console.error('Worker initialization failed:', error);
                    this.ready = false;
                    this.updateStatusDisplay();
                    reject(error);
                });
            } catch (error) {
                console.error('Failed to create worker:', error);
                this.ready = false;
                this.updateStatusDisplay();
                reject(error);
            }
        });
    }

    handleWorkerMessage(event) {
        const { action, success, ready, error, requestId, blobUrl } = event.data;
        if (action === 'initialized') {
            const initRequest = this.pendingRequests.get('initialization');
            if (initRequest) {
                success ? initRequest.resolve(true) : initRequest.reject(new Error(error || 'Initialization failed'));
                this.pendingRequests.delete('initialization');
            }
        } else if (action === 'generatedTts') {
            const request = this.pendingRequests.get(requestId);
            if (request) {
                if (success) {
                    fetch(blobUrl).then(r => r.blob()).then(audioBlob => {
                        URL.revokeObjectURL(blobUrl);
                        request.resolve(new Response(audioBlob, { headers: { 'Content-Type': 'audio/wav' } }));
                    }).catch(err => request.reject(new Error(`Failed to fetch TTS audio blob: ${err}`)));
                } else {
                    request.reject(new Error(error || 'TTS generation failed'));
                }
                this.pendingRequests.delete(requestId);
            }
        } else if (action === 'readyStatus') {
            this.ready = ready;
            this.updateStatusDisplay();
        }
    }

    updateStatusDisplay() {
        $('#kokoro_status_text').text(this.ready ? 'Ready' : 'Failed').css('color', this.ready ? 'green' : 'red');
    }

    async checkReady() {
        if (!this.worker) return await this.initializeWorker();
        this.worker.postMessage({ action: 'checkReady' });
        return this.ready;
    }

    async onRefreshClick() {
        return await this.initializeWorker();
    }

    async onSettingsChange() {
        super.onSettingsChange();
        this.initTtsDebounced();
    }

    async fetchTtsVoiceObjects() {
        if (!this.ready) await this.checkReady();
        return this.voices.map(voice => ({
            name: voice,
            voice_id: voice,
            preview_url: null,
            lang: voice.startsWith('b') ? 'en-GB' : 'en-US',
        }));
    }

    async previewTtsVoice(voiceId) {
        if (!this.ready) await this.checkReady();
        const voice = this.getVoice(voiceId);
        await this.playAudioGenerator(this.generateTts(getPreviewString(voice.lang), voiceId));
    }

    getVoiceDisplayName(voiceId) { return voiceId; }

    getVoice(voiceName) {
        const defaultVoice = this.settings.defaultVoice || 'af_heart';
        const actualVoiceName = this.voices.includes(voiceName) ? voiceName : defaultVoice;
        return {
            name: actualVoiceName,
            voice_id: actualVoiceName,
            preview_url: null,
            lang: actualVoiceName.startsWith('b') ? 'en-GB' : 'en-US',
        };
    }

    async* generateTts(text, voiceId) {
        if (!this.ready || !this.worker) await this.initializeWorker();
        if (!this.ready || !this.worker) throw new Error('Failed to initialize TTS engine');
        if (text.trim().length === 0) throw new Error('Empty text');

        const voice = this.getVoice(voiceId);
        const requestId = this.nextRequestId++;
        const chunks = splitRecursive(text, 400, ['\n\n', '\n', '.', '?', '!', ',', ' ', '']);
        for (const chunk of chunks) {
            yield await new Promise((resolve, reject) => {
                this.pendingRequests.set(requestId, { resolve, reject });
                this.worker.postMessage({
                    action: 'generateTts',
                    data: { text: chunk, voice: voice.voice_id, speakingRate: this.settings.speakingRate || 1.0, requestId },
                });
            });
        }
    }

    dispose() {
        super.dispose();
        if (this.worker) {
            this.worker.terminate();
            this.worker = null;
        }
    }
}
