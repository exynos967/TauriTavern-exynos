import { getRequestHeaders } from '../../../script.js';
import { SECRET_KEYS, secret_state } from '../../secrets.js';
import { getPreviewString } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { ChutesTtsProvider };

const KOKORO_VOICES = [
    ['af_alloy', 'Alloy (Female)', 'en-US'], ['af_aoede', 'Aoede (Female)', 'en-US'],
    ['af_bella', 'Bella (Female)', 'en-US'], ['af_heart', 'Heart (Female) - Default', 'en-US'],
    ['af_jessica', 'Jessica (Female)', 'en-US'], ['af_kore', 'Kore (Female)', 'en-US'],
    ['af_nicole', 'Nicole (Female)', 'en-US'], ['af_nova', 'Nova (Female)', 'en-US'],
    ['af_river', 'River (Female)', 'en-US'], ['af_sarah', 'Sarah (Female)', 'en-US'],
    ['af_sky', 'Sky (Female)', 'en-US'], ['am_adam', 'Adam (Male)', 'en-US'],
    ['am_echo', 'Echo (Male)', 'en-US'], ['am_eric', 'Eric (Male)', 'en-US'],
    ['am_fenrir', 'Fenrir (Male)', 'en-US'], ['am_liam', 'Liam (Male)', 'en-US'],
    ['am_michael', 'Michael (Male)', 'en-US'], ['am_onyx', 'Onyx (Male)', 'en-US'],
    ['am_puck', 'Puck (Male)', 'en-US'], ['am_santa', 'Santa (Male)', 'en-US'],
    ['bf_alice', 'Alice (British Female)', 'en-GB'], ['bf_emma', 'Emma (British Female)', 'en-GB'],
    ['bf_isabella', 'Isabella (British Female)', 'en-GB'], ['bf_lily', 'Lily (British Female)', 'en-GB'],
    ['bm_daniel', 'Daniel (British Male)', 'en-GB'], ['bm_fable', 'Fable (British Male)', 'en-GB'],
    ['bm_george', 'George (British Male)', 'en-GB'], ['bm_lewis', 'Lewis (British Male)', 'en-GB'],
    ['ef_dora', 'Dora (European Female)', 'es-ES'], ['em_alex', 'Alex (European Male)', 'es-ES'],
    ['em_santa', 'Santa (European Male)', 'es-ES'], ['ff_siwis', 'Siwis (French Female)', 'fr-FR'],
    ['hf_alpha', 'Alpha (Hindi Female)', 'hi-IN'], ['hf_beta', 'Beta (Hindi Female)', 'hi-IN'],
    ['hm_omega', 'Omega (Hindi Male)', 'hi-IN'], ['hm_psi', 'Psi (Hindi Male)', 'hi-IN'],
    ['if_sara', 'Sara (Italian Female)', 'it-IT'], ['im_nicola', 'Nicola (Italian Male)', 'it-IT'],
    ['jf_alpha', 'Alpha (Japanese Female)', 'ja-JP'], ['jf_gongitsune', 'Gongitsune (Japanese Female)', 'ja-JP'],
    ['jf_nezumi', 'Nezumi (Japanese Female)', 'ja-JP'], ['jf_tebukuro', 'Tebukuro (Japanese Female)', 'ja-JP'],
    ['jm_kumo', 'Kumo (Japanese Male)', 'ja-JP'], ['pf_dora', 'Dora (Portuguese Female)', 'pt-PT'],
    ['pm_alex', 'Alex (Portuguese Male)', 'pt-PT'], ['pm_santa', 'Santa (Portuguese Male)', 'pt-PT'],
    ['zf_xiaobei', 'Xiaobei (Chinese Female)', 'zh-CN'], ['zf_xiaoni', 'Xiaoni (Chinese Female)', 'zh-CN'],
    ['zf_xiaoxiao', 'Xiaoxiao (Chinese Female)', 'zh-CN'], ['zf_xiaoyi', 'Xiaoyi (Chinese Female)', 'zh-CN'],
    ['zm_yunjian', 'Yunjian (Chinese Male)', 'zh-CN'], ['zm_yunxi', 'Yunxi (Chinese Male)', 'zh-CN'],
    ['zm_yunxia', 'Yunxia (Chinese Male)', 'zh-CN'], ['zm_yunyang', 'Yunyang (Chinese Male)', 'zh-CN'],
].map(([voice_id, name, lang]) => ({ name, voice_id, lang }));

class ChutesTtsProvider extends BaseTtsProvider {
    models = [];

    defaultSettings = {
        voiceMap: {},
        model: 'kokoro',
        speed: 1,
    };

    get fieldsSchema() {
        return [
            { type: 'secret', id: 'chutes_tts_key', dataKey: 'api_key_chutes', leftText: 'Chutes TTS API' },
            {
                type: 'section',
                className: 'flex-container flexFlowColumn',
                fields: [
                    { type: 'select', id: 'chutes_tts_model', key: 'model', label: 'Model', inputClass: 'text_pole', wrap: 'flex1', options: [['kokoro', 'Kokoro']] },
                    { type: 'range', id: 'chutes_tts_speed', key: 'speed', label: 'Speed', min: 0.25, max: 3, step: 0.05 },
                ],
            },
        ];
    }

    async loadSettings(settings) {
        if (Object.keys(settings).length === 0) {
            Object.assign(settings, this.defaultSettings);
        }
        this.settings = settings;
        if (!this.settings.voiceMap) {
            this.settings.voiceMap = {};
        }

        this.bindSecretKeys([{ key: SECRET_KEYS.CHUTES, selector: '#chutes_tts_key' }]);
        await this.checkReady();
        this.bindSchemaFields();
    }

    async checkReady() {
        this.models = ['kokoro'];
        $('#chutes_tts_model').empty().append($('<option>').val('kokoro').text('Kokoro')).val('kokoro');
        this.settings.model = 'kokoro';
        this.voices = KOKORO_VOICES;
    }

    async getVoice(voiceName) {
        if (this.voices.length === 0) {
            this.voices = KOKORO_VOICES;
        }
        const voice = this.voices.find(v => v.name === voiceName || v.voice_id === voiceName);
        return voice || this.voices.find(v => v.voice_id === 'af_heart');
    }

    async fetchTtsGeneration(text, voiceId) {
        if (!secret_state[SECRET_KEYS.CHUTES]) {
            throw new Error('No Chutes API key found');
        }
        const response = await fetch('/api/openai/chutes/generate-voice', {
            method: 'POST',
            headers: getRequestHeaders(),
            body: JSON.stringify({
                input: text,
                voice: voiceId || 'af_heart',
                speed: this.settings.speed || 1,
            }),
        });
        if (!response.ok) {
            throw new Error(`Chutes TTS failed: ${await response.text()}`);
        }
        return response;
    }

    async fetchTtsVoiceObjects() {
        if (this.voices.length === 0) {
            this.voices = KOKORO_VOICES;
        }
        return this.voices.map(voice => ({ name: voice.name, voice_id: voice.voice_id, preview_url: false }));
    }

    async previewTtsVoice(voiceId) {
        await this.generateTts(getPreviewString(voiceId), voiceId);
    }
}
