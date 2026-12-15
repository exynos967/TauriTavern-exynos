import type { ReactNode } from 'react';
import { flushSync } from 'react-dom';
import { createRoot } from 'react-dom/client';

import type { PopupInstance } from './host';

/** The content commits before the popup opens: the popup may run onOpen while it shows. */
export async function showReactPopup(
    content: ReactNode,
    createPopup: (mount: HTMLElement) => PopupInstance,
): Promise<void> {
    const mount = document.createElement('div');
    const root = createRoot(mount);
    try {
        flushSync(() => root.render(content));
        await createPopup(mount).show();
    } finally {
        root.unmount();
    }
}
