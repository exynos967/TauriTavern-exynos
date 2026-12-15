import {
    ensureAgentPanelStylesheet,
    reportAgentSystemError,
    requireAgentApi,
    waitForHostReady,
} from './host-api';
import { translateAgentSystem as tr } from './i18n';
import { mountChatInputAgentToggle } from './chat-input-toggle';
import { mountEmbeddedAssetButtons } from './embedded-assets-buttons';
import { mountAgentRunTimelinePanel } from './run-timeline-panel';
import {
    loadAgentSystemSettings as loadSettings,
    patchAgentSystemSettings as patchSettings,
    subscribeAgentSystemSettings as subscribeSettings,
} from '../../../tauritavern/agent/agent-system-settings.js';
import { startModelTargetLlmConnectionSync, syncSavedModelTargetLlmConnections } from './model-target-connection';
import { subscribeAgentProfilesChanged } from '../../../tauritavern/agent/agent-profile-events.js';
import { AgentSystemEntryApp } from './AgentSystemEntryApp';
import { createAgentSystemEntryController } from './AgentSystemEntryController';
import { mountStrictRoot } from '../../../tauri/ui/mount';

function openAgentSystemPanelLazy(): void {
    void import('./panel-popup')
        .then(({ openAgentSystemPanel }) => openAgentSystemPanel())
        .catch(reportAgentSystemError);
}

function mountSkillManagerLazyShell(): void {
    if (document.getElementById('skill_manager_settings_mount') || document.getElementById('skill_manager_settings')) {
        return;
    }
    const block = document.getElementById('rm_extensions_block');
    const agentContainer = block?.querySelector('#agent_system_container');
    if (!(block instanceof HTMLElement) || !(agentContainer instanceof HTMLElement)) {
        throw new Error(tr('mountContainerNotFound'));
    }

    let container = document.getElementById('skill_manager_container');
    if (!(container instanceof HTMLElement)) {
        container = document.createElement('div');
        container.id = 'skill_manager_container';
        container.className = 'extension_container';
        agentContainer.insertAdjacentElement('afterend', container);
    }

    const shell = document.createElement('div');
    shell.id = 'skill_manager_settings';
    shell.className = 'ttas-root ttas-skill-manager-settings';
    const drawer = document.createElement('div');
    drawer.className = 'inline-drawer';
    const header = document.createElement('div');
    header.className = 'inline-drawer-toggle inline-drawer-header';
    const bold = document.createElement('b');
    bold.textContent = tr('skillExtension');
    const icon = document.createElement('div');
    icon.className = 'inline-drawer-icon fa-solid fa-circle-chevron-down down';
    header.append(bold, icon);
    const content = document.createElement('div');
    content.className = 'inline-drawer-content';
    drawer.append(header, content);
    shell.appendChild(drawer);
    container.appendChild(shell);

    let loading: Promise<void> | null = null;
    const expand = () => {
        if (loading) return;
        loading = (async () => {
            ensureAgentPanelStylesheet();
            const wasOpen = content.style.display !== 'none';
            const { mountSkillManagerSettingsPanel } = await import('./skill-manager/settings-entry');
            shell.remove();
            mountSkillManagerSettingsPanel({ openImmediately: wasOpen });
        })().catch((error) => {
            loading = null;
            reportAgentSystemError(error);
        });
    };
    header.addEventListener('click', expand, { once: true });
    header.addEventListener('keydown', (event: KeyboardEvent) => {
        if (event.key === 'Enter' || event.key === ' ') expand();
    });
}

async function mountAgentSystem(): Promise<void> {
    await waitForHostReady();
    startModelTargetLlmConnectionSync();
    await syncSavedModelTargetLlmConnections();

    const container = document.getElementById('agent_system_container');
    if (!(container instanceof HTMLElement)) {
        throw new Error(tr('mountContainerNotFound'));
    }

    const mount = document.createElement('div');
    mount.id = 'agent_system_mount';
    container.appendChild(mount);

    const controller = createAgentSystemEntryController({
        loadSettings,
        patchSettings,
        subscribeSettings,
        listProfiles: async () => {
            const result = await requireAgentApi().profiles.list();
            return Array.isArray(result?.profiles) ? result.profiles : [];
        },
        subscribeProfilesChanged: subscribeAgentProfilesChanged,
        notifyError: reportAgentSystemError,
        notifyWarning: (message) => window.toastr?.warning?.(message),
        tr,
    });

    mountStrictRoot(
        mount,
        <AgentSystemEntryApp controller={controller} tr={tr} onOpenPanel={openAgentSystemPanelLazy} />,
    );

    const entryInitialization = controller.init().catch((error) => {
        reportAgentSystemError(error);
        throw error;
    });
    mountSkillManagerLazyShell();
    mountEmbeddedAssetButtons();
    await Promise.all([
        entryInitialization,
        mountChatInputAgentToggle(),
        mountAgentRunTimelinePanel(),
    ]);
}

// Top-level await propagates startup failures after every independent mount
// has been started in contract order.
await mountAgentSystem();
