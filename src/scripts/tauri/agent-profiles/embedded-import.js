// @ts-check

import { t } from '../../i18n.js';
import { extractErrorText } from '../../util/command-error-utils.js';
import { sanitizePortableAgentProfile } from '../../tauritavern/agent/agent-profile-portable.js';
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
} from '../agent-skills/embedded-import-shared.js';
import { buildSkillImportReminderKey, hasSkillImportReminder, setSkillImportReminder } from '../agent-skills/reminders.js';

const EMBEDDED_PROFILES_VERSION = 1;

/**
 * @param {unknown} value
 * @returns {Record<string, any>}
 */
function requirePlainObject(value) {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
        throw new Error('Embedded Agent Profile payload must be an object');
    }

    return /** @type {Record<string, any>} */ (value);
}

/**
 * @param {unknown} embedded
 */
function normalizeEmbeddedProfiles(embedded) {
    if (embedded === null || embedded === undefined) {
        return [];
    }

    const payload = requirePlainObject(embedded);
    if (Number(payload.version) !== EMBEDDED_PROFILES_VERSION) {
        throw new Error(`Unsupported embedded Agent Profile schema version: ${payload.version}`);
    }
    if (!Array.isArray(payload.items)) {
        throw new Error('Embedded Agent Profile items must be an array');
    }

    return payload.items.map((item, index) => {
        const object = requirePlainObject(item);
        const profile = sanitizePortableAgentProfile(requirePlainObject(object.profile));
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
    const hostAbi = window.__TAURITAVERN__;
    if (!hostAbi) {
        return null;
    }

    const profileApi = hostAbi.api?.agent?.profiles;
    if (!profileApi || typeof profileApi !== 'object') {
        throw new Error('TauriTavern Agent Profile API is not available');
    }

    if (typeof profileApi.load !== 'function' || typeof profileApi.save !== 'function') {
        throw new Error('TauriTavern Agent Profile API is incomplete');
    }

    return profileApi;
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
 * @param {string} kind
 */
function conflictLabel(kind) {
    if (kind === 'new') {
        return t`New Agent Profile`;
    }
    if (kind === 'same') {
        return t`Already installed`;
    }
    if (kind === 'different') {
        return t`Different installed version`;
    }
    return kind;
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

        const header = document.createElement('div');
        header.style.display = 'flex';
        header.style.justifyContent = 'space-between';
        header.style.gap = '0.75rem';
        section.append(header);

        const name = appendText(header, 'strong', profileTitle(profile));
        name.style.overflowWrap = 'anywhere';

        const conflict = appendText(header, 'span', conflictLabel(entry.conflictKind));
        conflict.style.opacity = '0.8';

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
 * @param {HTMLElement} root
 * @param {{ item: any; existing: any; conflictKind: string }[]} previews
 */
function collectImportDecisions(root, previews) {
    const decisions = [];
    for (const entry of previews) {
        if (entry.conflictKind === 'new') {
            const checkbox = root.querySelector(`[data-profile-import-index="${entry.item.index}"]`);
            if (checkbox instanceof HTMLInputElement && checkbox.checked) {
                decisions.push(entry.item);
            }
            continue;
        }

        if (entry.conflictKind === 'different') {
            const select = root.querySelector(`[data-profile-conflict-index="${entry.item.index}"]`);
            if (select instanceof HTMLSelectElement && select.value === 'replace') {
                decisions.push(entry.item);
            }
        }
    }
    return decisions;
}

/**
 * @param {{ item: any; existing: any; conflictKind: string }[]} previews
 */
function hasImportablePreviews(previews) {
    return previews.some(entry => entry.conflictKind === 'new' || entry.conflictKind === 'different');
}

/**
 * @param {{ item: any; existing: any; conflictKind: string }[]} previews
 * @param {string} sourceLabel
 */
async function showImportPopup(previews, sourceLabel) {
    const root = buildPreviewPopupContent(previews, sourceLabel);
    return showEmbeddedImportPopup({
        root,
        popupClass: 'tauritavern-agent-profile-import-popup',
        hasImportable: hasImportablePreviews(previews),
        confirmButtonText: t`Import selected Profiles`,
        collectDecisions: () => collectImportDecisions(root, previews),
    });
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

    const decisions = await showImportPopup(previews, sourceLabel);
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
    console.error('Agent Profile embedded import failed', error);
    const message = extractErrorText(error) || t`Unknown error`;
    getToastr().error(message, t`Agent Profile import failed`);
}

/**
 * @param {{ apiId: string; name: string; preset: any }} options
 */
export async function maybePromptForPresetEmbeddedProfiles({ apiId, name, preset }) {
    try {
        if (!getAgentProfileApi()) {
            return;
        }

        const embedded = preset?.extensions?.tauritavern?.agentProfiles;
        const items = extractPresetEmbeddedProfiles(preset);
        if (items.length === 0) {
            return;
        }

        const hash = fnv1aHex(stableStringify(embedded));
        const storageKey = buildSkillImportReminderKey(['AlertProfilePreset', apiId, name, hash]);
        await previewAndPromptEmbeddedProfiles({
            items,
            sourceLabel: String(name || t`Imported preset`),
            storageKey,
        });
    } catch (error) {
        reportEmbeddedProfileError(error);
    }
}

/**
 * @param {{ avatarFileName: string; label: string; loadCharacter: () => Promise<any> }} options
 */
export async function maybePromptForCharacterEmbeddedProfiles({ avatarFileName, label, loadCharacter }) {
    try {
        if (!getAgentProfileApi()) {
            return;
        }

        if (typeof loadCharacter !== 'function') {
            throw new Error('loadCharacter is required');
        }

        const character = await loadCharacter();
        const embedded = character?.data?.extensions?.tauritavern?.agentProfiles
            ?? character?.extensions?.tauritavern?.agentProfiles;
        const items = extractCharacterEmbeddedProfiles(character);
        if (items.length === 0) {
            return;
        }

        const hash = fnv1aHex(stableStringify(embedded));
        const storageKey = buildSkillImportReminderKey(['AlertProfileCharacter', avatarFileName, hash]);
        await previewAndPromptEmbeddedProfiles({
            items,
            sourceLabel: String(label || character?.name || character?.data?.name || t`Imported character`),
            storageKey,
        });
    } catch (error) {
        reportEmbeddedProfileError(error);
    }
}
