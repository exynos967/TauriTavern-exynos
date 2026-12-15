import { getRequestHeaders } from '../../../script.js';
import { doExtrasFetch, getApiUrl, modules } from '../../extensions.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { EdgeTtsProvider };

const EDGE_TTS_PROVIDER = {
    extras: 'extras',
    plugin: 'plugin',
};

class EdgeTtsProvider extends BaseTtsProvider {
    defaultSettings = {
        voiceMap: {},
        rate: 0,
        provider: EDGE_TTS_PROVIDER.extras,
    };

    get fieldsSchema() {
        return [
            'Microsoft Edge TTS<br>',
            {
                type: 'select',
                id: 'edge_tts_provider',
                key: 'provider',
                label: 'Provider',
                wrap: false,
                options: [[EDGE_TTS_PROVIDER.extras, 'Extras'], [EDGE_TTS_PROVIDER.plugin, 'Plugin']],
            },
            { type: 'range', id: 'edge_tts_rate', key: 'rate', label: 'Rate:', min: -100, max: 100, step: 1, wrap: false },
        ];
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        this.settings.rate = this.settings.rate || 0;
        this.settings.provider = this.settings.provider || EDGE_TTS_PROVIDER.extras;
        this.bindSchemaFields();
        await this.checkReady();
        console.debug('EdgeTTS: Settings loaded');
    }

    async checkReady() {
        await this.throwIfModuleMissing();
        await this.fetchTtsVoiceObjects();
    }

    async onRefreshClick() { return; }

    async fetchTtsVoiceObjects() {
        await this.throwIfModuleMissing();
        const response = await this.doFetch(this.getEndpointUrl('list'));
        if (!response.ok) {
            throw new Error(`HTTP ${response.status}: ${await response.text()}`);
        }
        const responseJson = await response.json();
        return responseJson
            .sort((a, b) => a.Locale.localeCompare(b.Locale) || a.ShortName.localeCompare(b.ShortName))
            .map(x => ({ name: x.ShortName, voice_id: x.ShortName, preview_url: false, lang: x.Locale }));
    }

    async previewTtsVoice(id) {
        await super.previewTtsVoice(id, { readBodyOnError: true });
    }

    async fetchTtsGeneration(inputText, voiceId) {
        await this.throwIfModuleMissing();
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        const response = await this.doFetch(this.getEndpointUrl('generate'), {
            method: 'POST',
            headers: getRequestHeaders(),
            body: JSON.stringify({
                text: inputText,
                voice: voiceId,
                rate: Number(this.settings.rate),
            }),
        });
        if (!response.ok) {
            toastr.error(response.statusText, 'TTS Generation Failed');
            throw new Error(`HTTP ${response.status}: ${await response.text()}`);
        }
        return response;
    }

    doFetch(url, options) {
        if (this.settings.provider === EDGE_TTS_PROVIDER.extras) return doExtrasFetch(url, options);
        if (this.settings.provider === EDGE_TTS_PROVIDER.plugin) return fetch(url, options);
        throw new Error('Invalid TTS Provider');
    }

    getEndpointUrl(action) {
        if (this.settings.provider === EDGE_TTS_PROVIDER.extras) {
            const url = new URL(getApiUrl());
            url.pathname = `/api/edge-tts/${action}`;
            return url.toString();
        }
        if (this.settings.provider === EDGE_TTS_PROVIDER.plugin) {
            return `/api/plugins/edge-tts/${action}`;
        }
        throw new Error('Invalid TTS Provider');
    }

    async throwIfModuleMissing() {
        if (this.settings.provider === EDGE_TTS_PROVIDER.extras && !modules.includes('edge-tts')) {
            throw new Error('Edge TTS module not loaded. Add edge-tts to enable-modules and restart the Extras API.');
        }
        if (this.settings.provider === EDGE_TTS_PROVIDER.plugin && !this.isPluginAvailable()) {
            throw new Error('Edge TTS Server plugin not loaded. Install it from https://github.com/SillyTavern/SillyTavern-EdgeTTS-Plugin and restart the SillyTavern server.');
        }
    }

    async isPluginAvailable() {
        try {
            const result = await fetch('/api/plugins/edge-tts/probe', {
                method: 'POST',
                headers: getRequestHeaders({ omitContentType: true }),
            });
            return result.ok;
        } catch {
            return false;
        }
    }
}
