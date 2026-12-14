export type ExternalStore<T extends Record<string, unknown>> = {
    getSnapshot: () => T;
    subscribe: (listener: () => void) => () => void;
    commit: (patch: Partial<T>) => void;
    isDisposed: () => boolean;
    dispose: () => void;
};

export function createExternalStore<T extends Record<string, unknown>>(initial: T): ExternalStore<T> {
    let snapshot = initial;
    const listeners = new Set<() => void>();
    let disposed = false;

    return {
        getSnapshot: () => snapshot,
        subscribe(listener) {
            listeners.add(listener);
            return () => {
                listeners.delete(listener);
            };
        },
        commit(patch) {
            if (disposed) {
                return;
            }
            snapshot = { ...snapshot, ...patch };
            for (const listener of listeners) {
                listener();
            }
        },
        isDisposed: () => disposed,
        dispose() {
            if (disposed) {
                return;
            }
            disposed = true;
            listeners.clear();
        },
    };
}
