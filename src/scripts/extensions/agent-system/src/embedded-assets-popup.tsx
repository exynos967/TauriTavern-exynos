import { EmbeddedAssetsApp } from './EmbeddedAssetsApp';
import { openReactDialog } from './dialog-host';
import {
    buildSkillOptions,
    type EmbeddedAssetsActions,
    type EmbeddedAssetsInitial,
    type EmbeddedAssetTargetInput,
    type SkillOption,
} from './EmbeddedAssetsContract';
import {
    embedProfile,
    embedSkill,
    readEmbeddedAssets,
    removeEmbeddedProfile,
    removeEmbeddedSkill,
} from './embedded-assets';
import { reportAgentSystemError, requireAgentApi, requireSkillApi } from './host-api';
import { translateAgentSystem as tr } from './i18n';

let activePanel: HTMLDialogElement | null = null;

async function loadInitial(target: EmbeddedAssetTargetInput): Promise<EmbeddedAssetsInitial> {
    const [profileResult, skills, embedded] = await Promise.all([
        requireAgentApi().profiles.list(),
        requireSkillApi().list({ scope: { kind: 'all' } }),
        Promise.resolve(readEmbeddedAssets(target)),
    ]);
    return {
        targetInfo: embedded.target,
        profiles: Array.isArray(profileResult?.profiles) ? profileResult.profiles : [],
        skills: buildSkillOptions(skills),
        embeddedProfiles: embedded.profiles,
        embeddedSkills: embedded.skills,
    };
}

function createActions(target: EmbeddedAssetTargetInput): EmbeddedAssetsActions {
    return {
        embedProfile: async (profileId) => {
            const result = await requireAgentApi().profiles.load({ profileId });
            const profile = result?.profile ?? null;
            if (!profile) {
                throw new Error(tr('agentProfileNotFound', { id: profileId }));
            }
            await embedProfile(target, profile);
            return profile.id;
        },
        embedSkill: (skill: SkillOption) => embedSkill(target, { scope: skill.scope, name: skill.name }),
        removeProfile: (profileId) => removeEmbeddedProfile(target, profileId),
        removeSkill: (skillName) => removeEmbeddedSkill(target, skillName),
        readEmbedded: () => readEmbeddedAssets(target),
        toastSuccess: (message) => {
            window.toastr?.success?.(message);
        },
        reportError: reportAgentSystemError,
    };
}

export function openEmbeddedAssetsPanel(target: EmbeddedAssetTargetInput): void {
    if (activePanel?.open) {
        activePanel.focus();
        return;
    }

    let dialog: HTMLDialogElement | null = null;
    dialog = openReactDialog({
        dialogClassName: 'ttas-dialog ttas-embed-dialog',
        mountClassName: 'ttas-popup-mount ttas-embed-popup-mount',
        elementUnsupportedMessage: tr('agentAssetsElementUnsupported'),
        showModalUnsupportedMessage: tr('agentAssetsDialogUnsupported'),
        render: (close) => (
            <EmbeddedAssetsApp
                initialLoad={loadInitial(target)}
                actions={createActions(target)}
                tr={tr}
                onRequestClose={close}
            />
        ),
        onDispose: () => {
            if (activePanel === dialog) {
                activePanel = null;
            }
        },
    });
    activePanel = dialog;
}
