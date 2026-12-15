import { getRequestHeaders } from '../../../script.js';
import { SECRET_KEYS } from '../../secrets.js';
import { Popup } from '../../popup.js';
import { initVoiceMap, saveTtsProviderSettings } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { VolcengineTtsProvider };

const VOLCENGINE_DEFAULT_VOICES = [
    'zh_female_xiaohe_uranus_bigtts', 'zh_female_vv_uranus_bigtts',
    'saturn_zh_female_keainvsheng_tob', 'saturn_zh_female_tiaopigongzhu_tob',
    'saturn_zh_female_cancan_tob', 'saturn_zh_male_shuanglangshaonian_tob',
    'saturn_zh_male_tiancaitongzhuo_tob', 'zh_male_taocheng_uranus_bigtts',
].map(name => ({ name, voice_id: name, lang: 'cl' }));

class VolcengineTtsProvider extends BaseTtsProvider {
    static voices = VOLCENGINE_DEFAULT_VOICES;

    defaultSettings = {
        voiceMap: {},
        customVoices: [],
        resource_id: '',
        speed: 0,
        provider_endpoint: 'https://openspeech.bytedance.com/api/v3/tts/unidirectional',
    };

    processText(text) {
        return text.split('...').join('');
    }

    get fieldsSchema() {
        return [
            '<div>Volcengine (Doubao) TTS Configuration.</div><small>Hint: Volcengine (Doubao) TTS configuration items.</small><small>Please refer to the <a href="https://www.volcengine.com/docs/6561/1598757" target="_blank">documentation</a> to obtain the configuration items.</small>',
            `<div class="flex-container alignItemsCenter">
                <div id="volcengine-tts-app-id" class="menu_button menu_button_icon manage-api-keys" data-key="volcengine_app_id"><i class="fa-solid fa-key"></i><span>App ID</span></div>
                <div id="volcengine-tts-access-key" class="menu_button menu_button_icon manage-api-keys" data-key="volcengine_access_key"><i class="fa-solid fa-key"></i><span>Access Key</span></div>
            </div>`,
            { type: 'text', id: 'volcengine-tts-resource-id', key: 'resource_id', label: 'Resource ID:', event: 'change', omitValue: true },
            `<label for="volcengine-tts-voice">Custom Voice (Speaker):</label>
            <div class="tts_custom_voices">
                <select id="volcengine-tts-voice-select"></select>
                <i title="Add" id="volcengine-tts-add-voice" class="tts-button fa-solid fa-plus fa-xl success" role="button"></i>
                <i title="Delete" id="volcengine-tts-delete-voice" class="tts-button fa-solid fa-xmark fa-xl failure" tabindex="0" role="button"></i>
            </div>`,
            `<div><label for="volcengine-tts-speed">Speed:</label><div class="flex-container"><div class="range-block-range"><input type="range" id="volcengine-tts-speed" min="-50" max="100" step="1"></div><div class="range-block-counter"><input type="number" min="-50" max="100" step="1" data-for="volcengine-tts-speed" id="volcengine-tts-speed_counter"></div></div></div>`,
            { type: 'text', id: 'volcengine-tts-provider-endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', event: 'change', omitValue: true },
        ];
    }

    async previewTtsVoice(voice) {
        const audio = await this.generateTts('Hello! Nice to meet you!', voice);
        const audioElement = new Audio(URL.createObjectURL(await audio.blob()));
        audioElement.play().catch(e => console.error('Error playing audio:', e));
    }

    async fetchTtsVoiceObjects() {
        return this.getAllVoices();
    }

    async getVoice(voiceName) {
        return this.getAllVoices().find(voice => voice.name == voiceName);
    }

    getAllVoices() {
        return [
            ...VolcengineTtsProvider.voices,
            ...this.settings.customVoices.map(customVoice => ({ name: customVoice, voice_id: customVoice, lang: 'cl' })),
        ];
    }

    populateVoices() {
        const voiceSelect = $('#volcengine-tts-voice-select').empty();
        for (const customVoice of this.settings.customVoices) {
            const option = document.createElement('option');
            option.value = customVoice;
            option.textContent = customVoice;
            voiceSelect.append(option);
        }
    }

    onSettingsChange() {
        super.onSettingsChange();
        this.settings.speed = $('#volcengine-tts-speed').val();
        saveTtsProviderSettings();
        this.changeTTSSettings();
    }

    async changeTTSSettings() {
        $('#volcengine-tts-speed, #volcengine-tts-speed_counter').val(this.settings.speed);
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        if (!this.settings.customVoices) this.settings.customVoices = [];
        this.bindSchemaFields();
        $('#volcengine-tts-add-voice').on('click', () => this.createNewVoice());
        $('#volcengine-tts-delete-voice').on('click', () => this.deleteSelectedVoice());
        this.populateVoices();

        const speedInput = $('#volcengine-tts-speed');
        const speedCounter = $('#volcengine-tts-speed_counter');
        const onSpeed = (e) => {
            const value = $(e.target).val();
            this.settings.speed = value;
            speedInput.val(value);
            speedCounter.val(value);
            saveTtsProviderSettings();
            this.changeTTSSettings();
        };
        speedInput.val(this.settings.speed).on('input change', onSpeed);
        speedCounter.val(this.settings.speed).on('input change', onSpeed);

        this.bindSecretKeys([
            { key: SECRET_KEYS.VOLCENGINE_APP_ID, selector: '#volcengine-tts-app-id' },
            { key: SECRET_KEYS.VOLCENGINE_ACCESS_KEY, selector: '#volcengine-tts-access-key' },
        ]);

        await this.checkReady();
        console.info('Volcengine TTS: Settings loaded');
    }

    async createNewVoice() {
        const name = await Popup.show.input('Voice name: ', null);
        if (!name) return;
        if (this.settings.customVoices.includes(name)) {
            toastr.error('Voice name should be unique.');
            return;
        }
        this.settings.customVoices.push(name);
        this.populateVoices();
        initVoiceMap();
        saveTtsProviderSettings();
    }

    async deleteSelectedVoice() {
        const selectedVoiceName = $('#volcengine-tts-voice-select').val();
        if (!selectedVoiceName) {
            toastr.error('Please select a voice first.');
            return;
        }
        if (!(await Popup.show.confirm(`Are you sure you want to delete the selected voice ${selectedVoiceName}?`))) return;
        const idx = this.settings.customVoices.indexOf(selectedVoiceName);
        if (idx !== -1) this.settings.customVoices.splice(idx, 1);
        this.populateVoices();
        initVoiceMap();
        saveTtsProviderSettings();
    }

    async checkReady() {
        await Promise.allSettled([this.changeTTSSettings()]);
    }

    async fetchTtsGeneration(text, voice_speaker) {
        console.info(`Generating new TTS for voice_id ${voice_speaker}`);
        const response = await fetch('/api/volcengine/generate-voice', {
            method: 'POST',
            headers: getRequestHeaders(),
            body: JSON.stringify({
                provider_endpoint: this.settings.provider_endpoint,
                resource_id: this.settings.resource_id,
                text,
                voice_speaker,
                speed: this.settings.speed,
            }),
        });
        if (!response.ok) {
            const errorText = await response.text();
            console.error(`HTTP ${response.status}: ${errorText}`);
            toastr.error(errorText);
            throw new Error(`HTTP ${response.status}: ${errorText}`);
        }
        return response;
    }
}
