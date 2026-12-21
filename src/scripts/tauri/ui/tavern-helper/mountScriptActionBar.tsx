import { useSyncExternalStore } from 'react';

import type { ScopedScriptRuntimeSnapshot } from '../../../../tauri/main/services/tavern-helper/scoped-script-runtime.js';
import { isCommandCancelled } from '../../../util/command-error-utils.js';
import { isPlainObject } from '../host.ts';
import {
    assertMountElement,
    createExternalStore,
    mountStrictRoot,
    type ExternalStore,
    type MountedAppHandle,
} from '../mount.tsx';
import { ScriptActionBar } from './ScriptActionBar.tsx';

const SCRIPT_MANAGER_MODULE_URL = '/scripts/tauri/setting/script-manager.js';

async function openDefaultScriptManagerPanel(): Promise<void> {
    const mod: unknown = await import(/* webpackIgnore: true */ SCRIPT_MANAGER_MODULE_URL);
    if (!isPlainObject(mod) || typeof mod.openScriptManagerPanel !== 'function') {
        throw new Error('Script Manager panel module is unavailable');
    }
    const openPanel = mod.openScriptManagerPanel as () => Promise<void>;
    await openPanel();
}

export type MountedScriptActionBarHandle = MountedAppHandle & {
    updateSnapshot: (snapshot: ScopedScriptRuntimeSnapshot) => void;
};

type ScriptActionBarHostProps = {
    store: ExternalStore<ScopedScriptRuntimeSnapshot>;
    runtime: Pick<
        TauriTavernScopedScriptRuntime,
        'triggerButton' | 'approveScript' | 'revokeScriptApproval' | 'clearViolations'
    >;
    onOpenScriptManager: () => void | Promise<void>;
    className?: string;
};

function ScriptActionBarHost({ store, runtime, onOpenScriptManager, className }: ScriptActionBarHostProps) {
    const snapshot = useSyncExternalStore(store.subscribe, store.getSnapshot, store.getSnapshot);
    const handleApproveScript = async (target: TauriTavernScriptKey & { expectedSha256: string }) => {
        try {
            await runtime.approveScript(target);
        } catch (error: unknown) {
            if (isCommandCancelled(error)) {
                return;
            }
            throw error;
        }
    };
    return (
        <ScriptActionBar
            snapshot={snapshot}
            onTriggerButton={(target, buttonName) => runtime.triggerButton(target, buttonName)}
            onApproveScript={handleApproveScript}
            onRevokeScriptApproval={(target) => runtime.revokeScriptApproval(target).then(() => undefined)}
            onDismissViolations={() => runtime.clearViolations()}
            onOpenScriptManager={onOpenScriptManager}
            {...(className ? { className } : {})}
        />
    );
}

/**
 * Mounts the React 19 `<ScriptActionBar />` onto a host DOM element (such as
 * `#tt-script-action-bar-root` inside `#form_sheld`) backed by a lightweight
 * external store so `ScopedScriptRuntime` state updates re-render cleanly.
 */
export function mountScriptActionBar(
    mount: HTMLElement,
    runtime: Pick<
        TauriTavernScopedScriptRuntime,
        'getSnapshot' | 'triggerButton' | 'approveScript' | 'revokeScriptApproval' | 'clearViolations' | 'subscribe'
    >,
    options: { className?: string; onOpenScriptManager?: () => void | Promise<void> } = {},
): MountedScriptActionBarHandle {
    const container = assertMountElement(mount, 'mountScriptActionBar requires an HTMLElement mount container');
    const store = createExternalStore<ScopedScriptRuntimeSnapshot>(runtime.getSnapshot());
    const unsubscribe = typeof runtime.subscribe === 'function'
        ? runtime.subscribe((snapshot) => store.setState(snapshot))
        : () => {};
    const onOpenScriptManager = options.onOpenScriptManager ?? openDefaultScriptManagerPanel;
    const mounted = mountStrictRoot(
        container,
        <ScriptActionBarHost
            store={store}
            runtime={runtime}
            onOpenScriptManager={onOpenScriptManager}
            {...(options.className ? { className: options.className } : {})}
        />,
    );
    return {
        updateSnapshot(snapshot) {
            store.setState(snapshot);
        },
        unmount() {
            unsubscribe();
            store.dispose();
            mounted.unmount();
        },
    };
}
