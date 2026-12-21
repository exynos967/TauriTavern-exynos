// @ts-check

import { TavernHelperSandboxViolationError, deriveCharacterKey, dispatchHostToast, normalizeVariableOptionForIpc, resolveCanonicalScopeKey } from './protocol.js';
import { safeInvokeHostCallback, safeReportSandboxError } from './sandbox-host-helpers.js';

export { deriveCharacterKey };

const SAFE_AUDIO_URL_RE = /^(?:https?:|blob:|data:audio\/)/i;
const VALID_SCRIPT_SCOPES = new Set(['global', 'preset', 'character']);

/** @param {unknown} trees @returns {TauriTavernScriptRecord[]} */
function assertValidScriptTreeNodes(trees) {
    if (!Array.isArray(trees) || trees.some((n) => !n || typeof n !== 'object' || Array.isArray(n))) throw new Error('replaceScriptTrees requires an array of script tree nodes');
    return /** @type {TauriTavernScriptRecord[]} */ (trees);
}

/** @param {unknown} entries @returns {Record<string, unknown>[]} */
function assertValidWorldbookEntries(entries) {
    if (!Array.isArray(entries)) throw new TypeError('replaceWorldbook requires an array of worldbook entries');
    return /** @type {Record<string, unknown>[]} */ (entries);
}

/**
 * Checks whether an explicit host `allowScriptManagementScopes` entry authorizes `(scope, ownerId)`.
 *
 * @param {unknown} allowList
 * @param {TauriTavernScriptScopeKind} scope
 * @param {string} ownerId
 */
function isScopeExplicitlyAllowed(allowList, scope, ownerId) {
    if (!Array.isArray(allowList)) return false;
    for (const entry of allowList) {
        if (typeof entry === 'string') {
            const s = entry.trim();
            if ((s === scope && (scope === 'global' || !ownerId)) || s === `${scope}:${ownerId}`) return true;
        } else if (entry && typeof entry === 'object') {
            const e = /** @type {Record<string, unknown>} */ (entry);
            if (String(e.scope ?? e.scopeKind ?? '').trim().toLowerCase() !== scope) continue;
            if (scope === 'global' || (e.ownerId === undefined && e.owner_id === undefined)) return true;
            const eOwner = String(e.ownerId ?? e.owner_id ?? '').trim();
            if (eOwner === '*' || eOwner === ownerId) return true;
        }
    }
    return false;
}

/**
 * Resolves and authorizes target `{ scope, ownerId }` for `getScriptTrees` / `replaceScriptTrees`
 * strictly from the trusted host mount `context` and optional `allowScriptManagementScopes`.
 *
 * @param {TauriTavernHelperChatContext} context
 * @param {Record<string, any>} [option]
 * @param {unknown} [allowList]
 * @param {string} [operation]
 * @returns {{ scope: TauriTavernScriptScopeKind; ownerId: string }}
 */
function resolveAuthorizedScriptTreeTarget(context, option = {}, allowList = undefined, operation = 'scriptTrees') {
    const ctx = /** @type {Record<string, any>} */ (context || {});
    const opt = option && typeof option === 'object' ? option : {};
    const mountedScopeRaw = typeof ctx.scriptScopeKind === 'string' ? ctx.scriptScopeKind.trim().toLowerCase() : '';
    const isBackgroundScript = Boolean(mountedScopeRaw);
    if (isBackgroundScript && !VALID_SCRIPT_SCOPES.has(mountedScopeRaw)) {
        throw new TavernHelperSandboxViolationError(`Invalid mounted script scope: ${mountedScopeRaw}`, { operation });
    }
    const ownScope = /** @type {TauriTavernScriptScopeKind} */ (isBackgroundScript ? mountedScopeRaw : 'character');
    const ownOwnerId = ownScope === 'global'
        ? ''
        : (isBackgroundScript ? String(ctx.scriptOwnerId ?? '').trim() : deriveCharacterKey(ctx));

    const hasExplicitScope = opt.scope !== undefined || opt.type !== undefined;
    const reqScopeRaw = hasExplicitScope ? String(opt.scope ?? opt.type ?? '').trim().toLowerCase() : ownScope;
    if (!VALID_SCRIPT_SCOPES.has(reqScopeRaw)) {
        throw new TavernHelperSandboxViolationError(`Invalid script tree scope: ${reqScopeRaw}`, { operation });
    }
    const scope = /** @type {TauriTavernScriptScopeKind} */ (reqScopeRaw);
    const hasExplicitOwner = opt.ownerId !== undefined || opt.owner_id !== undefined;
    const ownerId = hasExplicitOwner
        ? String(opt.ownerId ?? opt.owner_id ?? '').trim()
        : (scope === 'global' ? '' : (scope === ownScope ? ownOwnerId : (scope === 'preset' ? String(ctx.presetName ?? '').trim() : deriveCharacterKey(ctx))));

    const missingOwner = scope !== 'global' && !ownerId;
    const isOwnTarget = !missingOwner && scope === ownScope && ownerId === ownOwnerId;
    const allowed = isOwnTarget
        || (!missingOwner && (isScopeExplicitlyAllowed(allowList, scope, ownerId) || isScopeExplicitlyAllowed(ctx.allowScriptManagementScopes, scope, ownerId)));
    if (!allowed) {
        throw new TavernHelperSandboxViolationError(
            `Sandbox is not authorized to manage script trees for scope "${scope}" (owner "${ownerId}")`,
            { operation },
        );
    }
    return { scope, ownerId };
}

/**
 * Strips private `data` from script tree records not owned by the mounted script caller
 * unless the scope/owner is explicitly authorized via `allowScriptManagementScopes`.
 *
 * @param {unknown} records
 * @param {TauriTavernHelperChatContext} context
 * @param {unknown} allowList
 * @param {{ scope: TauriTavernScriptScopeKind; ownerId: string }} [fallbackTarget]
 */
function sanitizeScriptTreeRecordsForCaller(records, context, allowList, fallbackTarget) {
    if (!Array.isArray(records)) return records;
    const ctx = /** @type {Record<string, any>} */ (context || {});
    const ownScope = typeof ctx.scriptScopeKind === 'string' ? ctx.scriptScopeKind.trim().toLowerCase() : '';
    const ownOwner = ownScope === 'global' ? '' : String(ctx.scriptOwnerId ?? '').trim();
    const ownId = typeof ctx.scriptId === 'string' ? ctx.scriptId.trim() : '';
    const hasOwn = Boolean(ownScope && ownId);
    const sanitizeNode = (/** @type {any} */ node) => {
        if (!node || typeof node !== 'object' || Array.isArray(node)) return node;
        const rawScope = String(node.scopeKind ?? node.scope ?? fallbackTarget?.scope ?? '').trim().toLowerCase();
        const nodeScope = VALID_SCRIPT_SCOPES.has(rawScope)
            ? /** @type {TauriTavernScriptScopeKind} */ (rawScope)
            : (fallbackTarget?.scope ?? 'character');
        const nodeOwner = nodeScope === 'global' ? '' : String(node.ownerId ?? node.owner_id ?? fallbackTarget?.ownerId ?? '').trim();
        const nodeId = String(node.id ?? '').trim();
        const isOwn = hasOwn && nodeScope === ownScope && nodeOwner === ownOwner && nodeId === ownId;
        const allowed = isOwn
            || isScopeExplicitlyAllowed(allowList, nodeScope, nodeOwner)
            || isScopeExplicitlyAllowed(ctx.allowScriptManagementScopes, nodeScope, nodeOwner);
        const next = allowed ? { ...node } : { ...node, data: {} };
        if (!allowed && 'data_json' in next) delete next.data_json;
        if (Array.isArray(next.children)) next.children = next.children.map(sanitizeNode);
        return next;
    };
    return records.map(sanitizeNode);
}

/**
 * Authorizes script identity on variable RPC options when `scope === 'script'`
 * and normalizes all options to canonical camelCase-only DTO keys (no Serde duplicate aliases).
 *
 * @param {TauriTavernHelperChatContext} context
 * @param {Record<string, any> | undefined} option
 * @param {unknown} allowList
 * @param {string} operation
 * @returns {Record<string, any> | undefined}
 */
function resolveAuthorizedScriptVariableOption(context, option, allowList, operation) {
    if (!option || typeof option !== 'object') return option;
    const rawScope = String(option.scope ?? option.type ?? '').trim().toLowerCase();
    if (rawScope !== 'script') return normalizeVariableOptionForIpc(option);
    const ctx = /** @type {Record<string, any>} */ (context || {});
    const ownScopeRaw = typeof ctx.scriptScopeKind === 'string' ? ctx.scriptScopeKind.trim().toLowerCase() : '';
    const ownOwnerId = ownScopeRaw === 'global' ? '' : String(ctx.scriptOwnerId ?? '').trim();
    const ownScriptId = typeof ctx.scriptId === 'string' ? ctx.scriptId.trim() : '';
    const isMountedScript = Boolean(ownScopeRaw && ownScriptId && VALID_SCRIPT_SCOPES.has(ownScopeRaw));
    const reqScopeRaw = (option.script_scope_kind !== undefined || option.scriptScopeKind !== undefined)
        ? String(option.scriptScopeKind ?? option.script_scope_kind ?? '').trim().toLowerCase() : ownScopeRaw;
    const reqOwnerId = (option.script_owner_id !== undefined || option.scriptOwnerId !== undefined)
        ? String(option.scriptOwnerId ?? option.script_owner_id ?? '').trim() : (reqScopeRaw === 'global' ? '' : ownOwnerId);
    const reqScriptId = (option.script_id !== undefined || option.scriptId !== undefined)
        ? String(option.scriptId ?? option.script_id ?? '').trim() : ownScriptId;
    if (!reqScopeRaw || !VALID_SCRIPT_SCOPES.has(reqScopeRaw) || !reqScriptId) {
        throw new TavernHelperSandboxViolationError('Sandbox is not authorized to access script variables without a mounted script identity', { operation });
    }
    const targetScope = /** @type {TauriTavernScriptScopeKind} */ (reqScopeRaw);
    const targetOwnerId = targetScope === 'global' ? '' : reqOwnerId;
    if (targetScope !== 'global' && !targetOwnerId) {
        throw new TavernHelperSandboxViolationError(`Sandbox is not authorized to access script variables for scope "${targetScope}" without ownerId`, { operation });
    }
    const isOwn = isMountedScript && targetScope === ownScopeRaw && targetOwnerId === ownOwnerId && reqScriptId === ownScriptId;
    const allowed = isOwn || isScopeExplicitlyAllowed(allowList, targetScope, targetOwnerId) || isScopeExplicitlyAllowed(ctx.allowScriptManagementScopes, targetScope, targetOwnerId);
    if (!allowed) {
        throw new TavernHelperSandboxViolationError(`Sandbox is not authorized to access script variables for (${targetScope}, "${targetOwnerId}", "${reqScriptId}")`, { operation });
    }
    return normalizeVariableOptionForIpc({
        ...option,
        scope: 'script',
        scriptScopeKind: targetScope,
        scriptOwnerId: targetOwnerId,
        scriptId: reqScriptId,
    });
}

/** @param {TauriTavernHelperChatContext} ctx @param {unknown} requested @returns {string} */
function resolveCharacterTarget(ctx, requested) {
    const trimmed = typeof requested === 'string' ? requested.trim() : '';
    return trimmed && trimmed !== 'current' ? trimmed : deriveCharacterKey(ctx);
}

/** @param {unknown} rawRes @param {TauriTavernHelperChatContext} context @param {Record<string, any> | undefined} option */
function formatVariableRpcResult(rawRes, context, option) {
    const res = rawRes && typeof rawRes === 'object' ? /** @type {Record<string, any>} */ (rawRes) : {};
    const variables = res.variables && typeof res.variables === 'object' && !Array.isArray(res.variables) ? res.variables : {};
    const scope = typeof res.scope === 'string' && res.scope ? res.scope : String(option?.type ?? option?.scope ?? 'chat');
    const scopeKey = typeof res.scopeKey === 'string' && res.scopeKey ? res.scopeKey : resolveCanonicalScopeKey(context, option, res);
    /** @type {Record<string, unknown>} */
    const out = { __ttVarResult: true, scope, scopeKey, variables };
    if (typeof res.revision === 'number') out.revision = res.revision;
    if (res.deleteOccurred !== undefined || res.delete_occurred !== undefined) out.deleteOccurred = Boolean(res.deleteOccurred ?? res.delete_occurred);
    if (typeof res.resolvedMessageId === 'number') out.resolvedMessageId = res.resolvedMessageId;
    if (typeof res.resolvedSwipeId === 'number') out.resolvedSwipeId = res.resolvedSwipeId;
    return out;
}

/**
 * Creates the host-side RPC dispatcher for a mounted TavernHelper sandbox instance.
 *
 * @param {{
 *   container?: HTMLElement | undefined;
 *   context?: TauriTavernHelperChatContext | undefined;
 *   getContext?: (() => TauriTavernHelperChatContext) | undefined;
 *   bridge: TauriTavernHelperApi | null;
 *   activeFloorGenerations: Set<string>;
 *   activeAudioClips: Map<string, HTMLAudioElement>;
 *   getHostPort: () => MessagePort | null;
 *   isDisposed: () => boolean;
 *   withSuppressedEcho: (fn: () => void) => void;
 *   pushContextSnapshot: () => Promise<void>;
 *   onToast?: ((req: import('./sandbox-host-controller.js').TavernHelperToastRequest) => unknown) | undefined;
 *   reportError?: ((context: string, error: unknown) => void) | undefined;
 *   onPopup?: ((req: import('./sandbox-host-controller.js').TavernHelperPopupRequest) => Promise<unknown>) | undefined;
 *   onOverlayRequest?: ((req: import('./sandbox-host-controller.js').TavernHelperOverlaySlotRequest) => unknown) | undefined;
 *   onOverlayClose?: (() => unknown) | undefined;
 *   onOverlaySlotChange?: ((req: import('./sandbox-host-controller.js').TavernHelperOverlaySlotRequest) => unknown) | undefined;
 *   onAudio?: ((action: 'play' | 'stop', payload: Record<string, unknown>) => Promise<unknown>) | undefined;
 *   onReplaceScriptButtons?: ((scriptId: string, buttons: Array<Record<string, unknown>>) => Promise<unknown>) | undefined;
 *   onGetScriptTrees?: (() => Promise<unknown>) | undefined;
 *   onReplaceScriptTrees?: ((trees: unknown, options?: { preserveForeignDataExceptScriptId?: string }) => Promise<unknown>) | undefined;
 *   allowScriptManagementScopes?: Array<string | { scope: TauriTavernScriptScopeKind; ownerId?: string }> | undefined;
 *   onSaveChat?: ((context: TauriTavernHelperChatContext) => Promise<void>) | undefined;
 *   onSaveMetadata?: ((context: TauriTavernHelperChatContext) => Promise<void>) | undefined;
 * }} deps
 */
export function createSandboxRpcDispatcher(deps) {
    const {
        context: staticContext = {}, getContext, bridge, activeFloorGenerations, activeAudioClips,
        getHostPort, isDisposed, withSuppressedEcho, pushContextSnapshot, onToast, onPopup,
        onOverlayRequest, onOverlayClose, onOverlaySlotChange, onAudio, onReplaceScriptButtons,
        onGetScriptTrees, onReplaceScriptTrees, allowScriptManagementScopes, onSaveChat, onSaveMetadata,
        reportError = safeReportSandboxError,
    } = deps;

    /** @returns {TauriTavernHelperChatContext} */
    function resolveContext() {
        if (typeof getContext === 'function') {
            const live = getContext();
            if (live && typeof live === 'object') return live;
        }
        return staticContext;
    }

    /**
     * @param {string} method
     * @param {Record<string, any>} params
     * @param {{ deferPostWrite?: (task: Promise<unknown>) => void }} [rpcOptions]
     */
    return async function dispatchRpc(method, params, rpcOptions) {
        const context = resolveContext();
        const syncContextAfterWrite = () => {
            const syncTask = pushContextSnapshot();
            if (typeof rpcOptions?.deferPostWrite === 'function') { rpcOptions.deferPostWrite(syncTask); return undefined; }
            return syncTask;
        };

        if (method === 'toast') { safeInvokeHostCallback('onToast', () => dispatchHostToast(params, onToast), reportError); return { ok: true }; }
        if (method === 'callGenericPopup') {
            if (typeof params.content !== 'string') {
                throw new TavernHelperSandboxViolationError('callGenericPopup only accepts plain text content; DOM nodes are forbidden.', { operation: 'callGenericPopup' });
            }
            if (typeof onPopup === 'function') return onPopup(/** @type {import('./sandbox-host-controller.js').TavernHelperPopupRequest} */ (params));
            if (params.type === 'confirm' || params.type === 2) return Boolean(globalThis.window?.confirm?.(params.content));
            if (params.type === 'input' || params.type === 3) return globalThis.window?.prompt?.(params.content, params.inputValue ?? '') ?? null;
            globalThis.window?.alert?.(params.content);
            return true;
        }
        if (method === 'requestOverlaySlot') {
            if (typeof onOverlayRequest !== 'function' && typeof onOverlaySlotChange !== 'function') throw new Error('Overlay slot is not supported by this host container');
            const rawOpts = params.options && typeof params.options === 'object' ? params.options : {};
            const mode = rawOpts.mode === 'sidebar' || rawOpts.mode === 'fullscreen' || rawOpts.mode === 'floating' ? rawOpts.mode : 'floating';
            const req = /** @type {import('./sandbox-host-controller.js').TavernHelperOverlaySlotRequest} */ ({
                mode,
                ...(typeof rawOpts.title === 'string' ? { title: rawOpts.title } : {}),
                ...(rawOpts.width !== undefined ? { width: rawOpts.width } : {}),
                ...(rawOpts.height !== undefined ? { height: rawOpts.height } : {}),
            });
            if (typeof onOverlayRequest === 'function') { const res = await onOverlayRequest(req); return res === undefined ? { ok: true, mode } : res; }
            await onOverlaySlotChange?.(req);
            return { ok: true, mode };
        }
        if (method === 'closeOverlaySlot') {
            if (typeof onOverlayClose !== 'function' && typeof onOverlaySlotChange !== 'function') throw new Error('Overlay slot is not supported by this host container');
            if (typeof onOverlayClose === 'function') { const res = await onOverlayClose(); return res === undefined ? { ok: true, mode: 'closed' } : res; }
            await onOverlaySlotChange?.({ mode: 'closed' });
            return { ok: true, mode: 'closed' };
        }

        if (method === 'playAudio') {
            const opts = params.options && typeof params.options === 'object' ? params.options : {};
            const url = String(opts.url ?? '').trim();
            if (!SAFE_AUDIO_URL_RE.test(url)) {
                throw new TavernHelperSandboxViolationError(`Blocked unsafe audio URL protocol in sandbox: ${url.slice(0, 48)}`, { operation: 'playAudio' });
            }
            if (typeof onAudio === 'function') return onAudio('play', opts);
            const clipId = `audio_${Date.now()}_${Math.random().toString(16).slice(2, 8)}`;
            if (typeof globalThis.Audio === 'function') {
                const clip = new globalThis.Audio(url);
                if (typeof opts.volume === 'number' && Number.isFinite(opts.volume)) clip.volume = Math.min(1, Math.max(0, opts.volume));
                clip.loop = Boolean(opts.loop);
                activeAudioClips.set(clipId, clip);
                clip.addEventListener('ended', () => activeAudioClips.delete(clipId), { once: true });
                await clip.play().catch(() => {});
            }
            return { id: clipId };
        }

        if (method === 'stopAudio') {
            if (typeof onAudio === 'function') return onAudio('stop', params);
            const id = params.id ? String(params.id) : null;
            if (id) {
                const clip = activeAudioClips.get(id);
                if (clip) { clip.pause(); activeAudioClips.delete(id); }
            } else {
                for (const clip of activeAudioClips.values()) clip.pause();
                activeAudioClips.clear();
            }
            return { stopped: true };
        }

        if (method === 'replaceScriptButtons') {
            const scriptId = String(params.scriptId ?? context.scriptId ?? '');
            const buttons = Array.isArray(params.buttons) ? params.buttons : [];
            if (typeof onReplaceScriptButtons === 'function') {
                return onReplaceScriptButtons(scriptId, buttons);
            }
            const anyCtx = /** @type {Record<string, any>} */ (context);
            const anyBridge = /** @type {Record<string, any> | null} */ (bridge);
            if (anyBridge && typeof anyBridge.updateScriptButtons === 'function' && anyCtx.scriptScopeKind && scriptId) {
                return anyBridge.updateScriptButtons({
                    scope: anyCtx.scriptScopeKind,
                    ownerId: anyCtx.scriptOwnerId ?? '',
                    id: scriptId,
                    buttons,
                });
            }
            if (bridge && typeof bridge.replaceScriptButtons === 'function') {
                return bridge.replaceScriptButtons(scriptId, buttons);
            }
            throw new Error('replaceScriptButtons is not supported by this TavernHelper host');
        }

        if (method === 'getScriptTrees') {
            const target = resolveAuthorizedScriptTreeTarget(context, params.option, allowScriptManagementScopes, 'getScriptTrees');
            let res;
            if (typeof onGetScriptTrees === 'function') res = await onGetScriptTrees();
            else {
                const anyBridge = /** @type {Record<string, any> | null} */ (bridge);
                if (anyBridge && typeof anyBridge.getScriptTrees === 'function') res = await anyBridge.getScriptTrees({ ...context, scope: target.scope, ownerId: target.ownerId });
                else if (bridge && typeof bridge.listScopeScripts === 'function') res = await bridge.listScopeScripts(target.scope, target.ownerId);
                else throw new Error('getScriptTrees is not supported by the TavernHelper bridge');
            }
            return sanitizeScriptTreeRecordsForCaller(res, context, allowScriptManagementScopes, target);
        }

        if (method === 'replaceScriptTrees') {
            const scripts = assertValidScriptTreeNodes(params.trees);
            const target = resolveAuthorizedScriptTreeTarget(context, params.option, allowScriptManagementScopes, 'replaceScriptTrees');
            const ctxRec = /** @type {Record<string, any>} */ (context || {});
            const isExplicitManager = isScopeExplicitlyAllowed(allowScriptManagementScopes, target.scope, target.ownerId)
                || isScopeExplicitlyAllowed(ctxRec.allowScriptManagementScopes, target.scope, target.ownerId);
            const ownScope = typeof ctxRec.scriptScopeKind === 'string' ? ctxRec.scriptScopeKind.trim().toLowerCase() : '';
            const ownOwner = ownScope === 'global' ? '' : String(ctxRec.scriptOwnerId ?? '').trim();
            const ownId = ownScope === target.scope && ownOwner === target.ownerId && typeof ctxRec.scriptId === 'string' ? ctxRec.scriptId.trim() : '';
            const preserveOpt = isExplicitManager ? undefined : { preserveForeignDataExceptScriptId: ownId || '' };
            let res;
            if (typeof onReplaceScriptTrees === 'function') res = await (preserveOpt ? onReplaceScriptTrees(scripts, preserveOpt) : onReplaceScriptTrees(scripts));
            else {
                const anyBridge = /** @type {Record<string, any> | null} */ (bridge);
                if (anyBridge && typeof anyBridge.replaceScriptTrees === 'function') res = await anyBridge.replaceScriptTrees({ ...context, scope: target.scope, ownerId: target.ownerId, scripts, ...(preserveOpt || {}) }, scripts, preserveOpt);
                else if (bridge && typeof bridge.replaceScopeScripts === 'function') res = await (preserveOpt ? bridge.replaceScopeScripts(target.scope, target.ownerId, scripts, preserveOpt) : bridge.replaceScopeScripts(target.scope, target.ownerId, scripts));
                else throw new Error('replaceScriptTrees is not supported by the TavernHelper bridge');
            }
            return sanitizeScriptTreeRecordsForCaller(res, context, allowScriptManagementScopes, target);
        }

        if (!bridge) throw new Error(`TavernHelper host bridge is unavailable for RPC \`${method}\``);

        switch (method) {
            case 'getVariables': {
                const opt = resolveAuthorizedScriptVariableOption(context, params.option, allowScriptManagementScopes, 'getVariables');
                return formatVariableRpcResult(await bridge.getVariables(context, opt), context, opt);
            }
            case 'replaceVariables': {
                const opt = resolveAuthorizedScriptVariableOption(context, params.option, allowScriptManagementScopes, 'replaceVariables');
                return formatVariableRpcResult(await bridge.replaceVariables(context, params.variables ?? {}, opt), context, opt);
            }
            case 'insertOrAssignVariables': {
                const opt = resolveAuthorizedScriptVariableOption(context, params.option, allowScriptManagementScopes, 'insertOrAssignVariables');
                return formatVariableRpcResult(await bridge.insertOrAssignVariables(context, params.variables ?? {}, opt), context, opt);
            }
            case 'insertVariables': {
                const opt = resolveAuthorizedScriptVariableOption(context, params.option, allowScriptManagementScopes, 'insertVariables');
                return formatVariableRpcResult(await (typeof bridge.insertVariables === 'function' ? bridge.insertVariables : bridge.insertOrAssignVariables)(context, params.variables ?? {}, opt), context, opt);
            }
            case 'deleteVariable': {
                const opt = resolveAuthorizedScriptVariableOption(context, params.option, allowScriptManagementScopes, 'deleteVariable');
                return formatVariableRpcResult(await bridge.deleteVariable(context, params.path, opt), context, opt);
            }
            case 'getLorebookNames': return bridge.getLorebookNames();
            case 'getGlobalWorldbookNames': return typeof bridge.getGlobalWorldbookNames === 'function' ? bridge.getGlobalWorldbookNames() : [];
            case 'rebindGlobalWorldbooks':
                if (typeof bridge.rebindGlobalWorldbooks !== 'function') throw new Error('rebindGlobalWorldbooks is unavailable on TavernHelper bridge');
                return bridge.rebindGlobalWorldbooks(params.names ?? []);
            case 'getCharLorebooks': return bridge.getCharLorebooks(resolveCharacterTarget(context, params.options?.name));
            case 'rebindCharWorldbooks':
                if (typeof bridge.rebindCharWorldbooks !== 'function') throw new Error('rebindCharWorldbooks is unavailable on TavernHelper bridge');
                return bridge.rebindCharWorldbooks(resolveCharacterTarget(context, params.characterName), params.primary ?? null, params.additional ?? []);
            case 'getCurrentCharPrimaryLorebook': return bridge.getCurrentCharPrimaryLorebook(deriveCharacterKey(context));
            case 'getChatWorldbookName': return typeof bridge.getChatWorldbookName === 'function' ? bridge.getChatWorldbookName(context) : null;
            case 'rebindChatWorldbook':
                if (typeof bridge.rebindChatWorldbook !== 'function') throw new Error('rebindChatWorldbook is unavailable on TavernHelper bridge');
                return bridge.rebindChatWorldbook(context, params.worldbookName ?? null);
            case 'getOrCreateChatWorldbook':
                if (typeof bridge.getOrCreateChatWorldbook !== 'function') throw new Error('getOrCreateChatWorldbook is unavailable on TavernHelper bridge');
                return bridge.getOrCreateChatWorldbook(context, params.worldbookName ?? null);
            case 'createWorldbook':
                if (typeof bridge.createWorldbook !== 'function') throw new Error('createWorldbook is unavailable on TavernHelper bridge');
                return bridge.createWorldbook(params.book, params.entries ?? []);
            case 'createOrReplaceWorldbook':
                if (typeof bridge.createOrReplaceWorldbook !== 'function') throw new Error('createOrReplaceWorldbook is unavailable on TavernHelper bridge');
                return bridge.createOrReplaceWorldbook(params.book, assertValidWorldbookEntries(params.entries));
            case 'deleteWorldbook':
                if (typeof bridge.deleteWorldbook !== 'function') throw new Error('deleteWorldbook is unavailable on TavernHelper bridge');
                return bridge.deleteWorldbook(params.book);
            case 'replaceWorldbook':
                if (typeof bridge.replaceWorldbook !== 'function') throw new Error('replaceWorldbook is unavailable on TavernHelper bridge');
                return bridge.replaceWorldbook(params.book, assertValidWorldbookEntries(params.entries));
            case 'getLorebookEntries': return bridge.getLorebookEntries(params.book, params.filter ?? undefined);
            case 'setLorebookEntries': return bridge.setLorebookEntries(params.book, params.entries ?? []);
            case 'createLorebookEntries': return bridge.createLorebookEntries(params.book, params.entries ?? []);
            case 'deleteLorebookEntries': return bridge.deleteLorebookEntries(params.book, params.uids ?? []);
            case 'getPreset':
                if (typeof bridge.getPreset !== 'function') throw new Error('getPreset is unavailable on TavernHelper bridge');
                return bridge.getPreset(context, params.presetName);
            case 'replacePreset':
                if (typeof bridge.replacePreset !== 'function') throw new Error('replacePreset is unavailable on TavernHelper bridge');
                return bridge.replacePreset(context, params.preset, params.presetName);
            case 'getCharacter':
                if (typeof bridge.getCharacter !== 'function') throw new Error('getCharacter is unavailable on TavernHelper bridge');
                return bridge.getCharacter(context, resolveCharacterTarget(context, params.characterName) || null);
            case 'replaceCharacter':
                if (typeof bridge.replaceCharacter !== 'function') throw new Error('replaceCharacter is unavailable on TavernHelper bridge');
                return bridge.replaceCharacter(context, params.character, resolveCharacterTarget(context, params.characterName) || null);
            case 'getChatMessages': return bridge.getChatMessages(context, params.range, params.options);
            case 'setChatMessages': { const res = await bridge.setChatMessages(context, params.messages ?? []); const sync = syncContextAfterWrite(); if (sync) await sync; return res; }
            case 'createChatMessages': { const res = await bridge.createChatMessages(context, params.messages ?? []); const sync = syncContextAfterWrite(); if (sync) await sync; return res; }
            case 'deleteChatMessages': { const res = await bridge.deleteChatMessages(context, params.ids ?? []); const sync = syncContextAfterWrite(); if (sync) await sync; return res; }
            case 'getLastMessageId': return bridge.getLastMessageId(context);
            case 'getTavernRegexes': return bridge.getTavernRegexes(context, params.query);
            case 'replaceTavernRegexes': return bridge.replaceTavernRegexes(context, params.scope ?? 'global', params.regexes ?? []);
            case 'formatAsTavernRegexedString': return bridge.formatAsTavernRegexedString(context, params.request);
            case 'eventEmit':
                withSuppressedEcho(() => { bridge.emitEvent(params.type, ...(Array.isArray(params.args) ? params.args : [])); });
                return true;
            case 'generate':
            case 'generateRaw': {
                const cfg = params.config ?? {};
                const genId = typeof cfg.generationId === 'string' ? cfg.generationId : undefined;
                if (genId) activeFloorGenerations.add(genId);
                try {
                    const runner = method === 'generateRaw' ? bridge.generateRaw : bridge.generate;
                    return await runner(context, cfg, (chunk) => {
                        const port = getHostPort();
                        if (!isDisposed() && port) {
                            port.postMessage({ type: 'stream_chunk', generationId: chunk.generationId, token: chunk.token, fullText: chunk.fullText });
                        }
                    });
                } finally {
                    if (genId) activeFloorGenerations.delete(genId);
                }
            }
            case 'stopGenerationById': return bridge.stopGenerationById(params.generationId);
            case 'stopAllGeneration': return bridge.stopAllGeneration();
            case 'substituteParams': return bridge.substituteParams(context, params.text);
            case 'saveChat': {
                if (typeof onSaveChat === 'function') { await onSaveChat(context); return true; }
                if (typeof bridge.saveChat === 'function') { await bridge.saveChat(context); return true; }
                throw new TavernHelperSandboxViolationError('SillyTavern.getContext().saveChat() requires a real host chat persistence handler.', { operation: 'saveChat' });
            }
            case 'saveMetadata': {
                if (typeof onSaveMetadata === 'function') { await onSaveMetadata(context); return true; }
                if (typeof bridge.saveMetadata === 'function') { await bridge.saveMetadata(context); return true; }
                throw new TavernHelperSandboxViolationError('SillyTavern.getContext().saveMetadata() requires a real host metadata persistence handler.', { operation: 'saveMetadata' });
            }
            case 'triggerSlash': {
                const res = await bridge.triggerSlash(context, params.command);
                if (res?.mutatedChat) { const sync = syncContextAfterWrite(); if (sync) await sync; }
                return res;
            }
            default:
                throw new Error(`Unsupported TavernHelper RPC method: ${method}`);
        }
    };
}
