import { SECRET_KEYS, secret_state } from '../../secrets.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { GrokTtsProvider };

const PREVIEW_LANGUAGE_MAP = {
    auto: 'en-US', en: 'en-US', 'ar-EG': 'ar-SA', 'ar-SA': 'ar-SA', 'ar-AE': 'ar-SA',
    bn: 'en-US', zh: 'zh-CN', fr: 'fr-FR', de: 'de-DE', hi: 'hi-IN', id: 'id-ID',
    it: 'it-IT', ja: 'ja-JP', ko: 'ko-KR', 'pt-BR': 'pt-BR', 'pt-PT': 'pt-PR',
    ru: 'ru-RU', 'es-MX': 'es-MX', 'es-ES': 'es-ES', tr: 'tr-TR', vi: 'vi-VN',
};

class GrokTtsProvider extends BaseTtsProvider {
    static voices = [
        { name: 'Ara', voice_id: 'ara', lang: 'en-US' },
        { name: 'Eve', voice_id: 'eve', lang: 'en-US' },
        { name: 'Leo', voice_id: 'leo', lang: 'en-US' },
        { name: 'Rex', voice_id: 'rex', lang: 'en-US' },
        { name: 'Sal', voice_id: 'sal', lang: 'en-US' },
    ];

    static languages = [
        { value: 'auto', label: 'Auto Detect' }, { value: 'en', label: 'English' },
        { value: 'ar-EG', label: 'Arabic (Egypt)' }, { value: 'ar-SA', label: 'Arabic (Saudi Arabia)' },
        { value: 'ar-AE', label: 'Arabic (UAE)' }, { value: 'bn', label: 'Bengali' },
        { value: 'zh', label: 'Chinese (Simplified)' }, { value: 'fr', label: 'French' },
        { value: 'de', label: 'German' }, { value: 'hi', label: 'Hindi' },
        { value: 'id', label: 'Indonesian' }, { value: 'it', label: 'Italian' },
        { value: 'ja', label: 'Japanese' }, { value: 'ko', label: 'Korean' },
        { value: 'pt-BR', label: 'Portuguese (Brazil)' }, { value: 'pt-PT', label: 'Portuguese (Portugal)' },
        { value: 'ru', label: 'Russian' }, { value: 'es-MX', label: 'Spanish (Mexico)' },
        { value: 'es-ES', label: 'Spanish (Spain)' }, { value: 'tr', label: 'Turkish' },
        { value: 'vi', label: 'Vietnamese' },
    ];

    defaultSettings = {
        voiceMap: {},
        language: 'auto',
        codec: 'mp3',
        sampleRate: 24000,
        bitRate: 128000,
    };

    get fieldsSchema() {
        return [
            '<div>Use xAI\'s Grok TTS endpoint.</div><small>Hint: save your xAI API key in the key manager to use Grok TTS here.</small>',
            { type: 'secret', id: 'grok_tts_key', dataKey: 'api_key_xai' },
            { type: 'select', id: 'grok_tts_language', key: 'language', label: 'Language:', inputClass: 'text_pole', options: GrokTtsProvider.languages, fallbackToDefault: true },
        ];
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        this.bindSchemaFields();
        this.bindSecretKeys([{ key: SECRET_KEYS.XAI, selector: '#grok_tts_key' }]);
        await this.checkReady();
    }

    async getVoice(voiceName) {
        return await super.getVoice(voiceName, { matchById: true, notFoundMessage: n => `TTS Voice not found: ${n}` });
    }

    async fetchTtsVoiceObjects() {
        if (!secret_state[SECRET_KEYS.XAI]) {
            return GrokTtsProvider.voices;
        }

        const response = await this.postTtsApi('/api/tts/grok/voices', undefined, { toastOnError: false });
        const payload = await response.json();
        const voices = Array.isArray(payload?.voices) ? payload.voices : [];
        const mappedVoices = voices.map(voice => ({
            name: String(voice?.name || voice?.voice_id || 'Unknown'),
            voice_id: String(voice?.voice_id || '').toLowerCase(),
            lang: 'en-US',
        })).filter(voice => voice.voice_id);

        if (!mappedVoices.length) {
            throw new Error('Grok voice list response did not include any voices');
        }
        return mappedVoices;
    }

    async previewTtsVoice(voiceId) {
        await super.previewTtsVoice(voiceId, { lang: this.mapXaiLanguageToPreviewLanguage(this.settings.language) });
    }

    mapXaiLanguageToPreviewLanguage(language) {
        return PREVIEW_LANGUAGE_MAP[language] || 'en-US';
    }

    async fetchTtsGeneration(inputText, voiceId) {
        return await this.postTtsApi('/api/tts/grok/generate', {
            text: inputText,
            voiceId: String(voiceId || 'eve').toLowerCase(),
            language: this.settings.language || 'auto',
            outputFormat: {
                codec: this.settings.codec,
                sampleRate: this.settings.sampleRate,
                bitRate: this.settings.bitRate,
            },
        });
    }
}
