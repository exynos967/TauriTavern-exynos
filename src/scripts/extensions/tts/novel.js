import { POPUP_TYPE, callGenericPopup } from '../../popup.js';
import { splitRecursive } from '../../utils.js';
import { getPreviewString, initVoiceMap, saveTtsProviderSettings } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { NovelTtsProvider };

const NOVEL_VOICES = [
    'Ligeia', 'Aini', 'Orea', 'Claea', 'Lim', 'Aurae', 'Naia', 'Aulon', 'Elei', 'Ogma', 'Raid', 'Pega', 'Lam',
];

class NovelTtsProvider extends BaseTtsProvider {
    defaultSettings = {
        voiceMap: {},
        customVoices: [],
    };

    processText(text) {
        return text.replace(/~/g, '.').replace(/\*/g, '');
    }

    get settingsHtml() {
        return `
        <div class="novel_tts_hints">
            <div>Use NovelAI's TTS engine.</div>
            <div>
                The default Voice IDs are only examples. Add custom voices and Novel will create a new random voice for it.
                Feel free to try different options!
            </div>
            <i>Hint: Save an API key in the NovelAI API settings to use it here.</i>
        </div>
        <label for="tts-novel-custom-voices-add">Custom Voices</label>
        <div class="tts_custom_voices">
            <select id="tts-novel-custom-voices-select"></select>
            <i id="tts-novel-custom-voices-add" class="tts-button fa-solid fa-plus fa-xl success" title="Add"></i>
            <i id="tts-novel-custom-voices-delete" class="tts-button fa-solid fa-xmark fa-xl failure" title="Delete"></i>
        </div>`;
    }

    async addCustomVoice() {
        const voiceName = await callGenericPopup('Custom Voice name:', POPUP_TYPE.INPUT);
        this.settings.customVoices.push(voiceName);
        this.populateCustomVoices();
        initVoiceMap();
        saveTtsProviderSettings();
    }

    deleteCustomVoice() {
        const selected = $('#tts-novel-custom-voices-select').find(':selected').val();
        const voiceIndex = this.settings.customVoices.indexOf(selected);
        if (voiceIndex !== -1) this.settings.customVoices.splice(voiceIndex, 1);
        this.populateCustomVoices();
        initVoiceMap();
        saveTtsProviderSettings();
    }

    populateCustomVoices() {
        const voiceSelect = $('#tts-novel-custom-voices-select').empty();
        this.settings.customVoices.forEach(voice => voiceSelect.append(`<option>${voice}</option>`));
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        $('#tts-novel-custom-voices-add').on('click', () => this.addCustomVoice());
        $('#tts-novel-custom-voices-delete').on('click', () => this.deleteCustomVoice());
        this.populateCustomVoices();
        await this.checkReady();
        console.debug('NovelTTS: Settings loaded');
    }

    async onRefreshClick() { return; }

    async getVoice(voiceName) {
        if (!voiceName) throw 'TTS Voice name not provided';
        return { name: voiceName, voice_id: voiceName, lang: 'en-US', preview_url: false };
    }

    generateTts(text, voiceId) {
        return this.fetchTtsGeneration(text, voiceId);
    }

    async fetchTtsVoiceObjects() {
        return [...NOVEL_VOICES, ...this.settings.customVoices].map(name => ({
            name,
            voice_id: name,
            lang: 'en-US',
            preview_url: false,
        }));
    }

    async previewTtsVoice(id) {
        await this.playAudioGenerator(this.generateTts(getPreviewString('en-US'), id));
    }

    async* fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        for (const chunk of splitRecursive(inputText, 1000)) {
            yield await this.postTtsApi('/api/novelai/generate-voice', { text: chunk, voice: voiceId });
        }
    }
}
