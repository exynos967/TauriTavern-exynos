import { event_types, eventSource, getRequestHeaders } from '../../../script.js';
import { secret_state } from '../../secrets.js';
import { getPreviewString, saveTtsProviderSettings } from './index.js';

const SECRET_EVENTS = [
    event_types.SECRET_WRITTEN,
    event_types.SECRET_DELETED,
    event_types.SECRET_ROTATED,
];

function escAttr(value) {
    return String(value ?? '')
        .replace(/&/g, '&amp;')
        .replace(/"/g, '&quot;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;');
}

function normalizeOptions(options) {
    if (!options) return [];
    if (!Array.isArray(options)) {
        return Object.entries(options).map(([label, value]) => ({ value, label }));
    }
    return options.map((opt) => {
        if (typeof opt === 'string') return { value: opt, label: opt };
        if (Array.isArray(opt)) return { value: opt[0], label: opt[1], disabled: !!opt[2] };
        return opt;
    });
}

function renderSelectOptions(options, selectedValue) {
    return options.map((opt) => {
        if (opt && typeof opt === 'object' && 'group' in opt) {
            return `<optgroup label="${escAttr(opt.group)}">${renderSelectOptions(normalizeOptions(opt.options), selectedValue)}</optgroup>`;
        }
        const value = typeof opt === 'string' ? opt : opt.value;
        const label = typeof opt === 'string' ? opt : (opt.label ?? opt.name ?? opt.value);
        const disabled = opt && typeof opt === 'object' && opt.disabled ? ' disabled' : '';
        const selected = selectedValue !== undefined && value == selectedValue ? ' selected' : '';
        return `<option value="${escAttr(value)}"${disabled}${selected}>${escAttr(label)}</option>`;
    }).join('');
}

/**
 * Renders a declarative TTS settings field or layout block into HTML.
 * @param {any} field
 * @param {Record<string, any>} values
 * @returns {string}
 */
export function renderTtsField(field, values = {}) {
    if (!field) return '';
    if (typeof field === 'string') return field;
    if (field.type === 'html') return field.html || '';
    if (field.type === 'row') {
        const cls = field.className || 'flex-container flexGap10';
        const inner = (field.fields || []).map(f => renderTtsField(f, values)).join('');
        return `<div${field.id ? ` id="${escAttr(field.id)}"` : ''} class="${escAttr(cls)}"${field.hidden ? ' style="display:none;"' : ''}>${inner}</div>`;
    }
    if (field.type === 'section') {
        const clsAttr = field.className ? ` class="${escAttr(field.className)}"` : '';
        const idAttr = field.id ? ` id="${escAttr(field.id)}"` : '';
        const styleAttr = field.hidden ? ' style="display: none;"' : '';
        const inner = (field.fields || []).map(f => renderTtsField(f, values)).join('');
        return `<div${idAttr}${clsAttr}${styleAttr}>${inner}</div>`;
    }
    if (field.type === 'secret') {
        const btnHtml = `<div id="${escAttr(field.id)}" class="menu_button menu_button_icon manage-api-keys" data-key="${escAttr(field.dataKey)}"><i class="fa-solid fa-key"></i><span>${escAttr(field.buttonText || 'API Key')}</span></div>`;
        if (field.headingHref) {
            return `<div class="flex-container alignItemsBaseline"><h4 for="${escAttr(field.id)}" class="flex1 margin0"><a href="${escAttr(field.headingHref)}" target="_blank">${escAttr(field.headingText)}</a></h4>${btnHtml}</div>`;
        }
        if (field.center) {
            return `<div class="tts_block justifyCenter">${btnHtml}</div>`;
        }
        const left = field.leftText ? `<div class="flex1">${escAttr(field.leftText)}</div>` : '<div class="flex1"></div>';
        return `<div class="flex-container alignItemsCenter">${left}${btnHtml}</div>`;
    }

    const rawVal = field.key ? values[field.key] : field.value;
    const val = field.formatInput ? field.formatInput(rawVal) : (rawVal ?? '');
    const wrap = (inner) => {
        if (field.wrap === false) return inner;
        const cls = typeof field.wrap === 'string' ? ` class="${escAttr(field.wrap)}"` : '';
        const idAttr = field.wrapId ? ` id="${escAttr(field.wrapId)}"` : '';
        const styleAttr = field.wrapHidden ? ' style="display:none;"' : '';
        return `<div${idAttr}${cls}${styleAttr}>${inner}</div>`;
    };

    if (field.type === 'checkbox') {
        const checked = rawVal ? ' checked' : '';
        const labelCls = field.labelClass ?? 'checkbox_label';
        const styleAttr = field.inputStyle ? ` style="${escAttr(field.inputStyle)}"` : '';
        if (field.inlineBefore) {
            return wrap(`<label for="${escAttr(field.id)}">${escAttr(field.label)}</label><input id="${escAttr(field.id)}"${styleAttr} type="checkbox"${checked} />`);
        }
        const textHtml = field.labelHtml || `<span>${escAttr(field.label)}</span>`;
        return wrap(`<label for="${escAttr(field.id)}" class="${escAttr(labelCls)}"><input id="${escAttr(field.id)}" type="checkbox"${checked} />${textHtml}</label>`);
    }

    if (field.type === 'range') {
        const outputId = field.outputId || `${field.id}_output`;
        const outText = field.outputFormat ? field.outputFormat(rawVal) : (field.initialOutput ? String(rawVal ?? '') : '');
        const labelHtml = `<label for="${escAttr(field.id)}">${escAttr(field.label)} <span id="${escAttr(outputId)}">${escAttr(outText)}</span></label>`;
        const inputHtml = `<input id="${escAttr(field.id)}" type="range" value="${escAttr(val)}" min="${escAttr(field.min)}" max="${escAttr(field.max)}" step="${escAttr(field.step ?? 0.01)}" />`;
        return wrap(`${labelHtml}${inputHtml}`);
    }

    if (field.type === 'select') {
        const clsAttr = field.inputClass ? ` class="${escAttr(field.inputClass)}"` : '';
        const opts = renderSelectOptions(normalizeOptions(field.options), rawVal);
        const labelHtml = field.label ? `<label for="${escAttr(field.id)}">${escAttr(field.label)}</label>` : '';
        return wrap(`${labelHtml}<select id="${escAttr(field.id)}"${clsAttr}>${opts}</select>`);
    }

    if (field.type === 'textarea') {
        const cls = field.inputClass || 'textarea_compact autoSetHeight';
        const phAttr = field.placeholder ? ` placeholder="${escAttr(field.placeholder)}"` : '';
        const maxAttr = field.maxlength ? ` maxlength="${escAttr(field.maxlength)}"` : '';
        const labelHtml = field.label ? `<label for="${escAttr(field.id)}">${escAttr(field.label)}</label>` : '';
        return wrap(`${labelHtml}<textarea id="${escAttr(field.id)}" class="${escAttr(cls)}"${phAttr}${maxAttr}></textarea>`);
    }

    // Default: text or number input
    const inputType = field.type === 'number' ? 'number' : 'text';
    const cls = field.inputClass ?? 'text_pole';
    const attrs = [
        `id="${escAttr(field.id)}"`,
        `type="${inputType}"`,
        cls ? `class="${escAttr(cls)}"` : '',
        field.maxlength ? `maxlength="${escAttr(field.maxlength)}"` : '',
        field.min !== undefined ? `min="${escAttr(field.min)}"` : '',
        field.max !== undefined ? `max="${escAttr(field.max)}"` : '',
        field.step !== undefined ? `step="${escAttr(field.step)}"` : '',
        field.placeholder ? `placeholder="${escAttr(field.placeholder)}"` : '',
        field.style ? `style="${escAttr(field.style)}"` : '',
        field.omitValue ? '' : `value="${escAttr(val)}"`,
    ].filter(Boolean).join(' ');
    const labelHtml = field.label ? `<label for="${escAttr(field.id)}">${escAttr(field.label)}</label>` : '';
    return wrap(`${labelHtml}<input ${attrs} />`);
}

function collectBoundFields(fields, out = []) {
    for (const field of fields || []) {
        if (!field || typeof field === 'string') continue;
        if (field.type === 'row' || field.type === 'section') {
            collectBoundFields(field.fields, out);
        } else if (field.id && field.key) {
            out.push(field);
        }
    }
    return out;
}

/**
 * Shared base class for SillyTavern TTS providers: handles declarative field rendering/binding,
 * secret key lifecycle subscriptions, voice lookup, audio preview playback, and JSON POST error handling.
 */
export class BaseTtsProvider {
    settings;
    voices = [];
    separator = ' . ';
    audioElement = document.createElement('audio');
    defaultSettings = { voiceMap: {} };

    /** @type {Array<{ key: string, selector: string, onChange?: () => Promise<void> | void }>} */
    _secretBindings = [];
    _secretHandler = null;

    /**
     * Subclasses may return an array of declarative field descriptors to auto-render and bind settings UI.
     * @returns {any[] | null}
     */
    get fieldsSchema() {
        return null;
    }

    get settingsHtml() {
        const schema = this.fieldsSchema;
        if (!schema) return '';
        const values = this.settings || this.defaultSettings;
        return schema.map(f => renderTtsField(f, values)).join('');
    }

    /**
     * Merges persisted settings into a fresh clone of defaultSettings.
     * @param {Record<string, any>} settings
     * @param {{ strict?: boolean, clone?: boolean }} [options]
     */
    mergeSettings(settings, { strict = true, clone = true } = {}) {
        if (Object.keys(settings || {}).length === 0) {
            console.info('Using default TTS Provider settings');
        }
        this.settings = clone ? { ...this.defaultSettings } : this.defaultSettings;
        for (const key in settings) {
            if (key in this.settings) {
                this.settings[key] = settings[key];
            } else if (strict) {
                throw `Invalid setting passed to TTS Provider: ${key}`;
            } else {
                console.debug(`Ignoring non-user-configurable setting: ${key}`);
            }
        }
    }

    /**
     * Populates DOM controls from `this.settings` and attaches input/change listeners for `fieldsSchema`.
     * @param {() => void} [onChange]
     */
    bindSchemaFields(onChange = () => this.onSettingsChange()) {
        const fields = collectBoundFields(this.fieldsSchema);
        for (const field of fields) {
            const $el = $(`#${field.id}`);
            const val = this.settings[field.key];
            if (field.type === 'checkbox') {
                $el.prop('checked', Boolean(val));
            } else {
                const displayVal = field.formatInput ? field.formatInput(val) : (val ?? '');
                $el.val(displayVal);
            }
            if (field.type === 'range') {
                const outputId = field.outputId || `${field.id}_output`;
                $(`#${outputId}`).text(field.outputFormat ? field.outputFormat(val) : String(val ?? ''));
            }
            const evt = field.event || (field.type === 'select' || field.type === 'checkbox' ? 'change' : 'input');
            $el.on(evt, () => onChange());
        }
    }

    /**
     * Reads all bound `fieldsSchema` controls back into `this.settings` and updates range outputs.
     */
    readSchemaFields() {
        const fields = collectBoundFields(this.fieldsSchema);
        for (const field of fields) {
            const $el = $(`#${field.id}`);
            let value;
            if (field.type === 'checkbox') {
                value = $el.is(':checked');
            } else if (field.type === 'select') {
                const selected = $el.find(':selected').val();
                value = selected !== undefined ? String(selected) : String($el.val() ?? '');
                if (!value && field.fallbackToDefault) {
                    value = this.defaultSettings[field.key];
                }
            } else if (field.parse) {
                value = field.parse($el.val());
            } else if (field.type === 'number' || field.type === 'range') {
                value = field.rawValue ? $el.val() : Number($el.val());
            } else {
                value = String($el.val() ?? '');
            }
            this.settings[field.key] = value;

            if (field.type === 'range') {
                const outputId = field.outputId || `${field.id}_output`;
                $(`#${outputId}`).text(field.outputFormat ? field.outputFormat(value) : String(value ?? ''));
            }
        }
    }

    /**
     * Subscribes to secret key lifecycle events and updates `.success` button indicators.
     * @param {Array<{ key: string, selector: string, onChange?: () => Promise<void> | void }>} bindings
     */
    bindSecretKeys(bindings) {
        this.disposeSecrets();
        this._secretBindings = bindings;
        const syncStates = () => {
            for (const b of bindings) {
                $(b.selector).toggleClass('success', !!secret_state[b.key]);
            }
        };
        syncStates();
        this._secretHandler = async (changedKey) => {
            const matched = bindings.find(b => b.key === changedKey);
            if (!matched) return;
            syncStates();
            if (matched.onChange) {
                await matched.onChange();
            } else {
                await this.onRefreshClick();
            }
        };
        for (const event of SECRET_EVENTS) {
            eventSource.on(event, this._secretHandler);
        }
    }

    disposeSecrets() {
        if (!this._secretHandler) return;
        for (const event of SECRET_EVENTS) {
            eventSource.removeListener(event, this._secretHandler);
        }
        this._secretHandler = null;
    }

    dispose() {
        this.disposeSecrets();
    }

    /**
     * Standard lifecycle helper: merges settings, binds schema fields and optional secrets, then checks readiness.
     * @param {Record<string, any>} settings
     * @param {{ strict?: boolean, secrets?: Array<{ key: string, selector: string, onChange?: () => Promise<void> | void }>, swallowReadyError?: boolean, logLabel?: string, logLevel?: 'debug' | 'info' }} [options]
     */
    async loadSettings(settings, { strict = true, secrets, swallowReadyError = false, logLabel, logLevel = 'debug' } = {}) {
        this.mergeSettings(settings, { strict });
        this.bindSchemaFields();
        if (secrets) {
            this.bindSecretKeys(secrets);
        }
        if (swallowReadyError) {
            try {
                await this.checkReady();
                if (logLabel) console[logLevel](`${logLabel}: Settings loaded`);
            } catch {
                if (logLabel) console[logLevel](`${logLabel}: Settings loaded, but not ready`);
            }
            return;
        }
        await this.checkReady();
        if (logLabel) {
            console[logLevel](`${logLabel}: Settings loaded`);
        }
    }

    onSettingsChange() {
        this.readSchemaFields();
        saveTtsProviderSettings();
    }

    async checkReady() {
        this.voices = await this.fetchTtsVoiceObjects();
    }

    async onRefreshClick() {
        await this.checkReady();
    }

    async getVoice(voiceName, { matchById = false, notFoundMessage } = {}) {
        if (this.voices.length === 0) {
            this.voices = await this.fetchTtsVoiceObjects();
        }
        const match = this.voices.find(v => v.name == voiceName || (matchById && v.voice_id == voiceName));
        if (!match) {
            throw notFoundMessage ? notFoundMessage(voiceName) : `TTS Voice name ${voiceName} not found`;
        }
        return match;
    }

    async generateTts(text, voiceId) {
        return await this.fetchTtsGeneration(text, voiceId);
    }

    async fetchTtsFromHistory(history_item_id) {
        return history_item_id;
    }

    /**
     * Stops current preview audio and plays a single Response blob, revoking the ObjectURL on end.
     * @param {Response} response
     * @param {{ readBodyOnError?: boolean }} [options]
     */
    async playAudioResponse(response, { readBodyOnError = false } = {}) {
        if (!response.ok) {
            throw new Error(readBodyOnError ? `HTTP ${response.status}: ${await response.text()}` : `HTTP ${response.status}`);
        }
        const audio = await response.blob();
        const url = URL.createObjectURL(audio);
        this.audioElement.src = url;
        this.audioElement.play();
        this.audioElement.onended = () => URL.revokeObjectURL(url);
    }

    /**
     * Plays a sequence of audio responses yielded by an async generator.
     * @param {AsyncIterable<Response>} generator
     */
    async playAudioGenerator(generator) {
        this.audioElement.pause();
        this.audioElement.currentTime = 0;
        for await (const response of generator) {
            const audio = await response.blob();
            const url = URL.createObjectURL(audio);
            await new Promise(resolve => {
                const audioElement = new Audio();
                audioElement.src = url;
                audioElement.play();
                audioElement.onended = () => resolve();
            });
            URL.revokeObjectURL(url);
        }
    }

    async previewTtsVoice(id, { lang, useVoiceLang = true, readBodyOnError = false } = {}) {
        this.audioElement.pause();
        this.audioElement.currentTime = 0;
        let previewLang = lang || 'en-US';
        if (!lang && useVoiceLang) {
            const voice = await this.getVoice(id);
            previewLang = voice?.lang || 'en-US';
        }
        const text = getPreviewString(previewLang);
        const response = await this.fetchTtsGeneration(text, id);
        await this.playAudioResponse(response, { readBodyOnError });
    }

    /**
     * Throws an error (and optionally shows a toast) if a TTS response is not OK.
     * @param {Response} response
     * @param {{ toastOnError?: boolean }} [options]
     * @returns {Promise<Response>}
     */
    async assertTtsResponse(response, { toastOnError = true } = {}) {
        if (!response.ok) {
            if (toastOnError) {
                toastr.error(response.statusText, 'TTS Generation Failed');
            }
            throw new Error(`HTTP ${response.status}: ${await response.text()}`);
        }
        return response;
    }

    /**
     * Shared JSON POST helper for backend TTS endpoints.
     * @param {string} url
     * @param {any} body
     * @param {{ toastOnError?: boolean, omitContentType?: boolean }} [options]
     * @returns {Promise<Response>}
     */
    async postTtsApi(url, body, { toastOnError = true, omitContentType = false } = {}) {
        const init = {
            method: 'POST',
            headers: getRequestHeaders(omitContentType ? { omitContentType: true } : undefined),
        };
        if (body !== undefined) {
            init.body = JSON.stringify(body);
        }
        const response = await fetch(url, init);
        return await this.assertTtsResponse(response, { toastOnError });
    }
}
