import { BaseTtsProvider } from './tts-provider-base.js';

export { GSVITtsProvider };

class GSVITtsProvider extends BaseTtsProvider {
    ready = false;
    separator = '. ';
    characterList = {};

    processText(text) {
        return text.replace('<br>', '\n');
    }

    languageLabels = {
        Multilingual: '多语种混合',
        Chinese: '中文',
        English: '英文',
        Japanese: '日文',
        'Chinese-English': '中英混合',
        'Japanese-English': '日英混合',
    };

    defaultSettings = {
        provider_endpoint: 'http://127.0.0.1:5000',
        language: '多语种混合',
        cha_name: '',
        character_emotion: 'default',
        speed: 1,
        top_k: 6,
        top_p: 0.85,
        temperature: 0.75,
        batch_size: 10,
        stream: false,
        stream_chunk_size: 100,
    };

    get fieldsSchema() {
        return [
            { type: 'select', id: 'gsvi_api_language', key: 'language', label: 'Text Language', options: this.languageLabels, wrap: false },
            '<label>GSVI Settings:</label><br/>',
            { type: 'text', id: 'gsvi_tts_endpoint', key: 'provider_endpoint', label: 'Provider Endpoint:', maxlength: 250, wrap: false },
            { type: 'range', id: 'gsvi_speed', outputId: 'gsvi_tts_speed_output', key: 'speed', label: 'Speed:', min: 0.5, max: 2, step: 0.01, parse: parseFloat, initialOutput: true, wrap: false },
            { type: 'range', id: 'gsvi_top_k', key: 'top_k', label: 'Top K:', min: 0, max: 100, step: 1, parse: v => parseInt(v, 10), initialOutput: true, wrap: false },
            { type: 'range', id: 'gsvi_top_p', key: 'top_p', label: 'Top P:', min: 0, max: 1, step: 0.01, parse: parseFloat, initialOutput: true, wrap: false },
            { type: 'range', id: 'gsvi_temperature', outputId: 'gsvi_tts_temperature_output', key: 'temperature', label: 'Temperature:', min: 0.01, max: 1, step: 0.01, parse: parseFloat, initialOutput: true, wrap: false },
            { type: 'range', id: 'gsvi_batch_size', key: 'batch_size', label: 'Batch Size:', min: 1, max: 35, step: 1, parse: v => parseInt(v, 10), initialOutput: true, wrap: false },
            { type: 'checkbox', id: 'gsvi_tts_streaming', key: 'stream', label: 'Streaming', wrap: false },
            { type: 'range', id: 'gsvi_stream_chunk_size', key: 'stream_chunk_size', label: 'Stream Chunk Size:', min: 100, max: 400, step: 1, parse: v => parseInt(v, 10), initialOutput: true, wrap: false },
            '<p>For more information, visit the <a href="https://github.com/X-T-E-R/GPT-SoVITS-Inference" target="_blank">GSVI project page</a>.</p>',
        ];
    }

    async fetchCharacterList() {
        const response = await fetch(`${this.settings.provider_endpoint}/character_list`);
        if (!response.ok) {
            throw new Error(`HTTP ${response.status}: ${await response.text()}`);
        }
        const characterList = await response.json();
        this.characterList = characterList;
        this.voices = Object.keys(characterList);
    }

    async loadSettings(settings) {
        this.mergeSettings(settings, { strict: false });
        this.bindSchemaFields();
        await this.checkReady();
        console.debug('GSVI: Settings loaded');
    }

    async checkReady() {
        await Promise.allSettled([this.fetchCharacterList()]);
    }

    async onRefreshClick() { return; }

    async getVoice(voiceName) {
        if (this.voices.length === 0) {
            await this.fetchCharacterList();
        }
        if (!this.voices.includes(voiceName)) {
            throw `TTS Voice name ${voiceName} not found`;
        }
        return { name: voiceName, voice_id: voiceName, preview_url: false, lang: 'zh-CN' };
    }

    async fetchTtsVoiceObjects() {
        if (this.voices.length === 0) {
            await this.fetchCharacterList();
        }
        return this.voices.map(x => ({ name: x, voice_id: x, preview_url: false, lang: 'zh-CN' }));
    }

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating new TTS for voice_id ${voiceId}`);
        const params = new URLSearchParams({
            text: inputText,
            cha_name: voiceId,
            text_language: this.settings.language,
            batch_size: String(this.settings.batch_size),
            speed: String(this.settings.speed),
            top_k: String(this.settings.top_k),
            top_p: String(this.settings.top_p),
            temperature: String(this.settings.temperature),
            stream: String(this.settings.stream),
        });
        return `${this.settings.provider_endpoint}/tts?${params.toString()}`;
    }

    async fetchTtsFromHistory(history_item_id) {
        return history_item_id;
    }
}
