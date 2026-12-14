// @ts-check

import { t, translate } from '../../i18n.js';
import { extractErrorText } from '../../util/command-error-utils.js';
import { characterStemFromAvatarFileName } from '../../../tauri/main/services/characters/character-identity.js';
import {
    appendConflictActionRow,
    appendText,
    createEmbeddedImportSection,
    createEmbeddedImportShell,
    fnv1aHex,
    getToastr,
    requireNonEmptyString,
    showEmbeddedImportPopup,
    stableStringify,
} from './embedded-import-shared.js';
import { buildSkillImportReminderKey, hasSkillImportReminder, setSkillImportReminder } from './reminders.js';

const EMBEDDED_SKILLS_VERSION = 1;
const INLINE_FILES_BUNDLE_FORMAT = 'inline-files-v1';
const ARCHIVE_BASE64_BUNDLE_FORMAT = 'ttskill-archive-base64-v1';

/**
 * @param {unknown} value
 * @returns {Record<string, any>}
 */
function requirePlainObject(value) {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
        throw new Error('Embedded Agent Skill payload must be an object');
    }

    return /** @type {Record<string, any>} */ (value);
}

/**
 * @param {unknown} value
 */
function normalizeEncoding(value) {
    const encoding = String(value || 'utf8').trim().toLowerCase();
    if (!['utf8', 'utf-8', 'base64'].includes(encoding)) {
        throw new Error(`Unsupported embedded Agent Skill file encoding: ${encoding}`);
    }

    return encoding;
}

/**
 * @param {unknown} value
 * @param {string} label
 */
function normalizeOptionalNonNegativeInteger(value, label) {
    if (value === null || value === undefined) {
        return undefined;
    }

    const number = Number(value);
    if (!Number.isInteger(number) || number < 0) {
        throw new Error(`${label} must be a non-negative integer`);
    }

    return number;
}

/**
 * @param {unknown} value
 * @param {{ kind: string; id: string; label: string }} fallbackSource
 */
function normalizeEmbeddedSource(value, fallbackSource) {
    const source = value === null || value === undefined ? {} : requirePlainObject(value);
    const kind = requireNonEmptyString(fallbackSource.kind || source.kind, 'source.kind');
    const id = requireNonEmptyString(fallbackSource.id || source.id, 'source.id');
    return {
        ...source,
        kind,
        id,
        label: String(source.label || fallbackSource.label || source.kind || fallbackSource.kind).trim(),
    };
}

/**
 * @param {unknown} value
 */
function normalizeEmbeddedFile(value) {
    const file = requirePlainObject(value);

    /** @type {Record<string, any>} */
    const output = {
        path: requireNonEmptyString(file.path, 'skill file path'),
        encoding: normalizeEncoding(file.encoding),
        content: file.content,
    };

    if (typeof output.content !== 'string') {
        throw new Error('skill file content must be a string');
    }

    const mediaType = String(file.mediaType || '').trim();
    if (mediaType) {
        output.mediaType = mediaType;
    }

    const sizeBytes = normalizeOptionalNonNegativeInteger(file.sizeBytes, 'sizeBytes');
    if (sizeBytes !== undefined) {
        output.sizeBytes = sizeBytes;
    }

    const sha256 = String(file.sha256 || '').trim();
    if (sha256) {
        output.sha256 = sha256;
    }

    return output;
}

/**
 * @param {unknown} value
 * @param {number} index
 * @param {{ kind: string; id: string; label: string }} fallbackSource
 */
function normalizeEmbeddedItem(value, index, fallbackSource) {
    const item = requirePlainObject(value);
    const bundleFormat = requireNonEmptyString(item.bundleFormat, `items[${index}].bundleFormat`);
    const skillName = String(item.skillName || '').trim();

    const source = normalizeEmbeddedSource(item.source, fallbackSource);
    if (bundleFormat === INLINE_FILES_BUNDLE_FORMAT) {
        if (!Array.isArray(item.files) || item.files.length === 0) {
            throw new Error(`Embedded Agent Skill item ${index + 1} requires at least one file`);
        }

        return {
            index,
            ...(skillName ? { skillName } : {}),
            input: {
                kind: 'inlineFiles',
                files: item.files.map(normalizeEmbeddedFile),
                source,
            },
        };
    }

    if (bundleFormat === ARCHIVE_BASE64_BUNDLE_FORMAT) {
        /** @type {Record<string, any>} */
        const input = {
            kind: 'archiveBase64',
            fileName: requireNonEmptyString(item.fileName, `items[${index}].fileName`),
            contentBase64: requireNonEmptyString(item.contentBase64, `items[${index}].contentBase64`),
            source,
        };
        const sha256 = String(item.sha256 || '').trim();
        if (sha256) {
            input.sha256 = sha256;
        }
        return {
            index,
            ...(skillName ? { skillName } : {}),
            input,
        };
    }

    throw new Error(`Unsupported embedded Agent Skill bundle format: ${bundleFormat}`);
}

/**
 * @param {unknown} embedded
 * @param {{ kind: string; id: string; label: string }} fallbackSource
 */
function normalizeEmbeddedSkills(embedded, fallbackSource) {
    if (embedded === null || embedded === undefined) {
        return [];
    }

    const payload = requirePlainObject(embedded);
    if (Number(payload.version) !== EMBEDDED_SKILLS_VERSION) {
        throw new Error(`Unsupported embedded Agent Skill schema version: ${payload.version}`);
    }

    if (payload.items === null || payload.items === undefined) {
        return [];
    }

    if (!Array.isArray(payload.items)) {
        throw new Error('Embedded Agent Skill items must be an array');
    }

    return payload.items.map((item, index) => normalizeEmbeddedItem(item, index, fallbackSource));
}

/**
 * @param {any} preset
 * @param {{ apiId: string; name: string }} source
 */
export function extractPresetEmbeddedSkills(preset, source) {
    const label = String(source.name || '').trim() || t`Imported preset`;
    return normalizeEmbeddedSkills(preset?.extensions?.tauritavern?.skills, {
        kind: 'preset',
        id: buildPresetSkillSourceId(source.apiId, label),
        label,
    });
}

/**
 * @param {any} character
 * @param {{ label: string; avatarFileName?: string; characterId?: string }} source
 */
export function extractCharacterEmbeddedSkills(character, source) {
    const embedded = character?.data?.extensions?.tauritavern?.skills
        ?? character?.extensions?.tauritavern?.skills;
    const label = String(source.label || character?.name || character?.data?.name || '').trim() || t`Imported character`;
    return normalizeEmbeddedSkills(embedded, {
        kind: 'character',
        id: buildCharacterSkillSourceId(source.avatarFileName || source.characterId || label),
        label,
    });
}

/**
 * @param {unknown} apiId
 * @param {unknown} name
 */
function buildPresetSkillSourceId(apiId, name) {
    return `preset:${requireNonEmptyString(apiId, 'apiId')}:${requireNonEmptyString(name, 'preset name')}`;
}

/**
 * @param {unknown} value
 */
function buildCharacterSkillSourceId(value) {
    const text = String(value ?? '');
    const characterId = text.endsWith('.png')
        ? characterStemFromAvatarFileName(text, 'character avatar', { required: true })
        : requireNonEmptyString(value, 'character id');
    return `character:${characterId}`;
}

function getSkillApi() {
    const hostAbi = window.__TAURITAVERN__;
    if (!hostAbi) {
        return null;
    }

    const skillApi = hostAbi.api?.skill;
    if (!skillApi || typeof skillApi !== 'object') {
        throw new Error('TauriTavern Agent Skill API is not available');
    }

    if (typeof skillApi.previewImport !== 'function' || typeof skillApi.installImport !== 'function') {
        throw new Error('TauriTavern Agent Skill API is incomplete');
    }

    return skillApi;
}

/**
 * @param {number} bytes
 */
function formatBytes(bytes) {
    if (!Number.isFinite(bytes) || bytes <= 0) {
        return '0 B';
    }

    const units = ['B', 'KiB', 'MiB', 'GiB'];
    let value = bytes;
    let unitIndex = 0;
    while (value >= 1024 && unitIndex < units.length - 1) {
        value /= 1024;
        unitIndex++;
    }

    return `${value.toFixed(value >= 10 || unitIndex === 0 ? 0 : 1)} ${units[unitIndex]}`;
}

/**
 * @param {any} preview
 */
function getConflictLabel(preview) {
    const kind = String(preview?.conflict?.kind || '');
    if (kind === 'new') {
        return t`New Agent Skill`;
    }
    if (kind === 'same') {
        return t`Already installed`;
    }
    if (kind === 'different') {
        return t`Different installed version`;
    }

    return kind || t`Unknown`;
}

/**
 * @param {{ preview: any; item: any }[]} previews
 * @param {string} sourceLabel
 */
function buildPreviewPopupContent(previews, sourceLabel) {
    const { root, list } = createEmbeddedImportShell({
        rootClass: 'tauritavern-agent-skill-import',
        titleText: t`Import embedded Agent Skills?`,
        sourceLabel,
    });

    for (const entry of previews) {
        const preview = entry.preview;
        const skill = preview?.skill || {};
        const conflictKind = String(preview?.conflict?.kind || '');

        const item = createEmbeddedImportSection();
        list.append(item);

        const header = document.createElement('div');
        header.style.display = 'flex';
        header.style.gap = '0.6rem';
        header.style.alignItems = 'center';
        header.style.justifyContent = 'space-between';
        item.append(header);

        const title = appendText(header, 'strong', String(skill.displayName || skill.name || t`Unnamed Skill`));
        title.style.overflowWrap = 'anywhere';

        const conflict = appendText(header, 'span', getConflictLabel(preview));
        conflict.style.fontSize = '0.9em';
        conflict.style.opacity = '0.8';

        const description = appendText(item, 'div', String(skill.description || ''));
        description.style.overflowWrap = 'anywhere';

        const totalBytes = Number(skill.totalBytes || 0);
        const metadata = [
            t`${Number(skill.fileCount || 0)} files`,
            formatBytes(totalBytes),
        ];
        if (skill.hasScripts) {
            metadata.push(t`scripts stored only`);
        }
        if (skill.hasBinary) {
            metadata.push(t`binary files`);
        }

        const meta = appendText(item, 'div', metadata.join(' · '));
        meta.style.fontSize = '0.9em';
        meta.style.opacity = '0.8';

        if (Array.isArray(preview.warnings) && preview.warnings.length > 0) {
            const warnings = document.createElement('ul');
            warnings.style.margin = '0.25rem 0 0 1rem';
            for (const warning of preview.warnings) {
                appendText(warnings, 'li', translate(String(warning)));
            }
            item.append(warnings);
        }

        const details = document.createElement('details');
        const summary = appendText(details, 'summary', t`Files`);
        summary.style.cursor = 'pointer';
        const files = document.createElement('ul');
        files.style.margin = '0.25rem 0 0 1rem';
        for (const file of Array.isArray(preview.files) ? preview.files : []) {
            appendText(files, 'li', `${String(file.path || '')} (${formatBytes(Number(file.sizeBytes || 0))})`);
        }
        details.append(files);
        item.append(details);

        appendConflictActionRow({
            parent: item,
            conflictKind,
            itemIndex: entry.item.index,
            importDataAttr: 'skillImportIndex',
            conflictDataAttr: 'skillConflictIndex',
            unchangedText: t`Link source`,
        });
    }

    return root;
}

/**
 * @param {HTMLElement} root
 * @param {{ preview: any; item: any }[]} previews
 */
function collectImportDecisions(root, previews) {
    const decisions = [];
    for (const entry of previews) {
        const conflictKind = String(entry.preview?.conflict?.kind || '');
        if (conflictKind === 'new') {
            const checkbox = root.querySelector(`[data-skill-import-index="${entry.item.index}"]`);
            if (checkbox instanceof HTMLInputElement && checkbox.checked) {
                decisions.push({ item: entry.item });
            }
            continue;
        }

        if (conflictKind === 'different') {
            const select = root.querySelector(`[data-skill-conflict-index="${entry.item.index}"]`);
            if (select instanceof HTMLSelectElement && select.value === 'replace') {
                decisions.push({ item: entry.item, conflictStrategy: 'replace' });
            }
            continue;
        }

        if (conflictKind === 'same') {
            decisions.push({ item: entry.item });
        }
    }

    return decisions;
}

/**
 * @param {{ preview: any; item: any }[]} previews
 * @param {string} sourceLabel
 */
async function showImportPopup(previews, sourceLabel) {
    const root = buildPreviewPopupContent(previews, sourceLabel);
    return showEmbeddedImportPopup({
        root,
        popupClass: 'tauritavern-agent-skill-import-popup',
        hasImportable: hasImportablePreviews(previews),
        confirmButtonText: t`Import or link selected Skills`,
        collectDecisions: () => collectImportDecisions(root, previews),
    });
}

/**
 * @param {{ preview: any; item: any }[]} previews
 */
function hasImportablePreviews(previews) {
    return previews.some(entry => {
        const kind = String(entry.preview?.conflict?.kind || '');
        return kind === 'new' || kind === 'different' || kind === 'same';
    });
}

/**
 * @param {any[]} results
 */
function reportInstallResults(results) {
    const installed = results.filter(result => result?.action === 'installed').length;
    const replaced = results.filter(result => result?.action === 'replaced').length;
    const unchanged = results.filter(result => result?.action === 'already_installed').length;

    const parts = [];
    if (installed) {
        parts.push(t`${installed} installed`);
    }
    if (replaced) {
        parts.push(t`${replaced} replaced`);
    }
    if (unchanged) {
        parts.push(t`${unchanged} unchanged`);
    }

    getToastr().success(parts.join(', ') || t`Agent Skills imported`, t`Agent Skills`);
}

/**
 * @param {unknown} error
 */
function reportEmbeddedSkillError(error) {
    console.error('Agent Skill embedded import failed', error);
    const message = extractErrorText(error) || t`Unknown error`;
    getToastr().error(message, t`Agent Skill import failed`);
}

/**
 * @param {any} item
 */
function embeddedSkillItemLabel(item) {
    const input = item?.input || {};
    const label = String(item?.skillName || input?.fileName || input?.source?.label || input?.source?.id || '').trim();
    if (label) {
        return label;
    }
    return t`Item ${Number(item?.index || 0) + 1}`;
}

/**
 * @param {'preview' | 'install'} phase
 * @param {any} item
 * @param {unknown} error
 */
function reportEmbeddedSkillItemError(phase, item, error) {
    console.error(`Agent Skill embedded ${phase} failed`, { item, error });
    const message = extractErrorText(error) || t`Unknown error`;
    const title = phase === 'preview' ? t`Agent Skill preview failed` : t`Agent Skill install failed`;
    getToastr().error(`${embeddedSkillItemLabel(item)}: ${message}`, title);
}

/**
 * @param {string} avatarFileName
 */
function characterIdFromAvatarName(avatarFileName) {
    return characterStemFromAvatarFileName(avatarFileName, 'avatarFileName', { required: true });
}

/**
 * @param {{ items: any[]; sourceLabel: string; storageKey: string; targetScope: any }} options
 */
async function previewAndPromptEmbeddedSkills({ items, sourceLabel, storageKey, targetScope }) {
    const skillApi = getSkillApi();
    if (!skillApi || items.length === 0) {
        return;
    }

    if (hasSkillImportReminder(storageKey)) {
        return;
    }

    const previews = [];
    let hadItemError = false;
    for (const item of items) {
        try {
            const preview = await skillApi.previewImport({ input: item.input, targetScope });
            previews.push({ item, preview });
        } catch (error) {
            hadItemError = true;
            reportEmbeddedSkillItemError('preview', item, error);
        }
    }
    if (previews.length === 0) {
        return;
    }

    const decisions = await showImportPopup(previews, sourceLabel);
    if (decisions === null) {
        if (!hadItemError) {
            setSkillImportReminder(storageKey);
        }
        return;
    }

    if (decisions.length === 0) {
        if (!hadItemError) {
            setSkillImportReminder(storageKey);
        }
        if (hasImportablePreviews(previews)) {
            getToastr().info(t`No Agent Skills imported`);
        }
        return;
    }

    const results = [];
    for (const decision of decisions) {
        const request = /** @type {any} */ ({
            input: decision.item.input,
            targetScope,
        });
        if (decision.conflictStrategy !== undefined) {
            request.conflictStrategy = decision.conflictStrategy;
        }
        try {
            const result = await skillApi.installImport(request);
            results.push(result);
        } catch (error) {
            hadItemError = true;
            reportEmbeddedSkillItemError('install', decision.item, error);
        }
    }

    if (results.length > 0) {
        reportInstallResults(results);
    }
    if (!hadItemError) {
        setSkillImportReminder(storageKey);
    }
}

/**
 * @param {{ apiId: string; name: string; preset: any }} options
 */
export async function maybePromptForPresetEmbeddedSkills({ apiId, name, preset }) {
    try {
        if (!getSkillApi()) {
            return;
        }

        const embedded = preset?.extensions?.tauritavern?.skills;
        const items = extractPresetEmbeddedSkills(preset, { apiId, name });
        if (items.length === 0) {
            return;
        }

        const hash = fnv1aHex(stableStringify(embedded));
        const storageKey = buildSkillImportReminderKey(['AlertSkillPreset', apiId, name, hash]);
        await previewAndPromptEmbeddedSkills({
            items,
            sourceLabel: String(name || t`Imported preset`),
            storageKey,
            targetScope: { kind: 'preset', apiId, name },
        });
    } catch (error) {
        reportEmbeddedSkillError(error);
    }
}

/**
 * @param {{ avatarFileName: string; label: string; loadCharacter: () => Promise<any> }} options
 */
export async function maybePromptForCharacterEmbeddedSkills({ avatarFileName, label, loadCharacter }) {
    try {
        if (!getSkillApi()) {
            return;
        }

        if (typeof loadCharacter !== 'function') {
            throw new Error('loadCharacter is required');
        }

        const character = await loadCharacter();
        const embedded = character?.data?.extensions?.tauritavern?.skills
            ?? character?.extensions?.tauritavern?.skills;
        const items = extractCharacterEmbeddedSkills(character, { label, avatarFileName });
        if (items.length === 0) {
            return;
        }

        const hash = fnv1aHex(stableStringify(embedded));
        const storageKey = buildSkillImportReminderKey(['AlertSkillCharacter', avatarFileName, hash]);
        await previewAndPromptEmbeddedSkills({
            items,
            sourceLabel: String(label || character?.name || character?.data?.name || t`Imported character`),
            storageKey,
            targetScope: { kind: 'character', characterId: characterIdFromAvatarName(avatarFileName) },
        });
    } catch (error) {
        reportEmbeddedSkillError(error);
    }
}
