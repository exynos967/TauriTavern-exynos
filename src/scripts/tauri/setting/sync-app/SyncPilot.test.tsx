import { act, fireEvent, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, test } from '@rstest/core';

import {
    mountTauriTavernSyncProgressApp,
    type SyncProgressHandle,
} from './SyncProgressApp';
import {
    mountTauriTavernSyncScopeApp,
    type SyncScopeDatasetCatalog,
    type SyncScopeHandle,
} from './SyncScopeApp';

declare global {
    // The mounts under test create React roots directly instead of going
    // through Testing Library's render(), so act() needs the explicit opt-in.
    var IS_REACT_ACT_ENVIRONMENT: boolean | undefined;
}
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const tr = (key: string) => key;

const handles: Array<SyncProgressHandle | SyncScopeHandle> = [];

function createContainer(): HTMLElement {
    const container = document.createElement('div');
    document.body.append(container);
    return container;
}

function track<T extends SyncProgressHandle | SyncScopeHandle>(handle: T): T {
    handles.push(handle);
    return handle;
}

function close(handle: SyncProgressHandle | SyncScopeHandle): void {
    act(() => handle.unmount());
    handles.splice(handles.indexOf(handle), 1);
}

afterEach(() => {
    for (const handle of handles.splice(0)) {
        close(handle);
    }
});

const PROGRESS_PAYLOAD = {
    direction: 'Push',
    phase: 'Uploading',
    files_done: 12,
    files_total: 40,
    bytes_done: 1536,
    bytes_total: 10485760,
    current_path: 'characters/Alice/main.png',
};

const SCOPE_CATALOG: SyncScopeDatasetCatalog = {
    policyVersion: 3,
    supportedDatasetIds: [
        'settings.core',
        'chat.character.history',
        'chat.group.metadata',
        'agent.profiles',
        'secrets.api_keys',
        'plugin.future',
    ],
    defaultDatasetIds: ['settings.core', 'chat.character.history'],
};

function mountScope(
    selection?: { policy_version: number; dataset_ids: string[] } | null,
    catalog: SyncScopeDatasetCatalog = SCOPE_CATALOG,
): {
    container: HTMLElement;
    handle: SyncScopeHandle;
} {
    const container = createContainer();
    let handle!: SyncScopeHandle;
    act(() => {
        handle = mountTauriTavernSyncScopeApp(container, { catalog, selection, tr });
    });
    track(handle);
    return { container, handle };
}

function scopeCheckbox(container: HTMLElement, name: RegExp): HTMLInputElement {
    return within(container).getByRole<HTMLInputElement>('checkbox', { name });
}

test('sync progress mount validates its boundary arguments', () => {
    expect(() => mountTauriTavernSyncProgressApp(null, { tr }))
        .toThrow('TauriTavern Sync progress mount element is required');
    expect(() => mountTauriTavernSyncProgressApp(createContainer(), {}))
        .toThrow('TauriTavern Sync progress translator is required');
});

test('sync progress renders the initial state and applies partial updates', () => {
    const container = createContainer();
    let handle!: SyncProgressHandle;
    act(() => {
        handle = mountTauriTavernSyncProgressApp(container, {
            title: 'LT-Sync progress',
            payload: PROGRESS_PAYLOAD,
            tr,
        });
    });
    track(handle);

    const view = () => within(container);
    expect(container.querySelector('b')?.textContent).toBe('LT-Sync progress');
    expect(view().getByText('Phase: Push / Uploading')).toBeTruthy();
    expect(view().getByText('Files: 12/40')).toBeTruthy();
    expect(view().getByText('Bytes: 1.5 KB/10.0 MB')).toBeTruthy();
    expect(container.querySelector('.tt-sync-progress-current')?.textContent)
        .toBe('Current: characters/Alice/main.png');

    // A payload update replaces the payload only; the title persists.
    act(() => handle.update({
        payload: { phase: 'Verifying', files_done: 40, files_total: 40 },
    }));
    expect(container.querySelector('b')?.textContent).toBe('LT-Sync progress');
    expect(view().getByText('Phase: Verifying')).toBeTruthy();
    expect(view().getByText('Files: 40/40')).toBeTruthy();
    expect(view().getByText('Bytes: 0 B/0 B')).toBeTruthy();
    expect(container.querySelector('.tt-sync-progress-current')?.textContent).toBe('');

    // A title update leaves the payload untouched.
    act(() => handle.update({ title: 'LAN Sync progress' }));
    expect(container.querySelector('b')?.textContent).toBe('LAN Sync progress');
    expect(view().getByText('Phase: Verifying')).toBeTruthy();
    expect(container.querySelector('.tt-sync-progress-hint')).toBeNull();

    // Reaching 100% during Uploading or Downloading shows a finalizing hint while commit/reconcile runs.
    act(() => handle.update({
        payload: { direction: 'Push', phase: 'Uploading', files_done: 40, files_total: 40 },
    }));
    expect(container.querySelector('.tt-sync-progress-hint')?.textContent)
        .toBe('Transfer buffered; waiting for the server to write and commit...');

    act(() => handle.update({
        payload: { direction: 'Pull', phase: 'Downloading', files_done: 40, files_total: 40 },
    }));
    expect(container.querySelector('.tt-sync-progress-hint')?.textContent)
        .toBe('Transfer finished; applying changes to local database...');

    act(() => handle.update({
        payload: { direction: 'Pull', phase: 'Deleting', files_done: 10, files_total: 10 },
    }));
    expect(container.querySelector('.tt-sync-progress-hint')?.textContent)
        .toBe('Transfer finished; applying changes to local database...');

    // Below 100%, empty 0/0 counts, and Scanning phase never display a finalizing hint.
    for (const noHintPayload of [
        { direction: 'Push', phase: 'Uploading', files_done: 39, files_total: 40 },
        { direction: 'Pull', phase: 'Downloading', files_done: 1, files_total: 2 },
        { direction: 'Pull', phase: 'Deleting', files_done: 9, files_total: 10 },
        { direction: 'Push', phase: 'Uploading', files_done: 0, files_total: 0 },
        { direction: 'Pull', phase: 'Downloading', files_done: 0, files_total: 0 },
        { direction: 'Pull', phase: 'Deleting', files_done: 0, files_total: 0 },
        { direction: 'Pull', phase: 'Scanning', files_done: 40, files_total: 40 },
    ]) {
        act(() => handle.update({ payload: noHintPayload }));
        expect(container.querySelector('.tt-sync-progress-hint')).toBeNull();
    }
});

test('sync progress renders defaults for an empty snapshot', () => {
    const container = createContainer();
    let handle!: SyncProgressHandle;
    act(() => {
        handle = mountTauriTavernSyncProgressApp(container, { tr });
    });
    track(handle);

    expect(container.querySelector('b')?.textContent).toBe('Sync progress');
    expect(within(container).getByText('Phase: Starting')).toBeTruthy();
    expect(within(container).getByText('Files: 0/0')).toBeTruthy();
    expect(within(container).getByText('Bytes: 0 B/0 B')).toBeTruthy();
    expect(container.querySelector('.tt-sync-progress-current')?.textContent).toBe('');
});

test('sync progress unmount clears the mount element', () => {
    const container = createContainer();
    let handle!: SyncProgressHandle;
    act(() => {
        handle = mountTauriTavernSyncProgressApp(container, { tr });
    });
    track(handle);
    expect(container.innerHTML).not.toBe('');

    close(handle);
    expect(container.innerHTML).toBe('');
});

test('sync scope mount validates its boundary arguments', () => {
    expect(() => mountTauriTavernSyncScopeApp(null, { catalog: SCOPE_CATALOG, tr }))
        .toThrow('TauriTavern Sync scope mount element is required');
    expect(() => mountTauriTavernSyncScopeApp(createContainer(), { catalog: SCOPE_CATALOG }))
        .toThrow('TauriTavern Sync translator is required');
});

test('sync scope renders the normalized selection, summary and the Other group', () => {
    const { container, handle } = mountScope({
        policy_version: 3,
        dataset_ids: ['agent.profiles', 'settings.core', 'agent.profiles', 'bogus'],
    });

    // Duplicates and unsupported ids are dropped; the stored order survives.
    expect(handle.getSelection()).toEqual({
        policy_version: 3,
        dataset_ids: ['agent.profiles', 'settings.core'],
    });
    expect(container.querySelector('.tt-sync-scope-summary b')?.textContent).toBe('2 / 6');

    expect(scopeCheckbox(container, /Core settings/).checked).toBe(true);
    expect(scopeCheckbox(container, /Agent profiles/).checked).toBe(true);
    expect(scopeCheckbox(container, /Group metadata/).checked).toBe(false);

    // A supported dataset unknown to the built-in groups lands in Other.
    const other = within(container).getByRole('button', { name: /^Other/ }).closest('section');
    expect(other?.textContent).toContain('plugin.future');

    // Sensitive datasets are marked, but the summary badge only appears when one is selected.
    expect(scopeCheckbox(container, /API keys/).closest('label')?.textContent).toContain('Sensitive');
    expect(container.querySelector('.tt-sync-scope-summary code')).toBeNull();
});

test('sync scope falls back to defaults when nothing stored is supported', () => {
    const { handle } = mountScope({ policy_version: 3, dataset_ids: ['bogus'] });
    expect(handle.getSelection().dataset_ids).toEqual(['settings.core', 'chat.character.history']);
});

test('sync scope presets replace the selection through supported filtering', async () => {
    const user = userEvent.setup();
    const { container, handle } = mountScope(null);

    await user.click(within(container).getByRole('button', { name: 'Chats' }));
    expect(handle.getSelection().dataset_ids).toEqual(['chat.character.history', 'chat.group.metadata']);

    await user.click(within(container).getByRole('button', { name: 'Full' }));
    expect(handle.getSelection().dataset_ids).toEqual(SCOPE_CATALOG.supportedDatasetIds);
    expect(container.querySelector('.tt-sync-scope-summary b')?.textContent).toBe('6 / 6');

    await user.click(within(container).getByRole('button', { name: 'Recommended' }));
    expect(handle.getSelection().dataset_ids).toEqual(SCOPE_CATALOG.defaultDatasetIds);
});

test('sync scope never deselects the last dataset', async () => {
    const user = userEvent.setup();
    const { container, handle } = mountScope({
        policy_version: 3,
        dataset_ids: ['agent.profiles', 'settings.core'],
    });

    await user.click(scopeCheckbox(container, /Core settings/));
    expect(handle.getSelection().dataset_ids).toEqual(['agent.profiles']);

    const last = scopeCheckbox(container, /Agent profiles/);
    await user.click(last);
    expect(handle.getSelection().dataset_ids).toEqual(['agent.profiles']);
    expect(last.checked).toBe(true);
});

test('sync scope group toggle adds missing ids in group order and removes a full group', async () => {
    const user = userEvent.setup();
    const { container, handle } = mountScope({
        policy_version: 3,
        dataset_ids: ['agent.profiles', 'settings.core'],
    });

    const coreHeader = within(container).getByRole('button', { name: /^Core/ });
    await user.click(coreHeader);
    expect(handle.getSelection().dataset_ids).toEqual([
        'agent.profiles',
        'settings.core',
        'chat.character.history',
        'chat.group.metadata',
    ]);

    await user.click(coreHeader);
    expect(handle.getSelection().dataset_ids).toEqual(['agent.profiles']);
});

test('sync scope getSelection reads the latest value and returns a fresh copy', () => {
    const { container, handle } = mountScope(null);

    // The popup reads the selection after its dialog may already be detached,
    // so the getter must reflect the user event without waiting for a commit.
    let snapshot: ReturnType<SyncScopeHandle['getSelection']> | undefined;
    act(() => {
        fireEvent.click(within(container).getByRole('button', { name: /^Agent continuity/ }));
        snapshot = handle.getSelection();
    });
    expect(snapshot).toEqual({
        policy_version: 3,
        dataset_ids: ['settings.core', 'chat.character.history', 'agent.profiles'],
    });

    snapshot?.dataset_ids.push('mutated');
    expect(handle.getSelection().dataset_ids).toHaveLength(3);
});

test('sync scope summary shows the sensitive badge once a sensitive dataset is selected', async () => {
    const user = userEvent.setup();
    const { container } = mountScope(null);
    const summary = container.querySelector('.tt-sync-scope-summary');
    expect(summary?.querySelector('code')).toBeNull();

    await user.click(scopeCheckbox(container, /API keys/));
    expect(summary?.querySelector('code')?.textContent).toBe('Sensitive');
});

const LEGACY_SCOPE_CATALOG: SyncScopeDatasetCatalog = {
    policyVersion: 3,
    supportedDatasetIds: [
        'settings.core',
        'chat.character.history',
        'preset.openai',
        'preset.novelai',
        'preset.textgen',
        'preset.kobold',
        'prompt.instruct',
        'prompt.context',
        'prompt.sysprompt',
        'prompt.reasoning',
    ],
    defaultDatasetIds: ['settings.core', 'preset.openai', 'preset.textgen', 'prompt.instruct'],
};

const HIDDEN_LEGACY_IDS = [
    'preset.novelai',
    'preset.textgen',
    'preset.kobold',
    'prompt.instruct',
    'prompt.context',
    'prompt.sysprompt',
];

function mountLegacyScope(selection?: { policy_version: number; dataset_ids: string[] } | null): {
    container: HTMLElement;
    handle: SyncScopeHandle;
} {
    const container = createContainer();
    let handle!: SyncScopeHandle;
    act(() => {
        handle = mountTauriTavernSyncScopeApp(container, {
            catalog: LEGACY_SCOPE_CATALOG,
            selection,
            tr,
        });
    });
    track(handle);
    return { container, handle };
}

test('sync scope preserves legacy-only selections without expanding to defaults', async () => {
    const user = userEvent.setup();
    const { container, handle } = mountLegacyScope({
        policy_version: 3,
        dataset_ids: ['preset.textgen', 'prompt.instruct'],
    });

    // Opening and confirming immediately must keep the exact legacy selection.
    expect(handle.getSelection()).toEqual({
        policy_version: 3,
        dataset_ids: ['preset.textgen', 'prompt.instruct'],
    });
    expect(container.querySelector('.tt-sync-scope-summary b')?.textContent).toBe('0 / 4');
    expect(within(container).getByRole('status').textContent)
        .toContain('Preserving legacy datasets for older devices (2)');
    expect(within(container).queryByRole('button', { name: /^Other/ })).toBeNull();
    for (const hiddenId of HIDDEN_LEGACY_IDS) {
        expect(container.textContent).not.toContain(hiddenId);
    }

    // Adding a visible dataset and then deselecting it returns cleanly to the preserved legacy selection.
    const openaiCheckbox = scopeCheckbox(container, /OpenAI presets/);
    await user.click(openaiCheckbox);
    expect(handle.getSelection().dataset_ids).toEqual(['preset.textgen', 'prompt.instruct', 'preset.openai']);
    await user.click(openaiCheckbox);
    expect(openaiCheckbox.checked).toBe(false);
    expect(handle.getSelection()).toEqual({
        policy_version: 3,
        dataset_ids: ['preset.textgen', 'prompt.instruct'],
    });
});

test('sync scope preserves hidden legacy datasets while editing visible selections', async () => {
    const user = userEvent.setup();
    const { container, handle } = mountLegacyScope({
        policy_version: 3,
        dataset_ids: ['chat.character.history', 'preset.textgen'],
    });

    expect(handle.getSelection()).toEqual({
        policy_version: 3,
        dataset_ids: ['chat.character.history', 'preset.textgen'],
    });
    expect(container.querySelector('.tt-sync-scope-summary b')?.textContent).toBe('1 / 4');
    expect(within(container).getByRole('status').textContent)
        .toContain('Preserving legacy datasets for older devices (1)');
    expect(within(container).queryByRole('button', { name: /^Other/ })).toBeNull();
    for (const hiddenId of HIDDEN_LEGACY_IDS) {
        expect(container.textContent).not.toContain(hiddenId);
    }

    // Adding and removing visible datasets must keep the hidden legacy dataset untouched.
    await user.click(scopeCheckbox(container, /OpenAI presets/));
    expect(handle.getSelection()).toEqual({
        policy_version: 3,
        dataset_ids: ['chat.character.history', 'preset.textgen', 'preset.openai'],
    });
    await user.click(scopeCheckbox(container, /Character chats/));
    expect(handle.getSelection()).toEqual({
        policy_version: 3,
        dataset_ids: ['preset.textgen', 'preset.openai'],
    });
    await user.click(scopeCheckbox(container, /OpenAI presets/));
    expect(handle.getSelection()).toEqual({
        policy_version: 3,
        dataset_ids: ['preset.textgen'],
    });

    // Group toggle and presets also preserve existing hidden legacy IDs without adding unselected ones.
    const presetsHeader = within(container).getByRole('button', { name: /^Presets & prompts/ });
    await user.click(presetsHeader);
    expect(handle.getSelection().dataset_ids).toEqual(['preset.textgen', 'preset.openai', 'prompt.reasoning']);
    await user.click(presetsHeader);
    expect(handle.getSelection().dataset_ids).toEqual(['preset.textgen']);

    await user.click(within(container).getByRole('button', { name: 'Recommended' }));
    expect(handle.getSelection().dataset_ids).toEqual(['settings.core', 'preset.openai', 'preset.textgen']);

    await user.click(within(container).getByRole('button', { name: 'Full' }));
    expect(handle.getSelection().dataset_ids).toEqual([
        'settings.core',
        'chat.character.history',
        'preset.openai',
        'prompt.reasoning',
        'preset.textgen',
    ]);
});

test('sync scope falls back to visible defaults when selection is empty or invalid', () => {
    for (const selection of [
        null,
        { policy_version: 3, dataset_ids: [] },
        { policy_version: 3, dataset_ids: ['bogus'] },
    ]) {
        const { container, handle } = mountLegacyScope(selection);
        expect(handle.getSelection()).toEqual({
            policy_version: 3,
            dataset_ids: ['settings.core', 'preset.openai'],
        });
        expect(container.querySelector('.tt-sync-scope-summary b')?.textContent).toBe('2 / 4');
        expect(within(container).queryByRole('status')).toBeNull();
    }

    // Hidden legacy IDs are preserved only when the full catalog actually supports them.
    const unsupportedHidden = mountScope({
        policy_version: 3,
        dataset_ids: ['preset.textgen'],
    });
    expect(unsupportedHidden.handle.getSelection()).toEqual({
        policy_version: 3,
        dataset_ids: ['settings.core', 'chat.character.history'],
    });
    expect(within(unsupportedHidden.container).queryByRole('status')).toBeNull();
});

test('sync scope groups world.compiler_ir in Core/Chats and mcp in Extensions', async () => {
    const { container, handle } = mountScope(null, {
        policyVersion: 2,
        supportedDatasetIds: ['settings.core', 'chat.character.history', 'world.info', 'world.compiler_ir', 'extensions.store', 'mcp'],
        defaultDatasetIds: ['settings.core', 'world.info', 'world.compiler_ir', 'mcp'],
    });
    const groupIds = (name: RegExp) => Array.from(within(container).getByRole('button', { name }).closest('section')?.querySelectorAll('small') ?? []).map(el => el.textContent);
    expect(groupIds(/^Core/)).toEqual(['settings.core', 'chat.character.history', 'world.info', 'world.compiler_ir']);
    expect(groupIds(/^Extensions/)).toEqual(['extensions.store', 'mcp']);
    expect(scopeCheckbox(container, /World Info compiled index \(IR\)/).closest('label')?.getAttribute('title'))
        .toBe('Compiled world-info IR, alias graph, and summaries for reuse across devices.');
    expect(scopeCheckbox(container, /MCP servers/).closest('label')?.getAttribute('title'))
        .toBe('MCP server registrations (excluding auth headers) and cached tool catalogs.');
    await userEvent.setup().click(within(container).getByRole('button', { name: 'Chats' }));
    expect(handle.getSelection().dataset_ids).toEqual(['chat.character.history', 'world.info', 'world.compiler_ir']);
});

test('sync scope unmount clears the mount element', () => {
    const { container, handle } = mountScope(null);
    expect(container.innerHTML).not.toBe('');

    close(handle);
    expect(container.innerHTML).toBe('');
});
