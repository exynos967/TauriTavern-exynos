import {
    ensureAgentPanelStylesheet,
    reportAgentSystemError,
    waitForHostReady,
} from './host-api';
import { translateAgentSystem as tr } from './i18n';
import { mountChatInputAgentToggle } from './chat-input-toggle';
import { mountEmbeddedAssetButtons } from './embedded-assets-buttons';
import {
    loadAgentSystemSettings as loadSettings,
    subscribeAgentSystemSettings as subscribeSettings,
} from '../../../tauritavern/agent/agent-system-settings.js';
import {
    getActiveAgentRun,
    subscribeAgentRunState,
} from '../../../tauritavern/agent/agent-run-controller.js';
import { startModelTargetLlmConnectionSync, syncSavedModelTargetLlmConnections } from './model-target-connection';

function openAgentSystemPanelLazy(): void {
    void import('./panel-popup')
        .then(({ openAgentSystemPanel }) => openAgentSystemPanel())
        .catch(reportAgentSystemError);
}

function mountAgentSystemEntryLazyShell(container: HTMLElement): void {
    if (document.getElementById('agent_system_mount') || document.getElementById('agent_system_settings')) {
        return;
    }

    const shell = document.createElement('div');
    shell.id = 'agent_system_settings';
    shell.className = 'ttas-root';
    const drawer = document.createElement('div');
    drawer.className = 'inline-drawer';
    const header = document.createElement('div');
    header.className = 'inline-drawer-toggle inline-drawer-header';
    const bold = document.createElement('b');
    bold.textContent = tr('agentSystem');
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
            const { mountAgentSystemEntryExpanded } = await import('./entry-mount');
            await mountAgentSystemEntryExpanded(container, shell, content, openAgentSystemPanelLazy);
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

async function mountAgentRunTimelineLazy(): Promise<void> {
    let timelineLoading: Promise<void> | null = null;
    const ensureMounted = (): Promise<void> => {
        if (timelineLoading) {
            return timelineLoading;
        }
        timelineLoading = import('./run-timeline-panel')
            .then(({ mountAgentRunTimelinePanel }) => mountAgentRunTimelinePanel())
            .catch((error) => {
                timelineLoading = null;
                reportAgentSystemError(error);
            });
        return timelineLoading;
    };

    subscribeSettings((next) => {
        if (next?.agentModeEnabled) {
            void ensureMounted();
        }
    });
    subscribeAgentRunState((state) => {
        if (state?.activeRun) {
            void ensureMounted();
        }
    });

    const settings = await loadSettings();
    if (settings?.agentModeEnabled || getActiveAgentRun()) {
        await ensureMounted();
    }
}

async function mountAgentSystem(): Promise<void> {
    await waitForHostReady();
    startModelTargetLlmConnectionSync();
    await syncSavedModelTargetLlmConnections();

    const container = document.getElementById('agent_system_container');
    if (!(container instanceof HTMLElement)) {
        throw new Error(tr('mountContainerNotFound'));
    }

    mountAgentSystemEntryLazyShell(container);
    mountSkillManagerLazyShell();
    mountEmbeddedAssetButtons();
    await Promise.all([
        mountChatInputAgentToggle(),
        mountAgentRunTimelineLazy(),
    ]);
}

// Top-level await propagates startup failures after every independent mount
// has been started in contract order.
await mountAgentSystem();
