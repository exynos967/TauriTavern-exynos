import { assertMountElement, mountStrictRoot } from '../../ui/mount';

import { validateDevLogsBoundary, type DevLogsHandle } from './DevLogsContract';
import { LiveLogPanel } from './LiveLogPanel';

export function mountTauriTavernDevLogsApp(mount: unknown, options: unknown): DevLogsHandle {
    const element = assertMountElement(mount, 'TauriTavern dev logs mount element is required');
    validateDevLogsBoundary(options);
    const { unmount } = mountStrictRoot(element, <LiveLogPanel {...options} />);
    return { unmount };
}
