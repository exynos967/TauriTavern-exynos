import { SECRET_KEYS, secret_state } from '../../secrets.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { AzureTtsProvider };

class AzureTtsProvider extends BaseTtsProvider {
    defaultSettings = {
        region: '',
        voiceMap: {},
    };

    get fieldsSchema() {
        return [{
            type: 'section',
            className: 'azure_tts_settings',
            fields: [
                {
                    type: 'secret',
                    id: 'azure_tts_key',
                    dataKey: 'api_key_azure_tts',
                    headingHref: 'https://portal.azure.com/',
                    headingText: 'Azure TTS Key',
                    buttonText: 'Click to set',
                },
                {
                    type: 'text',
                    id: 'azure_tts_region',
                    key: 'region',
                    label: 'Region:',
                    placeholder: 'e.g. westus',
                    wrap: false,
                    omitValue: true,
                },
                '<hr>',
            ],
        }];
    }

    onSettingsChange() {
        this.voices = [];
        super.onSettingsChange();
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        this.bindSchemaFields();
        this.bindSecretKeys([{ key: SECRET_KEYS.AZURE_TTS, selector: '#azure_tts_key' }]);

        try {
            await this.checkReady();
            console.debug('Azure: Settings loaded');
        } catch {
            console.debug('Azure: Settings loaded, but not ready');
        }
    }

    async checkReady() {
        if (secret_state[SECRET_KEYS.AZURE_TTS]) {
            await this.fetchTtsVoiceObjects();
        } else {
            this.voices = [];
        }
    }

    async fetchTtsVoiceObjects() {
        if (!secret_state[SECRET_KEYS.AZURE_TTS]) {
            console.warn('Azure TTS API Key not set');
            return [];
        }
        if (!this.settings.region) {
            console.warn('Azure TTS region not set');
            return [];
        }

        const response = await this.postTtsApi('/api/azure/list', { region: this.settings.region }, { toastOnError: false });
        const responseJson = await response.json();
        return responseJson
            .sort((a, b) => a.Locale.localeCompare(b.Locale) || a.ShortName.localeCompare(b.ShortName))
            .map(x => ({ name: x.ShortName, voice_id: x.ShortName, preview_url: false, lang: x.Locale }));
    }

    async previewTtsVoice(id) {
        await super.previewTtsVoice(id, { readBodyOnError: true });
    }

    async fetchTtsGeneration(text, voiceId) {
        if (!secret_state[SECRET_KEYS.AZURE_TTS]) {
            throw new Error('Azure TTS API Key not set');
        }
        if (!this.settings.region) {
            throw new Error('Azure TTS region not set');
        }

        return await this.postTtsApi('/api/azure/generate', {
            text,
            voice: voiceId,
            region: this.settings.region,
        });
    }
}
