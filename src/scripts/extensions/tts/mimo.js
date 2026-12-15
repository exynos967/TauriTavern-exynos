import { SECRET_KEYS } from '../../secrets.js';
import { initVoiceMap } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { MimoTtsProvider };

class MimoTtsProvider extends BaseTtsProvider {
    static models = [
        { id: 'mimo-v2-tts', name: 'MiMo-V2-TTS' },
        { id: 'mimo-v2.5-tts', name: 'MiMo-V2.5-TTS' },
    ];

    static modelVoices = {
        'mimo-v2-tts': [
            { name: 'MiMo Default', voice_id: 'mimo_default', lang: 'zh-CN' },
            { name: 'Chinese Female', voice_id: 'default_zh', lang: 'zh-CN' },
            { name: 'English Female', voice_id: 'default_en', lang: 'en-US' },
        ],
        'mimo-v2.5-tts': [
            { name: 'MiMo Default', voice_id: 'mimo_default', lang: 'zh-CN' },
            { name: 'Bingtang', voice_id: '冰糖', lang: 'zh-CN' },
            { name: 'Moli', voice_id: '茉莉', lang: 'zh-CN' },
            { name: 'Suda', voice_id: '苏打', lang: 'zh-CN' },
            { name: 'Baihua', voice_id: '白桦', lang: 'zh-CN' },
            { name: 'Mia', voice_id: 'Mia', lang: 'en-US' },
            { name: 'Chloe', voice_id: 'Chloe', lang: 'en-US' },
            { name: 'Milo', voice_id: 'Milo', lang: 'en-US' },
            { name: 'Dean', voice_id: 'Dean', lang: 'en-US' },
        ],
    };

    defaultSettings = {
        voiceMap: {},
        model: 'mimo-v2-tts',
        format: 'wav',
        instructions: '',
    };

    get fieldsSchema() {
        return [
            '<div>Use Xiaomi MiMo\'s speech synthesis API.</div><small>Hint: for MiMo V2.5, natural-language style instructions go in the prompt below; inline tags in the text itself also work.</small>',
            { type: 'secret', id: 'mimo_tts_key', dataKey: 'api_key_mimo' },
            {
                type: 'select',
                id: 'mimo_tts_model',
                key: 'model',
                label: 'Model:',
                inputClass: 'text_pole',
                options: MimoTtsProvider.models.map(m => ({ value: m.id, label: m.name })),
                fallbackToDefault: true,
            },
            {
                type: 'select',
                id: 'mimo_tts_format',
                key: 'format',
                label: 'Output Format:',
                inputClass: 'text_pole',
                options: [['wav', 'WAV'], ['mp3', 'MP3']],
                fallbackToDefault: true,
            },
            {
                type: 'textarea',
                id: 'mimo_tts_instructions',
                key: 'instructions',
                label: 'Optional Style Prompt:',
                placeholder: 'Example: Bright, excited tone with a slightly faster pace.',
            },
        ];
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        this.bindSchemaFields(() => { void this.onSettingsChange(); });
        this.bindSecretKeys([{ key: SECRET_KEYS.MIMO, selector: '#mimo_tts_key' }]);
        await this.checkReady();
    }

    async onSettingsChange() {
        const previousModel = this.settings.model;
        super.onSettingsChange();
        if (previousModel !== this.settings.model) {
            this.voices = this.getVoicesForCurrentModel();
            await initVoiceMap();
        }
    }

    async onRefreshClick() {
        this.voices = await this.fetchTtsVoiceObjects();
        await initVoiceMap();
    }

    getVoicesForCurrentModel() {
        return MimoTtsProvider.modelVoices[this.settings.model] || MimoTtsProvider.modelVoices[this.defaultSettings.model];
    }

    async getVoice(voiceName) {
        return await super.getVoice(voiceName, { matchById: true, notFoundMessage: n => `TTS Voice not found: ${n}` });
    }

    async fetchTtsVoiceObjects() {
        return this.getVoicesForCurrentModel();
    }

    async fetchTtsGeneration(inputText, voiceId) {
        return await this.postTtsApi('/api/tts/mimo/generate', {
            text: inputText,
            voiceId: voiceId || 'mimo_default',
            model: this.settings.model,
            format: this.settings.format,
            instructions: this.settings.instructions,
        });
    }
}
