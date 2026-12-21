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
        window.setTimeout(() => {
            uiTaskRanBeforeScanDone = !scanDone;
            resolve();
        }, 0);
    });

    const scan = await wi.checkWorldInfo(['hello trigger_one and trigger_two'], 8192, true, { trigger: 'normal' });
    scanDone = true;
    await uiTaskPromise;

    expect(uiTaskRanBeforeScanDone).toBe(true);
    expect([...scan.allActivatedEntries].map((entry) => `${entry.world}:${entry.uid}`).sort())
        .toEqual(['BookOne:150', 'BookTwo:155']);
});

test('checkWorldInfo suppresses per-entry console.debug flood by default and honors opt-in worldInfoDebug', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const wi = await load('scripts/world-info.js');

    const entries = {
        0: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 0, disable: true, key: ['disabled'], content: 'off' },
        1: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 1, constant: true, key: [], content: 'always', ignoreBudget: true },
        2: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 2, key: [], content: 'nokey' },
        3: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 3, key: ['lantern'], content: 'matched', scanDepth: 1, ignoreBudget: true },
        4: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 4, key: ['lantern'], content: 'winner', group: 'arena', groupOverride: true, order: 200, scanDepth: 1, ignoreBudget: true },
        5: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 5, key: ['lantern'], content: 'loser', group: 'arena', groupOverride: false, order: 100, scanDepth: 1, ignoreBudget: true },
    };
    wi.setWorldInfoSettings({ world_info: { globalSelect: ['DebugBook'] }, world_info_recursive: false }, { world_names: ['DebugBook'] });
    wi.worldInfoCache.set('DebugBook', { entries });

    const standaloneEntryUids = new Set();
    const anyLoggedEntryUids = new Set();
    let debugCallCount = 0;
    const collectEntryUids = (value, target) => {
        if (Array.isArray(value)) {
            value.forEach((item) => collectEntryUids(item, target));
        } else if (value && typeof value === 'object' && value.world === 'DebugBook' && typeof value.uid === 'number') {
            target.add(value.uid);
        }
    };
    const origDebug = window.console.debug.bind(window.console);
    window.console.debug = (...args) => {
        debugCallCount += 1;
        for (const arg of args) {
            if (arg && typeof arg === 'object' && !Array.isArray(arg) && arg.world === 'DebugBook' && typeof arg.uid === 'number') {
                standaloneEntryUids.add(arg.uid);
            }
            collectEntryUids(arg, anyLoggedEntryUids);
        }
    };
    onTestFinished(() => {
        if (window.console) window.console.debug = origDebug;
        globalThis.localStorage?.removeItem('worldInfoDebug');
    });

    window.localStorage.removeItem('worldInfoDebug');
    const defaultScan = await wi.checkWorldInfo(['bright lantern'], 8192, true, { trigger: 'normal' });
    const defaultActivatedUids = [...defaultScan.allActivatedEntries].map((entry) => entry.uid).sort((a, b) => a - b);
    expect(defaultActivatedUids).toEqual([1, 3, 4]);
    expect([...standaloneEntryUids]).toEqual([]);
    expect([...anyLoggedEntryUids].filter((uid) => !defaultActivatedUids.includes(uid))).toEqual([]);
    const defaultDebugCallCount = debugCallCount;

    standaloneEntryUids.clear();
    anyLoggedEntryUids.clear();
    debugCallCount = 0;
    window.localStorage.setItem('worldInfoDebug', 'true');
    const debugScan = await wi.checkWorldInfo(['bright lantern'], 8192, true, { trigger: 'normal' });
    expect([...debugScan.allActivatedEntries].map((entry) => entry.uid).sort((a, b) => a - b)).toEqual([1, 3, 4]);
    expect(debugCallCount).toBeGreaterThan(defaultDebugCallCount);
    expect(standaloneEntryUids.has(0)).toBe(true);
    expect(standaloneEntryUids.has(3)).toBe(true);
    expect(standaloneEntryUids.has(4)).toBe(true);
    expect(standaloneEntryUids.has(5)).toBe(true);
});
