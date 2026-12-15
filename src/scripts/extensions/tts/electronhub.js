import { SECRET_KEYS } from '../../secrets.js';
import { initVoiceMap, saveTtsProviderSettings } from './index.js';
import { BaseTtsProvider } from './tts-provider-base.js';

export { ElectronHubTtsProvider };

const STATIC_PARAM_EXCLUSIONS = [
    'input', 'response_format', 'model', 'speed', 'temperature', 'top_p', 'instructions',
    'speaker_transcript', 'cfg_scale', 'cfg_filter_top_k', 'speech_rate', 'pitch_adjustment', 'emotional_style',
];

class ElectronHubTtsProvider extends BaseTtsProvider {
    models = [];

    defaultSettings = {
        voiceMap: {},
        model: 'tts-1',
        speed: 1,
        temperature: 1,
        top_p: 1,
        instructions: '',
        speaker_transcript: '',
        cfg_filter_top_k: 25,
        cfg_scale: 3,
        speech_rate: 0,
        pitch_adjustment: 0,
        emotional_style: '',
    };

    get fieldsSchema() {
        return [
            '<div>Electron Hub unified TTS API.</div>',
            { type: 'secret', id: 'electronhub_tts_key', dataKey: 'api_key_electronhub' },
            {
                type: 'row',
                className: 'flex-container flexGap10 wrap',
                fields: [
                    { type: 'select', id: 'electronhub_tts_model', key: 'model', label: 'Model', inputClass: 'text_pole', wrap: 'flex1', fallbackToDefault: true },
                    { type: 'range', id: 'electronhub_tts_speed', key: 'speed', label: 'Speed', min: 0.25, max: 4, step: 0.05 },
                    { type: 'number', id: 'electronhub_tts_temperature', key: 'temperature', label: 'Temperature', min: 0, max: 2, step: 0.1 },
                    { type: 'number', id: 'electronhub_tts_top_p', key: 'top_p', label: 'Top-p', min: 0, max: 1, step: 0.01, wrapId: 'electronhub_block_top_p', wrapHidden: true },
                ],
            },
            {
                type: 'section',
                id: 'electronhub_block_instructions',
                hidden: true,
                fields: [
                    { type: 'textarea', id: 'electronhub_tts_instructions', key: 'instructions', label: 'Instructions (GPT-4o Mini TTS):', placeholder: 'e.g., \'Speak cheerfully and energetically\'', wrap: false },
                ],
            },
            {
                type: 'section',
                id: 'electronhub_block_dia',
                hidden: true,
                fields: [
                    { type: 'textarea', id: 'electronhub_tts_speaker_transcript', key: 'speaker_transcript', label: 'Speaker transcript (Dia):', maxlength: 1000, wrap: false },
                    { type: 'number', id: 'electronhub_tts_cfg_scale', key: 'cfg_scale', label: 'CFG scale (1-5):', min: 1, max: 5, step: 1, inputClass: '', omitValue: true, wrap: false },
                    { type: 'number', id: 'electronhub_tts_cfg_topk', key: 'cfg_filter_top_k', label: 'CFG filter top_k (15-50):', min: 15, max: 50, step: 1, inputClass: '', omitValue: true, wrap: false },
                ],
            },
            {
                type: 'section',
                id: 'electronhub_block_msft',
                hidden: true,
                fields: [
                    {
                        type: 'row',
                        className: 'flex-container flexGap10 wrap',
                        fields: [
                            { type: 'number', id: 'electronhub_tts_speech_rate', key: 'speech_rate', label: 'Speech rate (-100..100)', min: -100, max: 100, step: 1, style: 'width:120px;', omitValue: true },
                            { type: 'number', id: 'electronhub_tts_pitch_adjustment', key: 'pitch_adjustment', label: 'Pitch adjustment (-100..100)', min: -100, max: 100, step: 1, style: 'width:120px;', omitValue: true },
                        ],
                    },
                    {
                        type: 'row',
                        className: 'flex-container flexGap10',
                        fields: [
                            { type: 'text', id: 'electronhub_tts_emotional_style', key: 'emotional_style', label: 'Emotional style', placeholder: 'cheerful, sad, angry, gentle...', wrap: 'flex1', omitValue: true },
                        ],
                    },
                ],
            },
            '<div id="electronhub_dynamic_params" class="flex-container flexGap10 wrap" style="display:none;"></div>',
        ];
    }

    async loadSettings(settings) {
        this.mergeSettings(settings, { strict: false });
        await this.loadModels();
        this.populateModelSelect();
        this.bindSchemaFields(() => { void this.onSettingsChange(); });
        this.bindSecretKeys([{ key: SECRET_KEYS.ELECTRONHUB, selector: '#electronhub_tts_key' }]);
        await this.checkReady();
        this.updateConditionalBlocks();
        this.renderDynamicParams();
        console.debug('Electron Hub TTS: Settings loaded');
    }

    async onSettingsChange() {
        const previousModel = this.settings.model;
        this.readSchemaFields();
        this.updateConditionalBlocks();
        this.renderDynamicParams();
        saveTtsProviderSettings();
        if (previousModel !== this.settings.model) {
            this.voices = await this.fetchTtsVoiceObjects();
            await initVoiceMap();
        }
    }

    async loadModels() {
        try {
            const response = await this.postTtsApi('/api/openai/electronhub/models', undefined, { toastOnError: false, omitContentType: true });
            const data = await response.json();
            const allModels = Array.isArray(data) ? data : [];
            this.models = allModels.filter(m => {
                const eps = Array.isArray(m?.endpoints) ? m.endpoints : [];
                return eps.some(ep => typeof ep === 'string' && (ep === '/v1/audio/speech' || ep.endsWith('/audio/speech') || ep === 'audio/speech'));
            });
            if (this.models.length > 0 && !this.models.find(m => m.id === this.settings.model)) {
                this.settings.model = this.models[0].id;
                saveTtsProviderSettings();
            }
        } catch (err) {
            console.warn('Electron Hub models fetch failed', err);
            this.models = [];
        }
    }

    populateModelSelect() {
        const select = $('#electronhub_tts_model').empty();
        const groups = this.models.reduce((acc, curr) => {
            const vendor = String(curr?.name || curr?.id || 'Other').split(':')[0].trim() || 'Other';
            if (!acc.has(vendor)) acc.set(vendor, []);
            acc.get(vendor).push(curr);
            return acc;
        }, new Map());
        for (const [vendor, models] of groups.entries()) {
            const optgroup = document.createElement('optgroup');
            optgroup.label = vendor;
            for (const m of models) {
                const opt = document.createElement('option');
                opt.value = m.id;
                opt.text = m.name || m.id;
                optgroup.appendChild(opt);
            }
            select.append(optgroup);
        }
        if (this.models.find(x => x.id === this.settings.model)) {
            select.val(this.settings.model);
        }
    }

    updateConditionalBlocks() {
        const modelId = this.settings.model;
        const model = this.models.find(m => m.id === modelId);
        const params = model?.parameters || {};
        const vendorName = String(model?.name || '').split(':')[0].trim().toLowerCase();

        $('#electronhub_block_instructions').toggle('instructions' in params || modelId === 'gpt-4o-mini-tts');
        $('#electronhub_block_dia').toggle('speaker_transcript' in params || 'cfg_scale' in params || 'cfg_filter_top_k' in params || modelId.includes('dia'));
        $('#electronhub_block_msft').toggle('speech_rate' in params || 'pitch_adjustment' in params || 'emotional_style' in params || vendorName === 'microsoft' || modelId === 'microsoft-tts');
        $('#electronhub_block_top_p').toggle('top_p' in params);
    }

    renderDynamicParams() {
        const container = $('#electronhub_dynamic_params').empty();
        const model = this.models.find(m => m.id === this.settings.model);
        const params = model?.parameters || {};
        const exclude = new Set(STATIC_PARAM_EXCLUSIONS);
        if (Array.isArray(model?.voices) && model.voices.length > 0) exclude.add('voice');

        const entries = Object.entries(params).filter(([k]) => !exclude.has(k));
        container.toggle(entries.length > 0);
        for (const [key, spec] of entries) {
            const nice = key.replace(/_/g, ' ').replace(/\b\w/g, c => c.toUpperCase());
            const type = String(spec?.type || 'string');
            const id = `electronhub_dyn_${key.replace(/[^a-zA-Z0-9_-]/g, '_')}`;
            if (Array.isArray(spec?.enum) && spec.enum.length) {
                const select = $(`<div><label for="${id}">${nice}</label><select id="${id}" class="text_pole"></select></div>`).appendTo(container);
                const el = select.find('select');
                for (const opt of spec.enum) el.append(new Option(String(opt), String(opt)));
                el.val(String(this.settings[key] ?? spec.default ?? spec.enum[0]))
                    .on('change', () => { this.settings[key] = String(el.val() || ''); saveTtsProviderSettings(); });
            } else if (type === 'boolean') {
                const el = $(`<label class="checkbox_label" for="${id}"><input type="checkbox" id="${id}"> <small>${nice}</small></label>`).appendTo(container).find('input');
                el.prop('checked', !!(this.settings[key] ?? spec.default ?? false))
                    .on('change', () => { this.settings[key] = !!el.is(':checked'); saveTtsProviderSettings(); });
            } else if (type === 'number' || type === 'integer') {
                const { minimum: min, maximum: max } = spec;
                const step = type === 'integer' ? 1 : (spec.step ?? 0.01);
                const el = $(`<div><label for="${id}">${nice}${(min != null || max != null) ? ` (${min ?? ''}..${max ?? ''})` : ''}:</label><input id="${id}" type="number" class="text_pole" ${min != null ? `min="${min}"` : ''} ${max != null ? `max="${max}"` : ''} step="${step}"></div>`).appendTo(container).find('input');
                const val = this.settings[key] ?? spec.default ?? '';
                if (val !== '') el.val(val);
                el.on('input', () => { const raw = el.val(); this.settings[key] = raw === '' ? '' : Number(raw); saveTtsProviderSettings(); });
            } else {
                const isLong = /instructions|transcript|style|prompt|description/i.test(key);
                const tpl = isLong
                    ? `<div><label for="${id}">${nice}</label><textarea id="${id}" class="textarea_compact autoSetHeight"></textarea></div>`
                    : `<div><label for="${id}">${nice}</label><input id="${id}" type="text" class="text_pole" /></div>`;
                const el = $(tpl).appendTo(container).find(isLong ? 'textarea' : 'input');
                el.val(String(this.settings[key] ?? spec.default ?? ''))
                    .on('input', () => { this.settings[key] = String(el.val() || ''); saveTtsProviderSettings(); });
            }
        }
    }

    async onRefreshClick() {
        await this.loadModels();
        this.populateModelSelect();
        this.voices = await this.fetchTtsVoiceObjects();
        this.updateConditionalBlocks();
        this.renderDynamicParams();
        saveTtsProviderSettings();
    }

    async fetchTtsVoiceObjects() {
        const model = this.models.find(m => m.id === this.settings.model);
        const list = (model && Array.isArray(model.voices) && model.voices.length)
            ? model.voices
            : ['alloy', 'ash', 'ballad', 'coral', 'echo', 'fable', 'onyx', 'nova', 'sage', 'shimmer', 'verse'];
        return list.map(name => ({ name, voice_id: name, lang: 'en-US' }));
    }

    async previewTtsVoice(voiceId) {
        await super.previewTtsVoice(voiceId, { lang: 'en-US', useVoiceLang: false });
    }

    async fetchTtsGeneration(inputText, voiceId) {
        console.info(`Generating Electron Hub TTS for voice_id ${voiceId}`);
        const body = {
            input: inputText,
            voice: voiceId,
            speed: this.settings.speed,
            temperature: this.settings.temperature,
            model: this.settings.model,
        };
        const model = (this.settings.model || '').toLowerCase();
        if (model === 'gpt-4o-mini-tts' && this.settings.instructions?.trim()) {
            body.instructions = this.settings.instructions.trim();
        }
        if (model.includes('dia')) {
            if (this.settings.speaker_transcript?.trim()) body.speaker_transcript = this.settings.speaker_transcript.trim();
            if (Number.isFinite(this.settings.cfg_scale)) body.cfg_scale = Number(this.settings.cfg_scale);
            if (Number.isFinite(this.settings.cfg_filter_top_k)) body.cfg_filter_top_k = Number(this.settings.cfg_filter_top_k);
        }
        if (model.includes('microsoft-tts')) {
            if (Number.isFinite(this.settings.speech_rate)) body.speech_rate = Number(this.settings.speech_rate);
            if (Number.isFinite(this.settings.pitch_adjustment)) body.pitch_adjustment = Number(this.settings.pitch_adjustment);
            if ((this.settings.emotional_style || '').trim()) body.emotional_style = String(this.settings.emotional_style).trim();
        }
        if (Number.isFinite(this.settings.top_p)) body.top_p = Number(this.settings.top_p);

        const modelObj = this.models.find(m => m.id === this.settings.model);
        const params = modelObj?.parameters || {};
        const exclude = new Set(STATIC_PARAM_EXCLUSIONS);
        if (Array.isArray(modelObj?.voices) && modelObj.voices.length > 0) exclude.add('voice');
        for (const key of Object.keys(params)) {
            if (exclude.has(key)) continue;
            const val = this.settings[key];
            if (val !== undefined && val !== '') body[key] = val;
        }

        return await this.postTtsApi('/api/openai/electronhub/generate-voice', body, { toastOnError: false });
    }
}
