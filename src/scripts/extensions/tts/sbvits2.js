import { BaseTtsProvider } from './tts-provider-base.js';

export { SBVits2TtsProvider };

class SBVits2TtsProvider extends BaseTtsProvider {
    ready = false;
    separator = '. ';

    processText(text) {
        return text.replace(/\n+/g, '<br>');
    }

    languageLabels = { Chinese: 'ZH', English: 'EN', Japanese: 'JP' };
    langKey2LangCode = { ZH: 'zh-CN', EN: 'en-US', JP: 'ja-JP' };

    defaultSettings = {
        provider_endpoint: 'http://localhost:5000',
        sdp_ratio: 0.2,
        noise: 0.6,
        noisew: 0.8,
        length: 1,
        language: 'JP',
        auto_split: true,
        split_interval: 0.5,
        assist_text: '',
        assist_text_weight: 1,
        style: 'Neutral',
        style_weight: 1,
        reference_audio_path: '',
    };

    get fieldsSchema() {
        return [
            { type: 'select', id: 'sbvits_api_language', key: 'language', label: 'Language', options: this.languageLabels, wrap: false },
            '<label>SBVits2 Settings:</label><br/>',
            { type: 'text', id: 'sbvits_tts_endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', maxlength: 250, wrap: false },
            '<span>Use <a target="_blank" href="https://github.com/litagin02/Style-Bert-VITS2">Style-Bert-VITS2 API Server</a>.</span><br/>',
            { type: 'range', id: 'sbvits_sdp_ratio', key: 'sdp_ratio', label: 'sdp_ratio:', min: 0.0, max: 1, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'sbvits_noise', key: 'noise', label: 'noise:', min: 0.1, max: 2, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'sbvits_noisew', key: 'noisew', label: 'noisew:', min: 0.1, max: 2, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'sbvits_length', key: 'length', label: 'length:', min: 0.0, max: 5, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'checkbox', id: 'sbvits_auto_split', key: 'auto_split', label: 'Enable Text Splitting', wrap: false },
            { type: 'range', id: 'sbvits_split_interval', key: 'split_interval', label: 'split_interval:', min: 0.0, max: 5, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'text', id: 'sbvits_assist_text', key: 'assist_text', label: 'assist_text:', maxlength: 512, wrap: false },
            { type: 'range', id: 'sbvits_assist_text_weight', key: 'assist_text_weight', label: 'assist_text_weight:', min: 0.0, max: 1, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'sbvits_style_weight', key: 'style_weight', label: 'style_weight:', min: 0.0, max: 20, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'text', id: 'sbvits_reference_audio_path', key: 'reference_audio_path', label: 'reference_audio_path:', maxlength: 512, wrap: false },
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
        console.info('SBVits2: Settings loaded');
    }

    async checkReady() {
        await Promise.allSettled([this.fetchTtsVoiceObjects(), this.changeTTSSettings()]);
    }

    async onRefreshClick() { return; }

    async fetchTtsVoiceObjects() {
        const response = await fetch(`${this.settings.provider_endpoint}/models/info`);
        if (!response.ok) {
            throw new Error(`HTTP ${response.status}: ${await response.json()}`);
        }
        const data = await response.json();
        const voices = Object.keys(data).flatMap(key => {
            const { spk2id, style2id } = data[key];
            return Object.entries(spk2id).flatMap(([speaker, speaker_id]) =>
                Object.entries(style2id).map(([style]) => ({
                    name: `${speaker} (${style})`,
                    voice_id: `${key}-${speaker_id}-${style}`,
                    preview_url: false,
                })),
            );
        });
        this.voices = voices;
        return voices;
    }

    async changeTTSSettings() {}

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        const [model_id, speaker_id, ...rest] = voiceId.split('-');
        const style = rest.join('-');
        const params = new URLSearchParams({
            text: inputText.replaceAll('<br>', '\n'),
            model_id,
            speaker_id,
            sdp_ratio: this.settings.sdp_ratio,
            noise: this.settings.noise,
            noisew: this.settings.noisew,
            length: this.settings.length,
            language: this.settings.language,
            auto_split: this.settings.auto_split,
            split_interval: this.settings.split_interval,
            style,
            style_weight: this.settings.style_weight,
        });
        if (this.settings.assist_text) {
            params.append('assist_text', this.settings.assist_text);
            params.append('assist_text_weight', this.settings.assist_text_weight);
        }
        if (this.settings.reference_audio_path) {
            params.append('reference_audio_path', this.settings.reference_audio_path);
        }
        const response = await fetch(`${this.settings.provider_endpoint}/voice?${params.toString()}`, { method: 'POST', headers: {} });
        if (!response.ok) {
            toastr.error(response.statusText, 'TTS Generation Failed');
            throw new Error(`HTTP ${response.status}: ${await response.text()}`);
        }
        return response;
    }

    async previewTtsVoice(id) {
        const lang = this.langKey2LangCode[this.settings.lang] ?? 'ja-JP';
        await super.previewTtsVoice(id, { lang, useVoiceLang: false, readBodyOnError: true });
    }

    async fetchTtsFromHistory(history_item_id) {
        return history_item_id;
    }
}
