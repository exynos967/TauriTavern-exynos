import { BaseTtsProvider } from './tts-provider-base.js';

export { GptSovitsV2Provider };

class GptSovitsV2Provider extends BaseTtsProvider {
    ready = false;
    separator = '. ';
    audioFormats = ['wav', 'ogg', 'silk', 'mp3', 'flac'];
    languageLabels = { Auto: 'auto' };
    langKey2LangCode = { zh: 'zh-CN', en: 'en-US', ja: 'ja-JP', ko: 'ko-KR' };

    defaultSettings = {
        provider_endpoint: 'http://localhost:9880',
        format: 'wav',
        lang: 'auto',
        streaming: false,
        text_lang: 'zh',
        prompt_lang: 'zh',
    };

    processText(text) { return text; }

    get fieldsSchema() {
        return [
            { type: 'text', id: 'tts_endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', maxlength: 250, event: 'change', wrap: false },
            '<span>Use <a target="_blank" href="https://github.com/v3ucn/GPT-SoVITS-V2">GPT-SoVITS-V2</a>(Unofficial).</span><br/>',
            { type: 'text', id: 'text_lang', key: 'text_lang', label: 'Text Lang(Inference text language):', maxlength: 250, event: 'change', wrap: false },
            { type: 'text', id: 'prompt_lang', key: 'prompt_lang', label: 'Prompt Lang(Reference audio text language):', maxlength: 250, event: 'change', wrap: false },
            '<br/>',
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
        const prompt_text = voiceId.replace(/\[.*?\]/gu, '');
        const response = await fetch(`${this.settings.provider_endpoint}/`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({
                text: inputText,
                prompt_text,
                ref_audio_path: `./参考音频/${voiceId}.wav`,
                text_lang: this.settings.text_lang,
                prompt_lang: this.settings.prompt_lang,
                text_split_method: 'cut5',
                batch_size: 1,
                media_type: 'ogg',
                streaming_mode: 'true',
            }),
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
