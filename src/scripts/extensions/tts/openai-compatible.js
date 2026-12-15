import { SECRET_KEYS } from '../../secrets.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { OpenAICompatibleTtsProvider };

class OpenAICompatibleTtsProvider extends BaseTtsProvider {
    defaultSettings = {
        voiceMap: {},
        model: 'tts-1',
        speed: 1,
        available_voices: ['alloy', 'echo', 'fable', 'onyx', 'nova', 'shimmer'],
        provider_endpoint: 'http://127.0.0.1:8000/v1/audio/speech',
    };

    get fieldsSchema() {
        return [
            '<label for="openai_compatible_tts_endpoint">Provider Endpoint:</label>',
            {
                type: 'row',
                className: 'flex-container alignItemsCenter',
                fields: [
                    { type: 'text', id: 'openai_compatible_tts_endpoint', key: 'provider_endpoint', maxlength: 500, wrap: 'flex1' },
                    '<div id="openai_compatible_tts_key" class="menu_button menu_button_icon manage-api-keys" data-key="api_key_custom_openai_tts"><i class="fa-solid fa-key"></i><span>API Key</span></div>',
                ],
            },
            { type: 'text', id: 'openai_compatible_model', key: 'model', label: 'Model:', maxlength: 500, wrap: false },
            {
                type: 'text',
                id: 'openai_compatible_tts_voices',
                key: 'available_voices',
                label: 'Available Voices (comma separated):',
                wrap: false,
                formatInput: v => Array.isArray(v) ? v.join() : String(v ?? ''),
                parse: v => String(v ?? '').split(','),
            },
            { type: 'range', id: 'openai_compatible_tts_speed', key: 'speed', label: 'Speed:', min: 0.25, max: 4, step: 0.05, wrap: false },
        ];
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        this.bindSchemaFields();
        this.bindSecretKeys([{ key: SECRET_KEYS.CUSTOM_OPENAI_TTS, selector: '#openai_compatible_tts_key' }]);
        await this.checkReady();
        console.debug('OpenAI Compatible TTS: Settings loaded');
    }

    async onRefreshClick() { return; }

    async fetchTtsVoiceObjects() {
        return this.settings.available_voices.map(v => ({ name: v, voice_id: v, lang: 'en-US' }));
    }

    async previewTtsVoice(voiceId) {
        await super.previewTtsVoice(voiceId, { lang: 'en-US', useVoiceLang: false });
    }

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        return await this.postTtsApi('/api/openai/custom/generate-voice', {
            provider_endpoint: this.settings.provider_endpoint,
            model: this.settings.model,
            input: inputText,
            voice: voiceId,
            response_format: 'mp3',
            speed: this.settings.speed,
        });
    }
}
