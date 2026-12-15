import { getBase64Async } from '../../utils.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { SpeechT5TtsProvider };

class SpeechT5TtsProvider extends BaseTtsProvider {
    ready = false;
    separator = ' .. ';

    defaultSettings = {
        speakers: [],
        speaker: '',
        voiceMap: {},
    };

    get settingsHtml() {
        return `
        <label for="speecht5_tts_speaker">Speaker:</label>
        <div class="flex-container">
            <select id="speecht5_tts_speaker" class="text_pole flex1"></select>
            <div id="speecht5_tts_speaker_upload_button" class="menu_button" title="Upload speaker">
                <i class="fa-solid fa-upload"></i>
            </div>
            <div id="speecht5_tts_delete_speaker_button" class="menu_button" title="Delete speaker">
                <i class="fa-solid fa-trash"></i>
            </div>
        </div>
        <input type="file" id="speecht5_tts_speaker_upload" class="displayNone">
        <div><i>Loading model for the first time may take a while!</i></div>`;
    }

    onSettingsChange() {
        this.settings.speaker = $('#speecht5_tts_speaker').val();
        super.onSettingsChange();
    }

    async previewTtsVoice(voiceId) {
        await super.previewTtsVoice(voiceId, { lang: 'en-US', useVoiceLang: false });
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        const $speaker = $('#speecht5_tts_speaker');
        for (const speaker of this.settings.speakers) {
            $speaker.append($('<option>', { value: speaker.voice_id, text: speaker.name }));
        }
        $speaker.val(this.settings.speaker).on('change', () => this.onSettingsChange());
        $('#speecht5_tts_speaker_upload_button').on('click', () => $('#speecht5_tts_speaker_upload').trigger('click'));
        $('#speecht5_tts_speaker_upload').on('change', async (event) => {
            const file = event.target.files[0];
            if (file.size != 2048) {
                toastr.error('Invalid speaker file size, expected 2048 bytes');
                return;
            }
            const speaker = {
                voice_id: file.name,
                name: file.name,
                data: await getBase64Async(file),
                lang: 'en-US',
                preview_url: false,
            };
            this.settings.speakers.push(speaker);
            $speaker.append($('<option>', { value: speaker.voice_id, text: speaker.name })).val(speaker.name);
            this.onSettingsChange();
        });
        $('#speecht5_tts_delete_speaker_button').on('click', () => {
            if (!confirm('Are you sure you want to delete this speaker?')) return;
            const speaker = this.settings.speakers.find(s => s.voice_id === this.settings.speaker);
            if (!speaker) {
                toastr.error('Speaker not found');
                return;
            }
            this.settings.speakers.splice(this.settings.speakers.indexOf(speaker), 1);
            $(`#speecht5_tts_speaker option[value="${speaker.voice_id}"]`).remove();
            if (this.settings.speakers.length === 0) return;
            $speaker.val(this.settings.speakers[0].voice_id);
            this.onSettingsChange();
        });
        await this.checkReady();
        console.debug('SpeechT5: Settings loaded');
    }

    async checkReady() { return; }

    async getVoice(voiceName) {
        return this.settings.speakers.find(s => s.voice_id === voiceName);
    }

    async fetchTtsVoiceObjects() {
        return this.settings.speakers;
    }

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        const speaker = await this.getVoice(voiceId);
        if (!speaker) {
            toastr.error(`Speaker not found: ${voiceId}`, 'TTS Generation Failed');
            throw new Error(`Speaker not found: ${voiceId}`);
        }
        return await this.postTtsApi('/api/speech/synthesize', {
            text: inputText,
            speaker: speaker.data,
            model: 'Xenova/speecht5_tts',
        });
    }

    async fetchTtsFromHistory(history_item_id) {
        return history_item_id;
    }
}
