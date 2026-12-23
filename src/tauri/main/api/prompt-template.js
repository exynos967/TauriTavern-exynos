// @ts-check

import { advanceActiveChatRevision, isSameRevisionTarget } from '../../../scripts/tauri/chat/commit.js';

/**
 * Extracts authoritative global variables from a PromptTemplate IPC response.
 * @param {Record<string, any> | null | undefined} res
 * @returns {Record<string, unknown> | null}
 */
function extractNextGlobalsFromResponse(res) {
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
 * Installs `window.__TAURITAVERN__.api.promptTemplate` directly backed by the
 * Rust `prompt_template_handle` command.
 *
 * @param {TauriTavernHostApi} api
 * @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke'> & {
 *   captureGlobalVariablesSnapshot?: (() => TauriTavernGlobalVariablesSnapshot | null) | null;
 *   onSettingsRevisionTransition?: TauriTavernSettingsRevisionSyncHandler | null;
 * }} context
 */
export function installPromptTemplateApi(api, context) {
    const { safeInvoke, captureGlobalVariablesSnapshot, onSettingsRevisionTransition } = context;

    function safeReadCurrentChatRef() {
        try {
            return api.chat?.current?.ref?.() ?? null;
        } catch {
            return null;
        }
    }

    /** @returns {TauriTavernGlobalVariablesSnapshot | null} */
    function capturePreIpcGlobalSnapshot() {
        try {
            if (typeof captureGlobalVariablesSnapshot === 'function') {
                return captureGlobalVariablesSnapshot() ?? null;
            }
            const persistence = globalThis.window?.__tauritavernSettingsPersistence;
            if (typeof persistence?.captureGlobalVariablesSnapshot === 'function') {
                return persistence.captureGlobalVariablesSnapshot() ?? null;
            }
        } catch {
            // Ignore snapshot failures when script runtime has not initialized yet.
        }
        return null;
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

    /** @returns {TauriTavernSettingsRevisionSyncHandler | null} */
    function resolveSettingsRevisionHandler() {
        if (typeof onSettingsRevisionTransition === 'function') {
            return onSettingsRevisionTransition;
        }
        const persistence = globalThis.window?.__tauritavernSettingsPersistence;
        if (typeof persistence?.reconcileNativeSettingsWrite === 'function') {
            return persistence.reconcileNativeSettingsWrite;
        }
        if (typeof persistence?.advanceSettingsRevisionAfterNativeGlobalWrite === 'function') {
            return persistence.advanceSettingsRevisionAfterNativeGlobalWrite;
        }
        return null;
    }

    /**
     * Reconciles a settings revision transition returned by `apply_output_side_effects`
     * along a single pre-IPC-guarded path. Never dispatches a transitionless `null` write.
     *
     * @param {Record<string, any> | null | undefined} res
     * @param {TauriTavernGlobalVariablesSnapshot | null} preIpcGlobalSnapshot
     */
    function syncSettingsRevision(res, preIpcGlobalSnapshot) {
        if (!res || typeof res !== 'object') return;
        const transition = res.settingsRevisionTransition;
        if (!transition || typeof transition !== 'object') return;
        const handler = resolveSettingsRevisionHandler();
        if (typeof handler !== 'function') return;

        const reconciledGlobals = extractNextGlobalsFromResponse(res);
        try {
            if (preIpcGlobalSnapshot) {
                handler(
                    /** @type {TauriTavernSettingsRevisionTransition} */ (transition),
                    reconciledGlobals,
                    preIpcGlobalSnapshot,
                );
            } else {
                handler(
                    /** @type {TauriTavernSettingsRevisionTransition} */ (transition),
                    reconciledGlobals,
                );
            }
        } catch (err) {
            console.error('[PromptTemplateApi] settingsRevisionSyncHandler error:', err);
        }
    }

    /** @param {Record<string, any> | null | undefined} res @param {unknown} targetSnapshot */
    function syncActiveChatRevision(res, targetSnapshot) {
        const nextRevision = res && typeof res === 'object' ? res.chatRevision : undefined;
        if (!targetSnapshot || nextRevision === undefined || nextRevision === null) return;
        if (typeof api.chat?.current?.ref === 'function') {
            const currentRef = safeReadCurrentChatRef();
            if (!isSameRevisionTarget(currentRef, /** @type {object} */ (targetSnapshot))) {
                return;
            }
        }
        const customAdvance = /** @type {any} */ (globalThis.window)?.__tauritavernChatPersistence?.advanceActiveChatRevision;
        const advance = typeof customAdvance === 'function' ? customAdvance : advanceActiveChatRevision;
        advance(/** @type {object} */ (targetSnapshot), nextRevision);
    }

    api.promptTemplate = Object.freeze({
        async previewTemplate(request) {
            return safeInvoke('prompt_template_handle', {
                request: { action: 'preview_template', request },
            });
        },
        async applyOutputSideEffects(request) {
            const revisionTarget = captureOutputSideEffectTarget(request);
            const preIpcGlobalSnapshot = capturePreIpcGlobalSnapshot();
            const res = await safeInvoke('prompt_template_handle', {
                request: { action: 'apply_output_side_effects', request },
            });
            syncSettingsRevision(res, preIpcGlobalSnapshot);
            syncActiveChatRevision(res, revisionTarget);
            return res;
        },
    });
}
