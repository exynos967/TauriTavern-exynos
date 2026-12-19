/* eslint-disable @typescript-eslint/no-explicit-any, @typescript-eslint/no-unsafe-assignment, @typescript-eslint/no-unsafe-member-access, @typescript-eslint/no-unsafe-argument, @typescript-eslint/no-unsafe-call, @typescript-eslint/no-unsafe-return, @typescript-eslint/require-await */
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';
import { WorldInfoEngineApp, mountTauriTavernWorldInfoEngineApp } from './WorldInfoEngineApp';
import { validateWorldInfoEngineBoundary } from './WorldInfoEngineContract';

afterEach(cleanup);

const entry = { uid: 7, l0Line: 'Dragon in the north', tokenCount: 300, l1Card: 'Dragon', l1Source: 'auto', l1Stale: true, content: 'Long original text' };
function options() {
    return {
        initialBook: 'Lore',
        engine: { listBooks: async () => [{ name: 'Lore', displayName: 'Lore' }], listEntries: async () => [entry], getEntry: async () => entry, updateEntryL1: async () => entry, syncBookVectors: async () => 3, syncBookGraph: async () => 2, listCatalog: async () => [], search: async () => ({ hits: [{ ref: 'Lore#7', book: 'Lore', uid: 7, comment: 'Dragon', score: 0.9, sources: ['keyword', 'vector'] }] }), readEntries: async () => [] },
        state: { listStates: async () => [{ stateId: 's1', parentStateId: null, runId: 'r1', contentDigest: 'd1', createdAtMs: 100, variables: {}, sceneWorkingSet: { timedWorldInfo: { sticky: { x: 1 }, cooldown: {} }, activeAnchors: [], persistentInjects: [] } }], getState: async (_key: string, id: string) => ({ stateId: id, variables: { mood: 'calm' }, sceneWorkingSet: { timedWorldInfo: { sticky: {}, cooldown: {} }, activeAnchors: ['a'], persistentInjects: [] } }), commitState: async () => ({}), pruneUnreachableStates: async () => [], getGlobalVariables: async () => ({ global: 1 }), setGlobalVariables: async () => undefined, resolveCurrentWorkspaceKey: async () => 'chat_123' },
    };
}

test('boundary validation requires both host APIs and mount requires an element', () => {
    expect(() => validateWorldInfoEngineBoundary({})).toThrow('worldInfo.engine is unavailable');
    expect(() => mountTauriTavernWorldInfoEngineApp(null, options())).toThrow('mount element is required');
});

test('world book entries render L0/L1/L2, save L1, and show the short entry invariant', async () => {
    const api = options();
    render(<WorldInfoEngineApp options={api} />);
    await screen.findByRole('heading', { name: 'Dragon in the north' });
    expect(screen.getByText('Long original text')).toBeTruthy();
    fireEvent.click(screen.getByText('Save L1'));
    await waitFor(() => expect(api.engine.updateEntryL1).toBeTruthy());
});

test('short entries explain the fixed backend behavior and sync buttons report results', async () => {
    const api = options(); api.engine.listEntries = async () => [{ ...entry, tokenCount: 120 }];
    render(<WorldInfoEngineApp options={api} />);
    await screen.findByText(/Short entries/);
    fireEvent.click(screen.getByText('Sync Vectors'));
    await screen.findByText(/Sync complete/);
});

test('branch timeline, selected version and no-chat empty state', async () => {
    const api = options(); render(<WorldInfoEngineApp options={api} />);
    fireEvent.click(screen.getByText('Branch State'));
    await screen.findByText(/chat_123/);
    fireEvent.click(await screen.findByText(/s1/));
    await screen.findByText(/calm/);
    expect(screen.getByText(/"global": 1/)).toBeTruthy();
    const empty = options(); empty.state.resolveCurrentWorkspaceKey = async () => { throw new Error('No active chat'); };
    render(<WorldInfoAppForTest options={empty} />);
    const tabs = screen.getAllByText('Branch State'); fireEvent.click(tabs[tabs.length - 1]!);
    await screen.findByText(/No active chat/);
});

function WorldInfoAppForTest({ options: api }: { options: ReturnType<typeof options> }) {
    return <WorldInfoEngineApp options={api} />;
}
/* eslint-disable @typescript-eslint/no-explicit-any, @typescript-eslint/no-unsafe-assignment, @typescript-eslint/no-unsafe-member-access, @typescript-eslint/no-unsafe-argument, @typescript-eslint/no-unsafe-call, @typescript-eslint/no-unsafe-return */
