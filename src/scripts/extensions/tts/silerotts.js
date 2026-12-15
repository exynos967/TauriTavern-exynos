import { doExtrasFetch, getApiUrl, modules } from '../../extensions.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { SileroTtsProvider };

class SileroTtsProvider extends BaseTtsProvider {
    ready = false;
    separator = ' ';

    defaultSettings = {
        provider_endpoint: 'http://localhost:8001/tts',
        voiceMap: {},
    };

    get fieldsSchema() {
        return [
            { type: 'text', id: 'silero_tts_endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', maxlength: 250, wrap: false },
            '<span><span>Use <a target="_blank" href="https://github.com/SillyTavern/SillyTavern-extras">SillyTavern Extras API</a> or <a target="_blank" href="https://github.com/ouoertheo/silero-api-server">Silero TTS Server</a>.</span></span>',
        ];
    }

    onSettingsChange() {
        super.onSettingsChange();
        this.refreshSession();
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);

        const apiCheckInterval = setInterval(() => {
            if (modules.includes('tts') || modules.includes('silero-tts')) {
                const baseUrl = new URL(getApiUrl());
                baseUrl.pathname = '/api/tts';
                this.settings.provider_endpoint = baseUrl.toString();
                $('#silero_tts_endpoint').val(this.settings.provider_endpoint);
                clearInterval(apiCheckInterval);
            }
        }, 2000);

        this.bindSchemaFields();
        this.refreshSession();
        await this.checkReady();
        console.debug('SileroTTS: Settings loaded');
    }

    async onRefreshClick() { return; }

    async refreshSession() {
        await this.initSession();
    }

    async fetchTtsVoiceObjects() {
        const response = await doExtrasFetch(`${this.settings.provider_endpoint}/speakers`);
        if (!response.ok) {
            throw new Error(`HTTP ${response.status}: ${await response.json()}`);
        }
        return await response.json();
    }

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        const response = await doExtrasFetch(`${this.settings.provider_endpoint}/generate`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', 'Cache-Control': 'no-cache' },
            body: JSON.stringify({ text: inputText, speaker: voiceId, session: 'sillytavern' }),
        });
        if (!response.ok) {
            toastr.error(response.statusText, 'TTS Generation Failed');
            throw new Error(`HTTP ${response.status}: ${await response.text()}`);
        }
        return response;
    }

    async initSession() {
        console.info('Silero TTS: requesting new session');
        try {
            const response = await doExtrasFetch(`${this.settings.provider_endpoint}/session`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json', 'Cache-Control': 'no-cache' },
                body: JSON.stringify({ path: 'sillytavern' }),
            });
            if (!response.ok && response.status !== 404) {
                throw new Error(`HTTP ${response.status}: ${await response.text()}`);
            }
        } catch (error) {
            console.info('Silero TTS: endpoint not available', error);
        }
    }

    async fetchTtsFromHistory(history_item_id) {
        return history_item_id;
    }
}
