import { createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';

import { AssistantApp } from './AssistantApp';
import type { AssistantDrawer } from './drawer';
import type { AssistantActions, AssistantController } from './host';

export function mountAssistantUi(
    mount: HTMLElement,
    props: {
        controller: AssistantController;
        actions: AssistantActions;
        drawer: AssistantDrawer;
    },
): Root {
    const root = createRoot(mount);
    root.render(createElement(AssistantApp, props));
    return root;
}
