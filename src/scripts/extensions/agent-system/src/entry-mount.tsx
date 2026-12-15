import { AgentSystemEntryApp } from './AgentSystemEntryApp';
import { createAgentSystemEntryController } from './AgentSystemEntryController';
import { reportAgentSystemError, requireAgentApi } from './host-api';
import { translateAgentSystem as tr } from './i18n';
import {
    loadAgentSystemSettings as loadSettings,
    patchAgentSystemSettings as patchSettings,
    subscribeAgentSystemSettings as subscribeSettings,
} from '../../../tauritavern/agent/agent-system-settings.js';
import { subscribeAgentProfilesChanged } from '../../../tauritavern/agent/agent-profile-events.js';
import { mountStrictRoot } from '../../../tauri/ui/mount';

export async function mountAgentSystemEntryExpanded(
    container: HTMLElement,
    shell: HTMLElement,
    content: HTMLElement,
    onOpenPanel: () => void,
): Promise<void> {
    const wasOpen = content.style.display !== 'none';
    const mount = document.createElement('div');
    mount.id = 'agent_system_mount';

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

    shell.remove();
    container.appendChild(mount);
    mountStrictRoot(
        mount,
        <AgentSystemEntryApp controller={controller} tr={tr} onOpenPanel={onOpenPanel} />,
    );
    if (wasOpen) {
        requestAnimationFrame(() => {
            const nextContent = mount.querySelector('#agent_system_settings .inline-drawer-content');
            const nextIcon = mount.querySelector('#agent_system_settings .inline-drawer-icon');
            if (nextContent instanceof HTMLElement) {
                nextContent.style.display = 'block';
            }
            if (nextIcon instanceof HTMLElement) {
                nextIcon.classList.remove('down', 'fa-circle-chevron-down');
                nextIcon.classList.add('up', 'fa-circle-chevron-up');
            }
        });
    }
    await controller.init();
}
