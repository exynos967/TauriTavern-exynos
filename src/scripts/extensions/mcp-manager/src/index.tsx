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

    const shell = document.createElement('section');
    shell.id = 'mcp_manager_settings';
    shell.className = 'tt-mcp-root';
    const drawer = document.createElement('div');
    drawer.className = 'inline-drawer';
    const header = document.createElement('div');
    header.className = 'inline-drawer-toggle inline-drawer-header tt-mcp-drawer-header';
    const title = document.createElement('span');
    title.className = 'tt-mcp-title';
    const plugIcon = document.createElement('i');
    plugIcon.className = 'fa-solid fa-plug-circle-bolt';
    plugIcon.setAttribute('aria-hidden', 'true');
    const bold = document.createElement('b');
    bold.textContent = tr('mcp');
    title.append(plugIcon, bold);
    const chevron = document.createElement('div');
    chevron.className = 'inline-drawer-icon fa-solid fa-circle-chevron-down down';
    header.append(title, chevron);
    const content = document.createElement('div');
    content.className = 'inline-drawer-content';
    drawer.append(header, content);
    shell.append(drawer);
    container.append(shell);

    let mountPromise: Promise<void> | null = null;
    const mountOnExpand = () => {
        if (mountPromise) {
            return;
        }
        mountPromise = (async () => {
            const { mountMcpManagerExpanded } = await import('./mount-entry');
            await mountMcpManagerExpanded(container, shell, content);
        })().catch((error) => {
            mountPromise = null;
            console.error('[McpManager] Failed to mount on expand:', error);
            window.toastr?.error?.(errorText(error, tr('unknownError')));
        });
    };

    header.addEventListener('click', mountOnExpand, { once: true });
}

await mountMcpManager();
