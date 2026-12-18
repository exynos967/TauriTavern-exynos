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

test('large cached world info scan yields cooperatively so queued UI work runs before completion', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const wi = await load('scripts/world-info.js');

    const buildBook = (bookPrefix, hitUid) => {
        const entries = {};
        for (let i = 0; i < 160; i += 1) {
            entries[i] = {
                ...structuredClone(wi.newWorldInfoEntryTemplate),
                uid: i,
                key: [i === hitUid ? `trigger_${bookPrefix}` : `miss_${bookPrefix}_${i}`],
                content: `content_${bookPrefix}_${i}`,
                scanDepth: 1,
                ignoreBudget: true,
            };
        }
        return { entries };
    };

    wi.setWorldInfoSettings(
        { world_info: { globalSelect: ['BookOne', 'BookTwo'] }, world_info_recursive: false },
        { world_names: ['BookOne', 'BookTwo'] },
    );
    wi.worldInfoCache.set('BookOne', buildBook('one', 150));
    wi.worldInfoCache.set('BookTwo', buildBook('two', 155));

    const origNow = window.performance.now.bind(window.performance);
    let syntheticClock = 1000;
    window.performance.now = () => {
        syntheticClock += 5;
        return syntheticClock;
    };
    onTestFinished(() => { window.performance.now = origNow; });

    let scanDone = false;
    let uiTaskRanBeforeScanDone = false;
    const uiTaskPromise = new Promise((resolve) => {
        const runUiTask = () => {
            uiTaskRanBeforeScanDone = !scanDone;
            resolve();
        };
        if (typeof window.scheduler?.postTask === 'function') {
            window.scheduler.postTask(runUiTask, { priority: 'user-blocking' });
        } else {
            window.setTimeout(runUiTask, 0);
        }
    });

    const scan = await wi.checkWorldInfo(['hello trigger_one and trigger_two'], 8192, true, { trigger: 'normal' });
    scanDone = true;
    await uiTaskPromise;

    expect(uiTaskRanBeforeScanDone).toBe(true);
    expect([...scan.allActivatedEntries].map((entry) => `${entry.world}:${entry.uid}`).sort())
        .toEqual(['BookOne:150', 'BookTwo:155']);
});
