import { getPreviewString } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { VITSTtsProvider };

class VITSTtsProvider extends BaseTtsProvider {
    ready = false;
    separator = '. ';
    audioFormats = ['wav', 'ogg', 'silk', 'mp3', 'flac'];
    languageLabels = { Auto: 'auto', Chinese: 'zh', English: 'en', Japanese: 'ja', Korean: 'ko' };
    langKey2LangCode = { zh: 'zh-CN', en: 'en-US', ja: 'ja-JP', ko: 'ko-KR' };
    modelTypes = { VITS: 'VITS', W2V2_VITS: 'W2V2-VITS', BERT_VITS2: 'BERT-VITS2' };

    defaultSettings = {
        provider_endpoint: 'http://localhost:23456',
        format: 'wav',
        lang: 'auto',
        length: 1.0,
        noise: 0.33,
        noisew: 0.4,
        segment_size: 50,
        streaming: false,
        dim_emotion: 0,
        sdp_ratio: 0.2,
        emotion: 0,
        text_prompt: '',
        style_text: '',
        style_weight: 1,
    };

    processText(text) { return text; }

    get fieldsSchema() {
        return [
            { type: 'select', id: 'vits_lang', key: 'lang', label: 'Text Language', options: this.languageLabels, wrap: false },
            '<label>VITS / W2V2-VITS / Bert-VITS2 Settings:</label><br/>',
            { type: 'text', id: 'vits_endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', maxlength: 250, wrap: false },
            '<span>Use <a target="_blank" href="https://github.com/Artrajz/vits-simple-api">vits-simple-api</a>.</span><br/>',
            { type: 'select', id: 'vits_format', key: 'format', label: 'Audio format:', options: this.audioFormats, wrap: false },
            { type: 'range', id: 'vits_length', key: 'length', label: 'Audio length:', min: 0.0, max: 5, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'vits_noise', key: 'noise', label: 'Noise:', min: 0.1, max: 2, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'vits_noisew', key: 'noisew', label: 'SDP noise:', min: 0.1, max: 2, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'vits_segment_size', key: 'segment_size', label: 'Segment Size:', min: 0, max: 1000, step: 1, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'checkbox', id: 'vits_streaming', key: 'streaming', label: 'Streaming', wrap: false },
            '<label>W2V2-VITS Settings:</label><br/>',
            { type: 'number', id: 'vits_dim_emotion', key: 'dim_emotion', label: 'Dimensional emotion:', min: 0, max: 5457, step: 1, event: 'change', rawValue: true, wrap: false },
            '<label>BERT-VITS2 Settings:</label><br/>',
            { type: 'range', id: 'vits_sdp_ratio', key: 'sdp_ratio', label: 'sdp_ratio:', min: 0.0, max: 1, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'range', id: 'vits_emotion', key: 'emotion', label: 'emotion:', min: 0, max: 9, step: 1, event: 'change', rawValue: true, initialOutput: true, wrap: false },
            { type: 'text', id: 'vits_text_prompt', key: 'text_prompt', label: 'Text Prompt:', maxlength: 512, event: 'change', wrap: false },
            { type: 'text', id: 'vits_style_text', key: 'style_text', label: 'Style text:', maxlength: 512, event: 'change', wrap: false },
            { type: 'range', id: 'vits_style_weight', key: 'style_weight', label: 'Style weight', min: 0, max: 1, step: 0.01, event: 'change', rawValue: true, initialOutput: true, wrap: false },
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
        console.info('VITS: Settings loaded');
    }

    async checkReady() {
        await Promise.allSettled([this.fetchTtsVoiceObjects(), this.changeTTSSettings()]);
    }

    async onRefreshClick() { return; }

    async getVoiceById(voiceId) {
        if (this.voices.length === 0) {
            this.voices = await this.fetchTtsVoiceObjects();
        }
        const match = this.voices.find(v => v.voice_id == voiceId);
        if (!match) throw `TTS Voice id ${voiceId} not found`;
        return match;
    }

    async fetchTtsVoiceObjects() {
        const response = await fetch(`${this.settings.provider_endpoint}/voice/speakers`);
        if (!response.ok) {
            throw new Error(`HTTP ${response.status}: ${await response.json()}`);
        }
        const jsonData = await response.json();
        const voices = [];
        for (const modelType of Object.values(this.modelTypes)) {
            jsonData[modelType].forEach(voice => {
                voices.push({
                    name: `[${modelType}] ${voice.name} (${voice.lang})`,
                    voice_id: `${modelType}&${voice.id}`,
                    preview_url: false,
                    lang: voice.lang,
                });
            });
        }
        this.voices = voices;
        return voices;
    }

    async changeTTSSettings() {}

    async fetchTtsGeneration(inputText, voiceId, lang = null, forceNoStreaming = false) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        const streaming = !forceNoStreaming && this.settings.streaming;
        const [model_type, speaker_id] = voiceId.split('&');
        const params = new URLSearchParams({
            text: inputText,
            id: speaker_id,
            lang: lang ?? this.settings.lang,
            length: this.settings.length,
            noise: this.settings.noise,
            noisew: this.settings.noisew,
            segment_size: this.settings.segment_size,
        });
        if (streaming) params.append('streaming', streaming);
        else params.append('format', this.settings.format);

        if (model_type == this.modelTypes.W2V2_VITS) {
            params.append('emotion', this.settings.dim_emotion);
        } else if (model_type == this.modelTypes.BERT_VITS2) {
            params.append('sdp_ratio', this.settings.sdp_ratio);
            params.append('emotion', this.settings.emotion);
            if (this.settings.text_prompt) params.append('text_prompt', this.settings.text_prompt);
            if (this.settings.style_text) {
                params.append('style_text', this.settings.style_text);
                params.append('style_weight', this.settings.style_weight);
            }
        }

        const url = `${this.settings.provider_endpoint}/voice/${model_type.toLowerCase()}`;
        if (streaming) return `${url}?${params.toString()}`;

        const response = await fetch(url, {
            method: 'POST',
            headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
            body: params,
        });
        if (!response.ok) {
            toastr.error(response.statusText, 'TTS Generation Failed');
            throw new Error(`HTTP ${response.status}: ${await response.text()}`);
        }
        return response;
    }

    async previewTtsVoice(id) {
        this.audioElement.pause();
        this.audioElement.currentTime = 0;
        const voice = await this.getVoiceById(id);
        const lang = voice.lang.includes(this.settings.lang) ? this.settings.lang : voice.lang[0];
        const response = await this.fetchTtsGeneration(getPreviewString(this.langKey2LangCode[lang]), id, lang, true);
        if (typeof response !== 'string') {
            await this.playAudioResponse(response, { readBodyOnError: true });
        }
    }

    async fetchTtsFromHistory(history_item_id) {
        return history_item_id;
    }
}
