import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';

import { openInlineDrawerOnNextFrame } from '../../../tauri/ui/inline-drawer';

import {
    confirmActivate,
    confirmRemove,
    errorText,
    requireMcpApi,
    tr,
} from './host';
import { McpManagerApp, type McpManagerActions } from './McpManagerApp';
import { ensureExaRecommendation } from './recommendation';
import { openAddServerDialog, openEditServerDialog } from './server-dialog';
import { openTestCallDialog } from './test-call-dialog';
import { openToolDialog } from './tool-dialog';

export async function mountMcpManagerExpanded(
    container: HTMLElement,
    shell: HTMLElement,
    content: HTMLElement,
): Promise<void> {
    const api = requireMcpApi();
    const listed = await api.servers.list();
    const store = window.__TAURITAVERN__?.api?.extension?.store;
    const recommendation = store
        ? await ensureExaRecommendation(listed, api.servers.create, store)
        : { initial: listed, error: new Error('TauriTavern extension store is unavailable') };
    const actions: McpManagerActions = {
        addServer: () => openAddServerDialog(api.servers.create),
        editServer: server => openEditServerDialog(server, api.servers.update),
        setState: api.servers.setState,
        remove: api.servers.remove,
        discover: api.servers.discover,
        refresh: api.servers.refresh,
        setPermission: api.tools.setPermission,
        setDescriptionOverride: api.tools.setDescriptionOverride,
        openToolDialog,
        openTestCall: servers => openTestCallDialog({
            servers,
            discover: api.servers.discover,
            refresh: api.servers.refresh,
            testCall: api.tools.testCall,
        }),
        confirmActivate,
        confirmRemove,
    };

    const wasOpen = content.style.display !== 'none';
    shell.remove();
    createRoot(container).render(
        <StrictMode>
            <McpManagerApp
                initial={recommendation.initial}
                initialError={recommendation.error ? errorText(recommendation.error, tr('unknownError')) : ''}
                actions={actions}
                tr={tr}
            />
        </StrictMode>,
    );
    if (wasOpen) {
        openInlineDrawerOnNextFrame(container, '#mcp_manager_settings');
    }
}
