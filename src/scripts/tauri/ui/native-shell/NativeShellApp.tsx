import { useCallback, useEffect, useMemo, useRef, useSyncExternalStore } from 'react';
import {
    createNativeShellCommandBus,
    type NativeShellAssistantToolsApi,
} from './commands/shellCommandBus.ts';
import { AgentMcpWorkspace } from './components/AgentMcpWorkspace.tsx';
import { ChatWorkspace } from './components/ChatWorkspace.tsx';
import { PresetEjsWorkspace } from './components/PresetEjsWorkspace.tsx';
import { RightInspectorPanel } from './components/RightInspectorPanel.tsx';
import { ScriptManagerWorkspace } from './components/ScriptManagerWorkspace.tsx';
import { SettingsSyncWorkspace } from './components/SettingsSyncWorkspace.tsx';
import { ShellLayout } from './components/ShellLayout.tsx';
import { WorldInfoWorkspace } from './components/WorldInfoWorkspace.tsx';
import { createBridgeAdapter, createNativeShellClient } from './ipc/client.ts';
import { createNativeRuntimeHost } from './runtime/nativeRuntimeHost.ts';
import { createNativeShellStore } from './store/shellStore.ts';
import type { NativeShellClient, NativeShellCommandBus, NativeShellStore } from './types.ts';

export type NativeShellAppProps = {
    client?: NativeShellClient;
    store?: NativeShellStore;
    commandBus?: NativeShellCommandBus;
    autoBootstrap?: boolean;
    toolsApi?: NativeShellAssistantToolsApi | null;
};

export function NativeShellApp({
    client: clientProp,
    store: storeProp,
    commandBus: commandBusProp,
    autoBootstrap = true,
    toolsApi,
}: NativeShellAppProps) {
    const scriptHostRef = useRef<HTMLDivElement | null>(null);

    const client = useMemo(
        () => clientProp ?? storeProp?.client ?? createNativeShellClient(),
        [clientProp, storeProp],
    );

    const store = useMemo(
        () => storeProp ?? createNativeShellStore(client),
        [storeProp, client],
    );

    const commandBus = useMemo(
        () => commandBusProp ?? createNativeShellCommandBus(store),
        [commandBusProp, store],
    );

    const subscribeStore = useCallback(
        (listener: () => void) => store.subscribe(listener),
        [store],
    );

    const getStoreSnapshot = useCallback(
        () => store.getSnapshot(),
        [store],
    );

    const bridge = useMemo(
        () => createBridgeAdapter(client, {
            getState: () => store.getSnapshot(),
            onMutated: (kind) => {
                if (kind === 'chat') void store.applySlashMutations({ mutatedChat: true }).catch(() => {});
                else if (kind === 'variables') void store.applySlashMutations({ mutatedVariables: true }).catch(() => {});
                else if (kind === 'worldinfo') void store.applySlashMutations({ mutatedWorldInfo: true }).catch(() => {});
            },
            runSerializedChatMutation: (action, fn, opts) => store.runSerializedChatMutation(action, fn, opts),
        }),
        [client, store],
    );

    const state = useSyncExternalStore(
        subscribeStore,
        getStoreSnapshot,
        getStoreSnapshot,
    );

    useEffect(() => {
        if (typeof document !== 'undefined') {
            document.documentElement.dataset.ttTheme = state.theme;
        }
    }, [state.theme]);

    useEffect(() => {
        if (autoBootstrap === false) return;
        void store.bootstrap();
    }, [autoBootstrap, store]);

    useEffect(() => {
        const host = createNativeRuntimeHost({
            store,
            client,
            bridge,
            commandBus,
            container: scriptHostRef.current,
            ...(toolsApi !== undefined ? { toolsApi } : {}),
        });
        return () => {
            void host.dispose();
        };
    }, [bridge, client, commandBus, store, toolsApi]);

    const renderWorkspace = () => {
        switch (state.activeView) {
            case 'worldinfo':
                return <WorldInfoWorkspace state={state} store={store} />;
            case 'presets':
                return <PresetEjsWorkspace state={state} store={store} />;
            case 'scripts':
                return <ScriptManagerWorkspace state={state} store={store} />;
            case 'agent':
                return <AgentMcpWorkspace state={state} store={store} />;
            case 'settings':
                return <SettingsSyncWorkspace state={state} store={store} />;
            case 'chat':
            default:
                return <ChatWorkspace state={state} store={store} bridge={bridge} />;
        }
    };

    return (
        <>
            <div ref={scriptHostRef} style={{ display: 'none' }} aria-hidden="true" />
            <ShellLayout
                state={state}
                store={store}
                inspector={
                    <RightInspectorPanel
                        state={state}
                        store={store}
                        commandBus={commandBus}
                    />
                }
            >
                {renderWorkspace()}
            </ShellLayout>
        </>
    );
}
