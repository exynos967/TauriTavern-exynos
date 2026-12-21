import { createExternalStore } from '../../../tauri/ui/mount';
import { DEFAULT_PROFILE_ID } from './constants';
import { errorText, prettyJson } from './host-api';
import { loadAgentSystemProfileRuntime } from './AgentSystemProfileRuntime';
import {
    defaultProfile,
    normalizeProfileForSave,
    profileForEdit,
    type AgentProfileDraft,
} from './profile-model';
import {
    profilePresentationMemoryKey,
    rememberMainAgentPresentation,
    type AgentPresentationMemory,
} from './profile-draft-ops';
import {
    PANEL_TABS,
    PROFILE_TOOL_MATRIX_HIDDEN,
    createInitialPanelSnapshot,
    firstProfileSectionIdForMode,
    preferredProfileEditMode,
    profileSectionsForMode,
    type AgentProfileEditMode,
    type AgentProfileSectionId,
    type AgentSystemPanelControllerDeps,
    type AgentSystemPanelSnapshot,
} from './AgentSystemPanelContract';
import { isProfileRuntimeStateCurrent } from './AgentSystemPanelView';
import {
    createAgentSystemDraftEditor,
    type AgentSystemDraftEditor,
    type AgentSystemDraftEditorContext,
} from './AgentSystemDraftEditor';
import {
    createAgentSystemPanelPersistence,
    type AgentSystemPanelPersistence,
} from './AgentSystemPanelPersistence';
import type { AgentSystemSettings } from './RunTimelineContract';

export type AgentSystemPanelSession = {
    getSnapshot: () => AgentSystemPanelSnapshot;
    subscribe: (listener: () => void) => () => void;
    init: () => Promise<void>;
    dispose: () => void;
    setActiveProfile: (profileId: string) => Promise<void>;
    setTab: (tab: string) => Promise<void>;
    selectProfile: (profileId: string) => Promise<void>;
    setProfileEditMode: (mode: AgentProfileEditMode) => void;
    scrollToProfileSection: (sectionId: AgentProfileSectionId) => void;
};

export type AgentSystemPanelController = AgentSystemPanelSession
    & AgentSystemDraftEditor
    & Omit<AgentSystemPanelPersistence, 'refreshProfiles'>;

/** Mount-local panel state; dispose blocks every late completion and subscription. */
export function createAgentSystemPanelController(deps: AgentSystemPanelControllerDeps): AgentSystemPanelController {
    const store = createExternalStore(createInitialPanelSnapshot());
    const { getSnapshot, isDisposed, patch } = store;
    const unsubscribes: Array<() => void> = [];
    let initPromise: Promise<void> | null = null;
    let lastLoadedProfileJson = prettyJson(defaultProfile());
    let profileSelectionToken = 0;
    let profileSelectionSettingsQueue = Promise.resolve();
    // Remember direct-run presentation while converting profiles to/from SubAgent-only.
    const mainAgentPresentationByProfileId: AgentPresentationMemory = {};

    function unsubscribeAll(): void {
        unsubscribes.splice(0).forEach((unsubscribe) => unsubscribe());
    }

    function reportError(error: unknown): void {
        if (isDisposed()) {
            return;
        }
        const message = errorText(error);
        patch({ error: message });
        deps.notifyError(error);
    }

    async function execute<T>(operation: () => Promise<T>): Promise<T> {
        try {
            return await operation();
        } catch (error) {
            if (getSnapshot().error !== errorText(error)) {
                reportError(error);
            }
            throw error;
        }
    }

    // Subscription callbacks are fire-and-forget; failures stay visible via
    // the inline error + toastr and surface as unhandled rejections for the
    // dev-log capture.
    function runEventTask(task: () => Promise<void>): void {
        void (async () => {
            try {
                await task();
            } catch (error) {
                reportError(error);
                queueMicrotask(() => {
                    throw error;
                });
            }
        })();
    }

    async function saveSettingsPatch(patchValue: Partial<AgentSystemSettings>): Promise<void> {
        const settings = await deps.patchSettings(getSnapshot().settings, patchValue);
        patch({ settings });
    }

    function profileExists(profileId: string): boolean {
        return getSnapshot().profiles.some((profile) => profile.id === profileId);
    }

    function profileIsDirectRunnable(profileId: string): boolean {
        const profile = getSnapshot().profiles.find((item) => item.id === profileId);
        return Boolean(profile && profile.directRunnable !== false);
    }

    function catalogToolIds(): string[] {
        return getSnapshot().toolItems.map((tool) => tool.id);
    }

    function toolIdsForDraft(
        draft: AgentProfileDraft,
        toolItems: readonly TauriTavernAgentToolCatalogItem[],
    ): string[] {
        const available = toolItems
            .map((tool) => tool.id)
            .filter((tool) => !PROFILE_TOOL_MATRIX_HIDDEN.has(tool));
        const selected = Array.isArray(draft.tools?.allow) ? draft.tools.allow : [];
        return [...new Set([
            ...available,
            ...selected.filter((tool) => !PROFILE_TOOL_MATRIX_HIDDEN.has(tool)),
        ])];
    }

    function seedMainAgentPresentation(draft: AgentProfileDraft): void {
        rememberMainAgentPresentation(
            mainAgentPresentationByProfileId,
            profilePresentationMemoryKey(draft.id, getSnapshot().editingProfileId),
            draft.run.presentation || 'foreground',
        );
    }

    function editModeSyncPatch(draft: AgentProfileDraft): Pick<AgentSystemPanelSnapshot, 'profileEditMode' | 'activeProfileSectionId'> {
        const profileEditMode = preferredProfileEditMode(draft);
        return {
            profileEditMode,
            activeProfileSectionId: firstProfileSectionIdForMode(profileEditMode),
        };
    }

    function clearedRuntimeState(): Pick<AgentSystemPanelSnapshot,
        'resolvedAgentSystemPrompt' | 'profilePreviewError' | 'profileHealth' | 'profileDiagnosticError' | 'profileRuntimeStateJson'> {
        return {
            resolvedAgentSystemPrompt: '',
            profilePreviewError: '',
            profileHealth: null,
            profileDiagnosticError: '',
            profileRuntimeStateJson: '',
        };
    }

    function isCurrentProfileSelection(selectionToken: number, profileId: string | null = null): boolean {
        if (selectionToken !== profileSelectionToken) {
            return false;
        }
        return profileId === null || getSnapshot().editingProfileId === profileId;
    }

    async function refreshProfileRuntimeState(profileId: string, selectionToken: number): Promise<void> {
        const runtime = await loadAgentSystemProfileRuntime(deps.getProfilesApi(), profileId);
        if (!isDisposed() && isCurrentProfileSelection(selectionToken, profileId)) patch(runtime);
    }

    async function refreshCurrentProfileRuntimeState(): Promise<void> {
        const current = getSnapshot();
        if (!isProfileRuntimeStateCurrent(current.draft, current.profileRuntimeStateJson)) {
            return;
        }
        const profileId = current.editingProfileId || DEFAULT_PROFILE_ID;
        const selectionToken = profileSelectionToken;
        await refreshProfileRuntimeState(profileId, selectionToken);
    }

    async function refreshToolCatalog(): Promise<void> {
        const result = await deps.listTools({ context: 'chat' });
        if (isDisposed()) {
            return;
        }
        const current = getSnapshot();
        const toolIds = toolIdsForDraft(current.draft, result.tools);
        patch({
            toolItems: result.tools,
            toolCatalogDiagnostics: result.diagnostics,
            toolIds,
            selectedToolId: toolIds.includes(current.selectedToolId) ? current.selectedToolId : (toolIds[0] ?? ''),
        });
    }

    function refreshPresetOptions(): void {
        patch({ presetOptions: deps.listPresetOptions() });
    }

    function refreshModelTargets(): void {
        patch({ modelTargets: deps.listModelTargets() });
    }

    async function loadSupplemental(operation: () => void | Promise<void>): Promise<void> {
        try {
            await operation();
        } catch (error) {
            reportError(error);
        }
    }

    async function normalizeProfileSelections(): Promise<void> {
        const { settings } = getSnapshot();
        const activeProfileId = (settings.activeProfileId || DEFAULT_PROFILE_ID).trim() || DEFAULT_PROFILE_ID;
        const editingProfileId = (settings.editingProfileId || activeProfileId).trim() || activeProfileId;
        const patchValue: Partial<AgentSystemSettings> = {};
        const activeProfileNeedsReset = !profileIsDirectRunnable(activeProfileId);
        if (activeProfileNeedsReset) {
            patchValue.activeProfileId = DEFAULT_PROFILE_ID;
        }
        if (!profileExists(editingProfileId)) {
            patchValue.editingProfileId = DEFAULT_PROFILE_ID;
        }
        if (Object.keys(patchValue).length > 0) {
            await saveSettingsPatch(patchValue);
        }
        if (activeProfileNeedsReset && activeProfileId !== DEFAULT_PROFILE_ID) {
            deps.notifyWarning(deps.tr('activeProfileResetToDefault'));
        }
    }

    async function selectProfile(profileId: string, options: { persistEditing?: boolean } = {}): Promise<void> {
        const id = profileId || DEFAULT_PROFILE_ID;
        const selectionToken = ++profileSelectionToken;
        const result = await deps.getProfilesApi().load({ profileId: id });
        if (isDisposed() || !isCurrentProfileSelection(selectionToken)) {
            return;
        }
        if (!result?.profile) {
            throw new Error(deps.tr('agentProfileNotFound', { id }));
        }
        const loadedJson = prettyJson(normalizeProfileForSave(result.profile));
        const draft = profileForEdit(result.profile);
        seedMainAgentPresentation(draft);
        if (options.persistEditing !== false) {
            const persist: Promise<void> = profileSelectionSettingsQueue.then(async () => {
                if (isDisposed() || !isCurrentProfileSelection(selectionToken)) {
                    return;
                }
                await saveSettingsPatch({ editingProfileId: id });
            });
            profileSelectionSettingsQueue = persist.then<void, void>(() => undefined, () => undefined);
            await persist;
            if (isDisposed() || !isCurrentProfileSelection(selectionToken)) {
                return;
            }
        }
        lastLoadedProfileJson = loadedJson;
        patch({
            editingProfileId: id,
            externalProfileChangePending: false,
            draft,
            toolIds: toolIdsForDraft(draft, getSnapshot().toolItems),
            ...editModeSyncPatch(draft),
            draftJson: prettyJson(normalizeProfileForSave(draft)),
            ...clearedRuntimeState(),
            profileRuntimeStateJson: loadedJson,
        });
        void refreshProfileRuntimeState(id, selectionToken);
    }

    function currentProfileDraftHasUnsavedChanges(): boolean {
        return prettyJson(normalizeProfileForSave(getSnapshot().draft)) !== lastLoadedProfileJson;
    }

    async function handleProfilesChanged(): Promise<void> {
        const current = getSnapshot();
        if (!current.initialized || current.saving) {
            return;
        }
        await persistence.refreshProfiles({ repairListIssues: false });
        if (isDisposed()) {
            return;
        }
        const profileId = getSnapshot().editingProfileId || DEFAULT_PROFILE_ID;
        const result = await deps.getProfilesApi().load({ profileId });
        if (isDisposed()) {
            return;
        }
        const loadedProfileJson = result?.profile
            ? prettyJson(normalizeProfileForSave(result.profile))
            : null;
        if (currentProfileDraftHasUnsavedChanges()) {
            if (lastLoadedProfileJson && loadedProfileJson !== lastLoadedProfileJson) {
                if (!getSnapshot().externalProfileChangePending) {
                    deps.notifyWarning(deps.tr('agentProfileExternalChangePending'));
                }
                patch({ externalProfileChangePending: true });
            }
            return;
        }
        if (!result?.profile) {
            await selectProfile(DEFAULT_PROFILE_ID, { persistEditing: false });
            return;
        }
        await selectProfile(profileId, { persistEditing: false });
    }

    async function handleModelTargetsChanged(): Promise<void> {
        if (!getSnapshot().initialized) {
            return;
        }
        refreshModelTargets();
        if (isDisposed() || getSnapshot().saving) {
            return;
        }
        await refreshCurrentProfileRuntimeState();
    }

    async function handleLlmConnectionsChanged(): Promise<void> {
        const current = getSnapshot();
        if (!current.initialized || current.saving) {
            return;
        }
        await refreshCurrentProfileRuntimeState();
    }

    const persistence = createAgentSystemPanelPersistence({
        deps,
        getSnapshot,
        commit: patch,
        isDisposed,
        saveSettingsPatch,
        selectProfile,
        reportError,
    });

    const draftEditorContext: AgentSystemDraftEditorContext = {
        deps,
        getSnapshot,
        commit: patch,
        isDisposed,
        presentationMemory: mainAgentPresentationByProfileId,
        seedMainAgentPresentation,
        editModeSyncPatch,
        toolIdsForDraft: draft => toolIdsForDraft(draft, getSnapshot().toolItems),
        catalogToolIds,
        clearedRuntimeState,
        bumpProfileSelectionToken: () => {
            profileSelectionToken += 1;
        },
        resetLastLoadedProfileJson: () => {
            lastLoadedProfileJson = '';
        },
    };
    const draftEditor = createAgentSystemDraftEditor(draftEditorContext);

    async function init(): Promise<void> {
        initPromise ??= (async () => {
            patch({ loading: true });
            try {
                let settings = await deps.loadSettings();
                if (isDisposed()) {
                    return;
                }
                if (!PANEL_TABS.some((tab) => tab.id === settings.activeTab)) {
                    settings = await deps.patchSettings(settings, { activeTab: 'profiles' });
                    if (isDisposed()) {
                        return;
                    }
                }
                patch({ settings });
                await persistence.refreshProfiles();
                if (isDisposed()) {
                    return;
                }
                await normalizeProfileSelections();
                if (isDisposed()) {
                    return;
                }
                const editingProfileId = getSnapshot().settings.editingProfileId || DEFAULT_PROFILE_ID;
                await selectProfile(editingProfileId, { persistEditing: false });
                if (isDisposed()) {
                    return;
                }
                // Subscribe only after initialization so a panel closed while
                // loading cannot leave host listeners behind.
                unsubscribes.push(deps.subscribeProfilesChanged(() => {
                    runEventTask(handleProfilesChanged);
                }));
                unsubscribes.push(deps.subscribeModelTargetsChanged(() => {
                    runEventTask(handleModelTargetsChanged);
                }));
                unsubscribes.push(deps.subscribeLlmConnectionsChanged(() => {
                    runEventTask(handleLlmConnectionsChanged);
                }));
                patch({ initialized: true });
                if (getSnapshot().settings.activeTab === 'runs') {
                    deps.onRunsTabActivated();
                }
                await Promise.all([
                    loadSupplemental(refreshPresetOptions),
                    loadSupplemental(refreshModelTargets),
                    loadSupplemental(refreshToolCatalog),
                ]);
            } catch (error) {
                unsubscribeAll();
                reportError(error);
                throw error;
            } finally {
                if (!isDisposed()) {
                    patch({ loading: false });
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
        setActiveProfile(profileId: string): Promise<void> {
            return execute(async () => {
                const id = profileId.trim();
                if (!profileExists(id)) {
                    throw new Error(deps.tr('agentProfileNotFound', { id }));
                }
                if (!profileIsDirectRunnable(id)) {
                    throw new Error(deps.tr('agentProfileNotDirectRunnable', { id }));
                }
                await saveSettingsPatch({ activeProfileId: id });
            });
        },
        setTab(tab: string): Promise<void> {
            return execute(async () => {
                const previousTab = getSnapshot().settings.activeTab;
                await saveSettingsPatch({ activeTab: tab });
                if (isDisposed()) {
                    return;
                }
                if (tab === 'runs' && previousTab !== 'runs') {
                    deps.onRunsTabActivated();
                }
            });
        },
        selectProfile: (profileId: string) => execute(() => selectProfile(profileId)),
        setProfileEditMode(mode: AgentProfileEditMode): void {
            patch({ profileEditMode: mode, activeProfileSectionId: firstProfileSectionIdForMode(mode) });
        },
        scrollToProfileSection(sectionId: AgentProfileSectionId): void {
            const current = getSnapshot();
            if (!profileSectionsForMode(current.profileEditMode).some((section) => section.id === sectionId)) {
                throw new Error(`Unknown Agent profile section: ${sectionId}`);
            }
            patch({
                activeProfileSectionId: sectionId,
                profileSectionScrollRequest: current.profileSectionScrollRequest + 1,
            });
        },
        ...draftEditor,
        saveProfile: () => execute(persistence.saveProfile),
        deleteProfile: () => execute(persistence.deleteProfile),
        exportSelectedProfile: () => execute(persistence.exportSelectedProfile),
    };
}
