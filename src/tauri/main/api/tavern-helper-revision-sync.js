// @ts-check

import { advanceActiveChatRevision, getActiveChatRevision } from '../../../scripts/tauri/chat/commit.js';

/**
 * Extracts the chat worldbook name from either a raw value or a `{ name, chatRevision }` envelope.
 * @param {any} res
 * @param {boolean} nullable
 */
export function extractChatWorldbookName(res, nullable) {
    if (res && typeof res === 'object' && !Array.isArray(res) && 'name' in res) {
        return nullable ? (res.name ?? null) : res.name;
    }
    return res;
}

/**
 * Extracts authoritative global variables from a TavernHelper or PromptTemplate IPC response.
 * @param {Record<string, any> | null | undefined} res
 * @returns {Record<string, unknown> | null}
 */
export function extractNextGlobalsFromResponse(res) {
    if (!res || typeof res !== 'object') return null;
    if (res.nextGlobalVariables && typeof res.nextGlobalVariables === 'object' && !Array.isArray(res.nextGlobalVariables)) {
        return res.nextGlobalVariables;
    }
    if (Array.isArray(res.committedScopes)) {
        const globalEntry = res.committedScopes.find((e) => e && typeof e === 'object' && e.scope === 'global' && e.variables && typeof e.variables === 'object' && !Array.isArray(e.variables));
        if (globalEntry) return globalEntry.variables;
    }
    if (res.scope === 'global' && res.variables && typeof res.variables === 'object' && !Array.isArray(res.variables)) {
        return res.variables;
    }
    if (res.globalVariables && typeof res.globalVariables === 'object' && !Array.isArray(res.globalVariables)) {
        return res.globalVariables;
    }
    return null;
}

/**
 * Creates the shared revision-reconciliation helpers for TavernHelper / PromptTemplate host APIs.
 * @param {TauriTavernHostApi} api
 */
export function createTavernHelperRevisionSync(api) {
    /** @type {TauriTavernSettingsRevisionSyncHandler | null} */
    let settingsRevisionSyncHandler = null;

    /** @param {TauriTavernSettingsRevisionSyncHandler | null | undefined} fn */
    function setSettingsRevisionSyncHandler(fn) {
        settingsRevisionSyncHandler = typeof fn === 'function' ? fn : null;
    }

    /** @param {unknown} transition @param {Record<string, unknown> | null} [nextGlobals] */
    function notifySettingsRevisionTransition(transition, nextGlobals = null) {
        if (!transition || typeof transition !== 'object' || typeof settingsRevisionSyncHandler !== 'function') return;
        try {
            settingsRevisionSyncHandler(/** @type {TauriTavernSettingsRevisionTransition} */ (transition), nextGlobals);
        } catch (err) {
            console.error('[TavernHelperApi] settingsRevisionSyncHandler error:', err);
        }
    }

    /** @param {Record<string, any> | null | undefined} res @param {Record<string, unknown> | null} [reconciledGlobals] */
    function syncSettingsRevision(res, reconciledGlobals = null) {
        if (!res || typeof res !== 'object' || typeof settingsRevisionSyncHandler !== 'function') return;
        const list = Array.isArray(res.settingsRevisionTransitions) ? res.settingsRevisionTransitions : [];
        if (list.length > 0) {
            for (let i = 0; i < list.length; i += 1) {
                notifySettingsRevisionTransition(list[i], i === list.length - 1 ? reconciledGlobals : null);
            }
            return;
        }
        if (res.settingsRevisionTransition) {
            notifySettingsRevisionTransition(res.settingsRevisionTransition, reconciledGlobals);
        }
    }

    function safeReadCurrentChatRef() {
        try {
            return api.chat?.current?.ref?.() ?? null;
        } catch {
            return null;
        }
    }

    /**
     * Captures the target chat ref synchronously BEFORE awaiting IPC so mid-flight chat
     * switches never pollute the newly active chat's revision baseline.
     * Supports both camelCase `chatRef` and Rust snake_case `chat_ref`.
     * @param {TauriTavernHelperChatContext | Record<string, any> | undefined} chatContext
     */
    function captureChatRevisionTarget(chatContext) {
        const ctx = chatContext && typeof chatContext === 'object'
            ? /** @type {Record<string, any>} */ (chatContext)
            : null;
        if (ctx && (ctx.chatRef !== undefined || ctx.chat_ref !== undefined)) {
            return ctx.chatRef ?? ctx.chat_ref ?? null;
        }
        return safeReadCurrentChatRef();
    }

    /**
     * Captures the target chat ref for `apply_output_side_effects` synchronously BEFORE
     * awaiting IPC, mirroring Rust `build_optional_chat_ref`.
     * @param {Record<string, any> | undefined} request
     */
    function captureOutputSideEffectTarget(request) {
        const req = request && typeof request === 'object' ? request : {};
        if (req.context && typeof req.context === 'object') {
            const ctx = /** @type {Record<string, any>} */ (req.context);
            if (ctx.chatRef !== undefined || ctx.chat_ref !== undefined) {
                return ctx.chatRef ?? ctx.chat_ref ?? null;
            }
        }
        if (typeof req.groupId === 'string' && req.groupId.trim()) {
            const chatId = typeof req.chatFile === 'string' && req.chatFile.trim()
                ? req.chatFile.trim()
                : req.groupId.trim();
            return { kind: 'group', chatId };
        }
        if (
            typeof req.characterName === 'string' && req.characterName.trim()
            && typeof req.chatFile === 'string' && req.chatFile.trim()
        ) {
            return { kind: 'character', characterId: req.characterName, fileName: req.chatFile };
        }
        return safeReadCurrentChatRef();
    }

    /** @param {unknown} targetSnapshot @param {unknown} nextRevision */
    function syncActiveChatRevision(targetSnapshot, nextRevision) {
        if (!targetSnapshot || nextRevision === undefined || nextRevision === null) return;
        advanceActiveChatRevision(/** @type {object} */ (targetSnapshot), nextRevision);
    }

    /**
     * Extracts the worldbook name from a `{ name, chatRevision }` envelope and, when
     * `targetSnapshot` is active, syncs `chat_metadata.world_info` via `loadScript()`
     * before advancing the active revision. Leaves the optimistic lock armed if sync fails.
     * @param {unknown} targetSnapshot
     * @param {any} res
     * @param {boolean} nullable
     * @param {(() => Promise<{ syncActiveChatWorldbookBinding?: (target: object | null | undefined, worldbookName: string | null, chatRevision: unknown) => boolean }>) | undefined} loadScript
     */
    async function reconcileChatWorldbookResult(targetSnapshot, res, nullable, loadScript) {
        const name = extractChatWorldbookName(res, nullable);
        const chatRevision = res && typeof res === 'object' && !Array.isArray(res)
            ? res.chatRevision
            : undefined;
        if (
            targetSnapshot
            && typeof targetSnapshot === 'object'
            && chatRevision !== undefined
            && chatRevision !== null
            && getActiveChatRevision(targetSnapshot) !== undefined
            && typeof loadScript === 'function'
        ) {
            try {
                const script = await loadScript();
                if (typeof script?.syncActiveChatWorldbookBinding === 'function') {
                    script.syncActiveChatWorldbookBinding(
                        targetSnapshot,
                        typeof name === 'string' ? name : null,
                        chatRevision,
                    );
                }
            } catch {
                // Fail-safe: leave optimistic lock armed so stale chat_metadata cannot revert world_info.
            }
        }
        return name;
    }

    return {
        setSettingsRevisionSyncHandler,
        notifySettingsRevisionTransition,
        syncSettingsRevision,
        captureChatRevisionTarget,
        captureOutputSideEffectTarget,
        syncActiveChatRevision,
        reconcileChatWorldbookResult,
    };
}
