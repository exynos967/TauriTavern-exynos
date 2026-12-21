import { getRequestHeaders } from '../../../script.js';
import { oai_settings } from '../../openai.js';
import { isValidUrl } from '../../utils.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export class GoogleNativeTtsProvider extends BaseTtsProvider {
    defaultSettings = {
        voiceMap: {},
        model: 'gemini-3.8-flash-lite-tts',
        apiType: 'makersuite',
    };

    get fieldsSchema() {
        return [
            '<small>Hint: Save an API key in the Google AI Studio/Vertex AI connection settings</small>',
            {
                type: 'section',
                id: 'google-native-tts-settings',
                fields: [
                    {
                        type: 'select',
                        id: 'google-tts-api-type',
                        key: 'apiType',
                        label: 'API Type:',
                        options: [
                            ['makersuite', 'Google AI Studio (MakerSuite)'],
                            ['vertexai', 'Google Vertex AI (unsupported)', true],
                        ],
                    },
                    {
                        type: 'select',
                        id: 'google-tts-model',
                        key: 'model',
                        label: 'Model:',
                        options: [
                            ['gemini-3.8-flash-lite-tts', 'Gemini 3.8 Flash-Lite TTS'],
                            ['gemini-3.8-flash-tts', 'Gemini 3.8 Flash TTS'],
                            ['gemini-2.5-flash-preview-tts', 'Gemini 2.5 Flash Preview TTS'],
                            ['gemini-2.5-pro-preview-tts', 'Gemini 2.5 Pro Preview TTS'],
                            ['gemini-3.1-flash-tts-preview', 'Gemini 3.1 Flash TTS Preview'],
                        ],
                    },
                ],
            },
        ];
    }

    async loadSettings(settings) {
        this.mergeSettings(settings, { strict: false });
        this.bindSchemaFields();
        try {
            await this.checkReady();
            console.debug('Google TTS: Settings loaded');
        } catch (err) {
            console.warn('Google TTS: Settings loaded, but not ready.', err.message);
        }
    }

    onSettingsChange() {
        this.voices = [];
        super.onSettingsChange();
    }

    async getVoice(voiceName) {
        return await super.getVoice(voiceName, { matchById: true });
    }

    async parseJsonError(response) {
        let errorMessage = `HTTP ${response.status}: ${response.statusText}`;
        try {
            const errorJson = await response.json();
            if (errorJson.error) errorMessage = errorJson.error;
        } catch {
            // Non-JSON response keeps HTTP status message.
        }
        return new Error(errorMessage);
    }

    async fetchTtsVoiceObjects() {
        const response = await fetch('/api/google/list-native-voices', {
            method: 'POST',
            headers: getRequestHeaders(),
            body: JSON.stringify({}),
        });
        if (!response.ok) {
            throw await this.parseJsonError(response);
        }
        const responseJson = await response.json();
        if (!responseJson.voices || !Array.isArray(responseJson.voices)) {
            throw new Error('Invalid response format: voices array not found');
        }
        this.voices = responseJson.voices;
        console.info(`Google TTS: Loaded ${this.voices.length} voices`);
        return this.voices;
    }

    async previewTtsVoice(id) {
        try {
            await super.previewTtsVoice(id);
        } catch (error) {
            console.error('TTS Preview Error:', error);
            toastr.error(`Could not generate preview: ${error.message}`);
        }
    }

    async fetchTtsGeneration(text, voiceId) {
        console.info(`Generating native Google TTS for voice_id ${voiceId}`);
        const useReverseProxy = oai_settings.reverse_proxy && isValidUrl(oai_settings.reverse_proxy);

        const response = await fetch('/api/google/generate-native-tts', {
            method: 'POST',
            headers: getRequestHeaders(),
            body: JSON.stringify({
                text,
                voice: voiceId,
                model: this.settings.model,
                api: this.settings.apiType,
                reverse_proxy: useReverseProxy ? oai_settings.reverse_proxy : '',
                proxy_password: useReverseProxy ? oai_settings.proxy_password : '',
                vertexai_auth_mode: oai_settings.vertexai_auth_mode,
                vertexai_region: oai_settings.vertexai_region,
                vertexai_express_project_id: oai_settings.vertexai_express_project_id,
            }),
        });
        if (!response.ok) {
            throw await this.parseJsonError(response);
        }
        return response;
    }
}
