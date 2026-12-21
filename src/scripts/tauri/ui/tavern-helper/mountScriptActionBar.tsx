import { useSyncExternalStore } from 'react';

import type { ScopedScriptRuntimeSnapshot } from '../../../../tauri/main/services/tavern-helper/scoped-script-runtime.js';
import {
    assertMountElement,
    createExternalStore,
    mountStrictRoot,
    type ExternalStore,
    type MountedAppHandle,
} from '../mount.tsx';
import { ScriptActionBar } from './ScriptActionBar.tsx';

export type MountedScriptActionBarHandle = MountedAppHandle & {
    updateSnapshot: (snapshot: ScopedScriptRuntimeSnapshot) => void;
};

type ScriptActionBarHostProps = {
    store: ExternalStore<ScopedScriptRuntimeSnapshot>;
    runtime: Pick<
        TauriTavernScopedScriptRuntime,
        'triggerButton' | 'approveScript' | 'revokeScriptApproval' | 'clearViolations'
    >;
    className?: string;
};

function ScriptActionBarHost({ store, runtime, className }: ScriptActionBarHostProps) {
    const snapshot = useSyncExternalStore(store.subscribe, store.getSnapshot, store.getSnapshot);
    return (
        <ScriptActionBar
            snapshot={snapshot}
            onTriggerButton={(target, buttonName) => runtime.triggerButton(target, buttonName)}
            onApproveScript={(target) => runtime.approveScript(target).then(() => undefined)}
            onRevokeScriptApproval={(target) => runtime.revokeScriptApproval(target).then(() => undefined)}
            onDismissViolations={() => runtime.clearViolations()}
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
    options: { className?: string } = {},
): MountedScriptActionBarHandle {
    const container = assertMountElement(mount, 'mountScriptActionBar requires an HTMLElement mount container');
    const store = createExternalStore<ScopedScriptRuntimeSnapshot>(runtime.getSnapshot());
    const unsubscribe = typeof runtime.subscribe === 'function'
        ? runtime.subscribe((snapshot) => store.setState(snapshot))
        : () => {};
    const mounted = mountStrictRoot(
        container,
        <ScriptActionBarHost
            store={store}
            runtime={runtime}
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
