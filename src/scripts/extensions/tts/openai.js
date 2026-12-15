import { substituteParams } from '../../../script.js';
import { saveTtsProviderSettings, sanitizeId } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { OpenAITtsProvider };

class OpenAITtsProvider extends BaseTtsProvider {
    static voices = [
        'Alloy', 'Ash', 'Coral', 'Echo', 'Fable', 'Onyx', 'Nova', 'Sage', 'Shimmer',
    ].map(name => {
        const voice_id = name.toLowerCase();
        return { name, voice_id, lang: 'en-US', preview_url: `https://cdn.openai.com/API/docs/audio/${voice_id}.wav` };
    });

    defaultSettings = {
        voiceMap: {},
        customVoices: [],
        model: 'tts-1',
        speed: 1,
        characterInstructions: {},
    };

    get fieldsSchema() {
        return [
            '<div>Use OpenAI\'s TTS engine.</div><small>Hint: Save an API key in the OpenAI API settings to use it here.</small>',
            {
                type: 'select',
                id: 'openai-tts-model',
                key: 'model',
                label: 'Model:',
                options: [
                    { group: 'Latest', options: ['tts-1', 'tts-1-hd', 'gpt-4o-mini-tts'] },
                    { group: 'Snapshots', options: ['tts-1-1106', 'tts-1-hd-1106'] },
                ],
            },
            {
                type: 'range',
                id: 'openai-tts-speed',
                outputId: 'openai-tts-speed-output',
                key: 'speed',
                label: 'Speed:',
                min: 0.25,
                max: 4,
                step: 0.05,
            },
        ];
    }

    async loadSettings(settings) {
        this.mergeSettings(settings);
        this.bindSchemaFields();
        await this.checkReady();
        this.updateInstructionsUI();
        this.setupVoiceMapObserver();
        console.debug('OpenAI TTS: Settings loaded');
    }

    setupVoiceMapObserver() {
        if (this.voiceMapObserver) {
            this.voiceMapObserver.disconnect();
            this.voiceMapObserver = null;
        }
        const targetNode = document.getElementById('tts_voicemap_block');
        if (!targetNode) return;
        const observer = new MutationObserver(() => {
            if (this.settings.model === 'gpt-4o-mini-tts') {
                this.populateCharacterInstructions();
            }
        });
        observer.observe(targetNode, { childList: true, subtree: true });
        this.voiceMapObserver = observer;
    }

    dispose() {
        super.dispose();
        this.voiceMapObserver?.disconnect();
        this.voiceMapObserver = null;
    }

    onSettingsChange() {
        super.onSettingsChange();
        this.updateInstructionsUI();
    }

    updateInstructionsUI() {
        if (this.settings.model === 'gpt-4o-mini-tts') {
            if ($('#openai-instructions-container').length === 0) {
                $('#openai-tts-speed').parent().after(`
                    <div id="openai-instructions-container" style="display: none;">
                        <span>Voice Instructions (GPT-4o Mini TTS)</span><br>
                        <small>Customize how each character speaks</small>
                        <div id="openai-character-instructions"></div>
                    </div>
                `);
            }
            $('#openai-instructions-container').show();
            this.populateCharacterInstructions();
        } else {
            $('#openai-instructions-container').hide();
            this.voiceMapObserver?.disconnect();
            this.voiceMapObserver = null;
        }
    }

    populateCharacterInstructions() {
        const currentCharacters = $('.tts_voicemap_block_char span').map((_, el) => $(el).text()).get();
        $('#openai-character-instructions').empty();

        for (const char of currentCharacters) {
            if (char === 'SillyTavern System' || char === '[Default Voice]') continue;
            const sanitizedName = sanitizeId(char);
            const instructionBlock = document.createElement('div');
            const label = document.createElement('label');
            const textArea = document.createElement('textarea');
            instructionBlock.className = 'character-instructions';
            label.setAttribute('for', `openai_char_${sanitizedName}`);
            label.innerText = `${char}:`;
            textArea.id = `openai_char_${sanitizedName}`;
            textArea.placeholder = 'e.g., "Speak cheerfully and energetically"';
            textArea.className = 'textarea_compact autoSetHeight';
            textArea.value = this.settings.characterInstructions?.[char] || '';
            textArea.addEventListener('input', () => {
                if (!this.settings.characterInstructions) this.settings.characterInstructions = {};
                this.settings.characterInstructions[char] = textArea.value;
                saveTtsProviderSettings();
            });
            instructionBlock.append(label, textArea);
            $('#openai-character-instructions').append(instructionBlock);
        }
    }

    async onRefreshClick() { return; }

    async getVoice(voiceName) {
        if (!voiceName) throw 'TTS Voice name not provided';
        const voice = OpenAITtsProvider.voices.find(v => v.voice_id === voiceName || v.name === voiceName);
        if (!voice) throw `TTS Voice not found: ${voiceName}`;
        return voice;
    }

    async generateTts(text, voiceId, characterName = null) {
        return await this.fetchTtsGeneration(text, voiceId, characterName);
    }

    async fetchTtsVoiceObjects() {
        return OpenAITtsProvider.voices;
    }

    async previewTtsVoice(_) { return; }

    async fetchTtsGeneration(inputText, voiceId, characterName = null) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        const requestBody = {
            text: inputText,
            voice: voiceId,
            model: this.settings.model,
            speed: this.settings.speed,
        };
        if (this.settings.model === 'gpt-4o-mini-tts' && characterName) {
            const instructions = this.settings.characterInstructions?.[characterName];
            if (instructions && instructions.trim()) {
                requestBody.instructions = substituteParams(instructions);
            }
        }
        return await this.postTtsApi('/api/openai/generate-voice', requestBody);
    }
}
