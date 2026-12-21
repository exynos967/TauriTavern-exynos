import { BaseTtsProvider } from './tts-provider-base.js';

export { ChatterboxTtsProvider };

const CHATTERBOX_STYLE = `<style>
    .chatterbox-settings-container { padding: 10px; }
    .chatterbox-settings-header { display: flex; justify-content: space-between; align-items: center; margin-bottom: 15px; }
    .chatterbox-settings-header h3 { margin: 0; }
    .chatterbox-settings-container .status-indicator { font-weight: bold; }
    #chatterbox-status.ready { color: #4CAF50; }
    #chatterbox-status.offline { color: #f44336; }
    #chatterbox-status.processing { color: #2196F3; }
    .chatterbox-setting-row { margin-bottom: 10px; display: flex; align-items: center; gap: 10px; }
    .chatterbox-setting-row label { flex: 0 0 150px; }
    .chatterbox-setting-row label.checkbox_label { flex-basis: auto; }
    .chatterbox-setting-row input[type="text"], .chatterbox-setting-row input[type="number"], .chatterbox-setting-row select, .chatterbox-setting-row input[type="range"] { flex: 1; }
    .chatterbox-params-section { margin-top: 15px; padding-top: 15px; border-top: 1px solid #ccc; }
    .chatterbox-params-section h4 { margin-top: 0; margin-bottom: 10px; }
    .chatterbox-footer { margin-top: 15px; padding-top: 15px; border-top: 1px solid #ccc; text-align: center; font-size: 0.9em; }
</style>`;

class ChatterboxTtsProvider extends BaseTtsProvider {
    ready = false;
    separator = '. ';

    defaultSettings = {
        provider_endpoint: 'http://localhost:8004',
        voice_mode: 'predefined',
        predefined_voice: 'S1',
        reference_voice: '',
        temperature: 0.8,
        exaggeration: 0.5,
        cfg_weight: 0.5,
        seed: -1,
        speed_factor: 1.0,
        language: 'en',
        split_text: true,
        chunk_size: 120,
        output_format: 'wav',
        voiceMap: {},
    };

    constructor() {
        super();
        this.settings = { ...this.defaultSettings };
    }

    languageLabels = {
        English: 'en', Spanish: 'es', French: 'fr', German: 'de', Italian: 'it',
        Portuguese: 'pt', Polish: 'pl', Turkish: 'tr', Russian: 'ru', Dutch: 'nl',
        Czech: 'cs', Arabic: 'ar', Chinese: 'zh-cn', Japanese: 'ja', Korean: 'ko', Hindi: 'hi',
    };

    get fieldsSchema() {
        const row = 'chatterbox-setting-row';
        return [
            {
                type: 'section',
                className: 'chatterbox-settings-container',
                fields: [
                    '<div class="chatterbox-settings-header"><h3>Chatterbox TTS Settings</h3><div class="status-indicator">Status: <span id="chatterbox-status" class="offline">Offline</span></div></div>',
                    { type: 'text', id: 'chatterbox-endpoint', key: 'provider_endpoint', label: 'Server Endpoint:', wrap: row },
                    { type: 'select', id: 'chatterbox-language', key: 'language', label: 'Language:', options: this.languageLabels, wrap: row },
                    {
                        type: 'section',
                        className: 'chatterbox-params-section',
                        fields: [
                            '<h4>Generation Parameters</h4>',
                            { type: 'range', id: 'chatterbox-temperature', outputId: 'chatterbox-temperature-value', key: 'temperature', label: 'Temperature:', min: 0, max: 1, step: 0.1, parse: parseFloat, initialOutput: true, wrap: row },
                            { type: 'range', id: 'chatterbox-exaggeration', outputId: 'chatterbox-exaggeration-value', key: 'exaggeration', label: 'Exaggeration:', min: 0, max: 2, step: 0.1, parse: parseFloat, initialOutput: true, wrap: row },
                            { type: 'range', id: 'chatterbox-cfg-weight', outputId: 'chatterbox-cfg-weight-value', key: 'cfg_weight', label: 'CFG Weight:', min: 0, max: 1, step: 0.1, parse: parseFloat, initialOutput: true, wrap: row },
                            { type: 'range', id: 'chatterbox-speed', outputId: 'chatterbox-speed-value', key: 'speed_factor', label: 'Speed Factor:', min: 0.5, max: 2, step: 0.1, parse: parseFloat, initialOutput: true, wrap: row },
                            { type: 'number', id: 'chatterbox-seed', key: 'seed', label: 'Seed (-1 for random):', min: -1, event: 'change', parse: parseInt, wrap: row },
                            { type: 'checkbox', id: 'chatterbox-split-text', key: 'split_text', label: 'Split long texts into chunks', wrap: row },
                            { type: 'number', id: 'chatterbox-chunk-size', key: 'chunk_size', label: 'Chunk Size:', min: 50, max: 500, event: 'change', parse: parseInt, wrap: row, wrapId: 'chunk-size-row', wrapHidden: !this.settings.split_text },
                            { type: 'select', id: 'chatterbox-format', key: 'output_format', label: 'Output Format:', options: [['wav', 'WAV'], ['opus', 'Opus']], wrap: row },
                        ],
                    },
                    `<div class="chatterbox-footer"><a href="${this.settings.provider_endpoint}" target="_blank">Chatterbox Web UI</a> | <a href="https://github.com/devnen/Chatterbox-TTS-Server" target="_blank">Documentation</a></div>`,
                ],
            },
            CHATTERBOX_STYLE,
        ];
    }

    async loadSettings(settings) {
        this.updateStatus('Offline');
        this.mergeSettings(settings, { strict: false });
        this.updateUIFromSettings();
        console.debug('ChatterboxTTS: Settings loaded');

        try {
            await this.checkReady();
            if (this.ready) {
                await this.fetchTtsVoiceObjects();
                this.updateStatus('Ready');
            }
            this.setupEventListeners();
        } catch (error) {
            console.error('Error loading Chatterbox settings:', error);
            this.updateStatus('Offline');
        }
    }

    updateUIFromSettings() {
        $('#chunk-size-row').toggle(!!this.settings.split_text);
    }

    //##############################//
    // Check Server is Available    //
    //##############################//

    async checkReady() {
        try {
            const response = await fetch(`${this.settings.provider_endpoint}/api/ui/initial-data`);

            if (!response.ok) {
                throw new Error(`HTTP Error Response: ${response.status} ${response.statusText}`);
            }

            const data = await response.json();

            // Check if we got valid data
            if (data) {
                this.ready = true;
                console.log('Chatterbox TTS service is ready.');
            } else {
                this.ready = false;
                console.log('Chatterbox TTS service returned invalid data.');
            }
        } catch (error) {
            console.error('Error checking Chatterbox TTS service readiness:', error);
            this.ready = false;
        }
    }

    //######################//
    // Get Available Voices //
    //######################//

    async fetchTtsVoiceObjects() {
        try {
            // Always fetch predefined voices
            const predefinedResponse = await fetch(`${this.settings.provider_endpoint}/get_predefined_voices`);
            if (!predefinedResponse.ok) {
                throw new Error(`HTTP ${predefinedResponse.status}: ${predefinedResponse.statusText}`);
            }

            const predefinedData = await predefinedResponse.json();

            // Transform predefined voices
            const predefinedVoices = predefinedData.map(voice => ({
                name: voice.display_name,
                voice_id: voice.voice_id || voice.filename,
                preview_url: null,
                lang: voice.language || 'en',
            }));

            // Always try to fetch reference voices
            let referenceVoices = [];
            try {
                const refResponse = await fetch(`${this.settings.provider_endpoint}/get_reference_files`);
                if (refResponse.ok) {
                    const refData = await refResponse.json();
                    referenceVoices = refData.map(filename => ({
                        name: `[Clone] ${filename}`,
                        voice_id: `ref_${filename}`,
                        preview_url: null,
                        lang: 'en',
                    }));
                }
            } catch (error) {
                console.warn('Failed to fetch reference voices:', error);
            }

            // Combine all voices
            this.voices = [...predefinedVoices, ...referenceVoices];

            console.log(`Loaded ${this.voices.length} voices (${predefinedVoices.length} predefined, ${referenceVoices.length} reference)`);
            return this.voices;
        } catch (error) {
            console.error('Error fetching Chatterbox voices:', error);
            this.voices = [];
            return [];
        }
    }

    // Alias for internal use
    async fetchVoices() {
        return this.fetchTtsVoiceObjects();
    }

    //###########################//
    // Setup Event Listeners     //
    //###########################//

    setupEventListeners() {
        this.bindSchemaFields();
    }

    onSettingsChange() {
        super.onSettingsChange();
        this.updateUIFromSettings();
    }

    //#########################//
    // Handle Reload button    //
    //#########################//

    async onRefreshClick() {
        try {
            this.updateStatus('Processing');
            await this.checkReady();

            if (this.ready) {
                await this.fetchTtsVoiceObjects();
                this.updateStatus('Ready');
            } else {
                this.updateStatus('Offline');
            }
        } catch (error) {
            console.error('Error during refresh:', error);
            this.updateStatus('Offline');
        }
    }

    //##################//
    // Preview Voice    //
    //##################//

    async previewTtsVoice(voiceId) {
        try {
            this.updateStatus('Processing');

            const previewText = 'Hello! This is a preview of the selected voice.';

            // Determine if this is a reference voice
            let isReferenceVoice = false;
            let actualVoiceId = voiceId;

            if (voiceId && voiceId.startsWith('ref_')) {
                isReferenceVoice = true;
                actualVoiceId = voiceId.substring(4); // Remove 'ref_' prefix
            }

            // Generate preview using the main TTS endpoint
            const requestBody = {
                text: previewText,
                voice_mode: isReferenceVoice ? 'clone' : 'predefined',
                temperature: this.settings.temperature,
                exaggeration: this.settings.exaggeration,
                cfg_weight: this.settings.cfg_weight,
                seed: this.settings.seed >= 0 ? this.settings.seed : Math.floor(Math.random() * 2147483648), // Use random seed if -1
                speed_factor: this.settings.speed_factor,
                language: this.settings.language,
                split_text: false, // Don't split for preview
                output_format: this.settings.output_format,
            };

            // Add voice-specific parameters
            if (isReferenceVoice) {
                requestBody.reference_audio_filename = actualVoiceId;
            } else {
                requestBody.predefined_voice_id = actualVoiceId;
            }

            const response = await fetch(`${this.settings.provider_endpoint}/tts`, {
                method: 'POST',
                headers: {
                    'Content-Type': 'application/json',
                },
                body: JSON.stringify(requestBody),
            });

            if (!response.ok) {
                throw new Error(`HTTP ${response.status}: ${response.statusText}`);
            }

            // Get the audio blob and play it
            const audioBlob = await response.blob();
            const audioUrl = URL.createObjectURL(audioBlob);

            const audio = new Audio(audioUrl);
            audio.addEventListener('ended', () => {
                URL.revokeObjectURL(audioUrl);
                this.updateStatus('Ready');
            });

            await audio.play();
        } catch (error) {
            console.error('Error previewing voice:', error);
            this.updateStatus('Ready');
            throw error;
        }
    }

    //#####################//
    // Get Voice Object    //
    //#####################//

    async getVoice(voiceName) {
        // Ensure voices are loaded
        if (this.voices.length === 0) {
            await this.fetchTtsVoiceObjects();
        }

        // Find the voice object by name or voice_id
        let match = this.voices.find(voice =>
            voice.name === voiceName ||
            voice.voice_id === voiceName ||
            voice.display_name === voiceName,
        );

        if (!match) {
            console.warn(`Voice not found: ${voiceName}`);
            // Check if it's a reference voice that wasn't in the list
            if (voiceName && voiceName.startsWith('ref_')) {
                const filename = voiceName.substring(4);
                return {
                    name: `[Clone] ${filename}`,
                    voice_id: voiceName,
                    preview_url: null,
                    lang: 'en',
                };
            }
            // Return a default voice object
            return {
                name: voiceName || 'Default',
                voice_id: voiceName || this.settings.predefined_voice || 'S1',
                preview_url: null,
                lang: 'en',
            };
        }

        return match;
    }

    //##################//
    // Generate TTS     //
    //##################//

    async generateTts(inputText, voiceId) {
        try {
            this.updateStatus('Processing');

            // Determine if this is a reference voice
            let isReferenceVoice = false;
            let actualVoiceId = voiceId;

            if (voiceId && voiceId.startsWith('ref_')) {
                isReferenceVoice = true;
                actualVoiceId = voiceId.substring(4); // Remove 'ref_' prefix
            }

            // Prepare the request body
            const requestBody = {
                text: inputText,
                voice_mode: isReferenceVoice ? 'clone' : 'predefined',
                temperature: this.settings.temperature,
                exaggeration: this.settings.exaggeration,
                cfg_weight: this.settings.cfg_weight,
                seed: this.settings.seed >= 0 ? this.settings.seed : Math.floor(Math.random() * 2147483648), // Use random seed if -1
                speed_factor: this.settings.speed_factor,
                language: this.settings.language,
                split_text: this.settings.split_text,
                chunk_size: this.settings.chunk_size,
                output_format: this.settings.output_format,
            };

            // Add voice-specific parameters
            if (isReferenceVoice) {
                requestBody.reference_audio_filename = actualVoiceId;
            } else {
                requestBody.predefined_voice_id = actualVoiceId || this.settings.predefined_voice;
            }

            console.log('Generating TTS with params:', requestBody);

            const response = await fetch(`${this.settings.provider_endpoint}/tts`, {
                method: 'POST',
                headers: {
                    'Content-Type': 'application/json',
                    'Cache-Control': 'no-cache',
                },
                body: JSON.stringify(requestBody),
            });

            if (!response.ok) {
                const errorText = await response.text();
                console.error('TTS generation error:', errorText);
                throw new Error(`HTTP ${response.status}: ${errorText}`);
            }

            this.updateStatus('Ready');

            // Return the response directly - SillyTavern expects a Response object
            return response;
        } catch (error) {
            console.error('Error in generateTts:', error);
            this.updateStatus('Ready');
            throw error;
        }
    }

    //######################//
    // Update Status        //
    //######################//

    updateStatus(status) {
        const statusElement = document.getElementById('chatterbox-status');
        if (statusElement) {
            statusElement.textContent = status;
            statusElement.className = status.toLowerCase();
        }
    }
}
