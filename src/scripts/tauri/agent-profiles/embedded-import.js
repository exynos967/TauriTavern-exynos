// @ts-check

import { t } from '../../i18n.js';
import { sanitizePortableAgentProfile } from '../../tauritavern/agent/agent-profile-portable.js';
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
    maybePromptForCharacterEmbeddedImport,
    maybePromptForPresetEmbeddedImport,
    reportEmbeddedImportError,
    requireNonEmptyString,
    requirePlainObject,
    showImportPopup,
    stableStringify,
} from '../agent-skills/embedded-import-shared.js';
import { hasSkillImportReminder, setSkillImportReminder } from '../agent-skills/reminders.js';

const EMBEDDED_PROFILES_VERSION = 1;
const EMBEDDED_PROFILE_LABEL = 'Agent Profile';
const EMBEDDED_PROFILE_PAYLOAD_LABEL = 'Embedded Agent Profile payload';

/**
 * @param {unknown} embedded
 */
function normalizeEmbeddedProfiles(embedded) {
    return extractEmbeddedImportItems(embedded, {
        label: EMBEDDED_PROFILE_LABEL,
        version: EMBEDDED_PROFILES_VERSION,
    }).map((item, index) => {
        const object = requirePlainObject(item, EMBEDDED_PROFILE_PAYLOAD_LABEL);
        const profile = sanitizePortableAgentProfile(requirePlainObject(object.profile, EMBEDDED_PROFILE_PAYLOAD_LABEL));
        const id = requireNonEmptyString(profile.id, `items[${index}].profile.id`);
        if (id === 'default-writer') {
            throw new Error('Embedded Agent Profile cannot replace built-in profile: default-writer');
        }
        return { index, profile };
    });
}

/**
 * @param {any} preset
 */
export function extractPresetEmbeddedProfiles(preset) {
    return normalizeEmbeddedProfiles(preset?.extensions?.tauritavern?.agentProfiles);
}

/**
 * @param {any} character
 */
export function extractCharacterEmbeddedProfiles(character) {
    return normalizeEmbeddedProfiles(
        character?.data?.extensions?.tauritavern?.agentProfiles
        ?? character?.extensions?.tauritavern?.agentProfiles,
    );
}

function getAgentProfileApi() {
    return getEmbeddedImportApi({
        select: hostAbi => hostAbi.api?.agent?.profiles,
        label: EMBEDDED_PROFILE_LABEL,
        requiredMethods: ['load', 'save'],
    });
}

/**
 * @param {any} profile
 */
function profileTitle(profile) {
    return String(profile.displayName || profile.id || t`Unnamed Agent Profile`);
}

/**
 * @param {any} existing
 * @param {any} profile
 */
function profileConflictKind(existing, profile) {
    if (!existing) {
        return 'new';
    }
    return stableStringify(existing) === stableStringify(profile) ? 'same' : 'different';
}

/**
 * @param {{ item: any; existing: any; conflictKind: string }[]} previews
 * @param {string} sourceLabel
 */
function buildPreviewPopupContent(previews, sourceLabel) {
    const { root, list } = createEmbeddedImportShell({
        rootClass: 'tauritavern-agent-profile-import',
        titleText: t`Import embedded Agent Profiles?`,
        sourceLabel,
    });

    for (const entry of previews) {
        const profile = entry.item.profile;
        const section = createEmbeddedImportSection();
        list.append(section);

        appendEmbeddedImportHeader({
            parent: section,
            titleText: profileTitle(profile),
            statusText: getEmbeddedImportConflictLabel(entry.conflictKind, {
                newLabel: t`New Agent Profile`,
            }),
            gap: '0.75rem',
        });

        const id = appendText(section, 'div', String(profile.id));
        id.style.fontSize = '0.9em';
        id.style.opacity = '0.8';
        id.style.overflowWrap = 'anywhere';

        const description = String(profile.description || '').trim();
        if (description) {
            const desc = appendText(section, 'div', description);
            desc.style.overflowWrap = 'anywhere';
        }

        appendConflictActionRow({
            parent: section,
            conflictKind: entry.conflictKind,
            itemIndex: entry.item.index,
            importDataAttr: 'profileImportIndex',
            conflictDataAttr: 'profileConflictIndex',
            unchangedText: t`No action needed`,
        });
    }

    return root;
}

/**
 * @param {{ items: any[]; sourceLabel: string; storageKey: string }} options
 */
async function previewAndPromptEmbeddedProfiles({ items, sourceLabel, storageKey }) {
    const profileApi = getAgentProfileApi();
    if (!profileApi || items.length === 0) {
        return;
    }

    if (hasSkillImportReminder(storageKey)) {
        return;
    }

    const previews = [];
    for (const item of items) {
        const existing = (await profileApi.load({ profileId: item.profile.id }))?.profile || null;
        previews.push({
            item,
            existing,
            conflictKind: profileConflictKind(existing, item.profile),
        });
    }

    const decisions = await showImportPopup({
        previews,
        sourceLabel,
        buildContent: buildPreviewPopupContent,
        popupClass: 'tauritavern-agent-profile-import-popup',
        confirmButtonText: t`Import selected Profiles`,
        getConflictKind: entry => entry.conflictKind,
        importAttr: 'data-profile-import-index',
        conflictAttr: 'data-profile-conflict-index',
        mapDecision: entry => entry.item,
    });
    if (decisions === null) {
        setSkillImportReminder(storageKey);
        return;
    }

    for (const item of decisions) {
        await profileApi.save({ profile: item.profile });
    }
    if (decisions.length > 0) {
        getToastr().success(t`${decisions.length} Agent Profile(s) imported`, t`Agent Profiles`);
    }
    setSkillImportReminder(storageKey);
}

/**
 * @param {unknown} error
 */
function reportEmbeddedProfileError(error) {
    reportEmbeddedImportError(error, {
        logMessage: 'Agent Profile embedded import failed',
        title: t`Agent Profile import failed`,
    });
}

/**
 * @param {{ apiId: string; name: string; preset: any }} options
 */
export async function maybePromptForPresetEmbeddedProfiles({ apiId, name, preset }) {
    return maybePromptForPresetEmbeddedImport({
        getApi: getAgentProfileApi,
        reportError: reportEmbeddedProfileError,
        apiId,
        name,
        preset,
        extensionKey: 'agentProfiles',
        reminderPrefix: 'AlertProfilePreset',
        extractItems: () => extractPresetEmbeddedProfiles(preset),
        prompt: previewAndPromptEmbeddedProfiles,
    });
}

/**
 * @param {{ avatarFileName: string; label: string; loadCharacter: () => Promise<any> }} options
 */
export async function maybePromptForCharacterEmbeddedProfiles({ avatarFileName, label, loadCharacter }) {
    return maybePromptForCharacterEmbeddedImport({
        getApi: getAgentProfileApi,
        reportError: reportEmbeddedProfileError,
        avatarFileName,
        label,
        loadCharacter,
        extensionKey: 'agentProfiles',
        reminderPrefix: 'AlertProfileCharacter',
        extractItems: extractCharacterEmbeddedProfiles,
        prompt: previewAndPromptEmbeddedProfiles,
    });
}
