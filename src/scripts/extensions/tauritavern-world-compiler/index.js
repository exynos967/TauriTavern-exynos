import {
    getTauriTavernSettings,
    updateTauriTavernSettings,
} from '../../../tauri-bridge.js';
import { renderExtensionTemplateAsync } from '../../extensions.js';
import { translate } from '../../i18n.js';
import { getSillyTavernLocale } from '../../../tauri/main/adapters/st/sillytavern-i18n.js';
import { extractErrorText, toUserFacingErrorText } from '../../util/user-facing-error.js';

const MODULE_NAME = 'tauritavern-world-compiler';
const CONTAINER_ID = 'tauritavern_world_compiler_container';
const SETTINGS_ROOT_ID = 'tauritavern_world_compiler_settings';

export const WORLD_COMPILER_MODES = Object.freeze([
    'legacy',
    'compiler_local',
    'compiler_llm',
]);

export const LOCAL_EMBEDDING_MODELS = Object.freeze([
    'Qwen/Qwen3-Embedding-0.6B',
    'microsoft/harrier-oss-v1-270m',
    'hotchpotch/bekko-embedding-v1-a8m',
]);

export const WORLD_COMPILER_LIMITS = Object.freeze({
    agentMaxSteps: Object.freeze({ min: 1, max: 4, step: 1, default: 3 }),
    agentMaxTotalTokens: Object.freeze({ min: 2000, max: 0xFFFFFFFF, step: 1000, default: 32000 }),
    agentTimeoutMs: Object.freeze({ min: 2000, max: 60000, step: 1000, default: 12000 }),
    vectorTopK: Object.freeze({ min: 8, max: 128, step: 4, default: 32 }),
    vectorMinScore: Object.freeze({ min: 0.10, max: 0.90, step: 0.05, default: 0.35 }),
});

export const DEFAULT_WORLD_COMPILER_SETTINGS = Object.freeze({
    mode: 'legacy',
    embedding_source: 'remote',
    auto_vector_index_enabled: true,
    local_embedding_model: LOCAL_EMBEDDING_MODELS[0],
    adaptive_retrieval_agent_enabled: true,
    offline_llm_compile_enabled: true,
    agent_max_steps: WORLD_COMPILER_LIMITS.agentMaxSteps.default,
    agent_max_total_tokens: WORLD_COMPILER_LIMITS.agentMaxTotalTokens.default,
    agent_timeout_ms: WORLD_COMPILER_LIMITS.agentTimeoutMs.default,
    vector_top_k: WORLD_COMPILER_LIMITS.vectorTopK.default,
    vector_min_score: WORLD_COMPILER_LIMITS.vectorMinScore.default,
    agent_model_override: '',
});

const MODE_HINT_KEYS = Object.freeze({
    legacy: Object.freeze({
        key: 'ttwc.mode_hint_legacy',
        fallback: 'Classic native green-light keyword scanning (default) with no World Compiler.',
    }),
    compiler_local: Object.freeze({
        key: 'ttwc.mode_hint_compiler_local',
        fallback: 'Local fallback when no LLM is available: lightweight structured index and local vector recall with zero extra LLM calls.',
    }),
    compiler_llm: Object.freeze({
        key: 'ttwc.mode_hint_compiler_llm',
        fallback: 'Primary World Compiler mode: first-class LLM runtime condition evaluation, adaptive multi-step retrieval agent, and cached offline LLM semantic compilation.',
    }),
});

const MODE_INHERITED_LEGACY_NOTE = Object.freeze({
    key: 'ttwc.mode_inherited_legacy_note',
    fallback: 'Inherited from legacy World Info setting. Click any mode (including Legacy) to save it here.',
});

const AGENT_CONTROL_IDS = new Set([
    'ttwc_adaptive_retrieval_agent_enabled',
    'ttwc_offline_llm_compile_enabled',
    'ttwc_agent_max_steps',
    'ttwc_agent_max_total_tokens',
    'ttwc_agent_timeout_ms',
    'ttwc_agent_model_override',
]);

let defaultInitPromise = null;

function localize(key, fallback) {
    return translate(fallback, key);
}

function localizeTemplate(key, fallback, ...values) {
    const template = localize(key, fallback);
    return template.replace(/\$\{(\d+)\}/g, (_, index) => String(values[Number(index)] ?? ''));
}

function parseFiniteNumber(value) {
    if (typeof value === 'number') {
        return Number.isFinite(value) ? value : null;
    }
    if (typeof value === 'string') {
        const trimmed = value.trim();
        if (!trimmed) {
            return null;
        }
        const parsed = Number(trimmed);
        return Number.isFinite(parsed) ? parsed : null;
    }
    return null;
}

function clamp(value, min, max) {
    return Math.min(max, Math.max(min, value));
}

/**
 * Normalizes a World Compiler mode value.
 * @param {unknown} value
 * @returns {'legacy' | 'compiler_local' | 'compiler_llm'}
 */
export function normalizeWorldCompilerMode(value) {
    if (typeof value === 'string') {
        const normalized = value.trim().toLowerCase();
        if (WORLD_COMPILER_MODES.includes(normalized)) {
            return /** @type {'legacy' | 'compiler_local' | 'compiler_llm'} */ (normalized);
        }
    }
    return DEFAULT_WORLD_COMPILER_SETTINGS.mode;
}

/**
 * Normalizes a local embedding model identifier.
 * @param {unknown} value
 * @returns {string}
 */
export function normalizeLocalEmbeddingModel(value) {
    if (typeof value === 'string') {
        const trimmed = value.trim();
        if (LOCAL_EMBEDDING_MODELS.includes(trimmed)) {
            return trimmed;
        }
    }
    return DEFAULT_WORLD_COMPILER_SETTINGS.local_embedding_model;
}

/**
 * Clamps agent_max_steps into [1, 4].
 * @param {unknown} value
 * @param {number} [fallback]
 * @returns {number}
 */
export function normalizeAgentMaxSteps(value, fallback = DEFAULT_WORLD_COMPILER_SETTINGS.agent_max_steps) {
    const parsed = parseFiniteNumber(value);
    if (parsed === null) {
        return fallback;
    }
    const { min, max } = WORLD_COMPILER_LIMITS.agentMaxSteps;
    return clamp(Math.round(parsed), min, max);
}

/**
 * Preserve large user budgets within the backend's unsigned 32-bit field.
 * @param {unknown} value
 * @param {number} [fallback]
 * @returns {number}
 */
export function normalizeAgentMaxTotalTokens(
    value,
    fallback = DEFAULT_WORLD_COMPILER_SETTINGS.agent_max_total_tokens,
) {
    const parsed = parseFiniteNumber(value);
    if (parsed === null) {
        return fallback;
    }
    const { min, max } = WORLD_COMPILER_LIMITS.agentMaxTotalTokens;
    return clamp(Math.round(parsed), min, max);
}

/**
 * Clamps agent_timeout_ms into [2000, 60000].
 * @param {unknown} value
 * @param {number} [fallback]
 * @returns {number}
 */
export function normalizeAgentTimeoutMs(
    value,
    fallback = DEFAULT_WORLD_COMPILER_SETTINGS.agent_timeout_ms,
) {
    const parsed = parseFiniteNumber(value);
    if (parsed === null) {
        return fallback;
    }
    const { min, max } = WORLD_COMPILER_LIMITS.agentTimeoutMs;
    return clamp(Math.round(parsed), min, max);
}

/**
 * Clamps vector_top_k into [8, 128].
 * @param {unknown} value
 * @param {number} [fallback]
 * @returns {number}
 */
export function normalizeVectorTopK(value, fallback = DEFAULT_WORLD_COMPILER_SETTINGS.vector_top_k) {
    const parsed = parseFiniteNumber(value);
    if (parsed === null) {
        return fallback;
    }
    const { min, max } = WORLD_COMPILER_LIMITS.vectorTopK;
    return clamp(Math.round(parsed), min, max);
}

/**
 * Clamps vector_min_score into [0.10, 0.90] rounded to 2 decimal places.
 * @param {unknown} value
 * @param {number} [fallback]
 * @returns {number}
 */
export function normalizeVectorMinScore(value, fallback = DEFAULT_WORLD_COMPILER_SETTINGS.vector_min_score) {
    const parsed = parseFiniteNumber(value);
    if (parsed === null) {
        return fallback;
    }
    const { min, max } = WORLD_COMPILER_LIMITS.vectorMinScore;
    const clamped = clamp(parsed, min, max);
    return Math.round(clamped * 100) / 100;
}

/**
 * Normalizes the optional retrieval agent model override.
 * @param {unknown} value
 * @returns {string}
 */
export function normalizeAgentModelOverride(value) {
    if (typeof value !== 'string') {
        return '';
    }
    return value.trim();
}

function normalizeApi(api) {
    if (!api?.base_url) return null;
    return {
        base_url: String(api.base_url),
        model: String(api.model ?? ''),
        embedding_model: api.embedding_model || null,
    };
}

/**
 * Normalizes a raw `world_compiler` settings object from TauriTavern settings.
 * @param {unknown} raw
 */
export function normalizeWorldCompilerSettings(raw = null) {
    const source = raw && typeof raw === 'object' ? /** @type {Record<string, unknown>} */ (raw) : {};
    const explicitMode = typeof source.mode === 'string' && source.mode.trim()
        ? normalizeWorldCompilerMode(source.mode)
        : null;
    const effectiveMode = typeof source.effective_mode === 'string' && source.effective_mode.trim()
        ? normalizeWorldCompilerMode(source.effective_mode)
        : (explicitMode ?? DEFAULT_WORLD_COMPILER_SETTINGS.mode);
    const modeInheritedFromLegacy = Boolean(source.mode_inherited_from_legacy) && explicitMode === null;
    return {
        mode: effectiveMode,
        embedding_source: source.embedding_source === 'local' ? 'local' : 'remote',
        ...(source.api ? { api: normalizeApi(source.api) } : {}),
        explicitMode,
        modeInheritedFromLegacy,
        auto_vector_index_enabled: typeof source.auto_vector_index_enabled === 'boolean'
            ? source.auto_vector_index_enabled
            : DEFAULT_WORLD_COMPILER_SETTINGS.auto_vector_index_enabled,
        local_embedding_model: normalizeLocalEmbeddingModel(source.local_embedding_model),
        adaptive_retrieval_agent_enabled: typeof source.adaptive_retrieval_agent_enabled === 'boolean'
            ? source.adaptive_retrieval_agent_enabled
            : DEFAULT_WORLD_COMPILER_SETTINGS.adaptive_retrieval_agent_enabled,
        offline_llm_compile_enabled: typeof source.offline_llm_compile_enabled === 'boolean'
            ? source.offline_llm_compile_enabled
            : DEFAULT_WORLD_COMPILER_SETTINGS.offline_llm_compile_enabled,
        agent_max_steps: normalizeAgentMaxSteps(source.agent_max_steps),
        agent_max_total_tokens: normalizeAgentMaxTotalTokens(source.agent_max_total_tokens),
        agent_timeout_ms: normalizeAgentTimeoutMs(source.agent_timeout_ms),
        vector_top_k: normalizeVectorTopK(source.vector_top_k),
        vector_min_score: normalizeVectorMinScore(source.vector_min_score),
        agent_model_override: normalizeAgentModelOverride(source.agent_model_override),
    };
}

function applyWorldCompilerPatch(base, patch) {
    const hasMode = Object.hasOwn(patch, 'mode');
    const nextExplicitMode = hasMode
        ? (typeof patch.mode === 'string' && patch.mode.trim()
            ? normalizeWorldCompilerMode(patch.mode)
            : null)
        : base.explicitMode;
    const nextMode = hasMode
        ? (nextExplicitMode ?? DEFAULT_WORLD_COMPILER_SETTINGS.mode)
        : base.mode;
    const nextInherited = hasMode ? false : base.modeInheritedFromLegacy;
    return {
        ...base,
        ...(Object.hasOwn(patch, 'api') ? { api: normalizeApi(patch.api) } : {}),
        embedding_source: patch.embedding_source ?? base.embedding_source,
        mode: nextMode,
        explicitMode: nextExplicitMode,
        modeInheritedFromLegacy: nextInherited,
        auto_vector_index_enabled: Object.hasOwn(patch, 'auto_vector_index_enabled')
            ? (typeof patch.auto_vector_index_enabled === 'boolean'
                ? patch.auto_vector_index_enabled
                : base.auto_vector_index_enabled)
            : base.auto_vector_index_enabled,
        local_embedding_model: Object.hasOwn(patch, 'local_embedding_model')
            ? normalizeLocalEmbeddingModel(patch.local_embedding_model)
            : base.local_embedding_model,
        adaptive_retrieval_agent_enabled: Object.hasOwn(patch, 'adaptive_retrieval_agent_enabled')
            ? (typeof patch.adaptive_retrieval_agent_enabled === 'boolean'
                ? patch.adaptive_retrieval_agent_enabled
                : base.adaptive_retrieval_agent_enabled)
            : base.adaptive_retrieval_agent_enabled,
        offline_llm_compile_enabled: Object.hasOwn(patch, 'offline_llm_compile_enabled')
            ? (typeof patch.offline_llm_compile_enabled === 'boolean'
                ? patch.offline_llm_compile_enabled
                : base.offline_llm_compile_enabled)
            : base.offline_llm_compile_enabled,
        agent_max_steps: Object.hasOwn(patch, 'agent_max_steps')
            ? normalizeAgentMaxSteps(patch.agent_max_steps, base.agent_max_steps)
            : base.agent_max_steps,
        agent_max_total_tokens: Object.hasOwn(patch, 'agent_max_total_tokens')
            ? normalizeAgentMaxTotalTokens(patch.agent_max_total_tokens, base.agent_max_total_tokens)
            : base.agent_max_total_tokens,
        agent_timeout_ms: Object.hasOwn(patch, 'agent_timeout_ms')
            ? normalizeAgentTimeoutMs(patch.agent_timeout_ms, base.agent_timeout_ms)
            : base.agent_timeout_ms,
        vector_top_k: Object.hasOwn(patch, 'vector_top_k')
            ? normalizeVectorTopK(patch.vector_top_k, base.vector_top_k)
            : base.vector_top_k,
        vector_min_score: Object.hasOwn(patch, 'vector_min_score')
            ? normalizeVectorMinScore(patch.vector_min_score, base.vector_min_score)
            : base.vector_min_score,
        agent_model_override: Object.hasOwn(patch, 'agent_model_override')
            ? normalizeAgentModelOverride(patch.agent_model_override)
            : base.agent_model_override,
    };
}

function isAgentControl(control) {
    return control instanceof HTMLElement && AGENT_CONTROL_IDS.has(control.id);
}

function formatMinScore(score) {
    return normalizeVectorMinScore(score).toFixed(2);
}

function renderModeHint(root, settings) {
    const hint = root.querySelector('#ttwc_mode_hint');
    if (!(hint instanceof HTMLElement)) {
        return;
    }

    const descriptor = MODE_HINT_KEYS[settings.mode] ?? MODE_HINT_KEYS.legacy;
    const modeDescription = localize(descriptor.key, descriptor.fallback);
    hint.classList.toggle('ttwc-hint-active', settings.mode !== 'legacy');
    hint.classList.toggle('ttwc-hint-inherited', settings.modeInheritedFromLegacy);

    if (settings.modeInheritedFromLegacy) {
        const doc = hint.ownerDocument;
        const descriptionEl = doc.createElement('span');
        descriptionEl.textContent = modeDescription;
        const inheritedEl = doc.createElement('span');
        inheritedEl.className = 'ttwc-inherited-note';
        inheritedEl.textContent = localize(
            MODE_INHERITED_LEGACY_NOTE.key,
            MODE_INHERITED_LEGACY_NOTE.fallback,
        );
        hint.replaceChildren(descriptionEl, inheritedEl);
    } else {
        hint.textContent = modeDescription;
    }
}

function renderSettings(root, settings) {
    root.querySelectorAll('input[name="ttwc_mode"]').forEach((input) => {
        if (input instanceof HTMLInputElement) {
            input.checked = input.value === settings.mode;
        }
    });
    renderModeHint(root, settings);

    const agentModeActive = settings.mode === 'compiler_llm';
    root.querySelectorAll('.ttwc-agent-only').forEach((section) => {
        section.classList.toggle('ttwc-is-dimmed', !agentModeActive);
    });

    const autoVectorInput = root.querySelector('#ttwc_auto_vector_index_enabled');
    if (autoVectorInput instanceof HTMLInputElement) {
        autoVectorInput.checked = settings.auto_vector_index_enabled;
    }

    const modelSelect = root.querySelector('#ttwc_local_embedding_model');
    if (modelSelect instanceof HTMLSelectElement) {
        modelSelect.value = settings.local_embedding_model;
    }

    const adaptiveAgentInput = root.querySelector('#ttwc_adaptive_retrieval_agent_enabled');
    if (adaptiveAgentInput instanceof HTMLInputElement) {
        adaptiveAgentInput.checked = settings.adaptive_retrieval_agent_enabled;
    }

    const offlineLlmCompileInput = root.querySelector('#ttwc_offline_llm_compile_enabled');
    if (offlineLlmCompileInput instanceof HTMLInputElement) {
        offlineLlmCompileInput.checked = settings.offline_llm_compile_enabled;
    }

    const maxStepsInput = root.querySelector('#ttwc_agent_max_steps');
    if (maxStepsInput instanceof HTMLInputElement) {
        maxStepsInput.value = String(settings.agent_max_steps);
    }

    const maxTotalTokensInput = root.querySelector('#ttwc_agent_max_total_tokens');
    if (maxTotalTokensInput instanceof HTMLInputElement) {
        maxTotalTokensInput.value = String(settings.agent_max_total_tokens);
    }

    const timeoutMsInput = root.querySelector('#ttwc_agent_timeout_ms');
    if (timeoutMsInput instanceof HTMLInputElement) {
        timeoutMsInput.value = String(settings.agent_timeout_ms);
    }

    const topKInput = root.querySelector('#ttwc_vector_top_k');
    if (topKInput instanceof HTMLInputElement) {
        topKInput.value = String(settings.vector_top_k);
    }

    const minScoreInput = root.querySelector('#ttwc_vector_min_score');
    if (minScoreInput instanceof HTMLInputElement) {
        minScoreInput.value = formatMinScore(settings.vector_min_score);
    }

    const modelOverrideInput = root.querySelector('#ttwc_agent_model_override');
    if (modelOverrideInput instanceof HTMLInputElement) {
        modelOverrideInput.value = settings.agent_model_override;
    }
}

function normalizeApiBase(value) {
    try {
        const url = new URL(value.trim());
        if (!['https:', 'http:'].includes(url.protocol) || url.username || url.password
            || url.href.includes('?') || url.href.includes('#')) return null;
        url.pathname = url.pathname.replace(/\/+$/, '') || '/v1';
        if (/\/(chat\/completions|embeddings)$/.test(url.pathname)) return null;
        return url.href;
    } catch {
        return null;
    }
}

// Keep drafts separate from settings: an unrelated auto-save must never serialize a key
// or replace a partially edited connection with the last persisted one.
function bindConnection(root, persistPatch) {
    const panel = root.querySelector('#ttwc_connection');
    const source = panel.querySelector('#ttwc_api_source');
    const url = panel.querySelector('#ttwc_base_url');
    const key = panel.querySelector('#ttwc_api_key');
    const model = panel.querySelector('#ttwc_model_id');
    const embedding = panel.querySelector('#ttwc_embedding_source');
    const embeddingModel = panel.querySelector('#ttwc_embedding_model');
    const save = panel.querySelector('#ttwc_save_connection');
    let saved = null;
    let savedSource = 'remote';
    let dirty = false;

    function refresh() {
        const custom = source.value === 'custom';
        const remote = embedding.value === 'remote';
        panel.querySelector('#ttwc_api_fields').hidden = !custom;
        panel.querySelector('#ttwc_remote_fields').hidden = !remote || !custom;
        panel.querySelector('#ttwc_remote_inactive').hidden = !remote || (custom && Boolean(embeddingModel.value.trim()));
        root.querySelector('#ttwc_local_fields').hidden = remote;
        root.querySelector('#ttwc_override_fields').hidden = custom;
        panel.querySelector('#ttwc_connection_actions').hidden = !dirty && !custom;
        key.placeholder = saved && normalizeApiBase(url.value) === saved.base_url
            ? localize('ttwc.keep_key', 'Saved · Leave blank to keep')
            : localize('ttwc.enter_key', 'Enter an API key for this address');
    }

    function render(api, embeddingSource, force = false) {
        saved = api;
        savedSource = embeddingSource;
        if (dirty && !force) return;
        dirty = false;
        source.value = api ? 'custom' : 'inherit';
        url.value = api?.base_url ?? '';
        model.value = api?.model ?? '';
        embedding.value = embeddingSource;
        embeddingModel.value = api?.embedding_model ?? '';
        key.value = '';
        refresh();
    }

    function edit(event) {
        dirty = true;
        if (event.target === source && source.value === 'inherit') {
            key.value = '';
        }
        refresh();
    }
    panel.addEventListener('input', edit);
    panel.addEventListener('change', edit);

    save.addEventListener('click', async () => {
        const custom = source.value === 'custom';
        const base = normalizeApiBase(url.value);
        const remote = embedding.value === 'remote';
        if (custom) {
            if (!base) {
                globalThis.toastr?.error?.(localize('ttwc.invalid_url', 'Enter an HTTP(S) base URL without credentials, query, fragment or operation path.'));
                url.focus();
                return;
            }
            if (!key.value.trim() && saved?.base_url !== base) {
                globalThis.toastr?.error?.(localize('ttwc.enter_key', 'Enter an API key for this address'));
                key.focus();
                return;
            }
            if (!model.value.trim()) {
                globalThis.toastr?.error?.(localize('ttwc.missing_model', 'Enter a model ID for each selected service.'));
                model.focus();
                return;
            }
        }
        const api = custom ? {
            base_url: base, model: model.value.trim(),
            embedding_model: remote ? (embeddingModel.value.trim() || null)
                : (saved?.base_url === base ? saved.embedding_model : null),
        } : {};
        await persistPatch({ api, embedding_source: embedding.value }, getAllInteractiveControls(root), 'ttwc.save_failed',
            'Failed to save World Compiler setting: ${0}', () => {
                render(saved, savedSource, true);
                globalThis.toastr?.success?.(localize('ttwc.saved', 'Connection saved.'));
            }, custom ? { api_key: key.value.trim(), locale: getSillyTavernLocale() } : undefined);
    });
    return render;
}

function getAllInteractiveControls(root) {
    return Array.from(root.querySelectorAll('input, select, button'));
}

async function mountWorldCompilerExtension(options = {}) {
    const container = options.container instanceof HTMLElement
        ? options.container
        : document.getElementById(CONTAINER_ID);
    if (!container) {
        return null;
    }

    const getSettings = options.getSettings ?? getTauriTavernSettings;
    const updateSettings = options.updateSettings ?? updateTauriTavernSettings;
    const renderTemplate = options.renderTemplate
        ?? (() => renderExtensionTemplateAsync(MODULE_NAME, 'settings'));

    let root = container.querySelector(`#${SETTINGS_ROOT_ID}`);
    if (!(root instanceof HTMLElement)) {
        const html = await renderTemplate();
        if (typeof globalThis.jQuery === 'function') {
            globalThis.jQuery(container).append(html);
        } else {
            container.insertAdjacentHTML('beforeend', html);
        }
        root = container.querySelector(`#${SETTINGS_ROOT_ID}`);
    }

    if (!(root instanceof HTMLElement)) {
        return null;
    }

    let currentSettings = normalizeWorldCompilerSettings(null);
    let inFlightCount = 0;
    const disableCounts = new WeakMap();
    const resetButton = root.querySelector('#ttwc_reset_defaults');
    const renderConnection = bindConnection(root, persistPatch);

    function syncControlDisabledState(control) {
        if (
            control instanceof HTMLInputElement
            || control instanceof HTMLSelectElement
            || control instanceof HTMLButtonElement
        ) {
            const lockedByRequest = (disableCounts.get(control) ?? 0) > 0;
            const disabledByMode = isAgentControl(control) && currentSettings.mode !== 'compiler_llm';
            control.disabled = lockedByRequest || disabledByMode;
        }
    }

    function renderCurrentSettings() {
        renderSettings(root, currentSettings);
        renderConnection(currentSettings.api, currentSettings.embedding_source);
        for (const control of getAllInteractiveControls(root)) {
            syncControlDisabledState(control);
        }
    }

    function acquireDisabled(controls) {
        const uniqueControls = Array.from(new Set(controls));
        for (const control of uniqueControls) {
            if (
                control instanceof HTMLInputElement
                || control instanceof HTMLSelectElement
                || control instanceof HTMLButtonElement
            ) {
                const next = (disableCounts.get(control) ?? 0) + 1;
                disableCounts.set(control, next);
                syncControlDisabledState(control);
            }
        }
        return uniqueControls;
    }

    function releaseDisabled(uniqueControls) {
        for (const control of uniqueControls) {
            if (
                control instanceof HTMLInputElement
                || control instanceof HTMLSelectElement
                || control instanceof HTMLButtonElement
            ) {
                const next = Math.max(0, (disableCounts.get(control) ?? 1) - 1);
                disableCounts.set(control, next);
                syncControlDisabledState(control);
            }
        }
    }

    async function loadInitialSettings() {
        try {
            const settings = await getSettings();
            currentSettings = normalizeWorldCompilerSettings(settings?.world_compiler);
        } catch (error) {
            console.warn('TauriTavern World Compiler extension fallback to defaults:', error);
            currentSettings = normalizeWorldCompilerSettings(null);
        }
        renderCurrentSettings();
    }

    async function persistPatch(patch, controls, errorKey, errorFallback, onSuccess = null, credential = undefined) {
        const previousSlice = {};
        for (const key of Object.keys(patch)) {
            previousSlice[key] = currentSettings[key];
        }
        if (Object.hasOwn(patch, 'mode')) {
            previousSlice.explicitMode = currentSettings.explicitMode;
            previousSlice.modeInheritedFromLegacy = currentSettings.modeInheritedFromLegacy;
        }

        const lockedControls = acquireDisabled(
            resetButton instanceof HTMLButtonElement ? [...controls, resetButton] : controls,
        );
        inFlightCount += 1;

        try {
            const updated = await updateSettings({ world_compiler: patch }, credential);
            if (inFlightCount === 1 && updated && typeof updated === 'object' && updated.world_compiler && typeof updated.world_compiler === 'object') {
                currentSettings = normalizeWorldCompilerSettings(updated.world_compiler);
            } else {
                currentSettings = applyWorldCompilerPatch(currentSettings, patch);
            }
            renderCurrentSettings();
            onSuccess?.();
            return true;
        } catch (error) {
            currentSettings = { ...currentSettings, ...previousSlice };
            renderCurrentSettings();
            globalThis.toastr?.error?.(
                localizeTemplate(
                    errorKey,
                    errorFallback,
                    toUserFacingErrorText(error) || extractErrorText(error),
                ),
            );
            return false;
        } finally {
            inFlightCount = Math.max(0, inFlightCount - 1);
            releaseDisabled(lockedControls);
        }
    }

    function bindEvents() {
        const modeInputs = Array.from(root.querySelectorAll('input[name="ttwc_mode"]'))
            .filter((node) => node instanceof HTMLInputElement);
        const saveMode = (nextMode) => {
            void persistPatch(
                { mode: nextMode },
                modeInputs,
                'ttwc.save_failed',
                'Failed to save World Compiler setting: ${0}',
            );
        };
        for (const input of modeInputs) {
            input.addEventListener('change', () => {
                if (!input.checked) {
                    return;
                }
                const nextMode = normalizeWorldCompilerMode(input.value);
                if (nextMode === currentSettings.mode && currentSettings.explicitMode !== null) {
                    renderCurrentSettings();
                    return;
                }
                saveMode(nextMode);
            });
            input.addEventListener('click', () => {
                if (!input.checked || input.disabled) {
                    return;
                }
                const nextMode = normalizeWorldCompilerMode(input.value);
                if (nextMode === currentSettings.mode && currentSettings.explicitMode === null) {
                    saveMode(nextMode);
                }
            });
        }

        const autoVectorInput = root.querySelector('#ttwc_auto_vector_index_enabled');
        if (autoVectorInput instanceof HTMLInputElement) {
            autoVectorInput.addEventListener('change', () => {
                const nextEnabled = autoVectorInput.checked;
                if (nextEnabled === currentSettings.auto_vector_index_enabled) {
                    return;
                }
                void persistPatch(
                    { auto_vector_index_enabled: nextEnabled },
                    [autoVectorInput],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            });
        }

        const modelSelect = root.querySelector('#ttwc_local_embedding_model');
        if (modelSelect instanceof HTMLSelectElement) {
            modelSelect.addEventListener('change', () => {
                const nextModel = normalizeLocalEmbeddingModel(modelSelect.value);
                modelSelect.value = nextModel;
                if (nextModel === currentSettings.local_embedding_model) {
                    return;
                }
                void persistPatch(
                    { local_embedding_model: nextModel },
                    [modelSelect],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            });
        }

        const adaptiveAgentInput = root.querySelector('#ttwc_adaptive_retrieval_agent_enabled');
        if (adaptiveAgentInput instanceof HTMLInputElement) {
            adaptiveAgentInput.addEventListener('change', () => {
                const nextEnabled = adaptiveAgentInput.checked;
                if (nextEnabled === currentSettings.adaptive_retrieval_agent_enabled) {
                    return;
                }
                void persistPatch(
                    { adaptive_retrieval_agent_enabled: nextEnabled },
                    [adaptiveAgentInput],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            });
        }

        const offlineLlmCompileInput = root.querySelector('#ttwc_offline_llm_compile_enabled');
        if (offlineLlmCompileInput instanceof HTMLInputElement) {
            offlineLlmCompileInput.addEventListener('change', () => {
                const nextEnabled = offlineLlmCompileInput.checked;
                if (nextEnabled === currentSettings.offline_llm_compile_enabled) {
                    return;
                }
                void persistPatch(
                    { offline_llm_compile_enabled: nextEnabled },
                    [offlineLlmCompileInput],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            });
        }

        const maxStepsInput = root.querySelector('#ttwc_agent_max_steps');
        if (maxStepsInput instanceof HTMLInputElement) {
            maxStepsInput.addEventListener('change', () => {
                const nextSteps = normalizeAgentMaxSteps(maxStepsInput.value, currentSettings.agent_max_steps);
                maxStepsInput.value = String(nextSteps);
                if (nextSteps === currentSettings.agent_max_steps) {
                    return;
                }
                void persistPatch(
                    { agent_max_steps: nextSteps },
                    [maxStepsInput],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            });
        }

        const maxTotalTokensInput = root.querySelector('#ttwc_agent_max_total_tokens');
        if (maxTotalTokensInput instanceof HTMLInputElement) {
            maxTotalTokensInput.addEventListener('change', () => {
                const nextTokens = normalizeAgentMaxTotalTokens(
                    maxTotalTokensInput.value,
                    currentSettings.agent_max_total_tokens,
                );
                maxTotalTokensInput.value = String(nextTokens);
                if (nextTokens === currentSettings.agent_max_total_tokens) {
                    return;
                }
                void persistPatch(
                    { agent_max_total_tokens: nextTokens },
                    [maxTotalTokensInput],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            });
        }

        const timeoutMsInput = root.querySelector('#ttwc_agent_timeout_ms');
        if (timeoutMsInput instanceof HTMLInputElement) {
            timeoutMsInput.addEventListener('change', () => {
                const nextTimeoutMs = normalizeAgentTimeoutMs(
                    timeoutMsInput.value,
                    currentSettings.agent_timeout_ms,
                );
                timeoutMsInput.value = String(nextTimeoutMs);
                if (nextTimeoutMs === currentSettings.agent_timeout_ms) {
                    return;
                }
                void persistPatch(
                    { agent_timeout_ms: nextTimeoutMs },
                    [timeoutMsInput],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            });
        }

        const topKInput = root.querySelector('#ttwc_vector_top_k');
        if (topKInput instanceof HTMLInputElement) {
            topKInput.addEventListener('change', () => {
                const nextTopK = normalizeVectorTopK(topKInput.value, currentSettings.vector_top_k);
                topKInput.value = String(nextTopK);
                if (nextTopK === currentSettings.vector_top_k) {
                    return;
                }
                void persistPatch(
                    { vector_top_k: nextTopK },
                    [topKInput],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            });
        }

        const minScoreInput = root.querySelector('#ttwc_vector_min_score');
        if (minScoreInput instanceof HTMLInputElement) {
            minScoreInput.addEventListener('change', () => {
                const nextMinScore = normalizeVectorMinScore(minScoreInput.value, currentSettings.vector_min_score);
                minScoreInput.value = formatMinScore(nextMinScore);
                if (nextMinScore === currentSettings.vector_min_score) {
                    return;
                }
                void persistPatch(
                    { vector_min_score: nextMinScore },
                    [minScoreInput],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            });
        }

        const modelOverrideInput = root.querySelector('#ttwc_agent_model_override');
        if (modelOverrideInput instanceof HTMLInputElement) {
            const commitModelOverride = () => {
                const nextOverride = normalizeAgentModelOverride(modelOverrideInput.value);
                modelOverrideInput.value = nextOverride;
                if (nextOverride === currentSettings.agent_model_override) {
                    return;
                }
                void persistPatch(
                    { agent_model_override: nextOverride },
                    [modelOverrideInput],
                    'ttwc.save_failed',
                    'Failed to save World Compiler setting: ${0}',
                );
            };
            modelOverrideInput.addEventListener('change', commitModelOverride);
            modelOverrideInput.addEventListener('keydown', (event) => {
                if (event.key === 'Enter') {
                    event.preventDefault();
                    commitModelOverride();
                }
            });
        }

        const resetButton = root.querySelector('#ttwc_reset_defaults');
        if (resetButton instanceof HTMLButtonElement) {
            resetButton.addEventListener('click', () => {
                void persistPatch(
                    { ...DEFAULT_WORLD_COMPILER_SETTINGS, ...(currentSettings.api ? { api: {} } : {}) },
                    getAllInteractiveControls(root),
                    'ttwc.reset_failed',
                    'Failed to reset World Compiler settings: ${0}',
                    () => {
                        renderConnection(null, DEFAULT_WORLD_COMPILER_SETTINGS.embedding_source, true);
                        globalThis.toastr?.success?.(
                            localize('ttwc.reset_success', 'World Compiler settings reset to defaults.'),
                        );
                    },
                );
            });
        }
    }

    await loadInitialSettings();
    bindEvents();

    return {
        root,
        getCurrentSettings: () => ({ ...currentSettings }),
        reload: loadInitialSettings,
    };
}

/**
 * Initializes the World Compiler native extension panel.
 * Safe to invoke multiple times for the default container.
 * @param {{
 *   container?: HTMLElement,
 *   getSettings?: typeof getTauriTavernSettings,
 *   updateSettings?: typeof updateTauriTavernSettings,
 *   renderTemplate?: () => Promise<string>,
 * }} [options]
 */
export function initWorldCompilerExtension(options = {}) {
    const isCustomMount = Boolean(
        options.container
        || options.getSettings
        || options.updateSettings
        || options.renderTemplate,
    );
    if (isCustomMount) {
        return mountWorldCompilerExtension(options);
    }

    if (!defaultInitPromise) {
        defaultInitPromise = mountWorldCompilerExtension().catch((error) => {
            defaultInitPromise = null;
            throw error;
        });
    }
    return defaultInitPromise;
}

if (typeof globalThis.jQuery === 'function') {
    globalThis.jQuery(() => {
        void initWorldCompilerExtension();
    });
}
