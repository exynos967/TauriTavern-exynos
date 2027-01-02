import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend, frontendText } from '../helpers/frontend.mjs';

const EXT_BASE = 'scripts/extensions/tauritavern-world-compiler';

function extractDataI18nKeys(html) {
    const doc = new DOMParser().parseFromString(html, 'text/html');
    const keys = new Set();
    for (const element of doc.querySelectorAll('[data-i18n]')) {
        const raw = element.getAttribute('data-i18n') || '';
        for (const part of raw.split(';')) {
            const trimmed = part.trim();
            if (!trimmed) continue;
            const attrMatch = trimmed.match(/^\[[^\]]+\](.+)$/);
            keys.add(attrMatch ? attrMatch[1] : trimmed);
        }
    }
    return keys;
}

test('manifest, locale key parity (en/zh-cn/zh-tw), container wiring, and legacy dropdown removal', async () => {
    const [manifestRaw, enRaw, zhCnRaw, zhTwRaw, settingsHtml, indexHtml, worldInfoDrawerHtml] = await Promise.all([
        frontendText(`${EXT_BASE}/manifest.json`),
        frontendText(`${EXT_BASE}/locales/en.json`),
        frontendText(`${EXT_BASE}/locales/zh-cn.json`),
        frontendText(`${EXT_BASE}/locales/zh-tw.json`),
        frontendText(`${EXT_BASE}/settings.html`),
        frontendText('index.html'),
        frontendText('partials/drawers/world-info.html'),
    ]);

    const manifest = JSON.parse(manifestRaw);
    expect(manifest).toMatchObject({
        display_name: 'World Compiler',
        requires: [],
        optional: [],
        js: 'index.js',
        css: 'style.css',
        author: 'LumenTavern',
        version: '1.0.0',
        i18n: {
            en: 'locales/en.json',
            'zh-cn': 'locales/zh-cn.json',
            'zh-tw': 'locales/zh-tw.json',
        },
    });
    expect(typeof manifest.loading_order).toBe('number');

    const en = JSON.parse(enRaw);
    const zhCn = JSON.parse(zhCnRaw);
    const zhTw = JSON.parse(zhTwRaw);

    const enKeys = Object.keys(en).sort();
    const zhCnKeys = Object.keys(zhCn).sort();
    const zhTwKeys = Object.keys(zhTw).sort();
    expect(enKeys.length).toBeGreaterThan(0);
    expect(zhCnKeys).toEqual(enKeys);
    expect(zhTwKeys).toEqual(enKeys);

    for (const localeObj of [en, zhCn, zhTw]) {
        for (const [key, value] of Object.entries(localeObj)) {
            expect(typeof value, `locale key ${key} must be string`).toBe('string');
            expect(value.trim().length, `locale key ${key} must be non-empty`).toBeGreaterThan(0);
        }
    }

    // Every data-i18n key referenced in settings.html must exist in all locale files.
    const templateKeys = extractDataI18nKeys(settingsHtml);
    expect(templateKeys.size).toBeGreaterThan(0);
    for (const key of templateKeys) {
        expect(Object.hasOwn(en, key), `en.json missing ${key}`).toBe(true);
        expect(Object.hasOwn(zhCn, key), `zh-cn.json missing ${key}`).toBe(true);
        expect(Object.hasOwn(zhTw, key), `zh-tw.json missing ${key}`).toBe(true);
    }

    // Dynamic JS-owned hint element must NOT carry data-i18n (guards against i18n observer resets).
    const templateDoc = new DOMParser().parseFromString(settingsHtml, 'text/html');
    const modeHintEl = templateDoc.querySelector('#ttwc_mode_hint');
    expect(modeHintEl).not.toBeNull();
    expect(modeHintEl.hasAttribute('data-i18n')).toBe(false);

    // Pill order positions LLM + Agent (Primary) right after Legacy, followed by Local Fallback.
    const pillValues = Array.from(templateDoc.querySelectorAll('input[name="ttwc_mode"]'))
        .map((input) => input.getAttribute('value'));
    expect(pillValues).toEqual(['legacy', 'compiler_llm', 'compiler_local']);
    expect(en['ttwc.mode_compiler_llm']).toContain('LLM + Agent');
    expect(zhCn['ttwc.mode_compiler_llm']).toContain('LLM + Agent');
    expect(zhTw['ttwc.mode_compiler_llm']).toContain('LLM + Agent');

    // index.html mounts #tauritavern_world_compiler_container inside #extensions_settings2 next to version container.
    const indexDoc = new DOMParser().parseFromString(indexHtml, 'text/html');
    const extensionsSettings2 = indexDoc.querySelector('#extensions_settings2');
    expect(extensionsSettings2).not.toBeNull();
    const container = extensionsSettings2.querySelector('#tauritavern_world_compiler_container.extension_container');
    expect(container).not.toBeNull();
    const versionContainer = extensionsSettings2.querySelector('#lumentavern_version_container');
    expect(versionContainer?.nextElementSibling).toBe(container);

    // Temporary #world_info_compiler_mode dropdown is cleanly removed from SillyTavern World Info drawer.
    expect(worldInfoDrawerHtml).not.toContain('world_info_compiler_mode');
});

test('normalizeWorldCompilerSettings handles defaults, case/whitespace, clamping, and invalid inputs', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');

    const mod = await load(`${EXT_BASE}/index.js`);
    expect(mod.WORLD_COMPILER_LIMITS).toMatchObject({
        agentMaxSteps: { min: 1, max: 4, default: 3 },
        agentMaxTotalTokens: { min: 2000, max: 0xFFFFFFFF, default: 32000 },
        agentTimeoutMs: { min: 2000, max: 60000, default: 12000 },
    });
    expect(mod.DEFAULT_WORLD_COMPILER_SETTINGS).toEqual({
        mode: 'legacy',
        embedding_source: 'remote',
        auto_vector_index_enabled: true,
        local_embedding_model: 'Qwen/Qwen3-Embedding-0.6B',
        adaptive_retrieval_agent_enabled: true,
        offline_llm_compile_enabled: true,
        agent_max_steps: 3,
        agent_max_total_tokens: 32000,
        agent_timeout_ms: 12000,
        vector_top_k: 32,
        vector_min_score: 0.35,
        agent_model_override: '',
    });

    const expectedNormalizedDefault = {
        ...mod.DEFAULT_WORLD_COMPILER_SETTINGS,
        explicitMode: null,
        modeInheritedFromLegacy: false,
    };

    // Null / undefined / empty object fall back cleanly to defaults.
    expect(mod.normalizeWorldCompilerSettings(null)).toEqual(expectedNormalizedDefault);
    expect(mod.normalizeWorldCompilerSettings(undefined)).toEqual(expectedNormalizedDefault);
    expect(mod.normalizeWorldCompilerSettings({})).toEqual(expectedNormalizedDefault);

    // Legacy-inherited DTO (mode null/omitted, effective_mode set, mode_inherited_from_legacy true).
    expect(mod.normalizeWorldCompilerSettings({
        mode: null,
        effective_mode: ' COMPILER_LLM ',
        mode_inherited_from_legacy: true,
    })).toEqual({
        ...mod.DEFAULT_WORLD_COMPILER_SETTINGS,
        mode: 'compiler_llm',
        explicitMode: null,
        modeInheritedFromLegacy: true,
    });

    // Explicit native mode clears legacy inheritance even if flag were stale.
    expect(mod.normalizeWorldCompilerSettings({
        mode: 'legacy',
        effective_mode: 'legacy',
        mode_inherited_from_legacy: true,
    })).toEqual({
        ...mod.DEFAULT_WORLD_COMPILER_SETTINGS,
        mode: 'legacy',
        explicitMode: 'legacy',
        modeInheritedFromLegacy: false,
    });

    // Valid values with surrounding whitespace / mixed casing normalize cleanly.
    expect(mod.normalizeWorldCompilerSettings({
        mode: '  COMPILER_LLM ',
        embedding_source: 'local',
        auto_vector_index_enabled: false,
        local_embedding_model: ' microsoft/harrier-oss-v1-270m ',
        adaptive_retrieval_agent_enabled: false,
        offline_llm_compile_enabled: false,
        agent_max_steps: 4,
        agent_max_total_tokens: 24000,
        agent_timeout_ms: 18500,
        vector_top_k: 64,
        vector_min_score: 0.3499999940395355,
        agent_model_override: '  deepseek-flash  ',
    })).toEqual({
        mode: 'compiler_llm',
        explicitMode: 'compiler_llm',
        modeInheritedFromLegacy: false,
        embedding_source: 'local',
        auto_vector_index_enabled: false,
        local_embedding_model: 'microsoft/harrier-oss-v1-270m',
        adaptive_retrieval_agent_enabled: false,
        offline_llm_compile_enabled: false,
        agent_max_steps: 4,
        agent_max_total_tokens: 24000,
        agent_timeout_ms: 18500,
        vector_top_k: 64,
        vector_min_score: 0.35,
        agent_model_override: 'deepseek-flash',
    });

    // Clamping bounds and invalid values.
    expect(mod.normalizeWorldCompilerSettings({
        mode: 'unknown_mode',
        embedding_source: 'invalid',
        auto_vector_index_enabled: 'yes',
        local_embedding_model: 'unknown/model',
        adaptive_retrieval_agent_enabled: 0,
        offline_llm_compile_enabled: 'false',
        agent_max_steps: 99,
        agent_max_total_tokens: 999999,
        agent_timeout_ms: 500,
        vector_top_k: 2,
        vector_min_score: 1.5,
        agent_model_override: '   ',
    })).toEqual({
        mode: 'legacy',
        explicitMode: 'legacy',
        modeInheritedFromLegacy: false,
        embedding_source: 'remote',
        auto_vector_index_enabled: true,
        local_embedding_model: 'Qwen/Qwen3-Embedding-0.6B',
        adaptive_retrieval_agent_enabled: true,
        offline_llm_compile_enabled: true,
        agent_max_steps: 4,
        agent_max_total_tokens: 999999,
        agent_timeout_ms: 2000,
        vector_top_k: 8,
        vector_min_score: 0.9,
        agent_model_override: '',
    });

    expect(mod.normalizeAgentMaxSteps(0)).toBe(1);
    expect(mod.normalizeAgentMaxSteps(4)).toBe(4);
    expect(mod.normalizeAgentMaxSteps('')).toBe(3);
    expect(mod.normalizeAgentMaxSteps('abc', 4)).toBe(4);
    expect(mod.normalizeAgentMaxTotalTokens(100)).toBe(2000);
    expect(mod.normalizeAgentMaxTotalTokens(99999)).toBe(99999);
    expect(mod.normalizeAgentMaxTotalTokens(2 ** 32)).toBe(0xFFFFFFFF);
    expect(mod.normalizeAgentMaxTotalTokens('')).toBe(32000);
    expect(mod.normalizeAgentMaxTotalTokens('abc', 16000)).toBe(16000);
    expect(mod.normalizeAgentTimeoutMs(100)).toBe(2000);
    expect(mod.normalizeAgentTimeoutMs(99999)).toBe(60000);
    expect(mod.normalizeAgentTimeoutMs('')).toBe(12000);
    expect(mod.normalizeAgentTimeoutMs('abc', 15000)).toBe(15000);
    expect(mod.normalizeVectorTopK(999)).toBe(128);
    expect(mod.normalizeVectorTopK('', 48)).toBe(48);
    expect(mod.normalizeVectorMinScore(0.01)).toBe(0.1);
    expect(mod.normalizeVectorMinScore(Number.NaN, 0.45)).toBe(0.45);
});

test('compiler connection stores no key in settings, switches embedding sources and preserves drafts', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const mod = await load(`${EXT_BASE}/index.js`);
    const container = window.document.createElement('div');
    window.document.body.appendChild(container);
    onTestFinished(() => container.remove());
    let saved = { mode: 'compiler_llm' };
    const calls = [];
    const controller = await mod.initWorldCompilerExtension({
        container, renderTemplate: () => frontendText(`${EXT_BASE}/settings.html`),
        getSettings: async () => ({ world_compiler: saved }),
        updateSettings: async (dto, credential) => {
            calls.push({ dto, credential });
            saved = { ...saved, ...dto.world_compiler };
            return { world_compiler: saved };
        },
    });
    const field = id => controller.root.querySelector('#ttwc_' + id);
    const change = (id, value) => {
        field(id).value = value;
        field(id).dispatchEvent(new window.Event('change', { bubbles: true }));
    };
    const save = async () => {
        field('save_connection').click();
        await expect.poll(() => field('save_connection').disabled).toBe(false);
    };
    expect(field('embedding_source').value).toBe('remote');
    expect(field('local_fields').hidden).toBe(true);
    expect(field('remote_inactive').hidden).toBe(false);
    change('api_source', 'custom');
    expect(field('api_source').value).toBe('custom');
    expect(field('local_fields').hidden).toBe(true);
    change('base_url', 'https://side.example/v1');
    change('api_key', 'synthetic-secret');
    change('model_id', 'side-chat');
    change('embedding_model', 'side-embed');
    field('auto_vector_index_enabled').click();
    await expect.poll(() => field('auto_vector_index_enabled').disabled).toBe(false);
    expect(field('api_key').value).toBe('synthetic-secret');
    expect(calls[0].credential).toBeUndefined();
    await save();
    expect(calls.at(-1).credential.api_key).toBe('synthetic-secret');
    expect(saved.api).toEqual({ base_url: 'https://side.example/v1', model: 'side-chat', embedding_model: 'side-embed' });
    expect(JSON.stringify(controller.getCurrentSettings())).not.toContain('synthetic-secret');
    expect(field('api_key').value).toBe('');
    change('base_url', 'https://other.example/v1');
    await save();
    expect(calls).toHaveLength(2);
    change('base_url', 'https://side.example/v1/');
    change('embedding_source', 'local');
    await save();
    expect(calls).toHaveLength(3);
    expect(saved.api.base_url).toBe('https://side.example/v1');
    expect(calls.at(-1).credential.api_key).toBe('');
    expect(saved.embedding_source).toBe('local');
    expect(saved.api.embedding_model).toBe('side-embed');
    await controller.reload();
    expect(field('embedding_source').value).toBe('local');
    expect(field('local_fields').hidden).toBe(false);
    change('embedding_source', 'remote');
    expect(field('embedding_model').value).toBe('side-embed');
    await save();
    expect(saved.embedding_source).toBe('remote');
    change('api_source', 'inherit');
    await save();
    expect(field('api_fields').hidden).toBe(true);
    expect(field('override_fields').hidden).toBe(false);
    expect(saved.api).toEqual({});
    expect(field('embedding_source').value).toBe('remote');
    expect(field('remote_inactive').hidden).toBe(false);
    change('embedding_source', 'local');
    await save();
    expect(saved.embedding_source).toBe('local');
    field('reset_defaults').click();
    await expect.poll(() => field('reset_defaults').disabled).toBe(false);
    expect(saved.embedding_source).toBe('remote');
    expect(field('local_fields').hidden).toBe(true);
});

test('world compiler panel hydrates DOM, persists edits, clamps inputs, rolls back on error, and resets defaults', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);

    // An explicitly saved 12k budget must survive hydration until Reset Defaults.
    let persistedWorldCompiler = {
        mode: null,
        effective_mode: 'legacy',
        mode_inherited_from_legacy: false,
        auto_vector_index_enabled: true,
        local_embedding_model: 'Qwen/Qwen3-Embedding-0.6B',
        adaptive_retrieval_agent_enabled: true,
        offline_llm_compile_enabled: true,
        agent_max_steps: 3,
        agent_max_total_tokens: 12000,
        agent_timeout_ms: 12000,
        vector_top_k: 32,
        vector_min_score: 0.35,
        agent_model_override: null,
    };
    const updateCalls = [];
    let nextUpdateError = null;

    const origInvoke = window.__TAURI_INTERNALS__.invoke.bind(window.__TAURI_INTERNALS__);
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'get_tauritavern_settings') {
            const base = await origInvoke(command, args, options);
            return { ...base, world_compiler: structuredClone(persistedWorldCompiler) };
        }
        if (command === 'update_tauritavern_settings') {
            updateCalls.push(structuredClone(args?.dto));
            if (nextUpdateError) {
                const err = nextUpdateError;
                nextUpdateError = null;
                throw err;
            }
            const wcPatch = args?.dto?.world_compiler;
            if (wcPatch && typeof wcPatch === 'object') {
                const nextMode = Object.hasOwn(wcPatch, 'mode')
                    ? (String(wcPatch.mode).trim() || null)
                    : persistedWorldCompiler.mode;
                persistedWorldCompiler = {
                    ...persistedWorldCompiler,
                    ...wcPatch,
                    mode: nextMode,
                    effective_mode: nextMode ?? 'legacy',
                    mode_inherited_from_legacy: false,
                    agent_model_override: Object.hasOwn(wcPatch, 'agent_model_override')
                        ? (String(wcPatch.agent_model_override).trim() || null)
                        : persistedWorldCompiler.agent_model_override,
                };
            }
            const base = await origInvoke('get_tauritavern_settings', {}, options);
            return { ...base, world_compiler: structuredClone(persistedWorldCompiler) };
        }
        return origInvoke(command, args, options);
    };
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) window.__TAURI_INTERNALS__.invoke = origInvoke;
    });

    // Bootstrap caches native settings, so install the persisted fixture before startup.
    await startHost();
    await load('script.js');
    const wi = await load('scripts/world-info.js');
    expect(wi.world_info_compiler_mode).toBeUndefined();
    expect(wi.normalizeWorldInfoCompilerMode).toBeUndefined();
    expect(Object.hasOwn(wi.getWorldInfoSettings(), 'world_info_compiler_mode')).toBe(false);

    const toastErrors = [];
    const origToastError = window.toastr.error;
    window.toastr.error = (...args) => toastErrors.push(args.map(String).join(' '));
    onTestFinished(() => {
        window.toastr.error = origToastError;
    });

    const mod = await load(`${EXT_BASE}/index.js`);
    const controller = await mod.initWorldCompilerExtension();
    expect(controller).not.toBeNull();

    const doc = window.document;
    const root = doc.querySelector('#tauritavern_world_compiler_container #tauritavern_world_compiler_settings');
    expect(root).not.toBeNull();

    // Calling initWorldCompilerExtension again must NOT duplicate DOM.
    const secondController = await mod.initWorldCompilerExtension();
    expect(secondController).toBe(controller);
    expect(doc.querySelectorAll('#tauritavern_world_compiler_settings')).toHaveLength(1);

    const modeRadio = (value) => root.querySelector(`input[name="ttwc_mode"][value="${value}"]`);
    const modeHint = root.querySelector('#ttwc_mode_hint');
    const autoVectorToggle = root.querySelector('#ttwc_auto_vector_index_enabled');
    const modelSelect = root.querySelector('#ttwc_local_embedding_model');
    const adaptiveToggle = root.querySelector('#ttwc_adaptive_retrieval_agent_enabled');
    const offlineCompileToggle = root.querySelector('#ttwc_offline_llm_compile_enabled');
    const maxStepsInput = root.querySelector('#ttwc_agent_max_steps');
    const maxTotalTokensInput = root.querySelector('#ttwc_agent_max_total_tokens');
    const timeoutMsInput = root.querySelector('#ttwc_agent_timeout_ms');
    const topKInput = root.querySelector('#ttwc_vector_top_k');
    const minScoreInput = root.querySelector('#ttwc_vector_min_score');
    const overrideInput = root.querySelector('#ttwc_agent_model_override');
    const resetButton = root.querySelector('#ttwc_reset_defaults');

    // Initial hydration when mode is null -> 'legacy'.
    expect(modeRadio('legacy').checked).toBe(true);
    expect(modeRadio('compiler_local').checked).toBe(false);
    expect(modeRadio('compiler_llm').checked).toBe(false);
    const legacyHintText = modeHint.textContent;
    expect(legacyHintText.length).toBeGreaterThan(0);
    expect(autoVectorToggle.checked).toBe(true);
    expect(Array.from(modelSelect.options).map((o) => o.value)).toEqual([
        'Qwen/Qwen3-Embedding-0.6B',
        'microsoft/harrier-oss-v1-270m',
        'hotchpotch/bekko-embedding-v1-a8m',
    ]);
    expect(modelSelect.value).toBe('Qwen/Qwen3-Embedding-0.6B');
    expect(adaptiveToggle.checked).toBe(true);
    expect(adaptiveToggle.disabled).toBe(true);
    expect(offlineCompileToggle.checked).toBe(true);
    expect(offlineCompileToggle.disabled).toBe(true);
    expect(offlineCompileToggle.closest('.ttwc-agent-only')?.classList.contains('ttwc-is-dimmed')).toBe(true);
    expect(maxStepsInput.value).toBe('3');
    expect(maxStepsInput.disabled).toBe(true);
    expect(maxTotalTokensInput.value).toBe('12000');
    expect(maxTotalTokensInput.disabled).toBe(true);
    expect(maxTotalTokensInput.closest('.ttwc-agent-only')?.classList.contains('ttwc-is-dimmed')).toBe(true);
    expect(timeoutMsInput.value).toBe('12000');
    expect(timeoutMsInput.disabled).toBe(true);
    expect(timeoutMsInput.closest('.ttwc-agent-only')?.classList.contains('ttwc-is-dimmed')).toBe(true);
    expect(topKInput.value).toBe('32');
    expect(minScoreInput.value).toBe('0.35');
    expect(overrideInput.value).toBe('');
    expect(overrideInput.disabled).toBe(true);

    const fireChange = (el) => el.dispatchEvent(new window.Event('change', { bubbles: true }));

    // 1. Switch mode to compiler_local -> updates persisted state and dynamic hint text.
    modeRadio('compiler_local').checked = true;
    fireChange(modeRadio('compiler_local'));
    await expect.poll(() => updateCalls.length).toBe(1);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { mode: 'compiler_local' } });
    await expect.poll(() => modeRadio('compiler_local').disabled).toBe(false);
    expect(modeHint.textContent).not.toBe(legacyHintText);
    expect(modeHint.classList.contains('ttwc-hint-active')).toBe(true);
    expect(adaptiveToggle.disabled).toBe(true);
    expect(offlineCompileToggle.disabled).toBe(true);
    expect(offlineCompileToggle.closest('.ttwc-agent-only')?.classList.contains('ttwc-is-dimmed')).toBe(true);
    expect(maxStepsInput.disabled).toBe(true);
    expect(maxTotalTokensInput.disabled).toBe(true);
    expect(timeoutMsInput.disabled).toBe(true);
    expect(overrideInput.disabled).toBe(true);

    // 2. Switch mode to compiler_llm -> enables agent controls.
    modeRadio('compiler_llm').checked = true;
    fireChange(modeRadio('compiler_llm'));
    await expect.poll(() => updateCalls.length).toBe(2);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { mode: 'compiler_llm' } });
    await expect.poll(() => modeRadio('compiler_llm').disabled).toBe(false);
    expect(adaptiveToggle.disabled).toBe(false);
    expect(offlineCompileToggle.disabled).toBe(false);
    expect(offlineCompileToggle.closest('.ttwc-agent-only')?.classList.contains('ttwc-is-dimmed')).toBe(false);
    expect(maxStepsInput.disabled).toBe(false);
    expect(maxTotalTokensInput.disabled).toBe(false);
    expect(maxTotalTokensInput.closest('.ttwc-agent-only')?.classList.contains('ttwc-is-dimmed')).toBe(false);
    expect(timeoutMsInput.disabled).toBe(false);
    expect(timeoutMsInput.closest('.ttwc-agent-only')?.classList.contains('ttwc-is-dimmed')).toBe(false);
    expect(overrideInput.disabled).toBe(false);

    // 3. Toggle auto_vector_index_enabled, adaptive_retrieval_agent_enabled, and offline_llm_compile_enabled.
    autoVectorToggle.checked = false;
    fireChange(autoVectorToggle);
    await expect.poll(() => updateCalls.length).toBe(3);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { auto_vector_index_enabled: false } });
    await expect.poll(() => autoVectorToggle.disabled).toBe(false);

    adaptiveToggle.checked = false;
    fireChange(adaptiveToggle);
    await expect.poll(() => updateCalls.length).toBe(4);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { adaptive_retrieval_agent_enabled: false } });
    await expect.poll(() => adaptiveToggle.disabled).toBe(false);

    offlineCompileToggle.checked = false;
    fireChange(offlineCompileToggle);
    await expect.poll(() => updateCalls.length).toBe(5);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { offline_llm_compile_enabled: false } });
    await expect.poll(() => offlineCompileToggle.disabled).toBe(false);
    expect(persistedWorldCompiler.offline_llm_compile_enabled).toBe(false);

    // 4. Switch local embedding model.
    modelSelect.value = 'hotchpotch/bekko-embedding-v1-a8m';
    fireChange(modelSelect);
    await expect.poll(() => updateCalls.length).toBe(6);
    expect(updateCalls.at(-1)).toEqual({
        world_compiler: { local_embedding_model: 'hotchpotch/bekko-embedding-v1-a8m' },
    });
    await expect.poll(() => modelSelect.disabled).toBe(false);

    // 5. Numeric inputs clamp out-of-range values before persisting.
    maxStepsInput.value = '9';
    fireChange(maxStepsInput);
    await expect.poll(() => updateCalls.length).toBe(7);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { agent_max_steps: 4 } });
    await expect.poll(() => maxStepsInput.disabled).toBe(false);
    expect(maxStepsInput.value).toBe('4');

    maxTotalTokensInput.value = '99999';
    fireChange(maxTotalTokensInput);
    await expect.poll(() => updateCalls.length).toBe(8);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { agent_max_total_tokens: 99999 } });
    await expect.poll(() => maxTotalTokensInput.disabled).toBe(false);
    expect(maxTotalTokensInput.value).toBe('99999');

    timeoutMsInput.value = '500';
    fireChange(timeoutMsInput);
    await expect.poll(() => updateCalls.length).toBe(9);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { agent_timeout_ms: 2000 } });
    await expect.poll(() => timeoutMsInput.disabled).toBe(false);
    expect(timeoutMsInput.value).toBe('2000');

    topKInput.value = '256';
    fireChange(topKInput);
    await expect.poll(() => updateCalls.length).toBe(10);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { vector_top_k: 128 } });
    await expect.poll(() => topKInput.disabled).toBe(false);
    expect(topKInput.value).toBe('128');

    minScoreInput.value = '0.02';
    fireChange(minScoreInput);
    await expect.poll(() => updateCalls.length).toBe(11);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { vector_min_score: 0.1 } });
    await expect.poll(() => minScoreInput.disabled).toBe(false);
    expect(minScoreInput.value).toBe('0.10');

    // 6. Save and clear agent_model_override.
    overrideInput.value = '  deepseek-flash  ';
    fireChange(overrideInput);
    await expect.poll(() => updateCalls.length).toBe(12);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { agent_model_override: 'deepseek-flash' } });
    await expect.poll(() => overrideInput.disabled).toBe(false);
    expect(overrideInput.value).toBe('deepseek-flash');
    expect(persistedWorldCompiler.agent_model_override).toBe('deepseek-flash');

    overrideInput.value = '   ';
    fireChange(overrideInput);
    await expect.poll(() => updateCalls.length).toBe(13);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { agent_model_override: '' } });
    await expect.poll(() => overrideInput.disabled).toBe(false);
    expect(overrideInput.value).toBe('');
    expect(persistedWorldCompiler.agent_model_override).toBeNull();

    // Re-set override so we can verify reset clears it too.
    overrideInput.value = 'gpt-4.1-mini';
    fireChange(overrideInput);
    await expect.poll(() => updateCalls.length).toBe(14);
    await expect.poll(() => overrideInput.disabled).toBe(false);
    expect(overrideInput.value).toBe('gpt-4.1-mini');

    // 7. Optimistic rollback on save error (mode radio + toggle + numeric + budget + reset + toast error).
    nextUpdateError = new Error('Simulated disk write failure');
    modeRadio('legacy').checked = true;
    fireChange(modeRadio('legacy'));
    await expect.poll(() => toastErrors.length).toBe(1);
    await expect.poll(() => modeRadio('compiler_llm').disabled).toBe(false);
    expect(modeRadio('compiler_llm').checked).toBe(true);
    expect(modeRadio('legacy').checked).toBe(false);
    expect(toastErrors[0]).toContain('Simulated disk write failure');

    nextUpdateError = new Error('Toggle persist failed');
    autoVectorToggle.checked = true;
    fireChange(autoVectorToggle);
    await expect.poll(() => toastErrors.length).toBe(2);
    await expect.poll(() => autoVectorToggle.disabled).toBe(false);
    expect(autoVectorToggle.checked).toBe(false);
    expect(toastErrors[1]).toContain('Toggle persist failed');

    nextUpdateError = new Error('Offline compile persist failed');
    offlineCompileToggle.checked = true;
    fireChange(offlineCompileToggle);
    await expect.poll(() => toastErrors.length).toBe(3);
    await expect.poll(() => offlineCompileToggle.disabled).toBe(false);
    expect(offlineCompileToggle.checked).toBe(false);
    expect(toastErrors[2]).toContain('Offline compile persist failed');

    nextUpdateError = new Error('Top-K persist failed');
    topKInput.value = '64';
    fireChange(topKInput);
    await expect.poll(() => toastErrors.length).toBe(4);
    await expect.poll(() => topKInput.disabled).toBe(false);
    expect(topKInput.value).toBe('128');
    expect(toastErrors[3]).toContain('Top-K persist failed');

    nextUpdateError = new Error('Token budget persist failed');
    maxTotalTokensInput.value = '16000';
    fireChange(maxTotalTokensInput);
    await expect.poll(() => toastErrors.length).toBe(5);
    await expect.poll(() => maxTotalTokensInput.disabled).toBe(false);
    expect(maxTotalTokensInput.value).toBe('99999');
    expect(toastErrors[4]).toContain('Token budget persist failed');

    nextUpdateError = new Error('Timeout persist failed');
    timeoutMsInput.value = '30000';
    fireChange(timeoutMsInput);
    await expect.poll(() => toastErrors.length).toBe(6);
    await expect.poll(() => timeoutMsInput.disabled).toBe(false);
    expect(timeoutMsInput.value).toBe('2000');
    expect(toastErrors[5]).toContain('Timeout persist failed');

    nextUpdateError = new Error('Reset persist failed');
    resetButton.click();
    await expect.poll(() => toastErrors.length).toBe(7);
    await expect.poll(() => resetButton.disabled).toBe(false);
    expect(modeRadio('compiler_llm').checked).toBe(true);
    expect(offlineCompileToggle.checked).toBe(false);
    expect(maxTotalTokensInput.value).toBe('99999');
    expect(timeoutMsInput.value).toBe('2000');
    expect(overrideInput.value).toBe('gpt-4.1-mini');
    expect(toastErrors[6]).toContain('Reset persist failed');

    // 8. Reset Defaults persists defaults and restores every DOM control.
    resetButton.click();
    await expect.poll(() => updateCalls.length).toBe(22);
    expect(updateCalls.at(-1)).toEqual({
        world_compiler: mod.DEFAULT_WORLD_COMPILER_SETTINGS,
    });
    await expect.poll(() => resetButton.disabled).toBe(false);
    expect(modeRadio('legacy').checked).toBe(true);
    expect(modeHint.textContent).toBe(legacyHintText);
    expect(modeHint.classList.contains('ttwc-hint-active')).toBe(false);
    expect(autoVectorToggle.checked).toBe(true);
    expect(modelSelect.value).toBe('Qwen/Qwen3-Embedding-0.6B');
    expect(adaptiveToggle.checked).toBe(true);
    expect(adaptiveToggle.disabled).toBe(true);
    expect(offlineCompileToggle.checked).toBe(true);
    expect(offlineCompileToggle.disabled).toBe(true);
    expect(persistedWorldCompiler.offline_llm_compile_enabled).toBe(true);
    expect(maxStepsInput.value).toBe('3');
    expect(maxStepsInput.disabled).toBe(true);
    expect(maxTotalTokensInput.value).toBe('32000');
    expect(maxTotalTokensInput.disabled).toBe(true);
    expect(timeoutMsInput.value).toBe('12000');
    expect(timeoutMsInput.disabled).toBe(true);
    expect(topKInput.value).toBe('32');
    expect(minScoreInput.value).toBe('0.35');
    expect(overrideInput.value).toBe('');
    expect(overrideInput.disabled).toBe(true);
    expect(persistedWorldCompiler.agent_model_override).toBeNull();
});

test('world compiler panel displays legacy-inherited compiler_llm, rolls back cleanly on error, and allows overriding to legacy or locking in place', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');

    const settingsHtml = await frontendText(`${EXT_BASE}/settings.html`);
    const mod = await load(`${EXT_BASE}/index.js`);

    const makeHarness = async (initialWorldCompiler) => {
        let state = structuredClone(initialWorldCompiler);
        const updateCalls = [];
        let nextError = null;
        const container = window.document.createElement('div');
        window.document.body.appendChild(container);
        onTestFinished(() => container.remove());

        const controller = await mod.initWorldCompilerExtension({
            container,
            renderTemplate: async () => settingsHtml,
            getSettings: async () => ({ world_compiler: structuredClone(state) }),
            updateSettings: async (dto) => {
                updateCalls.push(structuredClone(dto));
                if (nextError) {
                    const err = nextError;
                    nextError = null;
                    throw err;
                }
                const wcPatch = dto?.world_compiler ?? {};
                const nextMode = Object.hasOwn(wcPatch, 'mode')
                    ? (String(wcPatch.mode).trim() || null)
                    : state.mode;
                state = {
                    ...state,
                    ...wcPatch,
                    mode: nextMode,
                    effective_mode: nextMode ?? 'compiler_llm',
                    mode_inherited_from_legacy: nextMode === null,
                };
                return { world_compiler: structuredClone(state) };
            },
        });

        return {
            controller,
            root: controller.root,
            updateCalls,
            setNextError: (err) => { nextError = err; },
        };
    };

    const toastErrors = [];
    const origToastError = window.toastr.error;
    window.toastr.error = (...args) => toastErrors.push(args.map(String).join(' '));
    onTestFinished(() => {
        window.toastr.error = origToastError;
    });

    const inheritedInitial = {
        mode: null,
        effective_mode: 'compiler_llm',
        mode_inherited_from_legacy: true,
        auto_vector_index_enabled: true,
        local_embedding_model: 'Qwen/Qwen3-Embedding-0.6B',
        adaptive_retrieval_agent_enabled: true,
        offline_llm_compile_enabled: true,
        agent_max_steps: 3,
        agent_max_total_tokens: 12000,
        agent_timeout_ms: 12000,
        vector_top_k: 32,
        vector_min_score: 0.35,
        agent_model_override: null,
    };

    const harness = await makeHarness(inheritedInitial);
    const { root, controller, updateCalls, setNextError } = harness;
    const modeRadio = (value) => root.querySelector(`input[name="ttwc_mode"][value="${value}"]`);
    const modeHint = root.querySelector('#ttwc_mode_hint');
    const adaptiveToggle = root.querySelector('#ttwc_adaptive_retrieval_agent_enabled');
    const offlineCompileToggle = root.querySelector('#ttwc_offline_llm_compile_enabled');
    const maxStepsInput = root.querySelector('#ttwc_agent_max_steps');
    const maxTotalTokensInput = root.querySelector('#ttwc_agent_max_total_tokens');
    const timeoutMsInput = root.querySelector('#ttwc_agent_timeout_ms');
    const overrideInput = root.querySelector('#ttwc_agent_model_override');
    const agentSections = Array.from(root.querySelectorAll('.ttwc-agent-only'));

    // 1. Panel displays effective mode `compiler_llm` (NOT `legacy`), enables agent controls,
    //    and renders the legacy-inherited notice in #ttwc_mode_hint.
    expect(modeRadio('compiler_llm').checked).toBe(true);
    expect(modeRadio('legacy').checked).toBe(false);
    expect(modeRadio('compiler_local').checked).toBe(false);
    expect(controller.getCurrentSettings()).toMatchObject({
        mode: 'compiler_llm',
        explicitMode: null,
        modeInheritedFromLegacy: true,
    });
    expect(adaptiveToggle.disabled).toBe(false);
    expect(offlineCompileToggle.disabled).toBe(false);
    expect(maxStepsInput.disabled).toBe(false);
    expect(maxTotalTokensInput.disabled).toBe(false);
    expect(timeoutMsInput.disabled).toBe(false);
    expect(overrideInput.disabled).toBe(false);
    expect(agentSections.length).toBe(6);
    expect(agentSections.every((el) => !el.classList.contains('ttwc-is-dimmed'))).toBe(true);
    expect(modeHint.classList.contains('ttwc-hint-active')).toBe(true);
    expect(modeHint.classList.contains('ttwc-hint-inherited')).toBe(true);
    const inheritedNoteEl = modeHint.querySelector('.ttwc-inherited-note');
    expect(inheritedNoteEl).not.toBeNull();
    expect(inheritedNoteEl.hasAttribute('data-i18n')).toBe(false);
    expect(modeHint.textContent).toContain('Inherited from legacy World Info setting');

    // 2. Failed save while overriding to `legacy` rolls back BOTH effectiveMode and modeInheritedFromLegacy.
    setNextError(new Error('Simulated legacy override write failure'));
    modeRadio('legacy').click();
    await expect.poll(() => toastErrors.length).toBe(1);
    await expect.poll(() => modeRadio('compiler_llm').disabled).toBe(false);
    expect(updateCalls).toEqual([{ world_compiler: { mode: 'legacy' } }]);
    expect(controller.getCurrentSettings()).toMatchObject({
        mode: 'compiler_llm',
        explicitMode: null,
        modeInheritedFromLegacy: true,
    });
    expect(modeRadio('compiler_llm').checked).toBe(true);
    expect(modeRadio('legacy').checked).toBe(false);
    expect(adaptiveToggle.disabled).toBe(false);
    expect(offlineCompileToggle.disabled).toBe(false);
    expect(maxStepsInput.disabled).toBe(false);
    expect(maxTotalTokensInput.disabled).toBe(false);
    expect(timeoutMsInput.disabled).toBe(false);
    expect(overrideInput.disabled).toBe(false);
    expect(modeHint.classList.contains('ttwc-hint-inherited')).toBe(true);
    expect(modeHint.querySelector('.ttwc-inherited-note')).not.toBeNull();
    expect(toastErrors[0]).toContain('Simulated legacy override write failure');

    // 3. Clicking `legacy` radio succeeds -> persists explicit `legacy`, disables agent controls,
    //    and clears the inherited notice.
    modeRadio('legacy').click();
    await expect.poll(() => updateCalls.length).toBe(2);
    expect(updateCalls.at(-1)).toEqual({ world_compiler: { mode: 'legacy' } });
    await expect.poll(() => modeRadio('legacy').disabled).toBe(false);
    expect(controller.getCurrentSettings()).toMatchObject({
        mode: 'legacy',
        explicitMode: 'legacy',
        modeInheritedFromLegacy: false,
    });
    expect(modeRadio('legacy').checked).toBe(true);
    expect(modeRadio('compiler_llm').checked).toBe(false);
    expect(adaptiveToggle.disabled).toBe(true);
    expect(offlineCompileToggle.disabled).toBe(true);
    expect(maxStepsInput.disabled).toBe(true);
    expect(maxTotalTokensInput.disabled).toBe(true);
    expect(timeoutMsInput.disabled).toBe(true);
    expect(overrideInput.disabled).toBe(true);
    expect(agentSections.every((el) => el.classList.contains('ttwc-is-dimmed'))).toBe(true);
    expect(modeHint.classList.contains('ttwc-hint-inherited')).toBe(false);
    expect(modeHint.querySelector('.ttwc-inherited-note')).toBeNull();

    // 4. Separate mount: clicking the ALREADY-checked inherited `compiler_llm` radio explicitly
    //    locks it into native settings (and a subsequent click no longer fires redundant saves).
    const lockHarness = await makeHarness(inheritedInitial);
    const lockRadio = lockHarness.root.querySelector('input[name="ttwc_mode"][value="compiler_llm"]');
    const lockHint = lockHarness.root.querySelector('#ttwc_mode_hint');
    expect(lockRadio.checked).toBe(true);
    expect(lockHint.classList.contains('ttwc-hint-inherited')).toBe(true);

    lockRadio.click();
    await expect.poll(() => lockHarness.updateCalls.length).toBe(1);
    expect(lockHarness.updateCalls[0]).toEqual({ world_compiler: { mode: 'compiler_llm' } });
    await expect.poll(() => lockRadio.disabled).toBe(false);
    expect(lockHarness.controller.getCurrentSettings()).toMatchObject({
        mode: 'compiler_llm',
        explicitMode: 'compiler_llm',
        modeInheritedFromLegacy: false,
    });
    expect(lockHint.classList.contains('ttwc-hint-inherited')).toBe(false);
    expect(lockHint.querySelector('.ttwc-inherited-note')).toBeNull();

    // Already explicit -> clicking same checked radio is now a no-op.
    lockRadio.click();
    await new Promise((resolve) => setTimeout(resolve, 25));
    expect(lockHarness.updateCalls.length).toBe(1);
});
