import { getRequestHeaders } from '/script.js';
import { SECRET_KEYS, secret_state, writeSecret } from '/scripts/secrets.js';
import { getBase64Async } from '/scripts/utils.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { ElevenLabsTtsProvider };

const EXTENDED_SETTINGS_MODELS = [
    'eleven_v3', 'eleven_ttv_v3', 'eleven_multilingual_v2', 'eleven_multilingual_ttv_v2',
];

const formatPercent = v => `${Math.round(v * 100)}%`;

class ElevenLabsTtsProvider extends BaseTtsProvider {
    separator = ' ... ... ... ';

    defaultSettings = {
        stability: 0.75,
        similarity_boost: 0.75,
        style_exaggeration: 0.00,
        speaker_boost: true,
        speed: 1.0,
        model: 'eleven_turbo_v2_5',
        voiceMap: {},
    };

    get fieldsSchema() {
        return [{
            type: 'section',
            className: 'elevenlabs_tts_settings',
            fields: [
                {
                    type: 'secret',
                    id: 'elevenlabs_tts_key',
                    dataKey: 'api_key_elevenlabs',
                    headingHref: 'https://elevenlabs.io/app/developers/api-keys',
                    headingText: 'ElevenLabs TTS Key',
                    buttonText: 'Click to set',
                },
                {
                    type: 'select',
                    id: 'elevenlabs_tts_model',
                    key: 'model',
                    label: 'Model',
                    inputClass: 'text_pole',
                    wrap: false,
                    options: [
                        ['eleven_v3', 'Eleven v3'], ['eleven_ttv_v3', 'Eleven ttv v3'],
                        ['eleven_multilingual_v2', 'Multilingual v2'], ['eleven_flash_v2_5', 'Eleven Flash v2.5'],
                        ['eleven_turbo_v2_5', 'Turbo v2.5'], ['eleven_multilingual_ttv_v2', 'Multilingual ttv v2'],
                        ['eleven_monolingual_v1', 'English v1 (Old)'], ['eleven_multilingual_v1', 'Multilingual v1 (Old)'],
                        ['eleven_turbo_v2', 'Turbo v2 (Old)'],
                    ],
                },
                { type: 'range', id: 'elevenlabs_tts_stability', key: 'stability', label: 'Stability:', min: 0, max: 1, step: 0.01, rawValue: true, outputFormat: formatPercent, wrap: false },
                { type: 'range', id: 'elevenlabs_tts_similarity_boost', key: 'similarity_boost', label: 'Similarity Boost:', min: 0, max: 1, step: 0.01, rawValue: true, outputFormat: formatPercent, wrap: false },
                { type: 'range', id: 'elevenlabs_tts_speed', key: 'speed', label: 'Speed:', min: 0.7, max: 1.2, step: 0.01, rawValue: true, outputFormat: v => `${v}x`, wrap: false },
                {
                    type: 'section',
                    id: 'elevenlabs_tts_v2_options',
                    hidden: true,
                    fields: [
                        { type: 'range', id: 'elevenlabs_tts_style_exaggeration', key: 'style_exaggeration', label: 'Style Exaggeration:', min: 0, max: 1, step: 0.01, rawValue: true, outputFormat: formatPercent, wrap: false },
                        { type: 'checkbox', id: 'elevenlabs_tts_speaker_boost', key: 'speaker_boost', label: 'Speaker Boost:', inlineBefore: true, inputStyle: 'display: inline-grid', wrap: false },
                    ],
                },
                `<hr>
                <div id="elevenlabs_tts_voice_cloning">
                    <span>Instant Voice Cloning</span><br>
                    <input id="elevenlabs_tts_voice_cloning_name" type="text" class="text_pole" placeholder="Voice Name"/>
                    <input id="elevenlabs_tts_voice_cloning_description" type="text" class="text_pole" placeholder="Voice Description"/>
                    <input id="elevenlabs_tts_voice_cloning_labels" type="text" class="text_pole" placeholder="Labels"/>
                    <div class="menu_button menu_button_icon" id="upload_audio_file">
                        <i class="fa-solid fa-file-import"></i>
                        <span>Upload Audio Files</span>
                    </div>
                    <input id="elevenlabs_tts_audio_files" type="file" name="audio_files" accept="audio/*" style="display: none;" multiple>
                    <div id="elevenlabs_tts_selected_files_list"></div>
                    <input id="elevenlabs_tts_clone_voice_button" class="menu_button menu_button_icon" type="button" value="Clone Voice">
                </div><hr>`,
            ],
        }];
    }

    shouldInvolveExtendedSettings() {
        return EXTENDED_SETTINGS_MODELS.includes(this.settings.model);
    }

    onSettingsChange() {
        super.onSettingsChange();
        $('#elevenlabs_tts_v2_options').toggle(this.shouldInvolveExtendedSettings());
    }

    async loadSettings(settings) {
        if (settings.multilingual !== undefined) {
            settings.model = settings.multilingual ? 'eleven_multilingual_v1' : 'eleven_monolingual_v1';
            delete settings.multilingual;
        }
        if (Object.hasOwn(settings, 'apiKey')) {
            if (settings.apiKey && !secret_state[SECRET_KEYS.ELEVENLABS]) {
                await writeSecret(SECRET_KEYS.ELEVENLABS, settings.apiKey);
            }
            delete settings.apiKey;
        }

        this.bindSecretKeys([{
            key: SECRET_KEYS.ELEVENLABS,
            selector: '#elevenlabs_tts_key',
            onChange: () => this.fetchTtsVoiceObjects(),
        }]);
        this.mergeSettings(settings);
        this.bindSchemaFields();
        $('#elevenlabs_tts_v2_options').toggle(this.shouldInvolveExtendedSettings());

        try {
            await this.checkReady();
            console.debug('ElevenLabs: Settings loaded');
        } catch {
            console.debug('ElevenLabs: Settings loaded, but not ready');
        }
        this.setupVoiceCloningMenu();
    }

    setupVoiceCloningMenu() {
        const audioFilesInput = /** @type {HTMLInputElement} */ (document.getElementById('elevenlabs_tts_audio_files'));
        const selectedFilesListElement = document.getElementById('elevenlabs_tts_selected_files_list');
        const cloneVoiceButton = document.getElementById('elevenlabs_tts_clone_voice_button');
        const uploadAudioFileButton = document.getElementById('upload_audio_file');
        const nameInput = /** @type {HTMLInputElement} */ (document.getElementById('elevenlabs_tts_voice_cloning_name'));
        const descInput = /** @type {HTMLInputElement} */ (document.getElementById('elevenlabs_tts_voice_cloning_description'));
        const labelsInput = /** @type {HTMLInputElement} */ (document.getElementById('elevenlabs_tts_voice_cloning_labels'));

        const updateCloneVisibility = () => {
            cloneVoiceButton.style.display = audioFilesInput.files.length > 0 ? 'inline-block' : 'none';
        };
        uploadAudioFileButton.addEventListener('click', () => audioFilesInput.click());
        audioFilesInput.addEventListener('change', () => {
            selectedFilesListElement.innerHTML = '';
            for (const file of audioFilesInput.files) {
                const listItem = document.createElement('div');
                listItem.textContent = file.name;
                selectedFilesListElement.appendChild(listItem);
            }
            updateCloneVisibility();
        });
        cloneVoiceButton.addEventListener('click', async () => {
            const voiceName = nameInput.value.trim();
            if (!voiceName) {
                toastr.error('Please provide a name for the cloned voice.');
                return;
            }
            try {
                await this.addVoice(voiceName, descInput.value.trim(), labelsInput.value.trim());
                toastr.success('Voice cloned successfully. Hit reload to see the new voice in the voice listing.');
                audioFilesInput.value = '';
                selectedFilesListElement.innerHTML = '';
                updateCloneVisibility();
                nameInput.value = '';
                descInput.value = '';
                labelsInput.value = '';
            } catch (error) {
                toastr.error(`Failed to clone voice: ${error.message}`);
            }
        });
        updateCloneVisibility();
    }

    async getVoice(voiceName) {
        return await super.getVoice(voiceName, { notFoundMessage: n => `TTS Voice name ${n} not found in ElevenLabs account` });
    }

    async generateTts(text, voiceId) {
        const historyId = await this.findTtsGenerationInHistory(text, voiceId);
        if (historyId) {
            return await this.fetchTtsFromHistory(historyId);
        }
        return await this.fetchTtsGeneration(text, voiceId);
    }

    async findTtsGenerationInHistory(message, voiceId) {
        const ttsHistory = await this.fetchTtsHistory();
        for (const history of ttsHistory) {
            if (message === history.text && history.voice_id == voiceId) {
                return history.history_item_id;
            }
        }
        return '';
    }

    async postElevenLabs(url, body, { toastOnError = false } = {}) {
        const hasBody = body !== undefined;
        const response = await fetch(url, {
            method: 'POST',
            headers: getRequestHeaders(hasBody ? undefined : { omitContentType: true }),
            ...(hasBody ? { body: JSON.stringify(body) } : {}),
        });
        if (!response.ok) {
            if (toastOnError) toastr.error(response.statusText, 'TTS Generation Failed');
            throw new Error(`HTTP ${response.status}. See server console for details.`);
        }
        return response;
    }

    async fetchTtsVoiceObjects() {
        const response = await this.postElevenLabs('/api/speech/elevenlabs/voices');
        return (await response.json()).voices;
    }

    async fetchTtsVoiceSettings() {
        const response = await this.postElevenLabs('/api/speech/elevenlabs/voice-settings');
        return response.json();
    }

    async fetchTtsGeneration(text, voiceId) {
        const model = this.settings.model ?? 'eleven_monolingual_v1';
        console.info(`Generating new TTS for voice_id ${voiceId}, model ${model}`);
        const request = {
            model_id: model,
            text,
            voice_settings: {
                stability: Number(this.settings.stability),
                similarity_boost: Number(this.settings.similarity_boost),
                speed: Number(this.settings.speed),
            },
        };
        if (this.shouldInvolveExtendedSettings()) {
            request.voice_settings.style = Number(this.settings.style_exaggeration);
            request.voice_settings.use_speaker_boost = Boolean(this.settings.speaker_boost);
        }
        return await this.postElevenLabs('/api/speech/elevenlabs/synthesize', { voiceId, request }, { toastOnError: true });
    }

    async fetchTtsFromHistory(historyItemId) {
        return await this.postElevenLabs('/api/speech/elevenlabs/history-audio', { historyItemId });
    }

    async fetchTtsHistory() {
        const response = await this.postElevenLabs('/api/speech/elevenlabs/history');
        return (await response.json()).history;
    }

    async addVoice(name, description, labels) {
        const audioFilesInput = /** @type {HTMLInputElement} */ (document.getElementById('elevenlabs_tts_audio_files'));
        if (!(audioFilesInput instanceof HTMLInputElement) || audioFilesInput.files.length === 0) {
            throw new Error('No audio files selected for voice cloning.');
        }
        const files = [];
        for (const file of audioFilesInput.files) {
            files.push(await getBase64Async(file));
        }
        const response = await this.postElevenLabs('/api/speech/elevenlabs/voices/add', { name, description, labels, files });
        return await response.json();
    }
}
