import { createExternalStore } from '../../../../tauri/ui/mount';
import { DEFAULT_PROFILE_ID } from '../constants';
import { skillScopeLabel } from '../skill-scope';
import { discoverSkillImports, installSkillImports, manualSkillImportInput, previewSkillImports, skillImportItemLabel } from './SkillImportOperation';
import {
    deleteSkillMutation,
    exportSkillArchive,
    moveSkillMutation,
    writeSkillFile,
} from './SkillManagerMutations';
import { createSkillManagerSections } from './SkillManagerSections';
import type {
    SkillImportDraft,
    SkillImportItem,
    SkillManagerController,
    SkillManagerDeps,
    SkillManagerSnapshot,
    SkillPreview,
    SkillSection,
    SkillSectionId,
} from './SkillManagerContract';
import { SKILL_HOST_EVENT_KEYS, emptySkillImportDraft } from './SkillManagerContract';
export function createSkillManagerController(deps: SkillManagerDeps): SkillManagerController {
    let sequence = 0;
    const store = createExternalStore<SkillManagerSnapshot>({
        initialized: false,
        loading: false,
        error: '',
        profiles: [],
        selectedProfileId: DEFAULT_PROFILE_ID,
        sections: [],
        importDraft: emptySkillImportDraft(sequence),
        importBusy: false,
        scopeDialog: { mode: '' },
        sourceDialog: { mode: '' },
        searchQuery: '',
        preview: null,
        fileViewer: null,
        supportsDirectoryImport: deps.supportsDirectoryImport,
    });
    const { getSnapshot, isDisposed, patch: commit } = store;
    const unsubscribes: Array<() => void> = [];
    let previewFilesEpoch = 0;
    let fileViewerEpoch = 0;
    let initPromise: Promise<void> | null = null;
    let importRelease: (() => Promise<void>) | null = null;
    async function releaseImport(): Promise<void> {
        const release = importRelease;
        try { await release?.(); } finally { if (importRelease === release) importRelease = null; }
    }
    function report(error: unknown): void {
        if (isDisposed()) return;
        commit({ error: deps.errorText(error) });
        deps.reportError(error);
    }

    async function execute<T>(operation: () => Promise<T>): Promise<T> {
        try {
            return await operation();
        } catch (error) {
            if (getSnapshot().error !== deps.errorText(error)) report(error);
            throw error;
        }
    }

    function fire(operation: () => Promise<unknown>): void {
        void execute(operation).catch(error => queueMicrotask(() => { throw error; }));
    }

    async function refreshChanged(ids: readonly SkillSectionId[]): Promise<void> {
        const changed = [...new Set(ids)];
        if (changed.length === 0) return;
        const { preview } = getSnapshot(); if (preview && changed.includes(preview.sectionId)) closePreview();
        const { importDraft } = getSnapshot(); if (importDraft.sectionId && changed.includes(importDraft.sectionId)) {
            try {
                await clearDraft();
            } catch (error) {
                report(error);
            }
        }
        if (getSnapshot().scopeDialog.mode) commit({ scopeDialog: { mode: '' } });
        if (getSnapshot().sourceDialog.mode) commit({ sourceDialog: { mode: '' } });
        await Promise.all(changed.map(refreshSection));
    }

    async function refreshCommittedSections(ids: readonly SkillSectionId[]): Promise<void> {
        await Promise.allSettled([...new Set(ids)].map(id => execute(() => refreshSection(id))));
    }

    async function refreshProfiles(): Promise<void> {
        const profiles = await deps.listProfiles();
        if (isDisposed()) return;
        const currentProfileId = getSnapshot().selectedProfileId;
        const selectedProfileId = profiles.some(profile => profile.id === currentProfileId)
            ? currentProfileId
            : profiles[0]?.id ?? DEFAULT_PROFILE_ID;
        commit({ profiles, selectedProfileId });
    }

    async function syncHostScopes(): Promise<void> {
        if (!isDisposed() && getSnapshot().initialized) await refreshChanged(rebuildSections());
    }

    async function syncSelectedProfile(settings: { editingProfileId?: string }): Promise<void> {
        const current = getSnapshot(); if (isDisposed() || !current.initialized) return;
        const next = String(settings.editingProfileId || DEFAULT_PROFILE_ID).trim() || DEFAULT_PROFILE_ID;
        if (next === current.selectedProfileId) return;
        commit({ selectedProfileId: next });
        await refreshProfiles();
        if (isDisposed()) return;
        await refreshChanged([...rebuildSections(), 'profile']);
    }

    async function syncProfiles(): Promise<void> {
        if (isDisposed() || !getSnapshot().initialized) return;
        await refreshProfiles();
        if (isDisposed()) return;
        await refreshChanged([...rebuildSections(), 'profile']);
    }

    function subscribeExternalEvents(): void {
        const context = deps.getHostContext();
        const { eventSource, eventTypes } = context;
        if (!eventSource || !eventTypes) throw new Error(deps.tr('sillyTavernContextUnavailable'));
        const pending: Array<() => void> = [];
        const onScopeChanged = () => fire(syncHostScopes);
        try {
            for (const key of SKILL_HOST_EVENT_KEYS) {
                const eventName = eventTypes[key];
                if (!eventName) throw new Error(`SillyTavern event type is unavailable: ${key}`);
                eventSource.on(eventName, onScopeChanged);
                pending.push(() => eventSource.removeListener(eventName, onScopeChanged));
            }
            pending.push(deps.subscribeSettings(settings => fire(() => syncSelectedProfile(settings))));
            pending.push(deps.subscribeProfilesChanged(() => fire(syncProfiles)));
            unsubscribes.push(...pending);
        } catch (error) {
            pending.reverse().forEach(unsubscribe => unsubscribe());
            throw error;
        }
    }

    async function init(): Promise<void> {
        if (initPromise !== null) return initPromise;
        const initialization = execute(async () => {
            commit({ loading: true, error: '' });
            try {
                const settings = await deps.loadSettings();
                if (isDisposed()) return;
                commit({ selectedProfileId: String(settings.editingProfileId || DEFAULT_PROFILE_ID) });
                await refreshProfiles();
                rebuildSections();
                await Promise.all(getSnapshot().sections.map(item => refreshSection(item.id)));
                if (isDisposed()) return;
                subscribeExternalEvents();
                commit({ initialized: true });
                await syncHostScopes();
            } catch (error) {
                unsubscribes.splice(0).reverse().forEach(unsubscribe => unsubscribe());
                commit({ initialized: false });
                throw error;
            } finally {
                commit({ loading: false });
            }
        });
        initPromise = initialization;
        try {
            await initialization;
        } catch (error) {
            if (initPromise === initialization) initPromise = null;
            throw error;
        }
    }

    async function clearDraft(expectedId = getSnapshot().importDraft.id): Promise<void> {
        const { importDraft } = getSnapshot(); if (importDraft.id !== expectedId) return;
        const hasItems = importDraft.items.length > 0;
        commit({ importDraft: emptySkillImportDraft(++sequence) });
        // A running operation releases its sources after its current IO finishes.
        if (hasItems && !getSnapshot().importBusy) {
            commit({ importBusy: true });
            try {
                await releaseImport();
            } finally {
                commit({ importBusy: false });
            }
        }
    }

    function patchImportItem(draftId: number, index: number, patch: Partial<SkillImportItem>): void {
        const { importDraft } = getSnapshot(); if (importDraft.id !== draftId) return;
        commit({ importDraft: {
            ...importDraft,
            items: importDraft.items.map((item, itemIndex) => itemIndex === index ? { ...item, ...patch } : item),
        } });
    }

    async function prepareImports(
        target: SkillSection,
        pickInputs: () => Promise<readonly TauriTavernSkillImportInput[] | null>,
    ): Promise<void> {
        if (getSnapshot().importBusy) return;
        if (!target.scope) throw new Error(deps.tr('skillScopeNotFound', { id: target.id }));
        const api = deps.getSkillApi();
        await clearDraft();
        if (isDisposed()) return;
        importRelease = api.acquireImport();
        const draft: SkillImportDraft = {
            ...emptySkillImportDraft(++sequence), sectionId: target.id, scope: target.scope,
        };
        commit({ importDraft: draft, importBusy: true });
        const isActive = () => !isDisposed() && getSnapshot().importDraft.id === draft.id;
        try {
            const inputs = await pickInputs();
            if (!isActive()) return;
            if (!inputs) return await clearDraft(draft.id);
            const items = await discoverSkillImports({
                inputs, discover: request => api.discoverImports(request), isActive, errorText: deps.errorText,
            });
            if (!isActive()) return;
            commit({ importDraft: { ...draft, items } });
            await previewSkillImports({
                items,
                targetScope: target.scope,
                preview: request => api.previewImport(request),
                isActive,
                onPreview: (index, preview) => patchImportItem(draft.id, index, { preview }),
                onError: (index, error) => {
                    patchImportItem(draft.id, index, { error: deps.errorText(error) });
                    deps.logError('Failed to preview Skill import', error);
                },
            });
        } catch (error) {
            await clearDraft(draft.id);
            throw error;
        } finally {
            if (!isActive() || !getSnapshot().importDraft.items.some(item => item.preview && !item.error)) {
                await releaseImport();
            }
            commit({ importBusy: false });
        }
    }

    async function confirmSource(): Promise<void> {
        const request = getSnapshot().sourceDialog;
        if (!request.mode) return;
        const isCurrent = () => { const dialog = getSnapshot().sourceDialog; return Boolean(dialog.mode && dialog.id === request.id); };
        const target = availableSection(request.sectionId);
        commit({ sourceDialog: { ...request, loading: true } });
        try {
            if (isCurrent()) {
                await prepareImports(target, async () => [request.mode === 'download'
                    ? await deps.getSkillApi().downloadImport({ url: request.url })
                    : manualSkillImportInput(request.content, deps.tr)]);
                if (isCurrent()) commit({ sourceDialog: { mode: '' } });
            }
        } catch (error) {
            if (isCurrent()) commit({ sourceDialog: { ...request, loading: false } });
            throw error;
        }
    }

    async function confirmScope(): Promise<void> {
        const current = getSnapshot(); if (current.importBusy) return;
        const request = current.scopeDialog;
        if (!request.mode) return;
        const target = availableSection(request.selectedSectionId);
        if (request.mode === 'import') {
            commit({ scopeDialog: { mode: '' } });
            if (request.importKind === 'manual' || request.importKind === 'download') {
                await clearDraft();
                commit({ sourceDialog: { id: ++sequence, mode: request.importKind, sectionId: target.id, content: '', url: '', loading: false } });
            } else {
                const api = deps.getSkillApi();
                await prepareImports(target, () => request.importKind === 'directory'
                    ? api.pickImportDirectories() : api.pickImportArchives());
            }
            return;
        }
        commit({ scopeDialog: { mode: '' } });
        await moveSkill(availableSection(request.sourceSectionId), request.skill, target);
    }

    async function installDraft(): Promise<void> {
        const current = getSnapshot(); if (current.importBusy) return;
        const draft = current.importDraft;
        const items = draft.items.filter(item => item.preview && !item.error);
        if (!draft.scope || !draft.sectionId || items.length === 0) throw new Error(deps.tr('previewSkillImportFirst'));
        commit({ importBusy: true, importDraft: { ...draft, installing: true } });
        try {
            const results = await installSkillImports({
                items,
                targetScope: draft.scope,
                install: request => deps.getSkillApi().installImport(request),
                syncPortability: deps.syncInstallPortability,
                onError: (item, error) => {
                    deps.logError('Failed to install Skill import', error);
                    deps.toastError(deps.tr('skillImportItemFailed', { name: skillImportItemLabel(item, deps.tr), error: deps.errorText(error) }));
                },
            });
            if (draft.items.length === 1) {
                const result = results[0];
                if (!result) throw new Error('Skill install returned no result');
                deps.toastSuccess(deps.tr('skillInstallToast', { action: deps.translateInstallAction(result.action), name: result.name }));
            } else {
                if (results.length) deps.toastSuccess(deps.tr('skillBatchInstallToast', { count: results.length, total: draft.items.length }));
                const failures = draft.items.length - results.length;
                if (failures) deps.toastError(deps.tr('skillBatchInstallFailed', { count: failures }));
            }
        } finally {
            await clearDraft(draft.id);
            await releaseImport();
            commit({ importBusy: false });
            await refreshCommittedSections([draft.sectionId]);
        }
    }

    async function loadPreviewFiles(previewId: number): Promise<void> {
        const current = getSnapshot().preview;
        if (!current || current.id !== previewId) return;
        const epoch = ++previewFilesEpoch;
        commit({ preview: { ...current, loading: true } });
        const activePreview = () => { const preview = getSnapshot().preview; return !isDisposed() && preview?.id === previewId && previewFilesEpoch === epoch ? preview : null; };
        try {
            const files = await deps.getSkillApi().listFiles({ scope: current.scope, name: current.skill.name });
            const preview = activePreview(); if (preview) commit({ preview: { ...preview, files } });
        } catch (error) {
            if (activePreview()) throw error;
        } finally {
            const preview = activePreview(); if (preview) commit({ preview: { ...preview, loading: false } });
        }
    }

    function closeFileViewer(): void {
        fileViewerEpoch += 1;
        commit({ fileViewer: null });
    }

    function closePreview(): void {
        previewFilesEpoch += 1;
        closeFileViewer();
        commit({ preview: null });
    }

    const { availableSection, rebuildSections, refreshSection } = createSkillManagerSections({
        deps,
        getSnapshot,
        commit,
        isDisposed,
        closePreview,
    });

    async function openFile(file: TauriTavernSkillFileRef): Promise<void> {
        const preview = getSnapshot().preview;
        if (!preview) throw new Error(deps.tr('selectSkillFirst'));
        if (file.kind === 'binary') throw new Error(deps.tr('cannotDisplayBinarySkillFile', { path: file.path }));
        const id = ++fileViewerEpoch;
        try {
            const result = await deps.getSkillApi().readFile({ scope: preview.scope, name: preview.skill.name, path: file.path });
            if (!isDisposed() && getSnapshot().preview?.id === preview.id && fileViewerEpoch === id) commit({ fileViewer: { id, file: result } });
        } catch (error) {
            if (!isDisposed() && getSnapshot().preview?.id === preview.id && fileViewerEpoch === id) throw error;
        }
    }

    async function saveOpenFile(content: string): Promise<TauriTavernSkillReadResult> {
        return execute(async () => {
            const { preview, fileViewer: viewer } = getSnapshot();
            if (!preview || !viewer) throw new Error(deps.tr('selectSkillFirst'));
            const result = await writeSkillFile(deps, preview, viewer.file, content, {
                onCommitted: file => {
                    if (getSnapshot().fileViewer?.id === viewer.id) commit({ fileViewer: { ...viewer, file } });
                },
                reconcile: () => Promise.allSettled([
                    execute(() => refreshSection(preview.sectionId)),
                    execute(() => loadPreviewFiles(preview.id)),
                ]),
            });
            deps.toastSuccess(deps.tr('savedSkillFile', { path: result.path }));
            return result;
        });
    }

    async function moveSkill(source: SkillSection & { scope: TauriTavernSkillScope }, skill: TauriTavernSkillIndexEntry, target: SkillSection & { scope: TauriTavernSkillScope }): Promise<void> {
        const moved = await moveSkillMutation(deps, source, skill, target, {
            onCommitted: () => {
                const { preview } = getSnapshot(); if (preview?.sectionId === source.id && preview.skill.name === skill.name) closePreview();
            },
            reconcile: () => refreshCommittedSections([source.id, target.id]),
        });
        if (!moved) return;
        deps.toastSuccess(deps.tr('skillMovedToast', { action: deps.translateInstallAction(moved.action), name: moved.name, scope: skillScopeLabel(target.scope) }));
    }

    async function exportSkill(sectionId: SkillSectionId, skill: TauriTavernSkillIndexEntry): Promise<void> {
        const source = availableSection(sectionId);
        if (await exportSkillArchive(deps, source.scope, skill)) {
            deps.toastSuccess(deps.tr('exportedSkill', { name: skill.name }));
        }
    }

    async function deleteSkill(sectionId: SkillSectionId, skill: TauriTavernSkillIndexEntry): Promise<void> {
        const source = availableSection(sectionId);
        if (!await deleteSkillMutation(deps, source.scope, skill, {
            onCommitted: () => {
                const { preview } = getSnapshot(); if (preview?.sectionId === source.id && preview.skill.name === skill.name) closePreview();
            },
            reconcile: () => refreshCommittedSections([source.id]),
        })) return;
        deps.toastSuccess(deps.tr('deletedSkill', { name: skill.name }));
    }

    return {
        getSnapshot,
        subscribe: store.subscribe,
        init,
        dispose() {
            if (isDisposed()) return;
            const current = getSnapshot(); const discard = current.importDraft.items.length > 0 && !current.importBusy;
            store.dispose();
            unsubscribes.splice(0).reverse().forEach(unsubscribe => unsubscribe());
            if (discard) void releaseImport().catch(error => { deps.reportError(error); queueMicrotask(() => { throw error; }); });
        },
        setSearchQuery: value => commit({ searchQuery: value }),
        selectProfile(profileId) {
            fire(async () => {
                commit({ selectedProfileId: profileId.trim() || DEFAULT_PROFILE_ID });
                await refreshChanged([...rebuildSections(), 'profile']);
            });
        },
        refreshAll: () => fire(async () => {
            if (!getSnapshot().initialized) {
                await init();
                return;
            }
            commit({ error: '' });
            closePreview();
            await refreshProfiles();
            rebuildSections();
            await Promise.all(getSnapshot().sections.map(item => refreshSection(item.id)));
        }),
        openImportScopeDialog(kind) {
            const current = getSnapshot(); if (current.importBusy) return;
            const target = current.sections.find(item => item.available);
            if (!target) { fire(() => Promise.reject(new Error(deps.tr('skillScopeUnavailable')))); return; }
            commit({ scopeDialog: { mode: 'import', importKind: kind, selectedSectionId: target.id } });
        },
        openMoveScopeDialog(sectionId, skill) {
            const target = getSnapshot().sections.find(item => item.available && item.id !== sectionId);
            if (!target) { fire(() => Promise.reject(new Error(deps.tr('skillMoveTargetUnavailable')))); return; }
            commit({ scopeDialog: { mode: 'move', sourceSectionId: sectionId, selectedSectionId: target.id, skill } });
        },
        setScopeDialogTarget(id) { const { scopeDialog } = getSnapshot(); if (scopeDialog.mode) commit({ scopeDialog: { ...scopeDialog, selectedSectionId: id } }); },
        setScopeImportKind(kind) { const { scopeDialog } = getSnapshot(); if (scopeDialog.mode === 'import') commit({ scopeDialog: { ...scopeDialog, importKind: kind } }); },
        closeScopeDialog: () => commit({ scopeDialog: { mode: '' } }),
        confirmScopeDialog: () => fire(confirmScope),
        setSourceContent(value) { const { sourceDialog } = getSnapshot(); if (sourceDialog.mode) commit({ sourceDialog: { ...sourceDialog, content: value } }); },
        setSourceUrl(value) { const { sourceDialog } = getSnapshot(); if (sourceDialog.mode) commit({ sourceDialog: { ...sourceDialog, url: value.trim() } }); },
        closeSourceDialog: () => commit({ sourceDialog: { mode: '' } }),
        confirmSourceDialog: () => fire(confirmSource),
        setImportConflict(index, strategy) { patchImportItem(getSnapshot().importDraft.id, index, { conflictStrategy: strategy }); },
        clearImportDraft: () => fire(clearDraft),
        installImports: () => execute(installDraft),
        openSkillPreview(sectionId, skill) {
            fire(async () => {
                const source = availableSection(sectionId);
                const preview: SkillPreview = { id: ++sequence, sectionId, scope: source.scope, scopeLabel: skillScopeLabel(source.scope), skill, files: [], loading: true, expandedFolders: {} };
                commit({ preview });
                await loadPreviewFiles(preview.id);
            });
        },
        closePreview,
        previewClosed: closePreview,
        previewCancelled() { if (getSnapshot().fileViewer) closeFileViewer(); else closePreview(); },
        togglePreviewFolder(path) {
            const preview = getSnapshot().preview;
            if (!preview) return;
            const key = `${preview.scopeLabel}:${preview.skill.name}:${path}`;
            commit({ preview: { ...preview, expandedFolders: { ...preview.expandedFolders, [key]: !preview.expandedFolders[key] } } });
        },
        openPreviewFile: file => fire(() => openFile(file)),
        closeFileViewer,
        saveOpenFile,
        exportSkill: (sectionId, skill) => fire(() => exportSkill(sectionId, skill)),
        deleteSkill: (sectionId, skill) => fire(() => deleteSkill(sectionId, skill)),
        dialogShowFailed(kind, error) {
            if (kind === 'scope') commit({ scopeDialog: { mode: '' } });
            if (kind === 'source') commit({ sourceDialog: { mode: '' } });
            if (kind === 'preview') closePreview();
            report(error);
            queueMicrotask(() => { throw error; });
        },
    };
}
