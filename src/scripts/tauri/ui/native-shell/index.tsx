import './native-shell.css';
import { assertMountElement, mountStrictRoot, type MountedAppHandle } from '../mount.tsx';
import { NativeShellApp, type NativeShellAppProps } from './NativeShellApp.tsx';

export type { NativeShellAppProps };
export { NativeShellApp };
export { createNativeShellCommandBus, registerNativeShellAssistantTools } from './commands/shellCommandBus.ts';
export { createNativeRuntimeHost } from './runtime/nativeRuntimeHost.ts';
export { createNativeShellStore } from './store/shellStore.ts';

const mountedRoots = new WeakSet<HTMLElement>();

export function mountNativeShellApp(
    mount: HTMLElement,
    options: NativeShellAppProps = {},
): MountedAppHandle {
    const container = assertMountElement(
        mount,
        'mountNativeShellApp requires an HTMLElement mount container',
    );
    const mounted = mountStrictRoot(container, <NativeShellApp {...options} />);
    mountedRoots.add(container);
    return {
        unmount() {
            mountedRoots.delete(container);
            mounted.unmount();
        },
    };
}

function autoMountNativeShell(): void {
    if (typeof document === 'undefined') return;
    const target = document.getElementById('tt-native-root');
    if (!target || mountedRoots.has(target)) return;
    mountNativeShellApp(target);
}

if (typeof document !== 'undefined') {
    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', autoMountNativeShell, { once: true });
    } else {
        autoMountNativeShell();
    }
}
