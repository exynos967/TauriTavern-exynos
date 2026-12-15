import { splitRecursive } from '../../utils.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { GoogleTranslateTtsProvider };

class GoogleTranslateTtsProvider extends BaseTtsProvider {
    defaultSettings = {
        region: '',
        voiceMap: {},
    };

    onSettingsChange() {
        this.voices = [];
        super.onSettingsChange();
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        try {
            await this.checkReady();
            console.debug('Google Translate TTS: Settings loaded');
        } catch {
            console.debug('Google Translate TTS: Settings loaded, but not ready');
        }
    }

    async getVoice(voiceName) {
        return await super.getVoice(voiceName, { matchById: true });
    }

    async fetchTtsVoiceObjects() {
        const response = await this.postTtsApi('/api/google/list-voices', {}, { toastOnError: false });
        const responseJson = await response.json();
        return Object.entries(responseJson)
            .sort((a, b) => a[1].localeCompare(b[1]))
            .map(x => ({ name: x[1], voice_id: x[0], preview_url: false, lang: x[0] }));
    }

    async previewTtsVoice(id) {
        await super.previewTtsVoice(id, { readBodyOnError: true });
    }

    async fetchTtsGeneration(text, voiceId) {
        return await this.postTtsApi('/api/google/generate-voice', {
            text: splitRecursive(text, 200),
            voice: voiceId,
        });
    }
}
