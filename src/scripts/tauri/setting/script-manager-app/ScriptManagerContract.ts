import type {
    ScopedScriptRuntimeSnapshot,
    ScopedScriptViolation,
} from '../../../../tauri/main/services/tavern-helper/scoped-script-runtime.js';
import { isPlainObject } from '../../ui/host';
import { requireMethods } from '../shared/contract-utils';

export type ScriptScopeFilter = 'all' | TauriTavernScriptScopeKind;

export type ScriptManagerApi = {
    listActiveScripts: (context: TauriTavernHelperChatContext) => Promise<TauriTavernScriptRecord[]>;
    listScopeScripts: (scope: TauriTavernScriptScopeKind, ownerId?: string) => Promise<TauriTavernScriptRecord[]>;
    upsertScript: (script: TauriTavernScriptRecord) => Promise<TauriTavernScriptRecord>;
    deleteScript: (key: TauriTavernScriptKey) => Promise<{ deleted: boolean }>;
    approveScript: (key: TauriTavernScriptKey & { expectedSha256: string }) => Promise<TauriTavernScriptRecord>;
    revokeScriptApproval: (key: TauriTavernScriptKey) => Promise<TauriTavernScriptRecord>;
    onScriptScopeChanged?: (
        listener: (event: { scope: TauriTavernScriptScopeKind; ownerId: string }) => void,
    ) => () => void;
};

export type ScriptManagerRuntime = Pick<
    TauriTavernScopedScriptRuntime,
    'getSnapshot' | 'approveScript' | 'revokeScriptApproval' | 'triggerButton' | 'clearViolations'
> & {
    subscribe?: (listener: (snapshot: ScopedScriptRuntimeSnapshot) => void) => () => void;
    reconcileScope?: (scope: TauriTavernScriptScopeKind, ownerId?: string) => Promise<ScopedScriptRuntimeSnapshot>;
};

export type ScriptManagerOptions = {
    api: ScriptManagerApi;
    runtime: ScriptManagerRuntime | null;
    getContext: () => TauriTavernHelperChatContext;
    initialScope?: ScriptScopeFilter;
    tr: (key: string) => string;
};

export type ScriptStatusKind = 'disabled' | 'scope-disabled' | 'approved' | 'pending';

export type ScriptStatusInfo = {
    kind: ScriptStatusKind;
    label: string;
};

export type ScriptDraft = {
    id: string;
    scopeKind: TauriTavernScriptScopeKind;
    ownerId: string;
    name: string;
    info: string;
    content: string;
    enabled: boolean;
    buttonEnabled: boolean;
    buttons: TauriTavernScriptButton[];
};

export type ScriptScopeTarget = {
    scope: TauriTavernScriptScopeKind;
    ownerId: string;
};

export type { ScopedScriptRuntimeSnapshot, ScopedScriptViolation };

const REQUIRED_API_METHODS = [
    'listActiveScripts',
    'listScopeScripts',
    'upsertScript',
    'deleteScript',
    'approveScript',
    'revokeScriptApproval',
] as const;

const REQUIRED_RUNTIME_METHODS = [
    'getSnapshot',
    'approveScript',
    'revokeScriptApproval',
    'triggerButton',
    'clearViolations',
] as const;

export function validateScriptManagerBoundary(value: unknown): asserts value is ScriptManagerOptions {
    if (!isPlainObject(value)) {
        throw new Error('Script Manager options are required');
    }
    requireMethods(value.api, REQUIRED_API_METHODS, 'tavernHelper');
    if (value.runtime !== null && value.runtime !== undefined) {
        requireMethods(value.runtime, REQUIRED_RUNTIME_METHODS, 'scopedScriptRuntime');
    }
    if (typeof value.getContext !== 'function') {
        throw new Error('Script Manager getContext callback is required');
    }
    if (typeof value.tr !== 'function') {
        throw new Error('Script Manager translator is required');
    }
}

export function scriptCompositeKey(
    script: Pick<TauriTavernScriptRecord, 'scopeKind' | 'ownerId' | 'id'>,
): string {
    return `${script.scopeKind}::${script.ownerId}::${script.id}`;
}

export function isScriptApproved(script: TauriTavernScriptRecord): boolean {
    return Boolean(!script.isFolder && script.contentSha256 && script.approvedSha256 === script.contentSha256);
}

export function isScriptScopeActive(script: TauriTavernScriptRecord): boolean {
    return script.effectiveEnabled !== false;
}

export function getScriptStatus(script: TauriTavernScriptRecord, tr: (key: string) => string): ScriptStatusInfo {
    if (!script.enabled) {
        return { kind: 'disabled', label: tr('Disabled') };
    }
    if (!isScriptScopeActive(script)) {
        return { kind: 'scope-disabled', label: tr('Scope Disabled') };
    }
    if (isScriptApproved(script)) {
        return { kind: 'approved', label: tr('Approved') };
    }
    return { kind: 'pending', label: tr('Awaiting SHA-256') };
}

export function getScriptBlockReason(
    script: TauriTavernScriptRecord,
    hasRuntime: boolean,
    tr: (key: string) => string,
): string | null {
    if (!hasRuntime) {
        return tr('Background Scoped Script Runtime is inactive (for example, delegated to JS-Slash-Runner). Declarative buttons cannot be triggered here.');
    }
    if (!script.enabled) {
        return tr('Script is disabled. Enable the script before triggering buttons.');
    }
    if (!isScriptScopeActive(script)) {
        return tr('Script is inactive because its parent folder or scope is disabled (effectiveEnabled=false).');
    }
    if (!isScriptApproved(script)) {
        return tr('Approve the SHA-256 digest before triggering declarative buttons.');
    }
    if (!script.buttonEnabled) {
        return tr('Declarative toolbar buttons are disabled for this script.');
    }
    return null;
}

export function resolveDefaultOwnerForScope(
    scope: TauriTavernScriptScopeKind,
    context: TauriTavernHelperChatContext,
): string {
    if (scope === 'global') {
        return '';
    }
    if (scope === 'preset') {
        return typeof context.presetName === 'string' ? context.presetName.trim() : '';
    }
    const charId = typeof context.characterId === 'string' ? context.characterId.trim() : '';
    if (charId) {
        return charId;
    }
    return typeof context.characterName === 'string' ? context.characterName.trim() : '';
}

function generateScriptId(): string {
    if (typeof globalThis.crypto?.randomUUID === 'function') {
        return globalThis.crypto.randomUUID();
    }
    return `script_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 10)}`;
}

export function createNewScriptDraft(
    scope: TauriTavernScriptScopeKind,
    context: TauriTavernHelperChatContext,
): ScriptDraft {
    return {
        id: generateScriptId(),
        scopeKind: scope,
        ownerId: resolveDefaultOwnerForScope(scope, context),
        name: '',
        info: '',
        content: '',
        enabled: true,
        buttonEnabled: true,
        buttons: [],
    };
}

export function scriptToDraft(script: TauriTavernScriptRecord): ScriptDraft {
    return {
        id: script.id,
        scopeKind: script.scopeKind,
        ownerId: script.ownerId,
        name: script.name,
        info: script.info,
        content: script.content,
        enabled: script.enabled,
        buttonEnabled: script.buttonEnabled,
        buttons: (script.buttons ?? []).map((btn) => ({ name: btn.name, visible: btn.visible !== false })),
    };
}

export function draftToUpsertRecord(
    draft: ScriptDraft,
    existing: TauriTavernScriptRecord | null,
): TauriTavernScriptRecord {
    const normalizedOwner = draft.scopeKind === 'global' ? '' : draft.ownerId.trim();
    const cleanedButtons = draft.buttons
        .map((btn) => ({ name: btn.name.trim(), visible: btn.visible !== false }))
        .filter((btn) => btn.name.length > 0);
    return {
        id: draft.id.trim(),
        scopeKind: draft.scopeKind,
        ownerId: normalizedOwner,
        ...(existing?.parentId !== undefined ? { parentId: existing.parentId } : {}),
        isFolder: false,
        name: draft.name.trim(),
        enabled: draft.enabled,
        content: draft.content,
        contentSha256: existing?.contentSha256 ?? '',
        info: draft.info.trim(),
        buttonEnabled: draft.buttonEnabled,
        buttons: cleanedButtons,
        data: existing?.data ? { ...existing.data } : {},
        exportWith: existing?.exportWith ? { ...existing.exportWith } : { data: true, button: true },
        displayOrder: existing?.displayOrder ?? 0,
        updatedAtMs: Date.now(),
    };
}
