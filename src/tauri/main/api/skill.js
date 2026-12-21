// @ts-check

import { isDesktopHost } from '../../../scripts/util/host-identity.js';
import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';
import { createFileStagingService } from '../services/files/file-staging-service.js';
import {
    normalizeOptionalNonNegativeInteger,
    normalizeSkillImportInput,
    normalizeSkillInstallRequest,
    normalizeSkillMoveRequest,
    normalizeSkillScope,
    normalizeSkillScopeFilter,
    normalizeSkillScopeRetargetRequest,
    requireNonEmptyString,
    requirePlainObject,
    toSkillImportCommandInput,
} from './skill-normalizers.js';

/**
 * @typedef {import('../context/types.js').TauriMainContext['safeInvoke']} SafeInvokeFn
 * @typedef {Extract<TauriTavernSkillImportInput, { path: string }>} PathSkillImportInput
 */

/**
 * @param {unknown} value
 * @returns {TauriTavernSkillImportInput}
 */
function parseSkillImportInput(value) {
    return /** @type {TauriTavernSkillImportInput} */ (normalizeSkillImportInput(value));
}

/**
 * @param {{
 *   safeInvoke: SafeInvokeFn;
 * }} deps
 * @returns {TauriTavernSkillApi}
 */
function createSkillApi({
    safeInvoke,
}) {
    const staging = createFileStagingService({ safeInvoke });

    // Pickers and cleanup share one batch. First-party views hold this lease
    // through preview and installation, including in-flight cleanup.
    let importAcquired = false;
    function acquireImport() {
        if (importAcquired) throw new Error('skill.import_busy: another Skill import is still open');
        importAcquired = true;
        /** @type {Promise<void> | undefined} */
        let releasing;
        return () => {
            releasing ??= discardPickedImport().finally(() => { importAcquired = false; });
            return releasing;
        };
    }
    /** @type {Map<string, (() => Promise<void>) | null>} */
    const pendingPickedImports = new Map();

    /**
     * @template {PathSkillImportInput} T
     * @param {T} input
     * @param {(() => Promise<void>) | null} cleanup
     * @returns {T}
     */
    function rememberPickedImport(input, cleanup) {
        pendingPickedImports.set(input.path, cleanup);
        return input;
    }

    /** @param {TauriTavernSkillImportInput | null} [input] */
    async function discardPickedImport(input = null) {
        const selected = input == null ? null : parseSkillImportInput(input);
        const paths = selected === null
            ? [...pendingPickedImports.keys()]
            : selected.kind === 'archiveFile' || selected.kind === 'directory' ? [selected.path] : [];

        for (const path of paths) {
            const cleanup = pendingPickedImports.get(path);
            pendingPickedImports.delete(path);
            try {
                await safeInvoke('discard_skill_import_archive', { path });
            } catch (error) {
                console.warn('Failed to cleanup extracted Skill import archive:', error);
            }
            try {
                await cleanup?.();
            } catch (error) {
                console.warn('Failed to cleanup staged Skill import source:', error);
            }
        }
    }

    /**
     * @param {{ input: TauriTavernSkillImportInput }} options
     * @returns {Promise<TauriTavernSkillImportInput[]>}
     */
    async function discoverImports(options) {
        const input = parseSkillImportInput(options?.input);
        if (input.kind !== 'directory' && input.kind !== 'archiveFile') return [input];
        if (input.kind === 'archiveFile' && !pendingPickedImports.has(input.path)) {
            rememberPickedImport(input, null);
        }
        const discovered = await safeInvoke('discover_skill_imports', {
            input: toSkillImportCommandInput(input),
        });
        if (!Array.isArray(discovered) || discovered.length === 0) {
            throw new Error('Skill import discovery returned no Skills');
        }
        return discovered.map(parseSkillImportInput);
    }

    /**
     * @param {TauriTavernSkillImportInput[] | null} inputs
     * @returns {TauriTavernSkillImportInput[] | null}
     */
    function rememberPickedImports(inputs) {
        return inputs?.map(input => (
            input.kind === 'archiveFile' || input.kind === 'directory'
                ? rememberPickedImport(input, () => staging.discardFile(input.path))
                : input
        )) ?? null;
    }

    /**
     * @param {boolean} multiple
     * @returns {Promise<TauriTavernSkillImportInput[] | null>}
     */
    async function pickImportArchiveInputs(multiple) {
        await discardPickedImport();
        /** @type {Array<{ path: string }> | null | undefined} */
        const files = await safeInvoke('pick_import_files', { kind: 'skill-archive', multiple });
        return rememberPickedImports(files?.map(({ path }) => ({ kind: /** @type {const} */ ('archiveFile'), path })) ?? null);
    }

    /** @param {{ scope?: TauriTavernSkillScopeFilter; filter?: TauriTavernSkillScopeFilter }} [options] */
    async function list(options = {}) {
        const request = requirePlainObject(options, 'skill list options');
        const scope = normalizeSkillScopeFilter(request.scope ?? request.filter, 'scope');
        return scope ? safeInvoke('list_skills', { scope }) : safeInvoke('list_skills');
    }

    /**
     * @param {'list_skill_files' | 'export_skill' | 'delete_skill'} command
     * @param {{ scope?: TauriTavernSkillScope; name: string }} options
     */
    async function invokeSkill(command, options) {
        const name = requireNonEmptyString(options?.name, 'skill name');
        const scope = normalizeSkillScope(options?.scope, 'scope');
        return safeInvoke(command, {
            name,
            ...(scope ? { scope } : {}),
        });
    }

    /** @param {{ scope?: TauriTavernSkillScope; name: string }} options */
    const listFiles = (options) => invokeSkill('list_skill_files', options);

    async function pickImportArchive() {
        const inputs = await pickImportArchiveInputs(false);
        return inputs?.[0] ?? null;
    }

    async function pickImportArchives() {
        return pickImportArchiveInputs(true);
    }

    function isDirectoryImportAvailable() {
        return isDesktopHost();
    }

    async function pickImportDirectories() {
        if (!isDirectoryImportAvailable()) {
            throw new Error('Skill directory import is only available on desktop');
        }
        await discardPickedImport();
        /** @type {unknown[] | null | undefined} */
        const inputs = await safeInvoke('pick_skill_import_directories');
        return rememberPickedImports(inputs?.map(parseSkillImportInput) ?? null);
    }

    /**
     * @param {{ url: string }} options
     * @returns {Promise<TauriTavernSkillImportInput>}
     */
    async function downloadImport(options) {
        const request = requirePlainObject(options, 'skill import download request');
        const url = requireNonEmptyString(request.url, 'skill import URL');
        return parseSkillImportInput(await safeInvoke('download_skill_import_url', {
            url,
            locale: getSillyTavernLocale(),
        }));
    }

    /** @param {{ input: TauriTavernSkillImportInput; targetScope?: TauriTavernSkillScope; target_scope?: TauriTavernSkillScope }} options */
    async function previewImport(options) {
        const request = requirePlainObject(options, 'skill import preview request');
        const input = parseSkillImportInput(request.input);
        const targetScope = normalizeSkillScope(request.targetScope ?? request.target_scope, 'targetScope');
        return safeInvoke('preview_skill_import', {
            input: toSkillImportCommandInput(input),
            ...(targetScope ? { targetScope } : {}),
        });
    }

    /** @param {{ input: TauriTavernSkillImportInput; targetScope?: TauriTavernSkillScope; conflictStrategy?: TauriTavernSkillInstallConflictStrategy }} request */
    async function installImport(request) {
        return safeInvoke('install_skill_import', {
            request: normalizeSkillInstallRequest(request),
        });
    }

    /** @param {{ scope?: TauriTavernSkillScope; name: string; path: string; startLine?: number; lineCount?: number }} options */
    async function readFile(options) {
        const name = requireNonEmptyString(options?.name, 'skill name');
        const path = requireNonEmptyString(options?.path, 'skill file path');
        const startLine = normalizeOptionalNonNegativeInteger(options?.startLine, 'startLine');
        const lineCount = normalizeOptionalNonNegativeInteger(options?.lineCount, 'lineCount');
        const scope = normalizeSkillScope(options?.scope, 'scope');
        return safeInvoke('read_skill_file', {
            name,
            path,
            ...(scope ? { scope } : {}),
            ...(startLine == null ? {} : { startLine }),
            ...(lineCount == null ? {} : { lineCount }),
        });
    }

    /** @param {{ scope?: TauriTavernSkillScope; name: string; path: string; content: string; expectedSha256?: string; expected_sha256?: string }} options */
    async function writeFile(options) {
        const name = requireNonEmptyString(options?.name, 'skill name');
        const path = requireNonEmptyString(options?.path, 'skill file path');
        if (typeof options?.content !== 'string') {
            throw new Error('skill file content must be a string');
        }
        const scope = normalizeSkillScope(options?.scope, 'scope');
        const expectedSha256 = String(options?.expectedSha256 ?? options?.expected_sha256 ?? '').trim();
        return safeInvoke('write_skill_file', {
            name,
            path,
            content: options.content,
            ...(scope ? { scope } : {}),
            ...(expectedSha256 ? { expectedSha256 } : {}),
        });
    }

    /** @param {{ scope?: TauriTavernSkillScope; name: string }} options */
    const exportSkill = (options) => invokeSkill('export_skill', options);
    /** @param {{ scope?: TauriTavernSkillScope; name: string }} options */
    const deleteSkill = (options) => invokeSkill('delete_skill', options);

    /** @param {{ name: string; fromScope: TauriTavernSkillScope; toScope: TauriTavernSkillScope; conflictStrategy?: TauriTavernSkillInstallConflictStrategy }} request */
    async function move(request) {
        return safeInvoke('move_skill', {
            request: normalizeSkillMoveRequest(request),
        });
    }

    /** @param {{ fromScope: TauriTavernSkillScope; toScope: TauriTavernSkillScope }} request */
    async function retargetScope(request) {
        return safeInvoke('retarget_skill_scope', {
            request: normalizeSkillScopeRetargetRequest(request),
        });
    }

    return {
        acquireImport,
        list,
        listFiles,
        pickImportArchive,
        pickImportArchives,
        pickImportDirectories,
        isDirectoryImportAvailable,
        discardPickedImport,
        discoverImports,
        downloadImport,
        previewImport,
        installImport,
        readFile,
        writeFile,
        export: exportSkill,
        delete: deleteSkill,
        move,
        retargetScope,
    };
}

/**
 * @param {TauriTavernHostApi} api
 * @param {import('../context/types.js').TauriMainContext} context
 */
export function installSkillApi(api, context) {
    api.skill = createSkillApi(context);
}
