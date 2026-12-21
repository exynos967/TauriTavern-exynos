import { createExternalStore } from '../../ui/mount';
import {
    createSettingsDraft,
    type ChatBackupStorageStats,
    type SettingsDraft,
    type SettingsValues,
} from './SettingsContract';

/**
 * Mount-local owner of the unsaved Settings draft and the asynchronously
 * loaded chat backup storage stats. Both the React view (via
 * subscribe/getSnapshot) and the public mount handle (getDraft) read from
 * this store, so `getDraft()` never depends on a committed React render.
 * Every transition produces a new immutable snapshot and notifies listeners
 * synchronously.
 */

export type SettingsSnapshot = {
    draft: SettingsDraft;
    chatBackupStorageStats: ChatBackupStorageStats | null;
};

export type SettingsController = {
    getSnapshot: () => SettingsSnapshot;
    subscribe: (listener: () => void) => () => void;
    getDraft: () => SettingsDraft;
    updateDraft: <K extends keyof SettingsDraft>(field: K, value: SettingsDraft[K]) => void;
    patchChatBackups: (patch: Partial<SettingsDraft['chatBackups']>) => void;
    patchRequestProxy: (patch: Partial<SettingsDraft['requestProxy']>) => void;
    patchDynamicTheme: (patch: Partial<SettingsDraft['dynamicTheme']>) => void;
    setChatBackupStorageStats: (stats: ChatBackupStorageStats | null) => void;
};

export function createSettingsController({
    values,
    chatBackupStorageStats,
}: {
    values: SettingsValues;
    chatBackupStorageStats: ChatBackupStorageStats | null;
}): SettingsController {
    const store = createExternalStore<SettingsSnapshot>({
        draft: createSettingsDraft(values),
        chatBackupStorageStats,
    });
    const { getSnapshot, subscribe, patch: setState } = store;

    /** Returns a fresh nested copy so the popup shell can never mutate the store. */
    function getDraft(): SettingsDraft {
        const { draft } = getSnapshot();
        return {
            ...draft,
            chatBackups: { ...draft.chatBackups },
            requestProxy: { ...draft.requestProxy },
            dynamicTheme: { ...draft.dynamicTheme },
        };
    }

    function updateDraft<K extends keyof SettingsDraft>(field: K, value: SettingsDraft[K]): void {
        setState({ draft: { ...getSnapshot().draft, [field]: value } });
    }

    function patchChatBackups(patch: Partial<SettingsDraft['chatBackups']>): void {
        const { draft } = getSnapshot();
        setState({ draft: { ...draft, chatBackups: { ...draft.chatBackups, ...patch } } });
    }

    function patchRequestProxy(patch: Partial<SettingsDraft['requestProxy']>): void {
        const { draft } = getSnapshot();
        setState({ draft: { ...draft, requestProxy: { ...draft.requestProxy, ...patch } } });
    }

    function patchDynamicTheme(patch: Partial<SettingsDraft['dynamicTheme']>): void {
        const { draft } = getSnapshot();
        setState({ draft: { ...draft, dynamicTheme: { ...draft.dynamicTheme, ...patch } } });
    }

    function setChatBackupStorageStats(stats: ChatBackupStorageStats | null): void {
        setState({ chatBackupStorageStats: stats });
    }

    return {
        getSnapshot,
        subscribe,
        getDraft,
        updateDraft,
        patchChatBackups,
        patchRequestProxy,
        patchDynamicTheme,
        setChatBackupStorageStats,
    };
}
