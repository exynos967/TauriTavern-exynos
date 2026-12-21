import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { NativeShellApp } from '../NativeShellApp.tsx';
import { createPreviewFixtureState, createPreviewShellClient } from '../ipc/previewFixture.ts';
import type { NativeShellClient, QuickReplySetItem, RegexScriptItem, RegexScriptScope } from '../types.ts';

function createDeferred<T>() {
    let resolve!: (value: T) => void;
    let reject!: (reason?: unknown) => void;
    const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
}

const makeRegexRule = (id: string, scriptName: string, scope: RegexScriptScope): RegexScriptItem => ({
    id, scriptName, findRegex: `/${id}/g`, replaceString: 'X', trimStrings: [], placement: [2],
    disabled: false, markdownOnly: true, promptOnly: false, runOnEdit: false,
    substituteRegex: 0, minDepth: null, maxDepth: null, scope,
});

async function openRegexManager(client: NativeShellClient) {
    render(<NativeShellApp client={client} />);
    await waitFor(() => { expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy(); });
    await openTavernHelperSection('3-Tier Regex');
    const listRegion = await screen.findByRole('complementary', { name: '3-Tier Regex Rules List' });
    await waitFor(() => { expect(listRegion.textContent).toContain('Hide OOC Brackets'); });
    const scopeGroup = within(listRegion).getByRole('group', { name: 'Regex Scope Filter' });
    const detailRegion = screen.getByRole('region', { name: 'Regex Rule Editor and Live Preview' });
    return { listRegion, scopeGroup, detailRegion };
}

afterEach(() => {
    cleanup();
    delete document.documentElement.dataset.ttTheme;
});

async function openTavernHelperSection(tabName: 'Scripts' | '3-Tier Regex' | 'Quick Replies') {
    await waitFor(() => {
        expect(screen.getByRole('button', { name: 'TavernHelper Scripts' })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole('button', { name: 'TavernHelper Scripts' }));
    const tablist = await screen.findByRole('tablist', { name: 'TavernHelper Studio Sections' });
    fireEvent.click(within(tablist).getByRole('tab', { name: tabName }));
}

test('3-Tier Regex Manager loads global/preset/character tiers, edits & toggles rules, runs Live Preview Tester, and persists across remount', async () => {
    const sharedState = createPreviewFixtureState();
    const { unmount } = render(<NativeShellApp client={createPreviewShellClient({ state: sharedState })} />);

    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });

    // Existing Scripts tab stays default and intact.
    fireEvent.click(screen.getByRole('button', { name: 'TavernHelper Scripts' }));
    expect(await screen.findByRole('heading', { level: 2, name: 'Scoped Scripts' })).toBeTruthy();

    // Switch to 3-Tier Regex tab.
    const tablist = screen.getByRole('tablist', { name: 'TavernHelper Studio Sections' });
    fireEvent.click(within(tablist).getByRole('tab', { name: '3-Tier Regex' }));

    const listRegion = await screen.findByRole('complementary', { name: '3-Tier Regex Rules List' });
    await waitFor(() => {
        expect(listRegion.textContent).toContain('Hide OOC Brackets');
    });

    // Verify preset and character seeded tiers load.
    const scopeGroup = within(listRegion).getByRole('group', { name: 'Regex Scope Filter' });
    fireEvent.click(within(scopeGroup).getByRole('button', { name: 'Preset' }));
    await waitFor(() => {
        expect(listRegion.textContent).toContain('Format Scene Heading');
    });

    fireEvent.click(within(scopeGroup).getByRole('button', { name: 'Character' }));
    await waitFor(() => {
        expect(listRegion.textContent).toContain('Highlight Relics');
    });

    // Switch back to Global, add a new rule + toggle Hide OOC Brackets disabled.
    fireEvent.click(within(scopeGroup).getByRole('button', { name: 'Global' }));
    await waitFor(() => {
        expect(listRegion.textContent).toContain('Hide OOC Brackets');
    });

    fireEvent.click(within(listRegion).getByRole('button', { name: '+ New Rule' }));
    const nameInput = screen.getByLabelText<HTMLInputElement>('Script Name');
    fireEvent.change(nameInput, { target: { value: 'Normalize Dice Tag' } });
    fireEvent.change(screen.getByLabelText('Find Regex'), { target: { value: '/\\[ROLL:(\\d+)\\]/g' } });
    fireEvent.change(screen.getByLabelText('Replace String'), { target: { value: '🎲$1' } });
    fireEvent.change(screen.getByLabelText('Min Depth (optional)'), { target: { value: '0' } });

    // Add a temporary rule and verify inline-confirmed deletion (cancel then confirm).
    fireEvent.click(within(listRegion).getByRole('button', { name: '+ New Rule' }));
    fireEvent.change(screen.getByLabelText('Script Name'), { target: { value: 'Temp Scratch Rule' } });
    const detailRegion = screen.getByRole('region', { name: 'Regex Rule Editor and Live Preview' });
    fireEvent.click(within(detailRegion).getByRole('button', { name: 'Delete Rule' }));
    fireEvent.click(within(detailRegion).getByRole('button', { name: 'Cancel' }));
    expect(listRegion.textContent).toContain('Temp Scratch Rule');

    fireEvent.click(within(detailRegion).getByRole('button', { name: 'Delete Rule' }));
    fireEvent.click(within(detailRegion).getByRole('button', { name: 'Confirm Delete' }));
    await waitFor(() => {
        expect(listRegion.textContent).not.toContain('Temp Scratch Rule');
    });

    // Toggle Hide OOC Brackets disabled so OOC stays visible in preview.
    fireEvent.click(within(listRegion).getByRole('button', { name: 'Disable Hide OOC Brackets' }));
    expect(within(listRegion).getByRole('button', { name: 'Enable Hide OOC Brackets' })).toBeTruthy();

    // Save Global scope.
    fireEvent.click(within(detailRegion).getByRole('button', { name: 'Save Scope' }));
    await waitFor(() => {
        expect(detailRegion.textContent).toContain('Saved 2 regex rule(s) to global scope.');
    });

    // Run Live Regex Preview Tester across all 3 tiers.
    fireEvent.change(screen.getByLabelText('Sample Text'), {
        target: { value: '## 钟楼档案\n[OOC: kept] 怀表钥匙 [ROLL:42]' },
    });
    fireEvent.click(within(detailRegion).getByRole('button', { name: 'Test Regex' }));
    await waitFor(() => {
        const output = screen.getByLabelText('Regex preview output').textContent ?? '';
        expect(output).toContain('【钟楼档案】');
        expect(output).toContain('[OOC: kept]');
        expect(output).toContain('「怀表钥匙」');
        expect(output).toContain('🎲42');
    });

    // Remount with same sharedState and verify persisted rule & disabled flag.
    unmount();
    render(<NativeShellApp client={createPreviewShellClient({ state: sharedState })} />);
    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });
    await openTavernHelperSection('3-Tier Regex');

    const reloadedList = await screen.findByRole('complementary', { name: '3-Tier Regex Rules List' });
    await waitFor(() => {
        expect(reloadedList.textContent).toContain('Normalize Dice Tag');
        expect(within(reloadedList).getByRole('button', { name: 'Enable Hide OOC Brackets' })).toBeTruthy();
    });
});

test('3-Tier Regex Manager shows clear warning when switching to Character scope with no selected character', async () => {
    const emptyState = createPreviewFixtureState({ emptyLibrary: true });
    render(<NativeShellApp client={createPreviewShellClient({ state: emptyState })} />);

    await openTavernHelperSection('3-Tier Regex');
    const listRegion = await screen.findByRole('complementary', { name: '3-Tier Regex Rules List' });
    const scopeGroup = within(listRegion).getByRole('group', { name: 'Regex Scope Filter' });
    fireEvent.click(within(scopeGroup).getByRole('button', { name: 'Character' }));

    const detailRegion = screen.getByRole('region', { name: 'Regex Rule Editor and Live Preview' });
    await waitFor(() => {
        expect(detailRegion.textContent).toContain('No character is currently selected');
    });
    expect(within(detailRegion).getByRole<HTMLButtonElement>('button', { name: 'Save Scope' }).disabled).toBe(true);
});

test('Quick Replies Manager loads seeded sets, creates & reorders entries, persists across remount, and deletes via inline confirm', async () => {
    const sharedState = createPreviewFixtureState();
    const { unmount } = render(<NativeShellApp client={createPreviewShellClient({ state: sharedState })} />);

    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });

    await openTavernHelperSection('Quick Replies');

    const listRegion = await screen.findByRole('complementary', { name: 'Quick Reply Sets List' });
    await waitFor(() => {
        expect(listRegion.textContent).toContain('CombatQR');
        expect(listRegion.textContent).toContain('ClocktowerRP');
    });

    // Inspect seeded ClocktowerRP entries.
    fireEvent.click(within(listRegion).getByRole('button', { name: /ClocktowerRP/u }));
    const editorRegion = screen.getByRole('region', { name: 'Quick Reply Set Editor' });
    await waitFor(() => {
        expect(editorRegion.textContent).toContain('查看状态');
    });

    // Create a new Quick Reply set with 2 entries and reorder them.
    fireEvent.click(within(listRegion).getByRole('button', { name: '+ New Set' }));
    fireEvent.change(screen.getByLabelText('Set Name *'), { target: { value: 'InvestigationQR' } });
    fireEvent.change(screen.getByLabelText('Color'), { target: { value: '#3b82f6' } });
    fireEvent.click(screen.getByLabelText('Disable Send'));

    fireEvent.click(within(editorRegion).getByRole('button', { name: '+ Add Entry' }));
    const labelInputs1 = screen.getAllByLabelText<HTMLInputElement>('Label');
    const titleInputs1 = screen.getAllByLabelText<HTMLInputElement>('Title / Tooltip');
    const msgInputs1 = screen.getAllByLabelText<HTMLTextAreaElement>('Message / Slash Command');
    expect(labelInputs1[0]).toBeTruthy();
    fireEvent.change(labelInputs1[0] as HTMLInputElement, { target: { value: 'Check Clues' } });
    fireEvent.change(titleInputs1[0] as HTMLInputElement, { target: { value: 'Inspect active clues' } });
    fireEvent.change(msgInputs1[0] as HTMLTextAreaElement, { target: { value: '/echo {{getvar::inventory}}' } });

    fireEvent.click(within(editorRegion).getByRole('button', { name: '+ Add Entry' }));
    const labelInputs2 = screen.getAllByLabelText<HTMLInputElement>('Label');
    const msgInputs2 = screen.getAllByLabelText<HTMLTextAreaElement>('Message / Slash Command');
    fireEvent.change(labelInputs2[1] as HTMLInputElement, { target: { value: 'Step Back' } });
    fireEvent.change(msgInputs2[1] as HTMLTextAreaElement, { target: { value: 'Retreat cautiously.' } });

    // Move entry #2 up so Step Back becomes first.
    fireEvent.click(within(editorRegion).getByRole('button', { name: 'Move entry 2 up' }));
    const reorderedLabels = screen.getAllByLabelText<HTMLInputElement>('Label');
    expect(reorderedLabels[0]?.value).toBe('Step Back');
    expect(reorderedLabels[1]?.value).toBe('Check Clues');

    // Save the new Quick Reply set.
    fireEvent.click(within(editorRegion).getByRole('button', { name: 'Save Quick Reply Set' }));
    await waitFor(() => {
        expect(editorRegion.textContent).toContain('Saved Quick Reply set "InvestigationQR" (2 entries).');
        expect(listRegion.textContent).toContain('InvestigationQR');
    });

    // Remount with same sharedState and verify persistence.
    unmount();
    render(<NativeShellApp client={createPreviewShellClient({ state: sharedState })} />);
    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });
    await openTavernHelperSection('Quick Replies');

    const reloadedList = await screen.findByRole('complementary', { name: 'Quick Reply Sets List' });
    await waitFor(() => {
        expect(reloadedList.textContent).toContain('InvestigationQR');
    });
    fireEvent.click(within(reloadedList).getByRole('button', { name: /InvestigationQR/u }));

    const reloadedEditor = screen.getByRole('region', { name: 'Quick Reply Set Editor' });
    await waitFor(() => {
        const labels = within(reloadedEditor).getAllByLabelText<HTMLInputElement>('Label');
        expect(labels[0]?.value).toBe('Step Back');
        expect(labels[1]?.value).toBe('Check Clues');
        expect(within(reloadedEditor).getByLabelText<HTMLInputElement>('Disable Send').checked).toBe(true);
    });

    // Delete the set via inline confirmation (cancel first, then confirm).
    fireEvent.click(within(reloadedEditor).getByRole('button', { name: 'Delete Set' }));
    fireEvent.click(within(reloadedEditor).getByRole('button', { name: 'Cancel' }));
    expect(reloadedList.textContent).toContain('InvestigationQR');

    fireEvent.click(within(reloadedEditor).getByRole('button', { name: 'Delete Set' }));
    fireEvent.click(within(reloadedEditor).getByRole('button', { name: 'Confirm Delete' }));
    await waitFor(() => {
        expect(reloadedEditor.textContent).toContain('Deleted Quick Reply set "InvestigationQR".');
        expect(reloadedList.textContent).not.toContain('InvestigationQR');
    });
    expect(sharedState.quickReplySets.some((s) => s.name === 'InvestigationQR')).toBe(false);
});

test('Quick Replies Manager preserves per-entry unknown raw fields across edit, reorder, add, delete, and save (R2-P1-03)', async () => {
    const sharedState = createPreviewFixtureState();
    sharedState.quickReplySets.unshift({
        name: 'PluginQR', version: 2, disableSend: false, placeBeforeInput: false,
        injectInput: false, color: '#10b981', onlyBorderColor: false,
        raw: { name: 'PluginQR', pluginVersion: '3.2.0', unknownSetFlag: true },
        qrList: [
            {
                id: 1, label: 'Strike', title: 'Melee strike', message: '/echo strike',
                showLabel: true, preventAutoExecute: false,
                raw: { id: 1, label: 'Strike', message: '/echo strike', icon: 'fa-sword', contextList: [{ setName: 'Combat' }], executeOnStartup: true },
            },
            {
                id: 2, label: 'Guard', title: 'Raise shield', message: '/echo guard',
                showLabel: true, preventAutoExecute: false,
                raw: { id: 2, label: 'Guard', message: '/echo guard', icon: 'fa-shield', customPluginMeta: { tag: 'defense' } },
            },
        ],
    });

    const baseClient = createPreviewShellClient({ state: sharedState });
    const savedPayloads: QuickReplySetItem[] = [];
    const wrappedClient: NativeShellClient = {
        ...baseClient,
        saveQuickReplySet: async (set) => { savedPayloads.push(set); await baseClient.saveQuickReplySet(set); },
    };

    render(<NativeShellApp client={wrappedClient} />);
    await waitFor(() => { expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy(); });
    await openTavernHelperSection('Quick Replies');

    const listRegion = await screen.findByRole('complementary', { name: 'Quick Reply Sets List' });
    await waitFor(() => { expect(listRegion.textContent).toContain('PluginQR'); });
    fireEvent.click(within(listRegion).getByRole('button', { name: /PluginQR/u }));

    const editorRegion = screen.getByRole('region', { name: 'Quick Reply Set Editor' });
    await waitFor(() => {
        const labels = within(editorRegion).getAllByLabelText<HTMLInputElement>('Label');
        expect(labels[0]?.value).toBe('Strike');
        expect(labels[1]?.value).toBe('Guard');
    });

    // Edit entry 1 label, move entry 1 down, add entry 3, delete entry 2 (now at index 0).
    fireEvent.change(within(editorRegion).getAllByLabelText<HTMLInputElement>('Label')[0] as HTMLInputElement, { target: { value: 'Heavy Strike' } });
    fireEvent.click(within(editorRegion).getByRole('button', { name: 'Move entry 1 down' }));
    fireEvent.click(within(editorRegion).getByRole('button', { name: '+ Add Entry' }));

    const afterAddLabels = within(editorRegion).getAllByLabelText<HTMLInputElement>('Label');
    const afterAddMsgs = within(editorRegion).getAllByLabelText<HTMLTextAreaElement>('Message / Slash Command');
    expect(afterAddLabels[0]?.value).toBe('Guard');
    expect(afterAddLabels[1]?.value).toBe('Heavy Strike');
    fireEvent.change(afterAddLabels[2] as HTMLInputElement, { target: { value: 'Taunt' } });
    fireEvent.change(afterAddMsgs[2] as HTMLTextAreaElement, { target: { value: '/echo taunt' } });

    fireEvent.click(within(editorRegion).getByRole('button', { name: 'Delete entry 1' }));
    fireEvent.click(within(editorRegion).getByRole('button', { name: 'Save Quick Reply Set' }));
    await waitFor(() => { expect(editorRegion.textContent).toContain('Saved Quick Reply set "PluginQR" (2 entries).'); });

    expect(savedPayloads).toHaveLength(1);
    const saved = savedPayloads[0] as QuickReplySetItem;
    expect(saved.raw).toEqual({ name: 'PluginQR', pluginVersion: '3.2.0', unknownSetFlag: true });
    expect(saved.qrList).toHaveLength(2);

    const [savedEntry1, savedEntry3] = saved.qrList;
    expect(savedEntry1?.id).toBe(1);
    expect(savedEntry1?.label).toBe('Heavy Strike');
    expect(savedEntry1?.raw?.['icon']).toBe('fa-sword');
    expect(savedEntry1?.raw?.['contextList']).toEqual([{ setName: 'Combat' }]);
    expect(savedEntry1?.raw?.['executeOnStartup']).toBe(true);
    expect(savedEntry3?.label).toBe('Taunt');
    expect(savedEntry3?.raw).toBeUndefined();
    expect(saved.qrList.some((entry) => entry.id === 2 || entry.label === 'Guard')).toBe(false);
});

test('3-Tier Regex Manager fails closed on scope load error and recovers cleanly via Retry (R2-P1-04A)', async () => {
    const baseClient = createPreviewShellClient();
    let failPreset = true;
    let replaceCalls = 0;
    const { listRegion, scopeGroup, detailRegion } = await openRegexManager({
        ...baseClient,
        listRegexScripts: (ctx, scope) => (
            scope === 'preset' && failPreset
                ? Promise.reject(new Error('Preset regex store unavailable'))
                : baseClient.listRegexScripts(ctx, scope)
        ),
        replaceRegexScripts: (ctx, scope, regexes) => {
            replaceCalls += 1;
            return baseClient.replaceRegexScripts(ctx, scope, regexes);
        },
    });

    fireEvent.click(within(scopeGroup).getByRole('button', { name: 'Preset' }));
    await waitFor(() => { expect(within(detailRegion).getByRole('alert').textContent).toContain('Preset regex store unavailable'); });
    expect(listRegion.textContent).not.toContain('Hide OOC Brackets');
    expect(within(detailRegion).getByRole<HTMLButtonElement>('button', { name: 'Save Scope' }).disabled).toBe(true);
    expect(within(listRegion).getByRole<HTMLButtonElement>('button', { name: '+ New Rule' }).disabled).toBe(true);
    expect(replaceCalls).toBe(0);

    failPreset = false;
    fireEvent.click(within(detailRegion).getByRole('button', { name: 'Retry' }));
    await waitFor(() => { expect(listRegion.textContent).toContain('Format Scene Heading'); });
    expect(within(detailRegion).queryByRole('alert')).toBeNull();
    expect(replaceCalls).toBe(0);
});

test('3-Tier Regex Manager clears previous scope immediately on pending switch and drops stale late load responses (R2-P1-04B)', async () => {
    const baseClient = createPreviewShellClient();
    const pendingPresetLoad = createDeferred<RegexScriptItem[]>();
    const { listRegion, scopeGroup, detailRegion } = await openRegexManager({
        ...baseClient,
        listRegexScripts: (ctx, scope) => (scope === 'preset' ? pendingPresetLoad.promise : baseClient.listRegexScripts(ctx, scope)),
    });

    fireEvent.click(within(scopeGroup).getByRole('button', { name: 'Preset' }));
    expect(listRegion.textContent).not.toContain('Hide OOC Brackets');
    expect(within(detailRegion).getByRole<HTMLButtonElement>('button', { name: 'Save Scope' }).disabled).toBe(true);

    // Switch back to Global before Preset resolves, then resolve stale Preset response.
    fireEvent.click(within(scopeGroup).getByRole('button', { name: 'Global' }));
    await waitFor(() => { expect(listRegion.textContent).toContain('Hide OOC Brackets'); });

    pendingPresetLoad.resolve([makeRegexRule('stale-preset', 'Stale Preset Leak', 'preset')]);
    await new Promise((resolve) => { setTimeout(resolve, 25); });

    expect(listRegion.textContent).toContain('Hide OOC Brackets');
    expect(listRegion.textContent).not.toContain('Stale Preset Leak');
    expect(detailRegion.textContent).not.toContain('Stale Preset Leak');
});

test('3-Tier Regex Manager drops stale save completion after switching scope (R2-P1-04C)', async () => {
    const baseClient = createPreviewShellClient();
    const pendingGlobalSave = createDeferred<RegexScriptItem[]>();
    const { listRegion, scopeGroup, detailRegion } = await openRegexManager({
        ...baseClient,
        replaceRegexScripts: (ctx, scope, regexes) => (scope === 'global' ? pendingGlobalSave.promise : baseClient.replaceRegexScripts(ctx, scope, regexes)),
    });

    fireEvent.change(screen.getByLabelText('Script Name'), { target: { value: 'Edited Global Rule' } });
    const saveBtn = within(detailRegion).getByRole<HTMLButtonElement>('button', { name: 'Save Scope' });
    expect(saveBtn.disabled).toBe(false);
    fireEvent.click(saveBtn);

    fireEvent.click(within(scopeGroup).getByRole('button', { name: 'Preset' }));
    await waitFor(() => { expect(listRegion.textContent).toContain('Format Scene Heading'); });

    pendingGlobalSave.resolve([makeRegexRule('stale-saved-global', 'Stale Saved Global', 'global')]);
    await new Promise((resolve) => { setTimeout(resolve, 25); });

    expect(listRegion.textContent).toContain('Format Scene Heading');
    expect(listRegion.textContent).not.toContain('Stale Saved Global');
    expect(detailRegion.textContent).not.toContain('Saved 1 regex rule(s) to global scope.');

    fireEvent.change(screen.getByLabelText('Script Name'), { target: { value: 'Updated Scene Heading' } });
    expect(within(detailRegion).getByRole<HTMLButtonElement>('button', { name: 'Save Scope' }).disabled).toBe(false);
});
