import { getPreviewString } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { TtsWebuiProvider };

class TtsWebuiProvider extends BaseTtsProvider {
    audioContext = null;
    audioWorkletNode = null;
    currentVolume = 1.0; // Track current volume

    defaultSettings = {
        voiceMap: {},
        model: 'chatterbox',
        speed: 1,
        volume: 1.0,
        available_voices: [''],
        provider_endpoint: 'http://127.0.0.1:7778/v1/audio/speech',
        streaming: true,
        stream_chunk_size: 100,
        desired_length: 80,
        max_length: 200,
        halve_first_chunk: true,
        exaggeration: 0.5,
        cfg_weight: 0.5,
        temperature: 0.8,
        device: 'auto',
        dtype: 'float32',
        cpu_offload: false,
        chunked: true,
        cache_voice: false,
        tokens_per_slice: 1000,
        remove_milliseconds: 45,
        remove_milliseconds_start: 25,
        chunk_overlap_method: 'zero',
        seed: -1,
    };

    get fieldsSchema() {
        const row = (fields, cls = 'flex gap10px marginBot10') => ({ type: 'row', className: cls, fields });
        const col = 'flex1 flexFlowColumn';
        const cbCls = 'checkbox_label alignItemsCenter flexGap5';
        return [
            '<h4 class="textAlignCenter">TTS WebUI Settings</h4>',
            row([{ type: 'text', id: 'tts_webui_endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', maxlength: 500, wrap: col }], 'flex gap10px marginBot10 alignItemsFlexEnd'),
            row([
                { type: 'text', id: 'tts_webui_model', key: 'model', label: 'Model:', maxlength: 500, wrap: col },
                { type: 'text', id: 'tts_webui_voices', key: 'available_voices', label: 'Available Voices (comma separated):', wrap: col, formatInput: v => Array.isArray(v) ? v.join() : String(v ?? ''), parse: v => String(v ?? '').split(',') },
            ]),
            row([
                { type: 'checkbox', id: 'tts_webui_streaming', key: 'streaming', label: 'Streaming', labelClass: cbCls, wrap: col },
                { type: 'range', id: 'tts_webui_volume', key: 'volume', label: 'Volume:', min: 0, max: 2, step: 0.1, initialOutput: true, wrap: col },
            ]),
            '<hr><h4 class="textAlignCenter">Generation Settings</h4>',
            row([
                { type: 'range', id: 'tts_webui_exaggeration', key: 'exaggeration', label: 'Exaggeration:', min: 0, max: 2, step: 0.1, initialOutput: true, wrap: col },
                { type: 'range', id: 'tts_webui_cfg_weight', key: 'cfg_weight', label: 'CFG Weight:', min: 0, max: 2, step: 0.1, initialOutput: true, wrap: col },
            ]),
            row([
                { type: 'range', id: 'tts_webui_temperature', key: 'temperature', label: 'Temperature:', min: 0, max: 2, step: 0.1, initialOutput: true, wrap: col },
                { type: 'text', id: 'tts_webui_seed', key: 'seed', label: 'Seed (-1 for random):', parse: v => parseInt(v) || -1, wrap: col },
            ]),
            '<hr><h4 class="textAlignCenter">Chunking</h4>',
            row([
                { type: 'checkbox', id: 'tts_webui_chunked', key: 'chunked', label: 'Split prompt into chunks', labelClass: cbCls, wrap: col },
                { type: 'checkbox', id: 'tts_webui_halve_first_chunk', key: 'halve_first_chunk', label: 'Halve First Chunk', labelClass: cbCls, wrap: col },
            ]),
            row([
                { type: 'range', id: 'tts_webui_desired_length', key: 'desired_length', label: 'Desired Length:', min: 25, max: 300, step: 5, initialOutput: true, wrap: col },
                { type: 'range', id: 'tts_webui_max_length', key: 'max_length', label: 'Max Length:', min: 50, max: 450, step: 5, initialOutput: true, wrap: col },
            ]),
            '<hr><h4 class="textAlignCenter">Model</h4>',
            row([
                { type: 'select', id: 'tts_webui_device', key: 'device', label: 'Device:', options: [['auto', 'Auto'], ['cuda', 'CUDA'], ['mps', 'MPS'], ['cpu', 'CPU']], wrap: col },
                { type: 'select', id: 'tts_webui_dtype', key: 'dtype', label: 'Data Type:', options: [['float32', 'Float32'], ['float16', 'Float16'], ['bfloat16', 'BFloat16']], wrap: col },
            ]),
            row([
                { type: 'checkbox', id: 'tts_webui_cpu_offload', key: 'cpu_offload', label: 'CPU Offload', labelClass: cbCls, wrap: col },
                '<div class="flex1"></div>',
            ]),
            '<hr><h4 class="textAlignCenter">Streaming (Advanced Settings)</h4>',
            row([
                { type: 'range', id: 'tts_webui_tokens_per_slice', key: 'tokens_per_slice', label: 'Tokens Per Slice:', min: 15, max: 1000, step: 1, initialOutput: true, wrap: col },
                { type: 'select', id: 'tts_webui_chunk_overlap_method', key: 'chunk_overlap_method', label: 'Chunk Overlap Method:', options: [['zero', 'Zero'], ['full', 'Full']], wrap: col },
            ]),
            row([
                { type: 'range', id: 'tts_webui_remove_milliseconds', key: 'remove_milliseconds', label: 'Remove Milliseconds:', min: 0, max: 100, step: 1, initialOutput: true, wrap: col },
                { type: 'range', id: 'tts_webui_remove_milliseconds_start', key: 'remove_milliseconds_start', label: 'Remove Milliseconds Start:', min: 0, max: 100, step: 1, initialOutput: true, wrap: col },
            ]),
        ];
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        this.bindSchemaFields();
        await this.checkReady();
        console.debug('OpenAI Compatible TTS: Settings loaded');
    }

    onSettingsChange() {
        this.readSchemaFields();
        this.setVolume(this.settings.volume);
        super.onSettingsChange();
    }

    async onRefreshClick() {
        await this.fetchTtsVoiceObjects();
        console.info('TTS voices refreshed');
    }

    async generateTts(text, voiceId) {
        const response = await this.fetchTtsGeneration(text, voiceId);

        if (this.settings.streaming) {
            // Stream audio in real-time
            await this.processStreamingAudio(response);
            // Return empty string since audio is already played via AudioWorklet
            return '';
        }

        return response;
    }

    async fetchTtsVoiceObjects() {
        // Try to fetch voices from the provider endpoint
        try {
            const voicesEndpoint = this.settings.provider_endpoint.replace('/speech', '/voices/' + this.settings.model);
            const response = await fetch(voicesEndpoint);

            if (!response.ok) {
                throw new Error(`HTTP ${response.status}`);
            }

            const responseJson = await response.json();
            console.info('Discovered voices from provider:', responseJson);

            this.voices = responseJson.voices.map(({ value, label }) => ({
                name: label,
                voice_id: value,
                lang: 'en-US',
            }));

            return this.voices;
        } catch (error) {
            console.warn('Voice discovery failed, using configured voices:', error);
        }

        // Fallback to configured voices
        this.voices = this.settings.available_voices.map(name => ({
            name, voice_id: name, lang: 'en-US',
        }));

        return this.voices;
    }

    async initAudioWorklet(wavSampleRate) {
        this.audioContext = new (window.AudioContext || window.webkitAudioContext)({ sampleRate: wavSampleRate });

        // Load the PCM processor from separate file
        const processorUrl = './scripts/extensions/tts/lib/pcm-processor.js';
        await this.audioContext.audioWorklet.addModule(processorUrl);
        this.audioWorkletNode = new AudioWorkletNode(this.audioContext, 'pcm-processor');
        this.audioWorkletNode.connect(this.audioContext.destination);
    }

    parseWavHeader(buffer) {
        const view = new DataView(buffer);
        // Sample rate is at bytes 24-27 (little endian)
        const sampleRate = view.getUint32(24, true);
        // Number of channels is at bytes 22-23 (little endian)
        const channels = view.getUint16(22, true);
        // Bits per sample is at bytes 34-35 (little endian)
        const bitsPerSample = view.getUint16(34, true);

        return { sampleRate, channels, bitsPerSample };
    }

    async processStreamingAudio(response) {
        if (!response.ok) {
            throw new Error(`HTTP ${response.status}`);
        }

        const reader = response.body.getReader();
        let headerParsed = false;
        let wavInfo = null;

        const processStream = async ({ done, value }) => {
            if (done) {
                return;
            }

            if (!headerParsed) {
                // Parse WAV header to get sample rate
                wavInfo = this.parseWavHeader(value.buffer);
                console.log('WAV Info:', wavInfo);

                // Initialize AudioWorklet with correct sample rate
                await this.initAudioWorklet(wavInfo.sampleRate);

                // Skip WAV header (first 44 bytes typically)
                const pcmData = value.slice(44);
                this.audioWorkletNode.port.postMessage({ pcmData });
                headerParsed = true;

                const next = await reader.read();
                return processStream(next);
            }

            // Send PCM data to AudioWorklet for immediate playback
            this.audioWorkletNode.port.postMessage({ pcmData: value });
            const next = await reader.read();
            return processStream(next);
        };

        const firstChunk = await reader.read();
        await processStream(firstChunk);
    }

    async previewTtsVoice(voiceId) {
        this.audioElement.pause();
        this.audioElement.currentTime = 0;

        const text = getPreviewString('en-US');
        const response = await this.fetchTtsGeneration(text, voiceId);

        if (this.settings.streaming) {
            // Use shared streaming method
            await this.processStreamingAudio(response);
        } else {
            // For non-streaming, response is a fetch Response object
            if (!response.ok) {
                throw new Error(`HTTP ${response.status}`);
            }

            const audio = await response.blob();
            const url = URL.createObjectURL(audio);
            this.audioElement.src = url;
            this.audioElement.play();
            this.audioElement.onended = () => URL.revokeObjectURL(url);
        }
    }

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);

        const settings = this.settings;
        const streaming = settings.streaming;

        const chatterboxParams = [
            'desired_length',
            'max_length',
            'halve_first_chunk',
            'exaggeration',
            'cfg_weight',
            'temperature',
            'device',
            'dtype',
            'cpu_offload',
            'chunked',
            'cache_voice',
            'tokens_per_slice',
            'remove_milliseconds',
            'remove_milliseconds_start',
            'chunk_overlap_method',
            'seed',
        ];
        const getParams = settings => Object.fromEntries(
            Object.entries(settings).filter(([key]) =>
                chatterboxParams.includes(key),
            ),
        );

        const requestBody = {
            model: settings.model,
            voice: voiceId,
            input: inputText,
            response_format: 'wav',
            speed: settings.speed,
            stream: streaming,
            params: getParams(settings),
        };

        const headers = {
            'Content-Type': 'application/json',
            'Cache-Control': streaming ? 'no-cache' : undefined,
        };

        if (streaming) {
            headers['Cache-Control'] = 'no-cache';
        }

        const response = await fetch(settings.provider_endpoint, {
            method: 'POST',
            headers,
            body: JSON.stringify(requestBody),
        });

        if (!response.ok) {
            toastr.error(response.statusText, 'TTS Generation Failed');
            throw new Error(
                `HTTP ${response.status}: ${await response.text()}`,
            );
        }

        return response;
    }

    setVolume(volume) {
        // Clamp volume between 0.0 and 2.0 (0% to 200%)
        this.currentVolume = Math.max(0, Math.min(2.0, volume));

        // Set volume for regular audio element (non-streaming)
        this.audioElement.volume = Math.min(this.currentVolume, 1.0); // HTML audio element max is 1.0

        // Set volume for AudioWorklet (streaming)
        if (this.audioWorkletNode) {
            this.audioWorkletNode.port.postMessage({ volume: this.currentVolume });
        }
    }
}
