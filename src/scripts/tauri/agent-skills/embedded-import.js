// @ts-check

import { t, translate } from '../../i18n.js';
import { extractErrorText } from '../../util/command-error-utils.js';
import { normalizeSkillInlineFile } from '../../../tauri/main/api/skill-normalizers.js';
import { characterStemFromAvatarFileName } from '../../../tauri/main/services/characters/character-identity.js';
import {
    appendConflictActionRow,
    appendEmbeddedImportHeader,
    appendText,
    createEmbeddedImportSection,
    createEmbeddedImportShell,
    extractEmbeddedImportItems,
    getEmbeddedImportApi,
    getEmbeddedImportConflictLabel,
    getToastr,
    hasImportablePreviews,
    maybePromptForCharacterEmbeddedImport,
    maybePromptForPresetEmbeddedImport,
    reportEmbeddedImportError,
    requireNonEmptyString,
    requirePlainObject,
    showImportPopup,
} from './embedded-import-shared.js';
import { hasSkillImportReminder, setSkillImportReminder } from './reminders.js';

const EMBEDDED_SKILLS_VERSION = 1;
const EMBEDDED_SKILL_LABEL = 'Agent Skill';
const EMBEDDED_SKILL_PAYLOAD_LABEL = 'Embedded Agent Skill payload';
const INLINE_FILES_BUNDLE_FORMAT = 'inline-files-v1';
const ARCHIVE_BASE64_BUNDLE_FORMAT = 'ttskill-archive-base64-v1';

/**
 * @param {unknown} value
 * @param {{ kind: string; id: string; label: string }} fallbackSource
 */
function normalizeEmbeddedSource(value, fallbackSource) {
    const source = value === null || value === undefined
        ? /** @type {Record<string, any>} */ ({})
        : requirePlainObject(value, EMBEDDED_SKILL_PAYLOAD_LABEL);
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
 * @param {number} index
 * @param {{ kind: string; id: string; label: string }} fallbackSource
 */
function normalizeEmbeddedItem(value, index, fallbackSource) {
    const item = requirePlainObject(value, EMBEDDED_SKILL_PAYLOAD_LABEL);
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
                files: item.files.map(normalizeSkillInlineFile),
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
    return extractEmbeddedImportItems(embedded, {
        label: EMBEDDED_SKILL_LABEL,
        version: EMBEDDED_SKILLS_VERSION,
        allowNullItems: true,
    }).map((item, index) => normalizeEmbeddedItem(item, index, fallbackSource));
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
    return getEmbeddedImportApi({
        select: hostAbi => hostAbi.api?.skill,
        label: EMBEDDED_SKILL_LABEL,
        requiredMethods: ['previewImport', 'installImport'],
    });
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
 * @param {{ preview: any }} entry
 */
function skillConflictKind(entry) {
    return String(entry.preview?.conflict?.kind || '');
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
        const conflictKind = skillConflictKind(entry);

        const item = createEmbeddedImportSection();
        list.append(item);

        appendEmbeddedImportHeader({
            parent: item,
            titleText: String(skill.displayName || skill.name || t`Unnamed Skill`),
            statusText: getEmbeddedImportConflictLabel(conflictKind, {
                newLabel: t`New Agent Skill`,
                unknownLabel: t`Unknown`,
            }),
            gap: '0.6rem',
            alignItems: 'center',
            statusFontSize: '0.9em',
        });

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
    reportEmbeddedImportError(error, {
        logMessage: 'Agent Skill embedded import failed',
        title: t`Agent Skill import failed`,
    });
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

    const decisions = await showImportPopup({
        previews,
        sourceLabel,
        buildContent: buildPreviewPopupContent,
        popupClass: 'tauritavern-agent-skill-import-popup',
        confirmButtonText: t`Import or link selected Skills`,
        getConflictKind: skillConflictKind,
        importAttr: 'data-skill-import-index',
        conflictAttr: 'data-skill-conflict-index',
        includeSame: true,
        mapDecision: (entry, action) => (
            /** @type {{ item: any; conflictStrategy?: 'replace' }} */ (
                action === 'replace' ? { item: entry.item, conflictStrategy: 'replace' } : { item: entry.item }
            )
        ),
    });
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
        if (hasImportablePreviews(previews, { getConflictKind: skillConflictKind, includeSame: true })) {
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
    return maybePromptForPresetEmbeddedImport({
        getApi: getSkillApi,
        reportError: reportEmbeddedSkillError,
        apiId,
        name,
        preset,
        extensionKey: 'skills',
        reminderPrefix: 'AlertSkillPreset',
        extractItems: () => extractPresetEmbeddedSkills(preset, { apiId, name }),
        prompt: options => previewAndPromptEmbeddedSkills({
            ...options,
            targetScope: { kind: 'preset', apiId, name },
        }),
    });
}

/**
 * @param {{ avatarFileName: string; label: string; loadCharacter: () => Promise<any> }} options
 */
export async function maybePromptForCharacterEmbeddedSkills({ avatarFileName, label, loadCharacter }) {
    return maybePromptForCharacterEmbeddedImport({
        getApi: getSkillApi,
        reportError: reportEmbeddedSkillError,
        avatarFileName,
        label,
        loadCharacter,
        extensionKey: 'skills',
        reminderPrefix: 'AlertSkillCharacter',
        extractItems: character => extractCharacterEmbeddedSkills(character, { label, avatarFileName }),
        prompt: options => previewAndPromptEmbeddedSkills({
            ...options,
            targetScope: { kind: 'character', characterId: characterIdFromAvatarName(avatarFileName) },
        }),
    });
}
