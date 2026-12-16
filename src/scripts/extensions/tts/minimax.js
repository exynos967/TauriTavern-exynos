import { getPreviewString, initVoiceMap, saveTtsProviderSettings } from './index.js';
import { getRequestHeaders } from '../../../script.js';
import { SECRET_KEYS, secret_state } from '../../secrets.js';
import { getBase64Async } from '../../utils.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { MiniMaxTtsProvider };

const MINIMAX_VOICE_LANGS = [
    ['auto', 'Auto Detect'], ['Chinese', 'Chinese (中文)'], ['Chinese,Yue', 'Chinese, Yue (粤语)'],
    ['English', 'English'], ['Arabic', 'Arabic (العربية)'], ['Russian', 'Russian (Русский)'],
    ['Spanish', 'Spanish (Español)'], ['French', 'French (Français)'], ['Portuguese', 'Portuguese (Português)'],
    ['German', 'German (Deutsch)'], ['Turkish', 'Turkish (Türkçe)'], ['Dutch', 'Dutch (Nederlands)'],
    ['Ukrainian', 'Ukrainian (Українська)'], ['Vietnamese', 'Vietnamese (Tiếng Việt)'],
    ['Indonesian', 'Indonesian (Bahasa Indonesia)'], ['Japanese', 'Japanese (日本語)'],
    ['Italian', 'Italian (Italiano)'], ['Korean', 'Korean (한국어)'], ['Thai', 'Thai (ไทย)'],
    ['Polish', 'Polish (Polski)'], ['Romanian', 'Romanian (Română)'], ['Greek', 'Greek (Ελληνικά)'],
    ['Czech', 'Czech (Čeština)'], ['Finnish', 'Finnish (Suomi)'], ['Hindi', 'Hindi (हिन्दी)'],
];

const CUSTOM_ITEM_SPECS = {
    model: {
        singular: 'model',
        plural: 'models',
        label: 'Model',
        settingsKey: 'customModels',
        defaultsKey: 'defaultModels',
        idKey: 'id',
        idSelector: '#minimax_custom_model_id',
        nameSelector: '#minimax_custom_model_name',
        listSelector: '#minimax_custom_models_list',
        emptyError: 'Please enter model ID and name',
        buildItem: (_provider, id, name) => ({ id, name }),
        clearExtra: () => {},
        formatDetails: item => `(${item.id})`,
        onSync: provider => provider.updateModelSelect(provider.getAllModels()),
    },
    voice: {
        singular: 'voice',
        plural: 'voices',
        label: 'Voice',
        settingsKey: 'customVoices',
        defaultsKey: 'defaultVoices',
        idKey: 'voice_id',
        idSelector: '#minimax_custom_voice_id',
        nameSelector: '#minimax_custom_voice_name',
        listSelector: '#minimax_custom_voices_list',
        emptyError: 'Please enter voice name and ID',
        buildItem: (provider, id, name) => ({
            name,
            voice_id: id,
            lang: provider.convertDisplayNameToLanguageCode($('#minimax_custom_voice_lang').val().toString().trim()),
            preview_url: null,
        }),
        clearExtra: () => $('#minimax_custom_voice_lang').val('auto'),
        formatDetails: item => `(${item.voice_id}) - ${item.lang}`,
        onSync: () => initVoiceMap(),
    },
};

class MiniMaxTtsProvider extends BaseTtsProvider {

    defaultSettings = {
        apiHost: 'https://api.minimax.io',
        model: 'speech-02-hd',
        voiceMap: {},
        speed: { default: 1.0, min: 0.5, max: 2.0, step: 0.1 },
        volume: { default: 1.0, min: 0.1, max: 10.0, step: 0.1 },
        pitch: { default: 0, min: -12, max: 12, step: 1 },
        audioSampleRate: 32000,
        bitrate: 128000,
        format: 'mp3',
        customModels: [],
        customVoices: [],
        customVoiceId: '',
    };

    // MiniMax API doesn't provide a method to list user's cloned voices
    // so users need to manually input their custom cloned voice IDs
    static defaultVoices = [
        { name: 'Unrestrained Young Man', voice_id: 'Chinese (Mandarin)_Unrestrained_Young_Man', lang: 'zh-CN', preview_url: null },
    ];

    // default models (by MiniMax doc)
    static defaultModels = [
        { id: 'speech-2.8-hd', name: 'Speech 2.8 HD' },
        { id: 'speech-2.8-turbo', name: 'Speech 2.8 Turbo' },
        { id: 'speech-2.6-hd', name: 'Speech 2.6 HD' },
        { id: 'speech-2.6-turbo', name: 'Speech 2.6 Turbo' },
        { id: 'speech-02-hd', name: 'Speech-02-HD (High Quality)' },
        { id: 'speech-02-turbo', name: 'Speech-02-Turbo (Fast)' },
        { id: 'speech-01-hd', name: 'Speech-01-HD' },
        { id: 'speech-01-turbo', name: 'Speech-01-Turbo' },
    ];

    availableModels = [];
    availableVoices = [];

    get fieldsSchema() {
        const block = 'tts_block';
        const fmtFixed1 = v => Number(v ?? 0).toFixed(1);
        const langOptionsHtml = MINIMAX_VOICE_LANGS.map(([v, l]) => `<option value="${v}">${l}</option>`).join('');
        return [{
            type: 'section',
            className: 'minimax_tts_settings',
            fields: [
                { type: 'secret', id: 'api_key_minimax', dataKey: 'api_key_minimax', buttonText: 'Click to set API Key', center: true },
                {
                    type: 'select', id: 'minimax_tts_api_host', key: 'apiHost', label: 'API Host', inputClass: 'text_pole', wrap: block,
                    options: [['https://api.minimax.io', 'Official (api.minimax.io)'], ['https://api.minimaxi.com', 'Mainland China (api.minimaxi.com)']],
                },
                {
                    type: 'select', id: 'minimax_tts_model', key: 'model', label: 'Model', inputClass: 'text_pole', wrap: block,
                    options: MiniMaxTtsProvider.defaultModels.map(m => [m.id, m.name]),
                },
                '<div class="tts_block"><input id="minimax_connect" class="menu_button" type="button" value="Connect" /><input id="minimax_refresh" class="menu_button" type="button" value="Refresh" /></div>',
                { type: 'range', id: 'minimax_tts_speed', key: 'speed', label: 'Speed:', min: this.defaultSettings.speed.min, max: this.defaultSettings.speed.max, step: this.defaultSettings.speed.step, parse: parseFloat, outputFormat: fmtFixed1, formatInput: v => (v && typeof v === 'object' ? v.default : v), wrap: block },
                { type: 'range', id: 'minimax_tts_volume', key: 'volume', label: 'Volume:', min: this.defaultSettings.volume.min, max: this.defaultSettings.volume.max, step: this.defaultSettings.volume.step, parse: parseFloat, outputFormat: fmtFixed1, formatInput: v => (v && typeof v === 'object' ? v.default : v), wrap: block },
                { type: 'range', id: 'minimax_tts_pitch', key: 'pitch', label: 'Pitch:', min: this.defaultSettings.pitch.min, max: this.defaultSettings.pitch.max, step: this.defaultSettings.pitch.step, parse: parseInt, formatInput: v => (v && typeof v === 'object' ? v.default : v), wrap: block },
                { type: 'select', id: 'minimax_tts_format', key: 'format', label: 'Audio Format', inputClass: 'text_pole', options: [['mp3', 'MP3'], ['wav', 'WAV'], ['flac', 'FLAC']], wrap: block },
                '<hr>',
                { type: 'text', id: 'minimax_tts_custom_voice_id', key: 'customVoiceId', label: 'Custom Voice ID (for \'customVoice\' option)', placeholder: 'Enter custom voice ID from MiniMax platform', omitValue: true, wrap: block },
                `<hr>
                <div id="minimax_custom_voice_cloning" class="tts_block flexFlowColumn">
                    <h4>Custom Voice Management</h4>
                    <div class="tts_block wide100p"><input id="minimax_custom_voice_name" type="text" class="text_pole" placeholder="Voice Name"/></div>
                    <div class="tts_block wide100p"><input id="minimax_custom_voice_id" type="text" class="text_pole" placeholder="Voice ID (from MiniMax platform)"/></div>
                    <div class="tts_block wide100p"><select id="minimax_custom_voice_lang" class="text_pole">${langOptionsHtml}</select></div>
                    <div class="tts_block"><input id="minimax_add_custom_voice" class="menu_button" type="button" value="Add Custom Voice"></div>
                    <div id="minimax_custom_voices_list" style="margin-top: 10px;"></div>
                </div>
                <hr>
                <div id="minimax_custom_model_management" class="tts_block flexFlowColumn">
                    <h4>Custom Model Management</h4>
                    <div class="tts_block wide100p"><input id="minimax_custom_model_id" type="text" class="text_pole" placeholder="Model ID"/></div>
                    <div class="tts_block wide100p"><input id="minimax_custom_model_name" type="text" class="text_pole" placeholder="Model Name"/></div>
                    <div class="tts_block"><input id="minimax_add_custom_model" class="menu_button" type="button" value="Add Custom Model"></div>
                    <div id="minimax_custom_models_list" style="margin-top: 10px;"></div>
                </div>`,
            ],
        }];
    }

    addCustomItem(spec) {
        const id = $(spec.idSelector).val().toString().trim();
        const name = $(spec.nameSelector).val().toString().trim();

        if (!id || !name) {
            toastr.error(spec.emptyError);
            return;
        }

        const customItems = this.settings[spec.settingsKey];
        const defaultItems = MiniMaxTtsProvider[spec.defaultsKey];

        if (customItems.find(item => item[spec.idKey] === id)) {
            toastr.error(`${spec.label} ID already exists in custom ${spec.plural}`);
            return;
        }
        if (defaultItems.find(item => item[spec.idKey] === id)) {
            toastr.error(`${spec.label} ID conflicts with default ${spec.singular}. Please use a different ${spec.singular} ID.`);
            return;
        }
        if (defaultItems.find(item => item.name === name)) {
            toastr.error(`${spec.label} name conflicts with default ${spec.singular}. Please use a different ${spec.singular} name.`);
            return;
        }

        customItems.push(spec.buildItem(this, id, name));
        $(spec.idSelector).val('');
        $(spec.nameSelector).val('');
        spec.clearExtra();

        this.updateCustomItemsDisplay(spec);
        spec.onSync(this);
        saveTtsProviderSettings();
        toastr.success(`${spec.label} added successfully`);
    }

    removeCustomItem(spec, itemId) {
        this.settings[spec.settingsKey] = this.settings[spec.settingsKey].filter(item => item[spec.idKey] !== itemId);
        this.updateCustomItemsDisplay(spec);
        spec.onSync(this);
        saveTtsProviderSettings();
        toastr.success(`${spec.label} removed successfully`);
    }

    updateCustomItemsDisplay(spec) {
        const container = $(spec.listSelector);
        container.empty();

        const items = this.settings[spec.settingsKey];
        if (items.length === 0) {
            container.append(`<div class="minimax-empty-list">No custom ${spec.plural} added</div>`);
            return;
        }

        items.forEach(item => {
            const itemDiv = $('<div></div>').addClass('minimax-custom-item');
            const itemInfo = $('<div></div>').addClass('minimax-custom-item-info');
            const itemName = $('<div></div>').addClass('minimax-custom-item-name').text(item.name);
            const itemDetails = $('<div></div>').addClass('minimax-custom-item-details').text(spec.formatDetails(item));
            itemInfo.append(itemName).append(itemDetails);

            const removeBtn = $('<button></button>')
                .addClass('menu_button minimax-custom-item-remove')
                .text('Remove')
                .on('click', () => {
                    try {
                        this.removeCustomItem(spec, item[spec.idKey]);
                    } catch (error) {
                        console.error(`MiniMax TTS: Error removing custom ${spec.singular}:`, error);
                        toastr.error(`Failed to remove custom ${spec.singular}: ${error.message}`);
                    }
                });

            itemDiv.append(itemInfo).append(removeBtn);
            container.append(itemDiv);
        });
    }

    addCustomModel() { this.addCustomItem(CUSTOM_ITEM_SPECS.model); }
    removeCustomModel(modelId) { this.removeCustomItem(CUSTOM_ITEM_SPECS.model, modelId); }
    addCustomVoice() { this.addCustomItem(CUSTOM_ITEM_SPECS.voice); }
    removeCustomVoice(voiceId) { this.removeCustomItem(CUSTOM_ITEM_SPECS.voice, voiceId); }

    // Helper function to escape HTML
    escapeHtml(text) {
        const div = document.createElement('div');
        div.textContent = text;
        return div.innerHTML;
    }

    updateCustomModelsDisplay() { this.updateCustomItemsDisplay(CUSTOM_ITEM_SPECS.model); }
    updateCustomVoicesDisplay() { this.updateCustomItemsDisplay(CUSTOM_ITEM_SPECS.voice); }

    // Get all models (default + custom)
    getAllModels() {
        return [...MiniMaxTtsProvider.defaultModels, ...this.settings.customModels];
    }

    // Get all voices (default + custom)
    getAllVoices() {
        return [...MiniMaxTtsProvider.defaultVoices, ...this.settings.customVoices];
    }

    /**
     * Convert display names to standard language codes
     * @param {string} displayName Language display name
     * @returns {string} Standard language code
     */
    convertDisplayNameToLanguageCode(displayName) {
        const displayNameToCode = {
            'Chinese': 'zh-CN',
            'Chinese,Yue': 'zh-TW',
            'English': 'en-US',
            'Japanese': 'ja-JP',
            'Korean': 'ko-KR',
            'French': 'fr-FR',
            'German': 'de-DE',
            'Spanish': 'es-ES',
            'Portuguese': 'pt-BR',
            'Italian': 'it-IT',
            'Arabic': 'ar-SA',
            'Russian': 'ru-RU',
            'Turkish': 'tr-TR',
            'Dutch': 'nl-NL',
            'Ukrainian': 'uk-UA',
            'Vietnamese': 'vi-VN',
            'Indonesian': 'id-ID',
            'Thai': 'th-TH',
            'Polish': 'pl-PL',
            'Romanian': 'ro-RO',
            'Greek': 'el-GR',
            'Czech': 'cs-CZ',
            'Finnish': 'fi-FI',
            'Hindi': 'hi-IN',
        };

        return displayNameToCode[displayName] || displayName;
    }

    updateModelSelect(models) {
        const modelSelect = $('#minimax_tts_model');
        const currentValue = modelSelect.val();

        // Clear existing options
        modelSelect.empty();

        // Add all models
        models.forEach(model => {
            const option = $('<option></option>');
            option.val(model.id);
            option.text(model.name);
            modelSelect.append(option);
        });

        // Restore previous selection if it still exists
        if (currentValue && models.find(m => m.id === currentValue)) {
            modelSelect.val(currentValue);
        }
    }

    async loadSettings(settings) {
        // Populate Provider UI given input settings
        if (Object.keys(settings).length === 0) {
            console.info('Using default MiniMax TTS Provider settings');
        }

        // Only accept keys defined in defaultSettings
        this.settings = { ...this.defaultSettings };

        // Flatten the settings fields with default/min/max definitions so the actual values are used
        this.settings = Object.fromEntries(
            Object.entries(this.defaultSettings).map(([key, value]) => {
                if (value && typeof value === 'object' && 'default' in value) {
                    return [key, value.default];
                }
                return [key, value];
            }),
        );

        for (const key in settings) {
            if (key in this.settings) {
                this.settings[key] = settings[key];
            } else {
                console.warn(`Invalid setting passed to MiniMax TTS Provider: ${key}`);
            }
        }

        // Ensure custom configuration arrays exist
        if (!this.settings.customModels) this.settings.customModels = [];
        if (!this.settings.customVoices) this.settings.customVoices = [];

        if (this.settings.apiHost === 'https://api.minimaxi.chat') {
            this.settings.apiHost = 'https://api.minimax.io';
        } else if (this.settings.apiHost === 'https://api.minimax.chat') {
            this.settings.apiHost = 'https://api.minimaxi.com';
        }

        if (['speech-01', 'speech-01-240228'].includes(this.settings.model)) {
            console.info(`MiniMax TTS: Migrated unsupported model ${this.settings.model} to ${this.defaultSettings.model}`);
            this.settings.model = this.defaultSettings.model;
        }

        // # Migrate settings
        // Pitch value changed from float to int. If it's a float, let's try to extrapolate it to the new range
        if (!Number.isInteger(this.settings.pitch)) {
            const oldPitch = parseFloat(this.settings.pitch);
            if (!isNaN(oldPitch)) {
                // map old [0.5..1.0] to [-12..0], and [1.0..2.0] to [0..12] (old default was 1.0, new default is 0)
                const newPitch = (oldPitch < 1.0) ? (oldPitch - 1.0) * 24 : (oldPitch - 1.0) * 12;
                this.settings.pitch = Math.max(-12, Math.min(12, Math.round(newPitch)));
                console.info(`MiniMax TTS: Migrated pitch from ${oldPitch} to ${this.settings.pitch}`);
            } else {
                this.settings.pitch = 0;
                console.info(`MiniMax TTS: Migration reset pitch to default ${this.settings.pitch}`);
            }
        }

        this.settings.apiHost = this.settings.apiHost || 'https://api.minimax.io';
        this.bindSchemaFields();

        $('#minimax_connect').on('click', () => {
            try { this.onConnectClick(); } catch (error) {
                console.error('MiniMax TTS: Error in connect click handler:', error);
                toastr.error(`Connection failed: ${error.message}`);
            }
        });
        $('#minimax_refresh').on('click', () => {
            try { this.onRefreshClick(); } catch (error) {
                console.error('MiniMax TTS: Error in refresh click handler:', error);
                toastr.error(`Refresh failed: ${error.message}`);
            }
        });
        $('#minimax_add_custom_model').on('click', () => {
            try { this.addCustomModel(); } catch (error) {
                console.error('MiniMax TTS: Error adding custom model:', error);
                toastr.error(`Failed to add custom model: ${error.message}`);
            }
        });
        $('#minimax_add_custom_voice').on('click', () => {
            try { this.addCustomVoice(); } catch (error) {
                console.error('MiniMax TTS: Error adding custom voice:', error);
                toastr.error(`Failed to add custom voice: ${error.message}`);
            }
        });

        const ENTER_KEY = 13;
        $('#minimax_custom_model_id, #minimax_custom_model_name').on('keypress', (e) => {
            if (e.which === ENTER_KEY) {
                try { this.addCustomModel(); } catch (error) { toastr.error(`Failed to add custom model: ${error.message}`); }
            }
        });
        $('#minimax_custom_voice_name, #minimax_custom_voice_id').on('keypress', (e) => {
            if (e.which === ENTER_KEY) {
                try { this.addCustomVoice(); } catch (error) { toastr.error(`Failed to add custom voice: ${error.message}`); }
            }
        });

        this.updateCustomModelsDisplay();
        this.updateCustomVoicesDisplay();
        this.updateModelSelect(this.getAllModels());

        try {
            await initVoiceMap();
        } catch {
            console.debug('MiniMax: Voice map initialization failed, but continuing');
        }

        this.bindSecretKeys([{ key: SECRET_KEYS.MINIMAX, selector: '#api_key_minimax' }]);

        // Only check ready status when API credentials are available
        if (secret_state[SECRET_KEYS.MINIMAX]) {
            try {
                await this.checkReady();
                console.debug('MiniMax TTS: Settings loaded and ready');
            } catch (error) {
                console.debug('MiniMax TTS: Settings loaded, but not ready:', error);
            }
        } else {
            console.debug('MiniMax TTS: Settings loaded, waiting for API credentials');
        }
    }

    // Perform a simple readiness check
    async checkReady() {
        if (!secret_state[SECRET_KEYS.MINIMAX]) {
            const error = new Error('API Key is required');
            console.error('MiniMax TTS checkReady error:', error.message);
            throw error;
        }
        // Try to fetch available models and voices, but don't block connection on failure
        try {
            await this.updateModelsAndVoices();
        } catch (error) {
            console.warn('MiniMax TTS: Failed to fetch models/voices during ready check, will use all available:', error);
            // Even if API call fails, set all available values to ensure basic functionality
            this.availableModels = this.getAllModels();
            this.availableVoices = this.getAllVoices();
        }

        // Ensure at least voices are available
        if (!this.availableVoices || this.availableVoices.length === 0) {
            this.availableVoices = this.getAllVoices();
        }
    }

    async onRefreshClick() {
        try {
            await this.updateModelsAndVoices();
            await initVoiceMap(); // Update voice map after refresh
            toastr.success('MiniMax TTS: Models and voices refreshed successfully');
        } catch (error) {
            toastr.error(`MiniMax TTS: Failed to refresh - ${error.message}`);
        }
    }

    async onConnectClick() {
        try {
            await this.checkReady();
            await initVoiceMap(); // Update voice map after connection
            toastr.success('MiniMax TTS: Connected successfully');
            saveTtsProviderSettings();
        } catch (error) {
            toastr.error(`MiniMax TTS: ${error.message}`);
        }
    }

    async getVoice(voiceName) {
        if (!voiceName) {
            const error = new Error('TTS Voice name not provided');
            console.error('MiniMax TTS getVoice error:', error.message);
            throw error;
        }

        // If no available voices, try to fetch them
        if (!this.availableVoices || this.availableVoices.length === 0) {
            this.availableVoices = await this.fetchTtsVoiceObjects();
        }

        // Ensure at least voices are available
        if (!this.availableVoices || this.availableVoices.length === 0) {
            this.availableVoices = this.getAllVoices();
        }

        const voice = this.availableVoices.find(voice =>
            voice.voice_id === voiceName || voice.name === voiceName,
        );

        if (!voice) {
            const error = new Error(`TTS Voice not found: ${voiceName}`);
            console.error('MiniMax TTS getVoice error:', error.message);
            throw error;
        }

        return voice;
    }

    async generateTts(text, voiceId) {
        // If voiceId is 'customVoice', use the custom voice ID from settings
        if (voiceId === 'customVoice') {
            const customVoiceId = this.settings.customVoiceId;
            if (!customVoiceId || customVoiceId.trim() === '') {
                const error = new Error('Please enter custom voice ID in settings first');
                console.error('MiniMax TTS generateTts error:', error.message);
                throw error;
            }
            voiceId = customVoiceId.trim();
        }

        // Get the voice object to determine language
        let language = null;
        try {
            const voice = await this.getVoice(voiceId);
            if (voice && voice.lang) {
                language = this.mapLanguageToMiniMaxFormat(voice.lang);
                console.debug(`MiniMax TTS: Using voice language ${voice.lang}, API language: ${language}`);
            }
        } catch (error) {
            console.debug('MiniMax TTS: Could not determine voice language, using default');
        }

        return await this.fetchTtsGeneration(text, voiceId, language);
    }

    async fetchTtsVoiceObjects() {
        // MiniMax API doesn't provide a voices listing endpoint.
        console.info('MiniMax TTS: Using all available voices (default + custom)');
        return this.getAllVoices();
    }

    async fetchTtsModels() {
        // MiniMax API doesn't provide a models listing endpoint
        // Using all available models (default + custom)
        console.info('MiniMax TTS: Using all available models (default + custom)');
        this.availableModels = this.getAllModels();
        return this.getAllModels();
    }

    async updateModelsAndVoices() {
        try {
            // Get models list
            this.availableModels = await this.fetchTtsModels();
            console.info(`MiniMax TTS: Loaded ${this.availableModels.length} models`);

            // Get voices list (now fetched from API)
            this.availableVoices = await this.fetchTtsVoiceObjects();
            console.info(`MiniMax TTS: Loaded ${this.availableVoices.length} voices`);

            // Update model dropdown
            this.updateModelSelect(this.availableModels);

            return {
                models: this.availableModels,
                voices: this.availableVoices,
            };
        } catch (error) {
            console.error('MiniMax TTS: Failed to update models and voices:', error);
            // Set all available values to ensure basic functionality
            this.availableModels = this.getAllModels();
            this.availableVoices = this.getAllVoices();
            throw error;
        }
    }

    // Get correct MIME type
    getAudioMimeType(format) {
        const mimeTypes = {
            'mp3': 'audio/mpeg',
            'wav': 'audio/wav',
            'pcm': 'audio/pcm',
            'flac': 'audio/flac',
            'aac': 'audio/aac',
        };
        return mimeTypes[format] || 'audio/mpeg';
    }

    async fetchTtsGeneration(inputText, voiceId, language = null) {
        console.info(`Generating new MiniMax TTS for voice_id ${voiceId}`);

        if (!secret_state[SECRET_KEYS.MINIMAX]) {
            const error = new Error('API Key is required');
            console.error('MiniMax TTS fetchTtsGeneration error:', error.message);
            throw error;
        }

        /** @param {number} number @param {number} lower @param {number} upper @returns {number} */
        const clamp = (number, lower, upper) => Math.min(Math.max(number, lower), upper);

        const requestBody = {
            text: inputText,
            voiceId: voiceId,
            apiHost: this.settings.apiHost,
            model: this.settings.model || this.defaultSettings.model,
            speed: clamp(Number(this.settings.speed) || this.defaultSettings.speed.default, this.defaultSettings.speed.min, this.defaultSettings.speed.max),
            volume: clamp(Number(this.settings.volume) || this.defaultSettings.volume.default, this.defaultSettings.volume.min, this.defaultSettings.volume.max),
            pitch: clamp(Math.round(Number(this.settings.pitch)) || this.defaultSettings.pitch.default, this.defaultSettings.pitch.min, this.defaultSettings.pitch.max),
            audioSampleRate: Number(this.settings.audioSampleRate) || this.defaultSettings.audioSampleRate,
            bitrate: Number(this.settings.bitrate) || this.defaultSettings.bitrate,
            format: this.settings.format || this.defaultSettings.format,
            language: language,
        };

        console.debug('MiniMax TTS Request:', {
            body: { ...requestBody, voiceId: '[REDACTED]' },
        });

        try {
            const response = await fetch('/api/minimax/generate-voice', {
                method: 'POST',
                headers: getRequestHeaders(),
                body: JSON.stringify(requestBody),
            });

            if (!response.ok) {
                let errorMessage = `HTTP ${response.status}`;

                try {
                    // Try to parse JSON error response from backend
                    const errorData = await response.clone().json();
                    console.error('MiniMax TTS backend error:', errorData);
                    errorMessage = errorData.error || errorMessage;
                } catch (jsonError) {
                    // If not JSON, try to read text
                    try {
                        const errorText = await response.text();
                        console.error('MiniMax TTS backend error (Text):', errorText);
                        errorMessage = errorText || errorMessage;
                    } catch (textError) {
                        console.error('MiniMax TTS: Failed to read error response:', textError);
                    }
                }

                toastr.error(`${errorMessage}`, 'MiniMax TTS Generation Failed');
                const error = new Error(errorMessage);
                console.error('MiniMax TTS fetchTtsGeneration error:', error.message);
                throw error;
            }

            // Backend handles all the complex processing and returns audio data directly
            console.debug('MiniMax TTS: Audio response received from backend');
            return response;
        } catch (error) {
            console.error('Error in MiniMax TTS generation:', error);
            throw error;
        }
    }

    /**
     * Map language codes to MiniMax API supported language format
     * @param {string} lang Language code or display name
     * @returns {string} MiniMax API language format
     */
    mapLanguageToMiniMaxFormat(lang) {
        // Convert display name to language code if needed
        const languageCode = this.convertDisplayNameToLanguageCode(lang);

        // Then map language codes to MiniMax API format
        const languageMap = {
            'zh-CN': 'Chinese',
            'zh-TW': 'Chinese,Yue',
            'en-US': 'English',
            'en-GB': 'English',
            'en-AU': 'English',
            'en-IN': 'English',
            'ja-JP': 'Japanese',
            'ko-KR': 'Korean',
            'fr-FR': 'French',
            'de-DE': 'German',
            'es-ES': 'Spanish',
            'pt-BR': 'Portuguese',
            'it-IT': 'Italian',
            'ar-SA': 'Arabic',
            'ru-RU': 'Russian',
            'tr-TR': 'Turkish',
            'nl-NL': 'Dutch',
            'uk-UA': 'Ukrainian',
            'vi-VN': 'Vietnamese',
            'id-ID': 'Indonesian',
            'th-TH': 'Thai',
            'pl-PL': 'Polish',
            'ro-RO': 'Romanian',
            'el-GR': 'Greek',
            'cs-CZ': 'Czech',
            'fi-FI': 'Finnish',
            'hi-IN': 'Hindi',
        };

        // Return mapped language or default to auto
        return languageMap[languageCode] || 'auto';
    }

    /**
     * Preview TTS for a given voice ID.
     * @param {string} voiceId Voice ID
     */
    async previewTtsVoice(voiceId) {
        this.audioElement.pause();
        this.audioElement.currentTime = 0;

        try {
            const voice = await this.getVoice(voiceId);
            // Get preview text based on voice language, defaulting to en-US
            const previewLang = voice.lang || 'en-US';
            const text = getPreviewString(previewLang);

            // Map the language to MiniMax API format for the request
            const apiLang = this.mapLanguageToMiniMaxFormat(previewLang);
            console.debug(`MiniMax TTS: Using preview language ${previewLang}, API language: ${apiLang}`);

            const response = await this.fetchTtsGeneration(text, voiceId, apiLang);

            if (!response.ok) {
                const errorText = await response.text();
                const error = new Error(`HTTP ${response.status}: ${errorText}`);
                console.error('MiniMax TTS previewTtsVoice error:', error.message);
                throw error;
            }

            const audio = await response.blob();
            console.debug(`MiniMax TTS: Audio blob size: ${audio.size}, type: ${audio.type}`);

            // Use the same method as other TTS providers - convert to base64 data URL
            const srcUrl = await getBase64Async(audio);
            console.debug('MiniMax TTS: Base64 data URL created');

            // Clean up previous event listener to prevent memory leaks
            this.audioElement.onended = null;
            this.audioElement.onerror = null;

            this.audioElement.src = srcUrl;
            this.audioElement.volume = Math.min(this.settings.volume || 1.0, 1.0); // HTML audio element max is 1.0

            // Add error handler for audio element
            this.audioElement.onerror = (e) => {
                console.error('MiniMax TTS: Audio element error:', e);
                console.error('MiniMax TTS: Audio element error details:', {
                    error: this.audioElement.error,
                    networkState: this.audioElement.networkState,
                    readyState: this.audioElement.readyState,
                    src: this.audioElement.src,
                });

                toastr.error('Audio playback failed. The audio format may not be supported by your browser.');
            };

            try {
                await this.audioElement.play();
                console.debug('MiniMax TTS: Audio playback started successfully');
            } catch (playError) {
                console.error('MiniMax TTS: Play error:', playError);
                throw new Error(`Audio playback failed: ${playError.message}`);
            }

            this.audioElement.onended = () => {
                this.audioElement.onended = null;
                this.audioElement.onerror = null;
            };
        } catch (error) {
            console.error('MiniMax TTS Preview Error:', error);
            toastr.error(`Could not generate preview: ${error.message}`);
        }
    }
}
