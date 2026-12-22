// @ts-check

import { CHAT_COMMIT_REASON } from '../chat-payload-transport.js';
import {
    createVariableProjectionCommitContext,
    reconcileCommittedVariableProjection,
} from '../../tauri/main/kernel/variable-projection.js';
import {
    advanceSettingsRevisionAfterNativeGlobalWrite,
    mergeGlobalVariablesThreeWay,
} from '../tauri/setting/settings-persistence.js';
import { getScriptRuntime } from './script-runtime.js';

let branchStateProjectionEpoch = 0;

/**
 * @param {any} a
 * @param {any} b
 * @returns {boolean}
 */
export function isSameChatRef(a, b) {
    if (!a || !b) return false;
    return a.kind === b.kind
        && a.characterId === b.characterId
        && a.fileName === b.fileName
        && a.chatId === b.chatId;
}

/**
 * @param {any} meta
 * @returns {string | null}
 */
export function getProjectedChatStateId(meta) {
    const canonical = meta?.extensions?.tauritavern?.projectedStateId;
    if (typeof canonical === 'string' && canonical.trim()) {
        return canonical.trim();
    }
    const legacy = meta?.tauritavern?.projectedStateId;
    return typeof legacy === 'string' && legacy.trim() ? legacy.trim() : null;
}

/**
 * @param {any} meta
 * @param {string | null} stateId
 */
export function setProjectedChatStateId(meta, stateId) {
    if (!meta || typeof meta !== 'object') {
        return;
    }
    if (stateId) {
        meta.extensions ??= {};
        meta.extensions.tauritavern = {
            ...meta.extensions.tauritavern,
            projectedStateId: stateId,
        };
    } else if (meta.extensions?.tauritavern && Object.prototype.hasOwnProperty.call(meta.extensions.tauritavern, 'projectedStateId')) {
        delete meta.extensions.tauritavern.projectedStateId;
        if (Object.keys(meta.extensions.tauritavern).length === 0) {
            delete meta.extensions.tauritavern;
        }
    }
    if (meta.tauritavern && Object.prototype.hasOwnProperty.call(meta.tauritavern, 'projectedStateId')) {
        delete meta.tauritavern.projectedStateId;
        if (Object.keys(meta.tauritavern).length === 0) {
            delete meta.tauritavern;
        }
    }
}

/**
 * @param {{
 *   prevMetaVariables: any;
 *   prevProjectedStateId: string | null;
 *   prevTimedSnake: any;
 *   prevTimedCamel: any;
 * }} snapshot
 */
export function restoreChatMetadataProjectionSnapshot({ prevMetaVariables, prevProjectedStateId, prevTimedSnake, prevTimedCamel }) {
    const chatMetadata = getScriptRuntime().chat_metadata;
    if (prevMetaVariables === undefined) delete chatMetadata.variables;
    else chatMetadata.variables = prevMetaVariables;
    setProjectedChatStateId(chatMetadata, prevProjectedStateId);
    if (prevTimedSnake === undefined) delete chatMetadata.timed_world_info;
    else chatMetadata.timed_world_info = prevTimedSnake;
    if (prevTimedCamel === undefined) delete chatMetadata.timedWorldInfo;
    else chatMetadata.timedWorldInfo = prevTimedCamel;
}

/** @returns {string | null} */
export function safeSnapshotVariablesJson() {
    try {
        return JSON.stringify(getScriptRuntime().chat_metadata?.variables ?? null);
    } catch {
        return null;
    }
}

/** @returns {Record<string, any>} */
export function snapshotGlobalVariablesObject() {
    const raw = getScriptRuntime().extension_settings?.variables?.global;
    if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
        return {};
    }
    try {
        return JSON.parse(JSON.stringify(raw));
    } catch {
        return {};
    }
}

/**
 * @param {any} left
 * @param {any} right
 * @returns {boolean}
 */
function sameJsonSerialized(left, right) {
    if (Object.is(left, right)) return true;
    try {
        return JSON.stringify(left) === JSON.stringify(right);
    } catch {
        return false;
    }
}

/**
 * @param {Record<string, any> | null | undefined} previousCommittedGlobals
 * @param {Record<string, any> | null | undefined} authoritativeGlobals
 * @param {Record<string, any>} [fallbackBase={}]
 */
export function applyReconciledGlobalVariablesUpdate(previousCommittedGlobals, authoritativeGlobals, fallbackBase = {}) {
    if (!authoritativeGlobals || typeof authoritativeGlobals !== 'object' || Array.isArray(authoritativeGlobals)) {
        return;
    }
    const rt = getScriptRuntime();
    const base = previousCommittedGlobals ?? fallbackBase ?? {};
    const liveGlobals = snapshotGlobalVariablesObject();
    const { value: merged, hasLocalDivergence } = mergeGlobalVariablesThreeWay(base, liveGlobals, authoritativeGlobals);
    rt.extension_settings.variables = {
        ...rt.extension_settings.variables,
        global: merged,
    };
    rt.notifyGlobalVariablesMutated();
    if (hasLocalDivergence && !rt.settingsSavePending) {
        rt.saveSettingsDebounced();
    }
}

/**
 * Reconciles a native Rust global-variable write against in-memory `extension_settings.variables.global`
 * and the cached settings revision BEFORE any chat-session-switch early return, because global
 * variables and settings revisions are app-global (not chat-scoped).
 *
 * Only merges into memory once the revision state machine actually advances along a contiguous
 * transition chain, using the exact pre-transition committed baseline and post-chain authoritative
 * globals so:
 * - Uncommitted in-flight JS saves that later 409 are never mistaken for committed baselines.
 * - Out-of-order native writes (`B -> C` arriving before `A -> B`) merge using the latest state `C`
 *   instead of resurrecting stale `B`.
 * - Nested object edits (e.g. `hero.hp` vs `hero.mp`) are merged recursively without losing either key.
 *
 * @param {{
 *   preIpcGlobalEpoch: number;
 *   preIpcGlobalVars: Record<string, any>;
 *   nextGlobalVariables: Record<string, any> | null | undefined;
 *   settingsRevisionTransition: TauriTavernSettingsRevisionTransition | null | undefined;
 * }} params
 */
export function reconcileNativeGlobalVariablesWrite({
    preIpcGlobalEpoch,
    preIpcGlobalVars,
    nextGlobalVariables,
    settingsRevisionTransition,
}) {
    const rt = getScriptRuntime();
    const hasNextGlobals = Boolean(
        nextGlobalVariables && typeof nextGlobalVariables === 'object' && !Array.isArray(nextGlobalVariables),
    );
    if (settingsRevisionTransition) {
        const outcome = advanceSettingsRevisionAfterNativeGlobalWrite(
            settingsRevisionTransition,
            hasNextGlobals ? /** @type {Record<string, any>} */ (nextGlobalVariables) : null,
        );
        if (!outcome.applied) {
            return;
        }
        if (outcome.authoritativeGlobals) {
            applyReconciledGlobalVariablesUpdate(
                outcome.previousCommittedGlobals,
                outcome.authoritativeGlobals,
                preIpcGlobalVars,
            );
        }
        // If an earlier JS save received a 409 before this native callback arrived (reverse race
        // order), any pending/unpersisted settings changes (including non-global edits) must be
        // re-scheduled now that `settingsRevision` has caught up to the native write.
        if (outcome.resolvedPriorConflict && !rt.settingsSavePending) {
            rt.saveSettingsDebounced();
        }
        return outcome;
    }
    if (!hasNextGlobals) {
        return;
    }
    const liveGlobals = snapshotGlobalVariablesObject();
    if (rt.globalVariablesMutationEpoch === preIpcGlobalEpoch && sameJsonSerialized(liveGlobals, preIpcGlobalVars)) {
        rt.extension_settings.variables = {
            ...rt.extension_settings.variables,
            global: structuredClone(nextGlobalVariables),
        };
        rt.notifyGlobalVariablesMutated();
    }
}

if (typeof globalThis === 'object' && globalThis !== null) {
    const g = /** @type {any} */ (globalThis);
    g.__tauritavernSettingsPersistence = {
        ...(g.__tauritavernSettingsPersistence || {}),
        advanceSettingsRevisionAfterNativeGlobalWrite,
        /**
         * @param {TauriTavernSettingsRevisionTransition | null | undefined} transition
         * @param {Record<string, unknown> | null} [reconciledGlobals=null]
         */
        reconcileNativeSettingsWrite(transition, reconciledGlobals = null) {
            const rt = getScriptRuntime();
            return reconcileNativeGlobalVariablesWrite({
                preIpcGlobalEpoch: rt.globalVariablesMutationEpoch,
                preIpcGlobalVars: snapshotGlobalVariablesObject(),
                nextGlobalVariables: reconciledGlobals,
                settingsRevisionTransition: transition,
            });
        },
    };
}

/**
 * @param {any[]} [messages]
 */
export function captureVariableProjectionCommitContext(messages = getScriptRuntime().chat) {
    const rt = getScriptRuntime();
    return createVariableProjectionCommitContext({
        messages,
        sessionEpoch: rt.activeChatSessionEpoch,
        stateMutationEpoch: rt.chatStateMutationEpoch,
        chatRef: rt.tryGetActiveChatRef(),
        chatArray: rt.chat,
        committedVariablesJson: safeSnapshotVariablesJson(),
    });
}

/**
 * Applies a Rust `ChatVariableProjection` returned by `finish_chunked_commit` (domain `chat`) back onto in-memory chat state.
 * Guarded by session epoch, state mutation epoch, live variables snapshot, active tail index/identity/swipe,
 * and `pointerWritten` so stale commits never overwrite newer edits/branches or fabricate pointers, while
 * safely backfilling committed `stateId` pointers (or marking backend realignment) during concurrent edits.
 *
 * @param {import('../../tauri/main/kernel/variable-projection.js').ChatVariableProjectionLike | null | undefined} projection
 * @param {import('../../tauri/main/kernel/variable-projection.js').VariableProjectionCommitContext | null | undefined} commitContext
 */
export function applyCommittedVariableProjection(projection, commitContext) {
    const rt = getScriptRuntime();
    const outcome = reconcileCommittedVariableProjection({
        projection,
        commitContext,
        activeSessionEpoch: rt.activeChatSessionEpoch,
        currentStateMutationEpoch: rt.chatStateMutationEpoch,
        activeChatRef: rt.tryGetActiveChatRef(),
        liveChat: rt.chat,
        chatMetadata: rt.chat_metadata,
        liveVariablesJson: safeSnapshotVariablesJson(),
        setProjectedChatStateId,
        projectTimedWorldInfoToMetadata: rt.projectTimedWorldInfoToMetadata,
    });

    if (outcome.status === 'full') {
        rt.clearPendingBranchStateRealignment();
    } else if (outcome.needsBackendRealignment && outcome.realignmentInfo) {
        rt.pendingBranchStateRealignment = outcome.realignmentInfo;
        rt.bumpChatStateMutationEpoch();
        console.warn(
            `Committed branch state "${outcome.realignmentInfo.committedStateId}" requires backend realignment (${outcome.realignmentInfo.reason})`,
        );
    }

    return outcome;
}

/**
 * Matches Rust `tt_domain::models::chat_state::extract_state_id_from_extra`.
 * @param {any} extra
 * @returns {string | null}
 */
export function extractBranchStateIdFromExtra(extra) {
    const direct = extra?.tauritavern?.stateId;
    if (typeof direct === 'string' && direct.trim()) {
        return direct.trim();
    }
    const agent = extra?.tauritavern?.agent;
    if (!agent || typeof agent !== 'object') {
        return null;
    }
    if (String(agent.persistStateStatus ?? '').trim() === 'not_committed') {
        return null;
    }
    const persist = agent.persistStateId;
    return typeof persist === 'string' && persist.trim() ? persist.trim() : null;
}

/**
 * @param {any[]} [messages]
 * @returns {string | null}
 */
export function resolveActiveBranchStateId(messages = getScriptRuntime().chat) {
    /** @type {any[]} */
    const list = messages;
    for (let i = list.length - 1; i >= 0; i -= 1) {
        /** @type {any} */
        const message = list[i];
        if (!message || typeof message !== 'object') continue;
        const swipeId = Number(message.swipe_id ?? 0);
        const swipeStateId = extractBranchStateIdFromExtra(message.swipe_info?.[swipeId]?.extra);
        if (swipeStateId) {
            return swipeStateId;
        }
        const directStateId = extractBranchStateIdFromExtra(message.extra);
        if (directStateId) {
            return directStateId;
        }
    }
    return null;
}

/**
 * @param {number | null} [swipedMesId=null]
 * @param {{ throwOnError?: boolean }} [options]
 */
export async function syncBranchStateProjectionForActiveSwipe(swipedMesId = null, { throwOnError = false } = {}) {
    const rt = getScriptRuntime();
    if (typeof swipedMesId === 'number' && rt.chat[swipedMesId]) {
        const msg = rt.chat[swipedMesId];
        const swipeId = Number(msg.swipe_id ?? 0);
        const swipeMessageVars = msg.extra?.tauritavern?.messageVars;
        // Never overwrite an existing canonical `msg.variables[swipeId]` slot with legacy extra mirror.
        const hasCanonicalSlot = Array.isArray(msg.variables) && msg.variables[swipeId] !== undefined;
        if (!hasCanonicalSlot && swipeMessageVars && typeof swipeMessageVars === 'object' && !Array.isArray(swipeMessageVars)) {
            msg.variables ??= [];
            msg.variables[swipeId] = structuredClone(swipeMessageVars);
        }
    }

    if (!rt.hostSupportsNativeChatCompiler || rt.isPromptTemplateDelegatedToThirdParty() || !rt.tryGetActiveChatRef()) {
        return;
    }
    const chatApi = window.__TAURITAVERN__?.api?.chat;
    const stateApi = chatApi?.state;
    if (!chatApi?.current?.ref || !chatApi?.current?.handle || !stateApi?.getState || !stateApi?.resolveWorkspaceKey) {
        return;
    }

    const currentProjectedId = getProjectedChatStateId(rt.chat_metadata);
    const targetStateId = resolveActiveBranchStateId(rt.chat);
    const needsBackendRealignment = rt.isPendingBranchStateRealignmentForActiveSession();
    if (!targetStateId) {
        // Switching/deleting back to a branch with no committed state resets stale projected variables & timed effects.
        if (currentProjectedId) {
            branchStateProjectionEpoch += 1;
            rt.chat_metadata.variables = {};
            setProjectedChatStateId(rt.chat_metadata, null);
            rt.projectTimedWorldInfoToMetadata(rt.chat_metadata, null);
            rt.bumpChatStateMutationEpoch();
        }
        rt.clearPendingBranchStateRealignment();
        return;
    }
    if (targetStateId === currentProjectedId && !needsBackendRealignment) {
        return;
    }

    const epoch = ++branchStateProjectionEpoch;
    const sessionGuard = rt.captureChatSessionGuard();
    try {
        const chatRef = sessionGuard.chatRef;
        const stableChatId = await sessionGuard.stableChatIdPromise;
        if (!chatRef || !stableChatId) {
            throw new Error(`Unable to resolve stable chat identity while projecting branch state "${targetStateId}"`);
        }
        if (epoch !== branchStateProjectionEpoch || !rt.isSameActiveChatSession(sessionGuard)) {
            return;
        }
        const workspaceKey = await stateApi.resolveWorkspaceKey(chatRef, String(stableChatId));
        const state = await stateApi.getState(workspaceKey, targetStateId);
        if (epoch !== branchStateProjectionEpoch || !rt.isSameActiveChatSession(sessionGuard)) {
            return;
        }
        if (!state) {
            throw new Error(`Committed branch state "${targetStateId}" not found in workspace "${workspaceKey}"`);
        }
        if (resolveActiveBranchStateId(rt.chat) !== targetStateId) {
            return;
        }

        rt.chat_metadata.variables = structuredClone(state.variables ?? {});
        setProjectedChatStateId(rt.chat_metadata, state.stateId);
        rt.projectTimedWorldInfoToMetadata(rt.chat_metadata, state.sceneWorkingSet?.timedWorldInfo);
        rt.clearPendingBranchStateRealignment();
        rt.bumpChatStateMutationEpoch();
    } catch (error) {
        if (throwOnError) {
            throw error;
        }
        console.warn(`Failed to project branch state "${targetStateId}"`, error);
    }
}

/**
 * @param {any} [chatRef]
 * @param {any} [message=null]
 * @param {any} [chidOverride=undefined]
 */
export function resolveFrozenTurnSpeakerAndPreset(chatRef = getScriptRuntime().tryGetActiveChatRef(), message = null, chidOverride = undefined) {
    const rt = getScriptRuntime();
    /** @param {any} raw */
    const stripPng = (raw) => (typeof raw === 'string' && raw.trim() ? raw.trim().replace(/\.png$/i, '') : null);
    const activeChid = chidOverride ?? rt.this_chid;
    const characters = rt.characters;
    const ch = activeChid !== undefined && activeChid !== null ? characters[activeChid] : null;
    const name2 = rt.name2;
    /** @type {string | null} */
    let activeCharacterId = null;
    /** @type {string | null} */
    let activeCharacterName = null;
    if (rt.selected_group || chatRef?.kind === 'group') {
        activeCharacterId = stripPng(ch?.avatar) ?? stripPng(message?.original_avatar);
        activeCharacterName = (typeof ch?.name === 'string' && ch.name.trim())
            ? ch.name.trim()
            : ((typeof message?.name === 'string' && message.name.trim() && !message.is_user)
                ? message.name.trim()
                : (typeof name2 === 'string' && name2.trim() ? name2.trim() : null));
        if (!activeCharacterId && activeCharacterName && Array.isArray(characters)) {
            const matched = characters.find((/** @type {any} */ c) => c && c.name === activeCharacterName && typeof c.avatar === 'string');
            activeCharacterId = stripPng(matched?.avatar);
        }
    } else {
        activeCharacterId = stripPng(ch?.avatar) ?? (chatRef?.kind === 'character' ? stripPng(chatRef.characterId) : null);
        activeCharacterName = (typeof ch?.name === 'string' && ch.name.trim())
            ? ch.name.trim()
            : (typeof name2 === 'string' && name2.trim() ? name2.trim() : null);
    }
    const oaiSettings = rt.oai_settings;
    const rawPreset = (typeof oaiSettings?.preset_settings_openai === 'string' && oaiSettings.preset_settings_openai.trim())
        ? oaiSettings.preset_settings_openai.trim()
        : (rt.getPresetManager()?.getSelectedPresetName() || '');
    const presetName = typeof rawPreset === 'string' && rawPreset.trim() ? rawPreset.trim() : null;
    return { activeCharacterId, activeCharacterName, presetName };
}

/**
 * @param {any} committedScopes
 */
export function broadcastCommittedScopesToTavernHelper(committedScopes) {
    if (!Array.isArray(committedScopes) || committedScopes.length === 0) return;
    const helperApi = window.__tauritavernTavernHelper ?? window.__TAURITAVERN__?.api?.tavernHelper;
    if (typeof helperApi?.emitMirrorSync !== 'function') return;
    for (const entry of committedScopes) {
        if (!entry || typeof entry !== 'object') continue;
        if (typeof entry.scopeKey !== 'string' || !entry.scopeKey.trim()) continue;
        helperApi.emitMirrorSync(entry);
    }
}

/**
 * Syncs in-memory `selected_world_info` and `world_info_settings.world_info.globalSelect`
 * with the authoritative backend `world_info_settings.world_info.globalSelect` setting so
 * frontend state never diverges after `rebindGlobalWorldbooks` mutations. Preserves an
 * unpersisted local UI selection only during pre-hydration startup (`!settingsReady`) or
 * while a local settings save is pending (`settingsSavePending || settingsSavePromise`),
 * whereas a post-hydration authoritative empty backend list clears local selection to `[]`.
 *
 * @param {{ allowEmptyOverride?: boolean }} [options]
 * @returns {Promise<string[]>}
 */
export async function syncAuthoritativeGlobalWorldbooks({ allowEmptyOverride } = {}) {
    const rt = getScriptRuntime();
    const initialSelected = rt.selected_world_info;
    /** @type {string[]} */
    const fallback = Array.isArray(initialSelected) ? [...initialSelected] : [];
    const helperApi = window.__tauritavernTavernHelper ?? window.__TAURITAVERN__?.api?.tavernHelper;
    if (typeof helperApi?.getGlobalWorldbookNames !== 'function') {
        return fallback;
    }
    try {
        const names = await helperApi.getGlobalWorldbookNames();
        if (!Array.isArray(names)) {
            return fallback;
        }
        /** @type {string[]} */
        const normalized = [];
        for (const raw of names) {
            const trimmed = typeof raw === 'string' ? raw.trim() : '';
            if (trimmed && !normalized.includes(trimmed)) {
                normalized.push(trimmed);
            }
        }
        // Preserve existing UI selection only before settings hydrate or while a local settings save is pending.
        const hasPendingLocalSave = Boolean(rt.settingsSavePending || rt.settingsSavePromise);
        if (normalized.length === 0 && fallback.length > 0 && (allowEmptyOverride === false || !rt.settingsReady || hasPendingLocalSave)) {
            return fallback;
        }
        const selectedWorldInfo = rt.selected_world_info;
        const worldInfo = rt.world_info;
        const settings = rt.settings;
        const unchanged = Array.isArray(selectedWorldInfo)
            && selectedWorldInfo.length === normalized.length
            && selectedWorldInfo.every((item, idx) => item === normalized[idx])
            && (!worldInfo || worldInfo.globalSelect === selectedWorldInfo)
            && (!settings?.world_info_settings?.world_info || settings.world_info_settings.world_info.globalSelect === selectedWorldInfo);
        if (!unchanged && Array.isArray(selectedWorldInfo)) {
            selectedWorldInfo.splice(0, selectedWorldInfo.length, ...normalized);
            if (worldInfo && typeof worldInfo === 'object') {
                worldInfo.globalSelect = selectedWorldInfo;
            }
            if (settings?.world_info_settings && typeof settings.world_info_settings === 'object') {
                if (!settings.world_info_settings.world_info || typeof settings.world_info_settings.world_info !== 'object') {
                    settings.world_info_settings.world_info = worldInfo;
                } else if (settings.world_info_settings.world_info !== worldInfo) {
                    settings.world_info_settings.world_info.globalSelect = selectedWorldInfo;
                }
            }
            const selectEl = document.getElementById('world_info');
            if (selectEl instanceof HTMLSelectElement) {
                for (const option of selectEl.options) {
                    option.selected = normalized.includes(option.textContent?.trim() ?? '')
                        || normalized.includes(option.value);
                }
            }
        }
        return normalized;
    } catch (error) {
        console.warn('[WorldInfo] Failed to sync global worldbooks from backend:', error);
        return fallback;
    }
}

/**
 * @param {number} messageId
 * @param {string | undefined} type
 * @param {Record<string, any>} [options={}]
 * @returns {Promise<boolean>}
 */
export async function applyNativeOutputSideEffects(messageId, type, options = {}) {
    const rt = getScriptRuntime();
    if (!rt.hostSupportsNativeChatCompiler || rt.isPromptTemplateDelegatedToThirdParty() || rt.main_api !== 'openai'
        || !['normal', 'regenerate', 'swipe', 'continue', 'appendFinal', undefined].includes(type)) return false;
    const api = window.__TAURITAVERN__?.api;
    if (!api?.chat?.current?.ref || !api?.chat?.current?.handle || !api.promptTemplate?.applyOutputSideEffects) return false;
    const message = options.capturedMessage ?? rt.chat[messageId];
    if (!message || rt.chat[messageId] !== message) return false;

    const capturedSessionEpoch = typeof options.capturedSessionEpoch === 'number'
        ? options.capturedSessionEpoch
        : rt.activeChatSessionEpoch;
    const capturedTarget = options.capturedChatRef
        ? { chatRef: options.capturedChatRef, stableChatIdPromise: Promise.resolve(options.capturedStableChatId ?? null) }
        : rt.captureActiveChatStableTarget();
    const chatRef = capturedTarget.chatRef;
    const swipeId = typeof options.capturedSwipeId === 'number' ? options.capturedSwipeId : Number(message.swipe_id ?? 0);
    const content = typeof options.capturedContent === 'string' ? options.capturedContent : message.mes;
    const userNameSnapshot = rt.name1;
    const compiledTurnState = options.compiledTurnState ?? null;
    const fallbackSpeaker = resolveFrozenTurnSpeakerAndPreset(chatRef, message, rt.this_chid);

    const stableChatId = await capturedTarget.stableChatIdPromise;
    if (!chatRef || !stableChatId) return false;
    const currentIndexBeforeSave = rt.chat.indexOf(message);
    if (rt.activeChatSessionEpoch !== capturedSessionEpoch
        || !isSameChatRef(rt.tryGetActiveChatRef(), chatRef)
        || currentIndexBeforeSave < 0) {
        return false;
    }

    const matchedCompiled = compiledTurnState
        && !compiledTurnState.consumed
        && compiledTurnState.sessionEpoch === capturedSessionEpoch
        && isSameChatRef(compiledTurnState.chatRef, chatRef)
        && compiledTurnState.stableChatId === String(stableChatId)
        ? compiledTurnState
        : null;
    if (matchedCompiled) {
        matchedCompiled.consumed = true;
    }

    const activeCharacterId = matchedCompiled?.activeCharacterId
        ?? options.capturedActiveCharacterId
        ?? fallbackSpeaker.activeCharacterId
        ?? undefined;
    const activeCharacterName = matchedCompiled?.activeCharacterName
        ?? options.capturedActiveCharacterName
        ?? fallbackSpeaker.activeCharacterName
        ?? undefined;
    const presetName = matchedCompiled?.presetName
        ?? options.capturedPresetName
        ?? fallbackSpeaker.presetName
        ?? undefined;

    // When this turn's native compile produced an explicit effective state (including '' for an
    // explicit empty root), pass it verbatim to Rust so it never falls back to a sibling state.
    const preTurnParentStateId = resolveActiveBranchStateId(rt.chat.slice(0, currentIndexBeforeSave));
    const explicitParentStateParam = matchedCompiled
        ? { parentStateId: matchedCompiled.effectiveStateId }
        : (preTurnParentStateId ? { parentStateId: preTurnParentStateId } : {});

    const isGenerationAborted = () => Boolean(options.abortSignal?.aborted);
    if (isGenerationAborted()) {
        return false;
    }

    // Ensure the target message exists in SQLite and pending settings (global variables) are
    // persisted right before invoking Rust output side effects so persisted globals are never stale.
    if (!options.alreadySaved) {
        if (rt.activeChatSessionEpoch !== capturedSessionEpoch
            || !isSameChatRef(rt.tryGetActiveChatRef(), chatRef)
            || rt.chat.indexOf(message) < 0
            || isGenerationAborted()) {
            return false;
        }
        await rt.saveChatConditional(CHAT_COMMIT_REASON.GENERATION_CHECKPOINT);
    }

    if (isGenerationAborted()) {
        return Boolean(!options.alreadySaved);
    }

    const settingsSaved = await rt.flushPendingSettingsSave(rt.flushPendingWorldInfoSettings());
    if (settingsSaved === false) {
        throw new Error('Failed to persist pending settings before applying native output side effects');
    }

    const activeBooksSnapshot = await syncAuthoritativeGlobalWorldbooks();
    const liveMessageIndex = rt.chat.indexOf(message);
    if (isGenerationAborted()
        || rt.activeChatSessionEpoch !== capturedSessionEpoch
        || !isSameChatRef(rt.tryGetActiveChatRef(), chatRef)
        || liveMessageIndex < 0) {
        return Boolean(!options.alreadySaved);
    }

    const preIpcMutationEpoch = rt.chatStateMutationEpoch;
    const preIpcVariablesJson = safeSnapshotVariablesJson();
    const preIpcGlobalEpoch = rt.globalVariablesMutationEpoch;
    const preIpcGlobalVarsSnapshot = snapshotGlobalVariablesObject();

    const result = await api.promptTemplate.applyOutputSideEffects(/** @type {any} */ ({
        characterName: chatRef.kind === 'character' ? chatRef.characterId : undefined,
        activeCharacterId,
        activeCharacterName,
        chatFile: chatRef.kind === 'character' ? chatRef.fileName : undefined,
        groupId: chatRef.kind === 'group' ? chatRef.chatId : undefined,
        stableChatId, messageIndex: liveMessageIndex, swipeId, content, userName: userNameSnapshot,
        presetName,
        activeWorldBooks: activeBooksSnapshot, ...explicitParentStateParam,
    }));
    if (result?.settingsRevisionTransition || (result?.applied && result?.nextGlobalVariables != null)) {
        reconcileNativeGlobalVariablesWrite({
            preIpcGlobalEpoch,
            preIpcGlobalVars: preIpcGlobalVarsSnapshot,
            nextGlobalVariables: result.nextGlobalVariables,
            settingsRevisionTransition: result.settingsRevisionTransition,
        });
    }
    if (Array.isArray(result?.committedScopes)) {
        broadcastCommittedScopesToTavernHelper(result.committedScopes);
    }

    // Re-verify chat/session/message identity after IPC before mutating live in-memory state.
    const liveIdxAfterIpc = rt.chat.indexOf(message);
    if (rt.activeChatSessionEpoch !== capturedSessionEpoch
        || !isSameChatRef(rt.tryGetActiveChatRef(), chatRef)
        || liveIdxAfterIpc < 0) {
        return true;
    }

    const swipeStillActive = Number(message.swipe_id ?? 0) === swipeId;
    if (result?.stateId) {
        if (swipeStillActive) {
            message.extra ??= {};
            message.extra.tauritavern = { ...message.extra.tauritavern, stateId: result.stateId };
        }
        if (message.swipe_info?.[swipeId]) {
            message.swipe_info[swipeId].extra ??= {};
            message.swipe_info[swipeId].extra.tauritavern = {
                ...message.swipe_info[swipeId].extra.tauritavern,
                stateId: result.stateId,
            };
        }
    }
    if (result?.applied) {
        if (result.nextMessageVars && typeof result.nextMessageVars === 'object' && !Array.isArray(result.nextMessageVars)) {
            message.variables ??= [];
            message.variables[swipeId] = structuredClone(result.nextMessageVars);
            if (swipeStillActive) {
                message.extra ??= {};
                message.extra.tauritavern = { ...message.extra.tauritavern, messageVars: structuredClone(result.nextMessageVars) };
            }
            if (message.swipe_info?.[swipeId]) {
                message.swipe_info[swipeId].extra ??= {};
                message.swipe_info[swipeId].extra.tauritavern = {
                    ...message.swipe_info[swipeId].extra.tauritavern,
                    messageVars: structuredClone(result.nextMessageVars),
                };
            }
        }
    }

    // Strictly align with Rust `bind_chat_state`: only project onto chat-level metadata when this
    // target is STILL the last message of the chat with its swipe active AND no newer local variable
    // edit happened while the IPC was in flight.
    const isTailMessage = liveIdxAfterIpc === rt.chat.length - 1;
    const localVarsUnchangedDuringIpc = rt.chatStateMutationEpoch === preIpcMutationEpoch
        && (preIpcVariablesJson === null || safeSnapshotVariablesJson() === preIpcVariablesJson);
    const canProjectChatHeader = Boolean(result?.stateId)
        && isTailMessage
        && swipeStillActive
        && resolveActiveBranchStateId(rt.chat) === result.stateId
        && localVarsUnchangedDuringIpc;
    if (canProjectChatHeader) {
        setProjectedChatStateId(rt.chat_metadata, result.stateId ?? null);
        if (result?.applied) {
            rt.chat_metadata.variables = structuredClone(result.nextVariables);
        }
        rt.bumpChatStateMutationEpoch();
    } else if (result?.stateId || result?.applied) {
        rt.bumpChatStateMutationEpoch();
    }
    return true;
}
