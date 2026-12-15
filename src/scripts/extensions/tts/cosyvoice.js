import { BaseTtsProvider } from './tts-provider-base.js';

export { CosyVoiceProvider };

class CosyVoiceProvider extends BaseTtsProvider {
    ready = false;
    separator = '. ';
    audioFormats = ['wav', 'ogg', 'silk', 'mp3', 'flac'];
    languageLabels = { Auto: 'auto' };
    langKey2LangCode = { zh: 'zh-CN', en: 'en-US', ja: 'ja-JP', ko: 'ko-KR' };
    modelTypes = { CosyVoice: 'CosyVoice' };

    defaultSettings = {
        provider_endpoint: 'http://localhost:9880',
        format: 'wav',
        lang: 'auto',
        streaming: false,
    };

    processText(text) { return text; }

    get fieldsSchema() {
        return [
            { type: 'text', id: 'tts_endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', maxlength: 250, event: 'change', wrap: false },
            '<span>Windows users Use <a target="_blank" href="https://github.com/v3ucn/CosyVoice_For_Windows">CosyVoice_For_Windows</a>(Unofficial).</span><br/><span>Macos Users Use <a target="_blank" href="https://github.com/v3ucn/CosyVoice_for_MacOs">CosyVoice_for_MacOs</a>(Unofficial).</span><br/><br/>',
        ];
    }

    onSettingsChange() {
        super.onSettingsChange();
        this.changeTTSSettings();
    }

    async loadSettings(settings) {
        this.mergeSettings(settings, { strict: false });
        this.bindSchemaFields();
        await this.checkReady();
        console.info('ITS: Settings loaded');
    }

    async checkReady() {
        await Promise.allSettled([this.fetchTtsVoiceObjects(), this.changeTTSSettings()]);
    }

    async fetchTtsVoiceObjects() {
        const response = await fetch(`${this.settings.provider_endpoint}/speakers`);
        if (!response.ok) {
            throw new Error(`HTTP ${response.status}: ${await response.json()}`);
        }
        const responseJson = await response.json();
        this.voices = responseJson;
        return responseJson;
    }

    async changeTTSSettings() {}

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        const params = { text: inputText, speaker: voiceId };
        if (this.settings.streaming) params.streaming = 1;
        const response = await fetch(`${this.settings.provider_endpoint}/`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(params),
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
