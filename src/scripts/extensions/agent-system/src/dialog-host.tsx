import { StrictMode, type ReactNode } from 'react';
import { createRoot } from 'react-dom/client';

import { ensureAgentPanelStylesheet } from './host-api';

export type ReactDialogOptions = {
    dialogClassName: string;
    mountClassName: string;
    elementUnsupportedMessage: string;
    showModalUnsupportedMessage?: string;
    render: (close: () => void) => ReactNode;
    onDispose?: () => void;
};

export function openReactDialog(options: ReactDialogOptions): HTMLDialogElement {
    ensureAgentPanelStylesheet();
    if (typeof HTMLDialogElement === 'undefined') {
        throw new Error(options.elementUnsupportedMessage);
    }

    const dialog = document.createElement('dialog');
    if (typeof dialog.showModal !== 'function') {
        throw new Error(options.showModalUnsupportedMessage ?? options.elementUnsupportedMessage);
    }
    dialog.className = options.dialogClassName;

    const mount = document.createElement('div');
    mount.className = options.mountClassName;
    dialog.appendChild(mount);
    document.body.appendChild(dialog);

    const root = createRoot(mount);
    let disposed = false;
    const cleanup = () => {
        if (disposed) {
            return;
        }
        disposed = true;
        options.onDispose?.();
        root.unmount();
        dialog.remove();
    };
    const close = () => {
        if (dialog.open) {
            dialog.close();
        } else {
            cleanup();
        }
    };

    dialog.addEventListener('close', cleanup, { once: true });
    dialog.addEventListener('cancel', (event) => {
        event.preventDefault();
        close();
    });

    root.render(<StrictMode>{options.render(close)}</StrictMode>);

    try {
        dialog.showModal();
    } catch (error) {
        cleanup();
        throw error;
    }

    return dialog;
}
