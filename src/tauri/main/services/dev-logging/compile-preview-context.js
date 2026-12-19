// @ts-check

/**
 * Builds a `CompileChatContextDto` for Rust `compile_chat_context_preview` using the active
 * canonical chat identity (never running legacy frontend `Generate(..., true)` dry-runs).
 *
 * @param {Record<string, unknown>} [overrides]
 */
export async function buildCompilePreviewDto(overrides = {}) {
    const chatApi = globalThis.window?.__TAURITAVERN__?.api?.chat;
    /** @type {any} */
    const chatRef = overrides.chatRef ?? chatApi?.current?.ref?.() ?? null;
    if (!chatRef || typeof chatRef !== 'object') {
        throw new Error('request_preview.chat_required: A request preview needs an open chat');
    }

    let stableChatId = typeof overrides.stableChatId === 'string' && overrides.stableChatId.trim()
        ? overrides.stableChatId.trim()
        : '';
    if (!stableChatId && chatApi && typeof chatApi.open === 'function') {
        try {
            const handle = chatApi.open(chatRef);
            if (handle && typeof handle.stableId === 'function') {
                stableChatId = await handle.stableId();
            }
        } catch {
            // Fall through to deterministic canonical fallback below.
        }
    }
    if (!stableChatId) {
        stableChatId = chatRef.kind === 'character'
            ? `character:${String(chatRef.characterId ?? '')}:${String(chatRef.fileName ?? '')}`
            : `group:${String(chatRef.chatId ?? '')}`;
    }

    /** @type {Record<string, unknown>} */
    const dto = {
        chatRef,
        stableChatId,
        generationType: typeof overrides.generationType === 'string' ? overrides.generationType : 'normal',
        compilationMode: typeof overrides.compilationMode === 'string' ? overrides.compilationMode : 'standard',
        includeWorldInfo: overrides.includeWorldInfo !== false,
    };

    for (const key of [
        'presetName',
        'inlinePreset',
        'connectionRef',
        'modelId',
        'userName',
        'personaDescription',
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
