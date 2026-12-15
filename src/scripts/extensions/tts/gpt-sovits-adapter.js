import { getCharacters } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { GptSoVITSAdapterProvider };

class GptSoVITSAdapterProvider extends BaseTtsProvider {
    ready = false;
    separator = '. ';
    audioFormats = ['wav', 'ogg', 'silk', 'mp3', 'flac'];
    langKey2LangCode = { zh: 'zh-CN', en: 'en-US', ja: 'ja-JP', ko: 'ko-KR' };

    defaultSettings = {
        provider_endpoint: 'http://localhost:9881',
        format: 'wav',
        lang: 'auto',
        streaming: false,
        text_lang: 'zh',
        media_type: 'auto',
    };

    processText(text) { return text; }

    get fieldsSchema() {
        return [
            { type: 'text', id: 'gpt_sovits_adapter_tts_endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', maxlength: 250, event: 'change', wrap: 'flex1' },
            '<span>Use <a target="_blank" href="https://github.com/guoql666/GPT-SoVITS_sillytavern_adapter">GPT-SoVITS-adapter</a>.</span><br/>',
            {
                type: 'select',
                id: 'text_lang',
                key: 'text_lang',
                label: 'Text Lang(Inference text language):',
                inputClass: 'text_pole',
                wrap: false,
                options: [['zh', 'Chinese'], ['en', 'English'], ['ja', 'Japanese'], ['ko', 'Korean']],
            },
            {
                type: 'select',
                id: 'media_type',
                key: 'media_type',
                label: 'Media Type:',
                inputClass: 'text_pole',
                wrap: false,
                options: [['auto', 'Auto'], ['wav', 'WAV'], ['mp3', 'MP3'], ['ogg', 'OGG'], ['silk', 'SILK'], ['flac', 'FLAC']],
            },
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

    async previewTtsVoice(voiceId) {
        const lang = this.langKey2LangCode[this.settings.text_lang] || 'zh-CN';
        await super.previewTtsVoice(voiceId, { lang, useVoiceLang: false });
    }

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        const response = await fetch(`${this.settings.provider_endpoint}/`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({
                text: inputText,
                card_name: getCharacters(false),
                use_st_adapter: true,
                target_voice: voiceId,
                text_lang: this.settings.text_lang,
                text_split_method: 'cut5',
                batch_size: 1,
                media_type: this.settings.media_type,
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
