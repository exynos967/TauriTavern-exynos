// @ts-check

import { TAVERN_HELPER_EVENTS, deriveCharacterKey } from '../services/tavern-helper/protocol.js';
import { extractChatWorldbookName } from './tavern-helper-revision-sync.js';

/**
 * Normalizes composite script key arguments (`{ scope, ownerId, id }` or `(scope, ownerId, id)`).
 *
 * @param {string} methodName
 * @param {unknown} first
 * @param {unknown} second
 * @param {unknown} third
 * @returns {{ scope: TauriTavernScriptScopeKind; ownerId: string; id: string }}
 */
function normalizeCompositeScriptKey(methodName, first, second, third) {
    if (first && typeof first === 'object') {
        const obj = /** @type {Record<string, unknown>} */ (first);
        const scope = String(obj.scope ?? obj.scopeKind ?? '').trim();
        const ownerId = String(obj.ownerId ?? obj.owner_id ?? '').trim();
        const id = String(obj.id ?? '').trim();
        if (!scope || !id) {
            throw new TypeError(`${methodName} requires composite script key { scope, ownerId, id }`);
        }
        return {
            scope: /** @type {TauriTavernScriptScopeKind} */ (scope),
            ownerId,
            id,
        };
    }
    const scope = String(first ?? '').trim();
    const ownerId = String(second ?? '').trim();
    const id = String(third ?? '').trim();
    if (!scope || !id) {
        throw new TypeError(`${methodName} requires composite script key { scope, ownerId, id }`);
    }
    return {
        scope: /** @type {TauriTavernScriptScopeKind} */ (scope),
        ownerId,
        id,
    };
}

/**
 * Resolves `{ scope, ownerId }` from either an explicit target or a chat context.
 *
 * @param {Record<string, any> | null | undefined} target
 * @returns {{ scope: TauriTavernScriptScopeKind; ownerId: string }}
 */
function normalizeScriptScopeTarget(target) {
    const t = target && typeof target === 'object' ? target : {};
    const rawScope = String(t.scope ?? t.scopeKind ?? t.scriptScopeKind ?? '').trim().toLowerCase();
    /** @type {TauriTavernScriptScopeKind} */
    let scope;
    if (rawScope === 'global' || rawScope === 'preset' || rawScope === 'character') {
        scope = rawScope;
    } else if (deriveCharacterKey(t)) {
        scope = 'character';
    } else if (typeof t.presetName === 'string' && t.presetName.trim()) {
        scope = 'preset';
    } else {
        scope = 'global';
    }
    if (typeof t.ownerId === 'string' || typeof t.owner_id === 'string') {
        return { scope, ownerId: String(t.ownerId ?? t.owner_id ?? '').trim() };
    }
    if (scope === 'global') return { scope, ownerId: '' };
    if (scope === 'preset') return { scope, ownerId: String(t.scriptOwnerId ?? t.presetName ?? '').trim() };
    return { scope, ownerId: String(t.scriptOwnerId ?? deriveCharacterKey(t)).trim() };
}

/**
 * Builds Worldbook (v3 & v4), Preset/Character, and SQLite v7 Script RPC methods
 * for `window.__TAURITAVERN__.api.tavernHelper`.
 *
 * @param {{
 *   safeInvoke: import('../context/types.js').TauriMainContext['safeInvoke'];
 *   emitEvent: (type: TauriTavernHelperEventType, ...args: unknown[]) => void;
 *   notifySettingsRevisionTransition?: (transition: unknown, nextGlobals?: Record<string, unknown> | null) => void;
 *   captureChatRevisionTarget?: (chatContext: TauriTavernHelperChatContext | undefined) => unknown;
 *   reconcileChatWorldbookResult?: (target: unknown, res: any, nullable: boolean) => Promise<any>;
 * }} deps
 */
export function createTavernHelperWorldbookAndScriptApi({ safeInvoke, emitEvent, notifySettingsRevisionTransition, captureChatRevisionTarget, reconcileChatWorldbookResult }) {
    /** @type {Set<(payload: { scope: TauriTavernScriptScopeKind; ownerId: string }) => void>} */
    const scriptScopeListeners = new Set();

    /** @param {{ scope: TauriTavernScriptScopeKind; ownerId?: string }} payload */
    function emitScriptScopeChanged(payload) {
        if (!payload || typeof payload !== 'object' || !payload.scope) return;
        const normalized = { scope: payload.scope, ownerId: String(payload.ownerId ?? '') };
        for (const fn of Array.from(scriptScopeListeners)) {
            try { fn(normalized); } catch (err) { console.error('[TavernHelperApi] scriptScopeChanged listener error:', err); }
        }
    }

    /** @param {(payload: { scope: TauriTavernScriptScopeKind; ownerId: string }) => void} listener */
    function onScriptScopeChanged(listener) {
        if (typeof listener !== 'function') throw new TypeError('TavernHelper scriptScopeChanged listener must be a function');
        scriptScopeListeners.add(listener);
        return () => { scriptScopeListeners.delete(listener); };
    }

    /**
     * @param {TauriTavernScriptScopeKind} scope
     * @param {string} [ownerId]
     */
    async function listScopeScripts(scope, ownerId = '') {
        return safeInvoke('tavern_helper_handle', {
            request: { action: 'list_scope_scripts', scope, ownerId },
        });
    }

    /**
     * @param {TauriTavernScriptScopeKind} scope
     * @param {string} ownerId
     * @param {TauriTavernScriptRecord[]} scripts
     * @param {{ preserveForeignDataExceptScriptId?: string }} [options]
     */
    async function replaceScopeScripts(scope, ownerId, scripts, options) {
        if (!Array.isArray(scripts) || scripts.some((n) => !n || typeof n !== 'object' || Array.isArray(n))) {
            throw new Error('replaceScopeScripts requires an array of script tree nodes');
        }
        const preserveId = options && typeof options === 'object' ? options.preserveForeignDataExceptScriptId : undefined;
        /** @type {Record<string, unknown>} */
        const request = { action: 'replace_scope_scripts', scope, ownerId, scripts };
        if (typeof preserveId === 'string') request.preserveForeignDataExceptScriptId = preserveId;
        const res = await safeInvoke('tavern_helper_handle', { request });
        emitScriptScopeChanged({ scope, ownerId: String(ownerId ?? '') });
        return res;
    }

    return {
        async getLorebookNames() {
            return safeInvoke('tavern_helper_handle', { request: { action: 'get_lorebook_names' } });
        },
        async getWorldbookNames() {
            return safeInvoke('tavern_helper_handle', { request: { action: 'get_lorebook_names' } });
        },
        async getGlobalWorldbookNames() {
            return safeInvoke('tavern_helper_handle', { request: { action: 'get_global_worldbook_names' } });
        },
        /** @param {string[]} names */
        async rebindGlobalWorldbooks(names) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'rebind_global_worldbooks', names },
            });
            if (res && typeof res === 'object' && !Array.isArray(res) && res.settingsRevisionTransition) {
                notifySettingsRevisionTransition?.(res.settingsRevisionTransition, null);
            }
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED);
            return Array.isArray(res) ? res : (Array.isArray(res?.names) ? res.names : []);
        },
        /** @param {string} characterName */
        async getCharLorebooks(characterName) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_char_lorebooks', characterName },
            });
        },
        /** @param {string} characterName */
        async getCharWorldbookNames(characterName) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_char_lorebooks', characterName },
            });
        },
        /**
         * @param {string} characterName
         * @param {string | null} primary
         * @param {string[]} [additional]
         */
        async rebindCharWorldbooks(characterName, primary, additional = []) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'rebind_char_worldbooks', characterName, primary, additional },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED);
            return res;
        },
        /** @param {string} characterName */
        async getCurrentCharPrimaryLorebook(characterName) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'get_char_lorebooks', characterName },
            });
            return res?.primary ?? null;
        },
        /** @param {TauriTavernHelperChatContext} chatContext */
        async getChatWorldbookName(chatContext) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_chat_worldbook_name', context: chatContext ?? {} },
            });
        },
        /** @param {TauriTavernHelperChatContext} chatContext @param {string | null} worldbookName */
        async rebindChatWorldbook(chatContext, worldbookName) {
            const revisionTarget = captureChatRevisionTarget ? captureChatRevisionTarget(chatContext) : null;
            const res = await safeInvoke('tavern_helper_handle', { request: { action: 'rebind_chat_worldbook', context: chatContext ?? {}, worldbookName } });
            const name = reconcileChatWorldbookResult ? await reconcileChatWorldbookResult(revisionTarget, res, true) : extractChatWorldbookName(res, true);
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, name);
            return name;
        },
        /** @param {TauriTavernHelperChatContext} chatContext @param {string | null} [worldbookName] */
        async getOrCreateChatWorldbook(chatContext, worldbookName = null) {
            const revisionTarget = captureChatRevisionTarget ? captureChatRevisionTarget(chatContext) : null;
            const res = await safeInvoke('tavern_helper_handle', { request: { action: 'get_or_create_chat_worldbook', context: chatContext ?? {}, worldbookName } });
            const name = reconcileChatWorldbookResult ? await reconcileChatWorldbookResult(revisionTarget, res, false) : extractChatWorldbookName(res, false);
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, name);
            return name;
        },
        /**
         * @param {string} book
         * @param {Record<string, unknown>[]} [entries]
         */
        async createWorldbook(book, entries = []) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'create_worldbook', book, entries },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        /**
         * @param {string} book
         * @param {Record<string, unknown>[]} entries
         */
        async createOrReplaceWorldbook(book, entries) {
            if (!Array.isArray(entries)) {
                throw new TypeError('replaceWorldbook requires an array of worldbook entries');
            }
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'create_or_replace_worldbook', book, entries },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        /** @param {string} book */
        async deleteWorldbook(book) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'delete_worldbook', book },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        /**
         * @param {string} book
         * @param {Record<string, unknown>} [filter]
         */
        async getWorldbook(book, filter) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_lorebook_entries', book, filter: filter ?? null },
            });
        },
        /**
         * @param {string} book
         * @param {Record<string, unknown>[]} entries
         */
        async replaceWorldbook(book, entries) {
            if (!Array.isArray(entries)) {
                throw new TypeError('replaceWorldbook requires an array of worldbook entries');
            }
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'replace_worldbook', book, entries },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        /**
         * @param {string} book
         * @param {Record<string, unknown>} [filter]
         */
        async getLorebookEntries(book, filter) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_lorebook_entries', book, filter: filter ?? null },
            });
        },
        /**
         * @param {string} book
         * @param {Record<string, unknown>[]} entries
         */
        async setLorebookEntries(book, entries) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'set_lorebook_entries', book, entries },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        /**
         * @param {string} book
         * @param {Record<string, unknown>[]} entries
         */
        async createLorebookEntries(book, entries) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'create_lorebook_entries', book, entries },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        /**
         * @param {string} book
         * @param {Record<string, unknown>[]} entries
         */
        async createWorldbookEntries(book, entries) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'create_lorebook_entries', book, entries },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        /**
         * @param {string} book
         * @param {number[]} uids
         */
        async deleteLorebookEntries(book, uids) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'delete_lorebook_entries', book, uids },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        /**
         * @param {string} book
         * @param {number[]} uids
         */
        async deleteWorldbookEntries(book, uids) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'delete_lorebook_entries', book, uids },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        /**
         * @param {TauriTavernHelperChatContext} chatContext
         * @param {string | null} [presetName]
         */
        async getPreset(chatContext, presetName) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_preset', context: chatContext ?? {}, presetName: presetName ?? null },
            });
        },
        /**
         * @param {TauriTavernHelperChatContext} chatContext
         * @param {Record<string, unknown>} preset
         * @param {string | null} [presetName]
         */
        async replacePreset(chatContext, preset, presetName) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'replace_preset', context: chatContext ?? {}, preset, presetName: presetName ?? null },
            });
        },
        /**
         * @param {TauriTavernHelperChatContext} chatContext
         * @param {string | null} [characterName]
         */
        async getCharacter(chatContext, characterName) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_character', context: chatContext ?? {}, characterName: characterName ?? null },
            });
        },
        /**
         * @param {TauriTavernHelperChatContext} chatContext
         * @param {Record<string, unknown>} character
         * @param {string | null} [characterName]
         */
        async replaceCharacter(chatContext, character, characterName) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'replace_character', context: chatContext ?? {}, character, characterName: characterName ?? null },
            });
        },
        /** @param {TauriTavernHelperChatContext} chatContext */
        async listActiveScripts(chatContext) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'list_active_scripts', context: chatContext ?? {} },
            });
        },
        listScopeScripts,
        /** @param {TauriTavernScriptRecord} script */
        async upsertScript(script) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'upsert_script', script },
            });
            const scope = /** @type {TauriTavernScriptScopeKind} */ (res?.scopeKind ?? script?.scopeKind ?? 'global');
            emitScriptScopeChanged({ scope, ownerId: String(res?.ownerId ?? script?.ownerId ?? '') });
            return res;
        },
        replaceScopeScripts,
        /**
         * @param {{ scope: TauriTavernScriptScopeKind; ownerId?: string; id: string } | TauriTavernScriptScopeKind} keyOrScope
         * @param {string} [ownerId]
         * @param {string} [id]
         */
        async deleteScript(keyOrScope, ownerId, id) {
            const key = normalizeCompositeScriptKey('deleteScript', keyOrScope, ownerId, id);
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'delete_script', scope: key.scope, ownerId: key.ownerId, id: key.id },
            });
            emitScriptScopeChanged({ scope: key.scope, ownerId: key.ownerId });
            return res;
        },
        /**
         * @param {{ scope: TauriTavernScriptScopeKind; ownerId?: string; id: string; expectedSha256?: string; locale?: string } | TauriTavernScriptScopeKind} keyOrScope
         * @param {string} [ownerIdOrSha]
         * @param {string} [id]
         * @param {string} [expectedSha256]
         */
        async approveScript(keyOrScope, ownerIdOrSha, id, expectedSha256) {
            const key = normalizeCompositeScriptKey('approveScript', keyOrScope, ownerIdOrSha, id);
            const sha = keyOrScope && typeof keyOrScope === 'object'
                ? String(keyOrScope.expectedSha256 ?? ownerIdOrSha ?? '')
                : String(expectedSha256 ?? '');
            const explicitLocale = keyOrScope && typeof keyOrScope === 'object' && typeof keyOrScope.locale === 'string' ? keyOrScope.locale.trim() : '';
            const stLocale = /** @type {any} */ (globalThis).SillyTavern?.getContext?.()?.getCurrentLocale?.();
            const locale = explicitLocale || String((typeof stLocale === 'string' && stLocale.trim()) || globalThis.document?.documentElement?.lang?.trim() || globalThis.navigator?.language?.trim() || '').toLowerCase();
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'approve_script', scope: key.scope, ownerId: key.ownerId, id: key.id, expectedSha256: sha, locale },
            });
            emitScriptScopeChanged({ scope: key.scope, ownerId: key.ownerId });
            return res;
        },
        /**
         * @param {{ scope: TauriTavernScriptScopeKind; ownerId?: string; id: string } | TauriTavernScriptScopeKind} keyOrScope
         * @param {string} [ownerId]
         * @param {string} [id]
         */
        async revokeScriptApproval(keyOrScope, ownerId, id) {
            const key = normalizeCompositeScriptKey('revokeScriptApproval', keyOrScope, ownerId, id);
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'revoke_script_approval', scope: key.scope, ownerId: key.ownerId, id: key.id },
            });
            emitScriptScopeChanged({ scope: key.scope, ownerId: key.ownerId });
            return res;
        },
        /**
         * @param {{ scope: TauriTavernScriptScopeKind; ownerId?: string; id: string; buttons?: TauriTavernScriptButton[] } | TauriTavernScriptScopeKind} keyOrScope
         * @param {string | TauriTavernScriptButton[]} [ownerIdOrButtons]
         * @param {string} [id]
         * @param {TauriTavernScriptButton[]} [buttons]
         */
        async updateScriptButtons(keyOrScope, ownerIdOrButtons, id, buttons) {
            const key = normalizeCompositeScriptKey('updateScriptButtons', keyOrScope, ownerIdOrButtons, id);
            const resolvedButtons = keyOrScope && typeof keyOrScope === 'object'
                ? (Array.isArray(keyOrScope.buttons) ? keyOrScope.buttons : (Array.isArray(ownerIdOrButtons) ? ownerIdOrButtons : []))
                : (Array.isArray(buttons) ? buttons : []);
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'update_script_buttons', scope: key.scope, ownerId: key.ownerId, id: key.id, buttons: resolvedButtons },
            });
        },
        /**
         * @param {{ scope?: TauriTavernScriptScopeKind; ownerId?: string } | TauriTavernHelperChatContext} [target]
         */
        async getScriptTrees(target) {
            const { scope, ownerId } = normalizeScriptScopeTarget(target);
            return listScopeScripts(scope, ownerId);
        },
        /**
         * @param {{ scope?: TauriTavernScriptScopeKind; ownerId?: string; scripts?: TauriTavernScriptRecord[]; trees?: TauriTavernScriptRecord[]; preserveForeignDataExceptScriptId?: string } | TauriTavernHelperChatContext} target
         * @param {TauriTavernScriptRecord[]} [maybeScripts]
         * @param {{ preserveForeignDataExceptScriptId?: string }} [options]
         */
        async replaceScriptTrees(target, maybeScripts, options) {
            const { scope, ownerId } = normalizeScriptScopeTarget(target);
            const raw = target && typeof target === 'object' ? /** @type {Record<string, unknown>} */ (target) : {};
            const candidate = Object.prototype.hasOwnProperty.call(raw, 'scripts')
                ? raw.scripts
                : (Object.prototype.hasOwnProperty.call(raw, 'trees') ? raw.trees : maybeScripts);
            if (!Array.isArray(candidate) || candidate.some((n) => !n || typeof n !== 'object' || Array.isArray(n))) {
                throw new Error('replaceScriptTrees requires an array of script tree nodes');
            }
            const preserveId = typeof options?.preserveForeignDataExceptScriptId === 'string'
                ? options.preserveForeignDataExceptScriptId
                : (typeof raw.preserveForeignDataExceptScriptId === 'string' ? raw.preserveForeignDataExceptScriptId : undefined);
            return replaceScopeScripts(
                scope, ownerId, /** @type {TauriTavernScriptRecord[]} */ (candidate),
                preserveId !== undefined ? { preserveForeignDataExceptScriptId: preserveId } : undefined,
            );
        },
        onScriptScopeChanged,
        emitScriptScopeChanged,
        /**
         * @param {string | null} presetName
         * @param {Record<string, unknown>} preset
         */
        async sanitizePresetForExport(presetName, preset) {
            return safeInvoke('tavern_helper_handle', {
                request: {
                    action: 'sanitize_preset_for_export',
                    presetName: presetName ?? null,
                    preset: preset ?? {},
                },
            });
        },
        /**
         * @param {TauriTavernScriptScopeKind} scope
         * @param {string} [ownerId]
         */
        async exportScopeScripts(scope, ownerId = '') {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'export_scope_scripts', scope, ownerId },
            });
        },
    };
}
