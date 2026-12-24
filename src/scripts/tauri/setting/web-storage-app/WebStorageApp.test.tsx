import { act, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, test } from '@rstest/core';

import {
    mountTauriTavernWebStorageApp,
    type WebStorageHandle,
    type WebStorageMountOptions,
    type WebStorageSelection,
} from './WebStorageApp';

declare global {
    var IS_REACT_ACT_ENVIRONMENT: boolean | undefined;
}
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const handles: WebStorageHandle[] = [];

afterEach(() => {
    for (const handle of handles.splice(0)) {
        act(() => handle.unmount());
    }
});

test('deleting passes exactly the checked entries, in list order', async () => {
    const requests: WebStorageSelection[] = [];
    const options: WebStorageMountOptions = {
        snapshot: {
            localStorage: {
                usedBytes: 4_900_000,
                quotaBytes: 5_242_880,
                nearlyFull: true,
                entries: [
                    { key: 'memory', bytes: 4_000_000 },
                    { key: 'button-position', bytes: 900_000 },
                ],
            },
            databases: ['gallery', 'tts-cache'],
        },
        actions: {
            cleanUp: selection => {
                requests.push(selection);
                return Promise.resolve();
            },
            copyText: () => Promise.resolve(),
        },
        tr: key => key,
    };
    const container = document.createElement('div');
    document.body.append(container);
    act(() => {
        handles.push(mountTauriTavernWebStorageApp(container, options));
    });
    const view = within(container);
    const user = userEvent.setup();

    expect(view.getByText('Storage is nearly used up. Extensions may fail to save data.')).toBeTruthy();
    const deleteButton = view.getByRole<HTMLButtonElement>('button', { name: 'Delete Selected' });
    expect(deleteButton.disabled, 'Nothing is deleted before the user chooses').toBe(true);

    await user.click(within(view.getByRole('region', { name: 'Local Storage' })).getByLabelText('Select All'));
    await user.click(within(view.getByRole('region', { name: 'IndexedDB' })).getByLabelText('tts-cache'));
    await user.click(deleteButton);

    expect(requests).toEqual([{ localStorageKeys: ['memory', 'button-position'], databases: ['tts-cache'] }]);
});

test('extension data tab filters the visible entries and submits only selected matches', async () => {
    const requests: { extensionSettingsKeys: string[]; extensionStoreNamespaces: string[] }[] = [];
    const options: WebStorageMountOptions = {
        snapshot: {
            localStorage: { usedBytes: 0, quotaBytes: 5_242_880, nearlyFull: false, entries: [] },
            databases: [],
            extensionData: {
                extensionSettings: { totalBytes: 28, entries: [
                    { key: 'alpha', bytes: 12, itemCount: 2, itemKind: 'keys' },
                    { key: 'beta', bytes: 16, itemCount: null, itemKind: null },
                ] },
                extensionStore: { totalBytes: 45, entries: [
                    { namespace: 'alpha-store', totalBytes: 45, jsonEntries: 2, blobEntries: 1 },
                ] },
            },
        },
        actions: {
            cleanUp: () => Promise.resolve(),
            copyText: () => Promise.resolve(),
            cleanUpExtensionData: selection => { requests.push(selection); return Promise.resolve(); },
        },
        tr: key => key,
        initialTab: 'web-storage',
    };
    const container = document.createElement('div');
    document.body.append(container);
    act(() => { handles.push(mountTauriTavernWebStorageApp(container, options)); });
    const view = within(container);
    const user = userEvent.setup();
    const webStorageTab = view.getByRole<HTMLButtonElement>('tab', { name: 'Web Storage' });
    const extensionDataTab = view.getByRole<HTMLButtonElement>('tab', { name: 'Extension Data' });
    expect(webStorageTab.getAttribute('aria-controls')).toBe('tt-web-storage-panel');
    expect(extensionDataTab.getAttribute('aria-controls')).toBe('tt-extension-data-panel');
    expect(webStorageTab.tabIndex).toBe(0);
    expect(extensionDataTab.tabIndex).toBe(-1);
    const webPanel = view.getByRole('tabpanel');
    expect(webPanel.getAttribute('id')).toBe('tt-web-storage-panel');
    expect(webPanel.getAttribute('aria-labelledby')).toBe(webStorageTab.id);
    webStorageTab.focus();
    await user.keyboard('{ArrowRight}');
    expect(document.activeElement).toBe(extensionDataTab);
    expect(extensionDataTab.tabIndex).toBe(0);
    const extensionPanel = view.getByRole('tabpanel');
    expect(extensionPanel.getAttribute('id')).toBe('tt-extension-data-panel');
    expect(extensionPanel.getAttribute('aria-labelledby')).toBe(extensionDataTab.id);
    expect(view.getByText('Extension Settings')).toBeTruthy();
    await user.type(view.getByLabelText('Filter by key or namespace'), 'beta');
    const settingsGroup = view.getByRole('region', { name: 'Extension Settings' });
    expect(within(settingsGroup).queryByLabelText('alpha')).toBeNull();
    await user.click(within(settingsGroup).getByLabelText('Select All'));
    expect(view.getByText('1 selected, freeing 16 B')).toBeTruthy();
    await user.click(view.getByRole('button', { name: 'Delete Selected' }));
    expect(requests).toEqual([{ extensionSettingsKeys: ['beta'], extensionStoreNamespaces: [] }]);
});
