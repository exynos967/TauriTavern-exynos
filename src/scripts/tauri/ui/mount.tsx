import { StrictMode, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';

export type MountedAppHandle = {
    unmount: () => void;
};

export function assertMountElement(mount: unknown, message: string): HTMLElement {
    if (!(mount instanceof HTMLElement)) {
        throw new Error(message);
    }
    return mount;
}

export function assertTranslator(
    tr: unknown,
    message: string,
): asserts tr is (key: string) => string {
    if (typeof tr !== 'function') {
        throw new Error(message);
    }
}

export function mountStrictRoot(
    mount: HTMLElement,
    element: ReactNode,
): { root: Root; unmount: () => void } {
    const root = createRoot(mount);
    root.render(<StrictMode>{element}</StrictMode>);
    return {
        root,
        unmount: () => root.unmount(),
    };
}

export type ExternalStore<T> = {
    getSnapshot: () => T;
    setState: (next: T) => void;
    update: (updater: (current: T) => T) => void;
    subscribe: (listener: () => void) => () => void;
};

export function createExternalStore<T>(initial: T): ExternalStore<T> {
    let snapshot = initial;
    const listeners = new Set<() => void>();

    const notify = () => {
        for (const listener of listeners) {
            listener();
        }
    };

    return {
        getSnapshot: () => snapshot,
        setState: (next: T) => {
            if (Object.is(snapshot, next)) {
                return;
            }
            snapshot = next;
            notify();
        },
        update: (updater: (current: T) => T) => {
            const next = updater(snapshot);
            if (Object.is(snapshot, next)) {
                return;
            }
            snapshot = next;
            notify();
        },
        subscribe: (listener: () => void) => {
            listeners.add(listener);
            return () => {
                listeners.delete(listener);
            };
        },
    };
}
