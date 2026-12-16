import { createExternalStore } from '../../../tauri/ui/mount';
import { DEFAULT_AGENT_PROFILE_ID } from '../../../tauritavern/agent/agent-system-settings.js';
import type { AgentSystemTr } from './i18n';
import type { AgentSystemSettings } from './RunTimelineContract';

export type AgentSystemEntrySnapshot = {
    loading: boolean;
    settings: AgentSystemSettings;
    profiles: TauriTavernAgentProfileSummary[];
};

export type AgentSystemEntryControllerDeps = {
    loadSettings: () => Promise<AgentSystemSettings>;
    patchSettings: (current: AgentSystemSettings, patch: Partial<AgentSystemSettings>) => Promise<AgentSystemSettings>;
    subscribeSettings: (listener: (settings: AgentSystemSettings) => void) => () => void;
    listProfiles: () => Promise<TauriTavernAgentProfileSummary[]>;
    subscribeProfilesChanged: (listener: () => void) => () => void;
    notifyError: (error: unknown) => void;
    notifyWarning: (message: string) => void;
    tr: AgentSystemTr;
};

export type AgentSystemEntryController = {
    getSnapshot: () => AgentSystemEntrySnapshot;
    subscribe: (listener: () => void) => () => void;
    init: () => Promise<void>;
    dispose: () => void;
    toggleAgentMode: () => Promise<void>;
    toggleChatInputToggleVisibility: () => Promise<void>;
    setActiveProfile: (profileId: string) => Promise<void>;
};

const DEFAULT_SETTINGS: AgentSystemSettings = {
    agentModeEnabled: false,
    chatInputToggleHidden: false,
    activeProfileId: DEFAULT_AGENT_PROFILE_ID,
    editingProfileId: DEFAULT_AGENT_PROFILE_ID,
    activeTab: 'profiles',
    runTimelineHeightPx: null,
};

/**
 * Mount-local owner of the settings-entry state. The composition root calls
 * init() exactly once as part of startup; React only subscribes to the
 * published snapshot, so StrictMode re-mounts cannot
 * duplicate Host subscriptions or writes.
 */
export function createAgentSystemEntryController(deps: AgentSystemEntryControllerDeps): AgentSystemEntryController {
    const store = createExternalStore<AgentSystemEntrySnapshot>({
        loading: false,
        settings: { ...DEFAULT_SETTINGS },
        profiles: [],
    });
    const { getSnapshot, isDisposed, patch: commit } = store;
    const unsubscribes: Array<() => void> = [];
    let initPromise: Promise<void> | null = null;

    function unsubscribeAll(): void {
        unsubscribes.splice(0).forEach((unsubscribe) => unsubscribe());
    }

    function activeProfileOptions(): TauriTavernAgentProfileSummary[] {
        return getSnapshot().profiles.filter((profile) => profile.directRunnable !== false);
    }

    function reportAndRethrow(error: unknown): never {
        deps.notifyError(error);
        throw error;
    }

    // Subscription callbacks are fire-and-forget; failures stay visible via
    // toastr and surface as unhandled rejections for the dev-log capture.
    function runEventTask(task: () => Promise<void>): void {
        void (async () => {
            try {
                await task();
            } catch (error) {
                deps.notifyError(error);
                queueMicrotask(() => {
                    throw error;
                });
            }
        })();
    }

    async function refreshProfiles(): Promise<void> {
        const profiles = await deps.listProfiles();
        if (isDisposed()) {
            return;
        }
        commit({ profiles });
    }

    async function setActiveProfile(profileId: string): Promise<void> {
        const id = profileId.trim();
        const current = getSnapshot();
        const profile = current.profiles.find((item) => item.id === id);
        if (!profile) {
            throw new Error(deps.tr('agentProfileNotFound', { id }));
        }
        if (profile.directRunnable === false) {
            throw new Error(deps.tr('agentProfileNotDirectRunnable', { id }));
        }
        const settings = await deps.patchSettings(current.settings, { activeProfileId: id });
        if (isDisposed()) {
            return;
        }
        commit({ settings });
    }

    async function ensureActiveProfileSelectable(): Promise<void> {
        const activeId = getSnapshot().settings.activeProfileId || DEFAULT_AGENT_PROFILE_ID;
        if (activeProfileOptions().some((profile) => profile.id === activeId)) {
            return;
        }
        const previousProfileId = activeId;
        await setActiveProfile(DEFAULT_AGENT_PROFILE_ID);
        if (isDisposed()) {
            return;
        }
        if (previousProfileId !== DEFAULT_AGENT_PROFILE_ID) {
            deps.notifyWarning(deps.tr('activeProfileResetToDefault'));
        }
    }

    async function init(): Promise<void> {
        initPromise ??= (async () => {
            commit({ loading: true });
            try {
                const settings = await deps.loadSettings();
                if (isDisposed()) {
                    return;
                }
                commit({ settings });
                await refreshProfiles();
                if (isDisposed()) {
                    return;
                }
                await ensureActiveProfileSelectable();
                if (isDisposed()) {
                    return;
                }
                unsubscribes.push(deps.subscribeSettings((settings) => {
                    if (isDisposed()) {
                        return;
                    }
                    commit({ settings });
                }));
                unsubscribes.push(deps.subscribeProfilesChanged(() => {
                    runEventTask(async () => {
                        await refreshProfiles();
                        if (isDisposed()) {
                            return;
                        }
                        await ensureActiveProfileSelectable();
                    });
                }));
            } catch (error) {
                unsubscribeAll();
                throw error;
            } finally {
                if (!isDisposed()) {
                    commit({ loading: false });
                }
            }
        })();
        return initPromise;
    }

    function dispose(): void {
        if (isDisposed()) {
            return;
        }
        store.dispose();
        unsubscribeAll();
    }

    return {
        getSnapshot,
        subscribe: store.subscribe,
        init,
        dispose,
        async toggleAgentMode() {
            try {
                const current = getSnapshot().settings;
                const settings = await deps.patchSettings(current, {
                    agentModeEnabled: !current.agentModeEnabled,
                });
                if (isDisposed()) {
                    return;
                }
                commit({ settings });
            } catch (error) {
                reportAndRethrow(error);
            }
        },
        async toggleChatInputToggleVisibility() {
            try {
                const current = getSnapshot().settings;
                const settings = await deps.patchSettings(current, {
                    chatInputToggleHidden: !current.chatInputToggleHidden,
                });
                if (isDisposed()) {
                    return;
                }
                commit({ settings });
            } catch (error) {
                reportAndRethrow(error);
            }
        },
        async setActiveProfile(profileId) {
            try {
                await setActiveProfile(profileId);
            } catch (error) {
                reportAndRethrow(error);
            }
        },
    };
}
