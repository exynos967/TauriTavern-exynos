// @ts-check

import { resolveRequiredChatIdentity } from '../../api/agent-chat-identity.js';

/**
 * Builds a `CompileChatContextDto` for Rust `compile_chat_context_preview` using the active
 * canonical chat identity (never running legacy frontend `Generate(..., true)` dry-runs).
 *
 * @param {Record<string, any>} [overrides]
 */
export async function buildCompilePreviewDto(overrides = {}) {
    const rawChatRef = overrides.chatRef ?? globalThis.window?.__TAURITAVERN__?.api?.chat?.current?.ref?.() ?? null;
    if (!rawChatRef || typeof rawChatRef !== 'object') {
        throw new Error('request_preview.chat_required: A request preview needs an open chat');
    }
    const { chatRef, stableChatId } = await resolveRequiredChatIdentity({
        chatRef: rawChatRef,
        stableChatId: overrides.stableChatId,
    });

    const isDelegated = /** @type {any} */ (globalThis.window)?.SillyTavern?.getContext?.()?.isPromptTemplateDelegatedToThirdParty;
    const evaluateEjs = typeof overrides.evaluateEjs === 'boolean'
        ? overrides.evaluateEjs
        : (typeof isDelegated === 'function' ? !isDelegated() : true);

    /** @type {Record<string, unknown>} */
    const dto = {
        chatRef,
        stableChatId,
        generationType: typeof overrides.generationType === 'string' ? overrides.generationType : 'normal',
        compilationMode: typeof overrides.compilationMode === 'string' ? overrides.compilationMode : 'standard',
        includeWorldInfo: overrides.includeWorldInfo !== false,
        evaluateEjs,
    };

    for (const key of [
        'presetName',
        'inlinePreset',
        'connectionRef',
        'modelId',
        'userName',
        'personaDescription',
        'extensionPrompts',
        'extraWorldBooks',
        'upToMessageCount',
        'worldInfoBudgetPct',
        'worldInfoHardTokenCap',
    ]) {
        if (overrides[key] !== undefined) {
            dto[key] = overrides[key];
        }
    }

    // Best-effort read of active preset/user name from live page context when caller omitted them.
    if (dto.presetName === undefined || dto.userName === undefined) {
        const stContext = /** @type {any} */ (globalThis.window)?.SillyTavern?.getContext?.();
        if (dto.userName === undefined && typeof stContext?.name1 === 'string' && stContext.name1.trim()) {
            dto.userName = stContext.name1;
        }
        const activePreset = stContext?.chatCompletionSettings?.preset_settings_openai;
        if (dto.presetName === undefined && typeof activePreset === 'string' && activePreset.trim()) {
            dto.presetName = activePreset;
        }
    }

    return dto;
}
