import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

test('lore matches respect depth, source, case and word boundaries across adjacent entries', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const wi = await load('scripts/world-info.js');
    const entries = {};
    function add(uid, key, options = {}) {
        entries[uid] = {
            ...structuredClone(wi.newWorldInfoEntryTemplate), uid, key: [key], content: String(uid),
            scanDepth: 1, matchWholeWords: true, caseSensitive: false, ignoreBudget: true, ...options,
        };
    }
    add(0, 'blue', { keysecondary: ['port'], content: 'signal' });
    add(1, 'blue', { caseSensitive: true });
    add(2, '/BLUE/');
    add(3, 'ports');
    add(4, 'ports', { matchWholeWords: false });
    add(5, 'quiet bay', { matchScenario: true });
    add(6, 'quiet bay');
    add(7, 'north', { scanDepth: 2 });
    add(8, 'north');
    add(9, 'blue', { keysecondary: ['sea.port'] });
    add(10, 'signal');
    wi.setWorldInfoSettings({ world_info: { globalSelect: ['Test'] }, world_info_recursive: true }, { world_names: ['Test'] });
    wi.worldInfoCache.set('Test', { entries });
    const scan = await wi.checkWorldInfo(['BLUE sea.portside sea.port!', 'North'], 8192, true, {
        trigger: 'normal', scenario: 'quiet bayfront',
    });
    expect([...scan.allActivatedEntries].map(entry => entry.uid).sort((a, b) => a - b)).toEqual([0, 2, 4, 5, 7, 9, 10]);
});
