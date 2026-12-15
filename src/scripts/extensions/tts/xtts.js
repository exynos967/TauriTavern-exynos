import { doExtrasFetch, getApiUrl, modules } from '../../extensions.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { XTTSTtsProvider };

class XTTSTtsProvider extends BaseTtsProvider {
    ready = false;
    separator = '. ';

    processText(text) {
        return text.replace(/…/g, '...').replace(/["“”‘’]/g, '').replace(/\.+/g, '.');
    }

    languageLabels = {
        Arabic: 'ar', 'Brazilian Portuguese': 'pt', Chinese: 'zh-cn', Czech: 'cs',
        Dutch: 'nl', English: 'en', French: 'fr', German: 'de', Italian: 'it',
        Polish: 'pl', Russian: 'ru', Spanish: 'es', Turkish: 'tr', Japanese: 'ja',
        Korean: 'ko', Hungarian: 'hu', Hindi: 'hi',
    };

    defaultSettings = {
        provider_endpoint: 'http://localhost:8020',
        language: 'en',
        temperature: 0.75,
        length_penalty: 1.0,
        repetition_penalty: 5.0,
        top_k: 50,
        top_p: 0.85,
        speed: 1,
        enable_text_splitting: true,
        stream_chunk_size: 100,
        voiceMap: {},
        streaming: false,
    };

    get fieldsSchema() {
        return [
            { type: 'select', id: 'xtts_api_language', key: 'language', label: 'Language', options: this.languageLabels, wrap: false },
            '<label>XTTS Settings:</label><br/>',
            { type: 'text', id: 'xtts_tts_endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', maxlength: 250, wrap: false },
            '<span>Use <a target="_blank" href="https://github.com/daswer123/xtts-api-server">XTTSv2 TTS Server</a>.</span>',
            { type: 'checkbox', id: 'xtts_tts_streaming', key: 'streaming', labelHtml: '<span>Streaming <small>(RVC not supported)</small></span>', wrap: false },
            { type: 'range', id: 'xtts_speed', outputId: 'xtts_tts_speed_output', key: 'speed', label: 'Speed:', min: 0.5, max: 2, step: 0.01, rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'xtts_temperature', outputId: 'xtts_tts_temperature_output', key: 'temperature', label: 'Temperature:', min: 0.01, max: 1, step: 0.01, rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'xtts_length_penalty', key: 'length_penalty', label: 'Length Penalty:', min: 0.5, max: 2, step: 0.1, rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'xtts_repetition_penalty', key: 'repetition_penalty', label: 'Repetition Penalty:', min: 1, max: 10, step: 0.1, rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'xtts_top_k', key: 'top_k', label: 'Top K:', min: 0, max: 100, step: 1, rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'xtts_top_p', key: 'top_p', label: 'Top P:', min: 0, max: 1, step: 0.01, rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'xtts_stream_chunk_size', key: 'stream_chunk_size', label: 'Stream Chunk Size:', min: 100, max: 400, step: 1, rawValue: true, initialOutput: true, wrap: false },
            { type: 'checkbox', id: 'xtts_enable_text_splitting', key: 'enable_text_splitting', label: 'Enable Text Splitting', wrap: false },
        ];
    }

    onSettingsChange() {
        super.onSettingsChange();
        this.changeTTSSettings();
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);

        const apiCheckInterval = setInterval(() => {
            if (modules.includes('tts') || modules.includes('xtts-tts')) {
                const baseUrl = new URL(getApiUrl());
                baseUrl.pathname = '/api/tts';
                this.settings.provider_endpoint = baseUrl.toString();
                $('#xtts_tts_endpoint').val(this.settings.provider_endpoint);
                clearInterval(apiCheckInterval);
            }
        }, 2000);

        this.bindSchemaFields();
        await this.checkReady();
        console.debug('XTTS: Settings loaded');
    }

    async checkReady() {
        await Promise.allSettled([this.fetchTtsVoiceObjects(), this.changeTTSSettings()]);
    }

    async onRefreshClick() { return; }

    async fetchTtsVoiceObjects() {
        const response = await doExtrasFetch(`${this.settings.provider_endpoint}/speakers`);
        if (!response.ok) {
            throw new Error(`HTTP ${response.status}: ${await response.json()}`);
        }
        return await response.json();
    }

    async changeTTSSettings() {
        if (!this.settings.provider_endpoint) return;
        return await doExtrasFetch(`${this.settings.provider_endpoint}/set_tts_settings`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', 'Cache-Control': 'no-cache' },
            body: JSON.stringify({
                temperature: this.settings.temperature,
                speed: this.settings.speed,
                length_penalty: this.settings.length_penalty,
                repetition_penalty: this.settings.repetition_penalty,
                top_p: this.settings.top_p,
                top_k: this.settings.top_k,
                enable_text_splitting: this.settings.enable_text_splitting,
                stream_chunk_size: this.settings.stream_chunk_size,
            }),
        });
    }

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);

        if (this.settings.streaming) {
            const params = new URLSearchParams({
                text: inputText,
                speaker_wav: voiceId,
                language: this.settings.language,
            });
            return `${this.settings.provider_endpoint}/tts_stream/?${params.toString()}`;
        }

        const response = await doExtrasFetch(`${this.settings.provider_endpoint}/tts_to_audio/`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', 'Cache-Control': 'no-cache' },
            body: JSON.stringify({ text: inputText, speaker_wav: voiceId, language: this.settings.language }),
        });
        if (!response.ok) {
            toastr.error(response.statusText, 'TTS Generation Failed');
            throw new Error(`HTTP ${response.status}: ${await response.text()}`);
        }
        return response;
    }

    async fetchTtsFromHistory(history_item_id) {
        return history_item_id;
    }
}
