import { mountLazyInlineDrawer } from '../../../tauri/ui/inline-drawer';
import {
    errorText,
    tr,
    waitForHostReady,
} from './host';

const CONTAINER_ID = 'mcp_manager_container';

function ensureContainer(): HTMLElement {
    const existing = document.getElementById(CONTAINER_ID);
    if (existing instanceof HTMLElement) {
        return existing;
    }

    const column = document.getElementById('extensions_settings2');
    if (!(column instanceof HTMLElement)) {
        throw new Error('SillyTavern extension settings column is unavailable');
    }

    const container = document.createElement('div');
    container.id = CONTAINER_ID;
    container.className = 'extension_container';

    const anchor = document.getElementById('skill_manager_container')
        ?? document.getElementById('agent_system_container');
    if (anchor?.parentElement === column) {
        anchor.insertAdjacentElement('afterend', container);
    } else {
        column.prepend(container);
    }
    return container;
}

async function mountMcpManager(): Promise<void> {
    await waitForHostReady();
    const container = ensureContainer();
    if (container.querySelector('#mcp_manager_settings')) {
        return;
    }

    mountLazyInlineDrawer({
        container,
        tagName: 'section',
        id: 'mcp_manager_settings',
        className: 'tt-mcp-root',
        headerClassName: 'tt-mcp-drawer-header',
        titleClassName: 'tt-mcp-title',
        iconClass: 'fa-solid fa-plug-circle-bolt',
        title: tr('mcp'),
        onExpand: async ({ shell, content }) => {
            const { mountMcpManagerExpanded } = await import('./mount-entry');
            await mountMcpManagerExpanded(container, shell, content);
        },
        onError: (error) => {
            console.error('[McpManager] Failed to mount on expand:', error);
            window.toastr?.error?.(errorText(error, tr('unknownError')));
        },
    });
}

await mountMcpManager();
