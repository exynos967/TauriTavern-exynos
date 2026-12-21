import { createAgentToolsApi } from '../../../../../tauri/main/api/agent-tools.js';
import { createScopedScriptRuntime } from '../../../../../tauri/main/services/tavern-helper/scoped-script-runtime.js';
import { invoke as rawBridgeInvoke } from '../../../../../tauri-bridge.js';
import {
    registerNativeShellAssistantTools,
    type NativeShellAssistantToolsApi,
    type RegisteredAssistantToolsHandle,
} from '../commands/shellCommandBus.ts';
import type {
    NativeRuntimeHostStatus, NativeScriptItem, NativeShellClient, NativeShellCommandBus,
    NativeShellMode, NativeShellState, NativeShellStore, ScopedScriptViolation,
} from '../types.ts';
import { buildCanonicalSandboxMirror } from './sandboxMirror.ts';

export type { NativeRuntimeHostStatus };

export type NativeRuntimeHostOptions = {
    store: NativeShellStore;
    client: NativeShellClient;
    bridge: TauriTavernHelperApi;
    commandBus: NativeShellCommandBus;
    container: HTMLElement | null;
    toolsApi?: NativeShellAssistantToolsApi | null;
    enableScopedScripts?: boolean;
    extensionId?: string;
    onViolation?: (violation: ScopedScriptViolation) => void;
    onStatusChange?: (status: NativeRuntimeHostStatus) => void;
};

export type NativeRuntimeHostHandle = {
    readonly scopedRuntime: TauriTavernScopedScriptRuntime | null;
    getStatus(): NativeRuntimeHostStatus;
    ready(): Promise<NativeRuntimeHostStatus>;
    dispose(): Promise<void>;
};

type BridgeInvokeFn = (command: string, args?: Record<string, unknown>) => Promise<unknown>;

const bridgeInvoke = rawBridgeInvoke as unknown as BridgeInvokeFn;
const extensionLifecycleQueues = new Map<string, Promise<void>>();
const stripPng = (avatar: string): string => avatar.replace(/\.png$/iu, '');
const isRecord = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);
const toErrorMessage = (err: unknown): string => (err instanceof Error ? err.message : String(err));

function enqueueExtensionLifecycle(extensionId: string, task: () => Promise<void>): Promise<void> {
    const previous = extensionLifecycleQueues.get(extensionId) ?? Promise.resolve();
    const run = previous.catch(() => undefined).then(task);
    const settled = run.then(() => undefined, () => undefined);
    extensionLifecycleQueues.set(extensionId, settled);
    void settled.finally(() => {
        if (extensionLifecycleQueues.get(extensionId) === settled) {
            extensionLifecycleQueues.delete(extensionId);
        }
    });
    return run;
}

function toScriptRecord(item: NativeScriptItem): TauriTavernScriptRecord {
    return {
        id: item.id, scopeKind: item.scopeKind, ownerId: item.ownerId, parentId: null, isFolder: false,
        name: item.name, enabled: item.enabled, effectiveEnabled: item.effectiveEnabled, content: item.content,
        contentSha256: item.contentSha256, approvedSha256: item.approvedSha256, info: item.info,
        buttonEnabled: item.buttonEnabled, buttons: item.buttons.map((b) => ({ name: b.name, visible: b.visible })),
        data: item.data ?? {}, exportWith: { data: true, button: true },
        displayOrder: item.displayOrder ?? 0, updatedAtMs: item.updatedAtMs ?? 0,
    };
}

function buildRuntimeContext(state: NativeShellState, contextEpoch: number): TauriTavernHelperChatContext {
    const avatar = state.selectedCharacterAvatar;
    const stem = avatar ? stripPng(avatar) : '';
    const charObj = avatar ? state.characters.find((c) => c.avatar === avatar) : undefined;
    const lastMsg = state.messages[state.messages.length - 1];
    return {
        ...(stem && state.selectedChatFile ? { chatRef: { kind: 'character' as const, characterId: stem, fileName: state.selectedChatFile } } : {}),
        ...(state.stableChatId ? { stableChatId: state.stableChatId } : {}),
        ...(stem ? { characterId: stem } : {}),
        ...(charObj?.name ? { characterName: charObj.name } : {}),
        ...(state.selectedPresetName ? { presetName: state.selectedPresetName } : {}),
        userName: '调查员',
        ...(lastMsg ? { messageId: lastMsg.messageId, swipeId: lastMsg.swipeId } : {}),
        contextEpoch,
    };
}

type MirrorRefs = Pick<NativeShellState, 'chatVariables' | 'globalVariables' | 'scopedVariables' | 'worldBooks' | 'selectedWorldBook' | 'activeStateId' | 'messages'>;
const captureMirrorRefs = (st: NativeShellState): MirrorRefs => ({
    chatVariables: st.chatVariables, globalVariables: st.globalVariables, scopedVariables: st.scopedVariables,
    worldBooks: st.worldBooks, selectedWorldBook: st.selectedWorldBook, activeStateId: st.activeStateId, messages: st.messages,
});
const hasMirrorRefsChanged = (prev: MirrorRefs | null, st: NativeShellState): boolean => (
    !prev || st.chatVariables !== prev.chatVariables || st.globalVariables !== prev.globalVariables
    || st.scopedVariables !== prev.scopedVariables || st.worldBooks !== prev.worldBooks
    || st.selectedWorldBook !== prev.selectedWorldBook || st.activeStateId !== prev.activeStateId || st.messages !== prev.messages
);

function enhanceRuntimeBridge(bridge: TauriTavernHelperApi, client: NativeShellClient, store: NativeShellStore): TauriTavernHelperApi {
    if (typeof bridge.listScopeScripts === 'function') return bridge;
    return {
        ...bridge,
        listScopeScripts: async (scope, ownerId = '') => {
            const all = await client.listScripts(buildRuntimeContext(store.getSnapshot(), 0));
            const owner = ownerId.trim();
            return all.filter((item) => item.scopeKind === scope && (scope === 'global' || item.ownerId === owner)).map(toScriptRecord);
        },
        approveScript: async (target) => toScriptRecord(await client.approveScript(target)),
        revokeScriptApproval: async (target) => toScriptRecord(await client.revokeScriptApproval(target)),
    };
}

const computeContextSig = (st: NativeShellState): string =>
    JSON.stringify([st.stableChatId ?? '', st.selectedCharacterAvatar ?? '', st.selectedChatFile ?? '', st.selectedPresetName ?? '']);

function isToolsApi(candidate: unknown): candidate is NativeShellAssistantToolsApi {
    return isRecord(candidate) && typeof candidate['register'] === 'function'
        && typeof candidate['setEnabled'] === 'function' && typeof candidate['list'] === 'function';
}

function resolveHostToolsApi(
    injected: NativeShellAssistantToolsApi | null | undefined,
    mode: NativeShellMode,
): NativeShellAssistantToolsApi | null {
    if (injected !== undefined) return injected;
    if (typeof window !== 'undefined') {
        const host: unknown = window.__TAURITAVERN__;
        if (window.__TAURITAVERN__?.api?.agent?.tools) return window.__TAURITAVERN__.api.agent.tools;
        if (isRecord(host) && isRecord(host['agent']) && isToolsApi(host['agent']['tools'])) return host['agent']['tools'];
    }
    if (mode === 'tauri') {
        return createAgentToolsApi({
            safeInvoke: (cmd: string, args?: Record<string, unknown>) =>
                (args === undefined ? bridgeInvoke(cmd) : bridgeInvoke(cmd, args)),
        });
    }
    return null;
}

export function createNativeRuntimeHost(options: NativeRuntimeHostOptions): NativeRuntimeHostHandle {
    const { store, client, bridge, commandBus, container } = options;
    let disposed = false;
    let disposePromise: Promise<void> | null = null;
    let scopedRuntime: TauriTavernScopedScriptRuntime | null = null;
    let toolsHandle: RegisteredAssistantToolsHandle | null = null;
    let unsubStore: () => void = () => {};

    const toolsApi = resolveHostToolsApi(options.toolsApi, client.mode);
    const disposeSemantics: NativeRuntimeHostStatus['disposeSemantics'] =
        typeof toolsApi?.unregister === 'function' ? 'unregistered' : 'disabled';
    const unavailableAvailability: NativeRuntimeHostStatus['toolsAvailability'] =
        toolsApi === null && client.mode === 'preview' ? 'preview_unavailable' : 'unavailable';

    let status: NativeRuntimeHostStatus = {
        scopedRuntimeActive: false,
        assistantToolsRegistered: false,
        registeredToolIds: [],
        assistantToolsError: null,
        toolsAvailability: unavailableAvailability,
        disposeSemantics,
    };

    const getStatus = (): NativeRuntimeHostStatus => ({ ...status, registeredToolIds: status.registeredToolIds.slice() });
    const emitStatus = () => {
        const snapshot = getStatus();
        store.setRuntimeHostStatus(snapshot);
        options.onStatusChange?.(snapshot);
    };
    const reportWarning = (prefix: string, err: unknown) => {
        if (disposed) return;
        store.reportRuntimeWarning(`${prefix}: ${toErrorMessage(err)}`);
    };

    if (container && (options.enableScopedScripts ?? client.mode === 'tauri')) {
        const runtime = createScopedScriptRuntime({
            container,
            bridge: enhanceRuntimeBridge(bridge, client, store),
            onStateChange: (snapshot) => { if (!disposed) store.syncRuntimeSnapshotFromHost(snapshot); },
            ...(options.onViolation ? { onViolation: (v) => { if (!disposed) options.onViolation?.(v); } } : {}),
        });
        scopedRuntime = runtime;
        client.attachScopedScriptRuntime?.(runtime);
        status = { ...status, scopedRuntimeActive: true };

        let contextEpoch = 1;
        let mirrorRevision = 1;
        let lastCtxSig = '';
        let lastMirrorRefs: MirrorRefs | null = null;
        let lastScripts: NativeShellState['scripts'] | null = null;

        const syncFromState = (forceContextSync: boolean) => {
            if (disposed || !scopedRuntime) return;
            const st = store.getSnapshot();
            const ctxSig = computeContextSig(st);
            const ctxChanged = forceContextSync || ctxSig !== lastCtxSig;
            const scriptsChanged = st.scripts !== lastScripts;

            if (ctxChanged) {
                if (!forceContextSync) contextEpoch += 1;
                mirrorRevision += 1;
                lastCtxSig = ctxSig; lastMirrorRefs = captureMirrorRefs(st); lastScripts = st.scripts;
                void scopedRuntime
                    .syncContext(buildRuntimeContext(st, contextEpoch), buildCanonicalSandboxMirror(st, { contextEpoch, revision: mirrorRevision }), { contextEpoch, resetOnSwitch: !forceContextSync })
                    .catch((err: unknown) => reportWarning('Scoped script context sync failed', err));
                return;
            }
            if (hasMirrorRefsChanged(lastMirrorRefs, st)) {
                mirrorRevision += 1;
                lastMirrorRefs = captureMirrorRefs(st);
                scopedRuntime.refreshMirror(buildCanonicalSandboxMirror(st, { contextEpoch, revision: mirrorRevision }), contextEpoch);
            }
            if (scriptsChanged) {
                lastScripts = st.scripts;
                const presetOwner = st.selectedPresetName ?? '';
                const charOwner = st.selectedCharacterAvatar ? stripPng(st.selectedCharacterAvatar) : '';
                void scopedRuntime.reconcileScope('global', '').catch((err: unknown) => reportWarning('Scoped script reconcile failed (global)', err));
                if (presetOwner) void scopedRuntime.reconcileScope('preset', presetOwner).catch((err: unknown) => reportWarning(`Scoped script reconcile failed (preset/${presetOwner})`, err));
                if (charOwner) void scopedRuntime.reconcileScope('character', charOwner).catch((err: unknown) => reportWarning(`Scoped script reconcile failed (character/${charOwner})`, err));
            }
        };

        syncFromState(true);
        unsubStore = store.subscribe(() => syncFromState(false));
    }

    const extensionId = options.extensionId?.trim() || 'native-shell';
    const toolsInitPromise: Promise<void> = toolsApi
        ? enqueueExtensionLifecycle(extensionId, async () => {
            if (disposed) return;
            try {
                const handle = await registerNativeShellAssistantTools(toolsApi, commandBus, { extensionId });
                if (disposed) { await handle.unregister(); return; }
                toolsHandle = handle;
                status = {
                    ...status,
                    assistantToolsRegistered: true,
                    registeredToolIds: handle.registeredIds.slice(),
                    assistantToolsError: null,
                    toolsAvailability: 'registered',
                };
                emitStatus();
            } catch (err: unknown) {
                if (disposed) return;
                status = {
                    ...status,
                    assistantToolsRegistered: false,
                    registeredToolIds: [],
                    assistantToolsError: toErrorMessage(err),
                    toolsAvailability: 'error',
                };
                emitStatus();
            }
        })
        : Promise.resolve();

    emitStatus();

    return {
        get scopedRuntime() { return scopedRuntime; },
        getStatus,
        async ready(): Promise<NativeRuntimeHostStatus> { await toolsInitPromise; return getStatus(); },
        dispose(): Promise<void> {
            if (disposed) return disposePromise ?? Promise.resolve();
            disposed = true;
            unsubStore();
            if (scopedRuntime) { client.attachScopedScriptRuntime?.(null); scopedRuntime.dispose(); scopedRuntime = null; }
            status = {
                ...status,
                scopedRuntimeActive: false,
                assistantToolsRegistered: false,
                registeredToolIds: [],
                toolsAvailability: unavailableAvailability,
            };
            emitStatus();
            disposePromise = toolsApi
                ? enqueueExtensionLifecycle(extensionId, async () => {
                    await toolsInitPromise;
                    if (toolsHandle) { const h = toolsHandle; toolsHandle = null; await h.unregister(); }
                })
                : Promise.resolve();
            return disposePromise;
        },
    };
}
