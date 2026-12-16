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
    patch: [T] extends [object] ? (partial: Partial<T>) => void : never;
    subscribe: (listener: () => void) => () => void;
    isDisposed: () => boolean;
    dispose: () => void;
};

export function createExternalStore<T>(initial: T): ExternalStore<T> {
    let snapshot = initial;
    let disposed = false;
    const listeners = new Set<() => void>();

    const notify = () => {
        for (const listener of listeners) {
            listener();
        }
    };

    const patch = (partial: Partial<T>) => {
        if (disposed) {
            return;
        }
        if (typeof snapshot !== 'object' || snapshot === null) {
            throw new TypeError('ExternalStore.patch requires an object snapshot');
        }
        snapshot = Object.assign({}, snapshot, partial);
        notify();
    };

    return {
        getSnapshot: () => snapshot,
        setState: (next: T) => {
            if (disposed || Object.is(snapshot, next)) {
                return;
            }
            snapshot = next;
            notify();
        },
        update: (updater: (current: T) => T) => {
            if (disposed) {
                return;
            }
            const next = updater(snapshot);
            if (Object.is(snapshot, next)) {
                return;
            }
            snapshot = next;
            notify();
        },
        patch: patch as ExternalStore<T>['patch'],
        subscribe: (listener: () => void) => {
            listeners.add(listener);
            return () => {
                listeners.delete(listener);
            };
        },
        isDisposed: () => disposed,
        dispose: () => {
            if (disposed) {
                return;
            }
            disposed = true;
            listeners.clear();
        },
    };
}
