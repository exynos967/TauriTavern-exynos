import { splitRecursive } from '../../utils.js';
import { getPreviewString } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export class PollinationsTtsProvider extends BaseTtsProvider {
    defaultSettings = {
        model: 'openai-audio',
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
            console.debug('Pollinations TTS: Settings loaded');
        } catch {
            console.debug('Pollinations TTS: Settings loaded, but not ready');
        }
    }

    async getVoice(voiceName) {
        return await super.getVoice(voiceName, { matchById: true });
    }

    generateTts(text, voiceId) {
        return this.fetchTtsGeneration(text, voiceId);
    }

    async fetchTtsVoiceObjects() {
        const response = await this.postTtsApi('/api/speech/pollinations/voices', { model: this.settings.model }, { toastOnError: false });
        const responseJson = await response.json();
        return responseJson.sort().map(x => ({ name: x, voice_id: x, preview_url: false, lang: 'en-US' }));
    }

    async previewTtsVoice(id) {
        const voice = await this.getVoice(id);
        await this.playAudioGenerator(this.generateTts(getPreviewString(voice.lang), id));
    }

    async* fetchTtsGeneration(text, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        for (const chunk of splitRecursive(text, 1000)) {
            yield await this.postTtsApi('/api/speech/pollinations/generate', {
                model: this.settings.model,
                text: `Say exactly this and nothing else:\n${chunk}`,
                voice: voiceId,
            });
        }
    }
}
