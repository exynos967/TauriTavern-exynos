import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

test('getWorldInfoPrompt preserves exact ascending (order, world, uid) order across entries, events, and all prompt slots', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const wi = await load('scripts/world-info.js');

    const alphaEntries = {
        2: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 2, key: ['lantern'], content: 'After alpha 150', order: 150, position: wi.world_info_position.after },
        4: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 4, key: ['lantern'], content: 'AN before 80', order: 80, position: wi.world_info_position.ANTop },
        5: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 5, key: ['lantern'], content: 'Depth alpha 120', order: 120, depth: 2, role: 0, position: wi.world_info_position.atDepth },
        6: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 6, key: ['unmatched_key'], content: 'Forced secret', order: 50, position: wi.world_info_position.after },
        7: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 7, key: ['lantern'], content: 'Example alpha 90', order: 90, position: wi.world_info_position.EMTop },
        8: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 8, key: ['lantern'], content: 'Outlet alpha 8', order: 100, outletName: 'lore_slot', position: wi.world_info_position.outlet },
        10: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 10, constant: true, content: 'Before alpha 50', order: 50, position: wi.world_info_position.before },
        12: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 12, key: ['lantern'], content: 'Outlet alpha 12', order: 100, outletName: 'lore_slot', position: wi.world_info_position.outlet },
        14: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 14, key: ['lantern'], content: 'AN before 160', order: 160, position: wi.world_info_position.ANTop },
        16: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 16, key: ['lantern'], content: 'AN after 110', order: 110, position: wi.world_info_position.ANBottom },
        30: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 30, constant: true, content: 'Before alpha 100', order: 100, position: wi.world_info_position.before },
    };

    const betaEntries = {
        0: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 0, disable: true, constant: true, content: 'Disabled constant', order: 1, position: wi.world_info_position.before },
        9: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 9, key: ['lantern'], content: 'Example beta 150', order: 150, position: wi.world_info_position.EMBottom },
        11: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 11, key: ['lantern'], content: 'Depth beta 200', order: 200, depth: 2, role: 0, position: wi.world_info_position.atDepth },
        15: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 15, key: ['lantern'], content: 'Outlet beta 100', order: 100, outletName: 'lore_slot', position: wi.world_info_position.outlet },
        20: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 20, constant: true, content: 'Before beta 100', order: 100, position: wi.world_info_position.before },
    };

    // Intentionally pass Beta before Alpha to verify tie-break sorting by world name (not input order).
    wi.setWorldInfoSettings(
        { world_info: { globalSelect: ['ScanBookBeta', 'ScanBookAlpha'] } },
        { world_names: ['ScanBookBeta', 'ScanBookAlpha'] },
    );
    await wi.saveWorldInfo('ScanBookBeta', { entries: betaEntries }, true);
    await wi.saveWorldInfo('ScanBookAlpha', { entries: alphaEntries }, true);

    // Queue a non-immediate edit to verify getWorldInfoPrompt flushes pending saves before activate IPC.
    alphaEntries[10].content = 'Before alpha 50 updated';
    await wi.saveWorldInfo('ScanBookAlpha', { entries: alphaEntries }, false);

    const activateCalls = [];
    const origInvoke = window.__TAURI_INTERNALS__.invoke.bind(window.__TAURI_INTERNALS__);
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'world_info_engine_handle' && args?.request?.action === 'activate') {
            activateCalls.push(structuredClone(args.request));
        }
        return origInvoke(command, args, options);
    };
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) window.__TAURI_INTERNALS__.invoke = origInvoke;
    });

    wi.consumeForcedWorldInfoRefs();
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [{ world: 'ScanBookAlpha', uid: 6 }]);

    const activatedEvents = [];
    const onActivated = (list) => activatedEvents.push(list);
    eventSource.on(event_types.WORLD_INFO_ACTIVATED, onActivated);
    onTestFinished(() => eventSource.removeListener(event_types.WORLD_INFO_ACTIVATED, onActivated));

    const expectedOrder = [
        'ScanBookAlpha#6',   // order 50, Alpha, uid 6
        'ScanBookAlpha#10',  // order 50, Alpha, uid 10
        'ScanBookAlpha#4',   // order 80, Alpha, uid 4
        'ScanBookAlpha#7',   // order 90, Alpha, uid 7
        'ScanBookAlpha#8',   // order 100, Alpha, uid 8
        'ScanBookAlpha#12',  // order 100, Alpha, uid 12
        'ScanBookAlpha#30',  // order 100, Alpha, uid 30
        'ScanBookBeta#15',   // order 100, Beta, uid 15
        'ScanBookBeta#20',   // order 100, Beta, uid 20
        'ScanBookAlpha#16',  // order 110, Alpha, uid 16
        'ScanBookAlpha#5',   // order 120, Alpha, uid 5
        'ScanBookAlpha#2',   // order 150, Alpha, uid 2
        'ScanBookBeta#9',    // order 150, Beta, uid 9
        'ScanBookAlpha#14',  // order 160, Alpha, uid 14
        'ScanBookBeta#11',   // order 200, Beta, uid 11
    ];

    const dryResult = await wi.getWorldInfoPrompt(['bright lantern'], 8192, true, {
        trigger: 'normal',
        scenario: 'harbor night',
        personaDescription: 'detective',
    });

    expect(wi.checkWorldInfo).toBeUndefined();
    expect(activateCalls).toHaveLength(1);
    expect(activateCalls[0]).toMatchObject({
        action: 'activate',
        books: ['ScanBookBeta', 'ScanBookAlpha'],
        messages: ['bright lantern'],
        maxContext: 8192,
        generationType: 'normal',
        scenario: 'harbor night',
        personaDescription: 'detective',
        forcedRefs: [{ world: 'ScanBookAlpha', uid: '6' }],
        isDryRun: true,
    });
    expect(dryResult.worldInfoBefore).toBe('Before alpha 50 updated\nBefore alpha 100\nBefore beta 100');
    expect(dryResult.worldInfoAfter).toBe('Forced secret\nAfter alpha 150');
    expect(dryResult.worldInfoString).toBe(`${dryResult.worldInfoBefore}${dryResult.worldInfoAfter}`);
    expect(dryResult.anBefore).toEqual(['AN before 80', 'AN before 160']);
    expect(dryResult.anAfter).toEqual(['AN after 110']);
    expect(dryResult.outletEntries).toEqual({
        lore_slot: ['Outlet alpha 8', 'Outlet alpha 12', 'Outlet beta 100'],
    });
    expect(dryResult.worldInfoDepth).toEqual([
        { depth: 2, role: 0, entries: ['Depth alpha 120', 'Depth beta 200'] },
    ]);
    expect(dryResult.worldInfoExamples).toEqual([
        { position: wi.wi_anchor_position.before, content: 'Example alpha 90' },
        { position: wi.wi_anchor_position.after, content: 'Example beta 150' },
    ]);
    // Raw unsorted array order must strictly match ascending (order, world, uid).
    expect(dryResult.allActivatedEntries.map((entry) => `${entry.world}#${entry.uid}`)).toEqual(expectedOrder);
    expect(activatedEvents).toHaveLength(0);
    // Dry run must preserve queued forced refs.
    expect(wi.peekForcedWorldInfoRefs()).toEqual([{ world: 'ScanBookAlpha', uid: '6' }]);

    const liveResult = await wi.getWorldInfoPrompt(['bright lantern'], 8192, false, { trigger: 'normal' });
    expect(activateCalls).toHaveLength(2);
    expect(activateCalls[1].isDryRun).toBe(false);
    expect(activateCalls[1].forcedRefs).toEqual([{ world: 'ScanBookAlpha', uid: '6' }]);
    expect(liveResult.allActivatedEntries.map((entry) => `${entry.world}#${entry.uid}`)).toEqual(expectedOrder);
    expect(activatedEvents).toHaveLength(1);
    expect(activatedEvents[0].map((entry) => `${entry.world}#${entry.uid}`)).toEqual(expectedOrder);
    expect(wi.peekForcedWorldInfoRefs()).toEqual([]);
});

test('getWorldInfoPrompt retains forcedWorldInfoRefs on IPC failure, protects in-flight re-queued refs, and projects committed timed state', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const main = await load('script.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const wi = await load('scripts/world-info.js');

    const entries = {
        1: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 1, key: ['unmatched'], content: 'Forced one', order: 50, position: wi.world_info_position.after },
        2: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 2, key: ['unmatched'], content: 'Forced two', order: 60, position: wi.world_info_position.after },
    };
    wi.setWorldInfoSettings({ world_info: { globalSelect: ['RaceBook'] } }, { world_names: ['RaceBook'] });
    await wi.saveWorldInfo('RaceBook', { entries }, true);

    let mode = 'reject';
    let inFlightGate = null;
    let activateEntered = null;
    const origInvoke = window.__TAURI_INTERNALS__.invoke.bind(window.__TAURI_INTERNALS__);
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'world_info_engine_handle' && args?.request?.action === 'activate') {
            if (mode === 'reject') {
                throw new Error('simulated activate IPC failure');
            }
            if (mode === 'in_flight_requeue') {
                activateEntered?.resolve();
                await inFlightGate.promise;
                const base = await origInvoke(command, args, options);
                return {
                    ...base,
                    timedStateCommitted: true,
                    nextTimedState: {
                        sticky: { 'RaceBook#1': 2 },
                        cooldown: { 'RaceBook#2': 3 },
                    },
                };
            }
            if (mode === 'dry_with_timed') {
                const base = await origInvoke(command, args, options);
                return {
                    ...base,
                    timedStateCommitted: true,
                    nextTimedState: {
                        sticky: { 'RaceBook#1': 99 },
                        cooldown: {},
                    },
                };
            }
        }
        return origInvoke(command, args, options);
    };
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) window.__TAURI_INTERNALS__.invoke = origInvoke;
    });

    wi.consumeForcedWorldInfoRefs();
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'RaceBook', uid: 1 },
        { world: 'RaceBook', uid: 2 },
    ]);

    // 1. IPC rejection must preserve all queued forced refs.
    await expect(wi.getWorldInfoPrompt(['hello'], 4096, false, { trigger: 'normal' }))
        .rejects.toThrow('simulated activate IPC failure');
    expect(wi.peekForcedWorldInfoRefs()).toEqual([
        { world: 'RaceBook', uid: '1' },
        { world: 'RaceBook', uid: '2' },
    ]);

    // 2. While activate IPC is in flight, re-queueing RaceBook#1 must bump its version
    // so acknowledging the old snapshot deletes only RaceBook#2 and preserves RaceBook#1.
    main.chat_metadata.timedWorldInfo = { sticky: { 'Legacy.1': 5 }, cooldown: {} };
    delete main.chat_metadata.timed_world_info;
    mode = 'in_flight_requeue';
    inFlightGate = Promise.withResolvers();
    activateEntered = Promise.withResolvers();

    const scanPromise = wi.getWorldInfoPrompt(['hello'], 4096, false, { trigger: 'normal' });
    await activateEntered.promise;
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'RaceBook', uid: 1 },
        { world: 'RaceBook', uid: 3 },
    ]);
    inFlightGate.resolve();
    await scanPromise;

    expect(wi.peekForcedWorldInfoRefs()).toEqual([
        { world: 'RaceBook', uid: '1' },
        { world: 'RaceBook', uid: '3' },
    ]);
    // Live committed timed state must project onto canonical chat_metadata.timed_world_info and clear legacy shadow.
    expect(main.chat_metadata.timedWorldInfo).toBeUndefined();
    expect(main.chat_metadata.timed_world_info).toEqual({
        sticky: { 'RaceBook#1': 2 },
        cooldown: { 'RaceBook#2': 3 },
    });

    // 3. Dry run must never project timed state or acknowledge forced refs.
    mode = 'dry_with_timed';
    await wi.getWorldInfoPrompt(['hello'], 4096, true, { trigger: 'normal' });
    expect(main.chat_metadata.timed_world_info).toEqual({
        sticky: { 'RaceBook#1': 2 },
        cooldown: { 'RaceBook#2': 3 },
    });
    expect(wi.peekForcedWorldInfoRefs()).toEqual([
        { world: 'RaceBook', uid: '1' },
        { world: 'RaceBook', uid: '3' },
    ]);
});

test('Generate preserves forcedWorldInfoRefs on pre-compile errors, compile rejection, skipWIAN, dryRun, and in-flight re-queue', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const main = await load('script.js');
    const openai = await load('scripts/openai.js');
    const { ToolManager } = await load('scripts/tool-calling.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const wi = await load('scripts/world-info.js');
    const { initRegisterMacros } = await load('scripts/macros/macro-system.js');
    initRegisterMacros();

    const capturedCompileDtos = [];
    const capturedTextCompileDtos = [];
    let compileBehavior = 'ok';
    let compileEntered = null;
    let compileGate = null;

    const origInvoke = window.__TAURI_INTERNALS__.invoke.bind(window.__TAURI_INTERNALS__);
    const initialSettingsBytes = await origInvoke('get_sillytavern_settings');
    const initialSettingsPayload = JSON.parse(new window.TextDecoder().decode(initialSettingsBytes));

    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'compile_chat_context') {
            capturedCompileDtos.push(structuredClone(args.dto));
            if (compileBehavior === 'reject') {
                throw new Error('simulated compile_chat_context failure');
            }
            if (compileBehavior === 'in_flight_requeue') {
                compileEntered?.resolve();
                await compileGate.promise;
            }
            return {
                messages: [{ role: 'user', content: 'hello world' }],
                worldInfoActivation: [],
                stateChanged: false,
                provenance: { pieces: [] },
                staticPrefixEndIndex: 0,
                historyEndIndex: 1,
                cacheScope: 'test',
            };
        }
        if (command === 'compile_text_completion_context') {
            capturedTextCompileDtos.push(structuredClone(args.dto));
            if (compileBehavior === 'reject') {
                throw new Error('simulated compile_text_completion_context failure');
            }
            return {
                prompt: 'hello world',
                worldInfoActivation: [],
                stateChanged: false,
                provenance: { pieces: [] },
                historyMessageCount: 1,
                stopStrings: [],
            };
        }
        if (command === 'get_sillytavern_settings') {
            return new window.TextEncoder().encode(JSON.stringify({ result: 'file not find' }));
        }
        if (command === 'generate_chat_completion') {
            return {
                choices: [{ message: { role: 'assistant', content: 'ok' } }],
            };
        }
        return origInvoke(command, args, options);
    };
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) window.__TAURI_INTERNALS__.invoke = origInvoke;
    });

    window.__TAURITAVERN__?.invoke?.invalidateAll?.('get_sillytavern_settings');
    await main.getSettings();
    (await load('scripts/tauri/setting/settings-persistence.js')).captureSettingsSaveState(
        JSON.parse(initialSettingsPayload.settings),
        initialSettingsPayload.tauritavern_settings_revision,
    );
    main.changeMainAPI('openai');
    main.setOnlineStatus('connected');
    main.chat.length = 0;
    main.chat.push({ name: 'User', is_user: true, is_system: false, mes: 'hello world' });

    wi.consumeForcedWorldInfoRefs();
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [{ world: 'GenBook', uid: 7 }]);

    // 1. Pre-compile tool setup error (createToolData throws) must NOT consume forced refs.
    const prevFuncCalling = openai.oai_settings.function_calling;
    const prevSource = openai.oai_settings.chat_completion_source;
    const origRegisterTools = ToolManager.registerFunctionToolsOpenAI;
    openai.oai_settings.chat_completion_source = 'openai';
    openai.oai_settings.function_calling = true;
    ToolManager.registerFunctionToolsOpenAI = async () => {
        throw new Error('simulated createToolData failure');
    };
    try {
        await expect(main.Generate('normal', {}, false))
            .rejects.toThrow('simulated createToolData failure');
    } finally {
        ToolManager.registerFunctionToolsOpenAI = origRegisterTools;
        openai.oai_settings.function_calling = prevFuncCalling;
        openai.oai_settings.chat_completion_source = prevSource;
    }
    expect(capturedCompileDtos).toHaveLength(0);
    expect(wi.peekForcedWorldInfoRefs()).toEqual([{ world: 'GenBook', uid: '7' }]);

    // 2. skipWIAN = true must neither forward nor consume forced refs.
    compileBehavior = 'ok';
    await main.Generate('quiet', { quiet_prompt: 'check', skipWIAN: true }, false);
    expect(capturedCompileDtos).toHaveLength(1);
    expect(capturedCompileDtos[0].includeWorldInfo).toBe(false);
    expect(capturedCompileDtos[0].forcedWorldInfoRefs).toEqual([]);
    expect(wi.peekForcedWorldInfoRefs()).toEqual([{ world: 'GenBook', uid: '7' }]);

    // 3. dryRun = true must forward forced refs without consuming them.
    capturedCompileDtos.length = 0;
    await main.Generate('quiet', { quiet_prompt: 'preview' }, true);
    expect(capturedCompileDtos).toHaveLength(1);
    expect(capturedCompileDtos[0].forcedWorldInfoRefs).toEqual([{ world: 'GenBook', uid: '7' }]);
    expect(wi.peekForcedWorldInfoRefs()).toEqual([{ world: 'GenBook', uid: '7' }]);

    // 4. compile_chat_context rejection must preserve forced refs for retry.
    capturedCompileDtos.length = 0;
    compileBehavior = 'reject';
    await expect(main.Generate('quiet', { quiet_prompt: 'retry-fail' }, false))
        .rejects.toThrow('simulated compile_chat_context failure');
    expect(capturedCompileDtos).toHaveLength(1);
    expect(capturedCompileDtos[0].forcedWorldInfoRefs).toEqual([{ world: 'GenBook', uid: '7' }]);
    expect(wi.peekForcedWorldInfoRefs()).toEqual([{ world: 'GenBook', uid: '7' }]);

    // 5. Retry succeeds while same (world, uid) is re-queued in-flight: old snapshot must NOT delete the re-queued ref.
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [{ world: 'GenBook', uid: 8 }]);
    capturedCompileDtos.length = 0;
    compileBehavior = 'in_flight_requeue';
    compileEntered = Promise.withResolvers();
    compileGate = Promise.withResolvers();

    const genPromise = main.Generate('quiet', { quiet_prompt: 'retry-ok' }, false);
    await compileEntered.promise;
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [{ world: 'GenBook', uid: 7 }]);
    compileGate.resolve();
    await genPromise;

    expect(capturedCompileDtos).toHaveLength(1);
    expect(capturedCompileDtos[0].forcedWorldInfoRefs).toEqual([
        { world: 'GenBook', uid: '7' },
        { world: 'GenBook', uid: '8' },
    ]);
    // GenBook#8 was acknowledged and removed; re-queued GenBook#7 survived with bumped version!
    expect(wi.peekForcedWorldInfoRefs()).toEqual([{ world: 'GenBook', uid: '7' }]);

    // 6. Tier 2 (textgenerationwebui) rejection retains GenBook#7; skipWIAN skips; live compile consumes it.
    main.changeMainAPI('textgenerationwebui');
    main.cancelPendingSettingsSave();
    main.setOnlineStatus('connected');
    capturedTextCompileDtos.length = 0;
    compileBehavior = 'reject';
    await expect(main.Generate('quiet', { quiet_prompt: 'tc-fail' }, false))
        .rejects.toThrow('simulated compile_text_completion_context failure');
    expect(capturedTextCompileDtos).toHaveLength(1);
    expect(capturedTextCompileDtos[0].forcedWorldInfoRefs).toEqual([{ world: 'GenBook', uid: '7' }]);
    expect(wi.peekForcedWorldInfoRefs()).toEqual([{ world: 'GenBook', uid: '7' }]);

    // Final clean generation on OpenAI consumes the re-queued GenBook#7 once.
    main.changeMainAPI('openai');
    main.cancelPendingSettingsSave();
    main.setOnlineStatus('connected');
    capturedCompileDtos.length = 0;
    compileBehavior = 'ok';
    await main.Generate('quiet', { quiet_prompt: 'final-consume' }, false);
    expect(capturedCompileDtos).toHaveLength(1);
    expect(capturedCompileDtos[0].forcedWorldInfoRefs).toEqual([{ world: 'GenBook', uid: '7' }]);
    expect(wi.peekForcedWorldInfoRefs()).toEqual([]);
});

test('WORLDINFO_FORCE_ACTIVATE queues valid refs, filters invalid entries, and separates peek vs consume', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const wi = await load('scripts/world-info.js');

    wi.consumeForcedWorldInfoRefs();
    expect(wi.peekForcedWorldInfoRefs()).toEqual([]);

    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        null,
        undefined,
        'invalid-string',
        { world: 'BookA' },
        { uid: 1 },
        { world: '', uid: 1 },
        { world: '   ', uid: 2 },
        { world: 'BookA', uid: '' },
        { world: 'BookA', uid: null },
        { world: 'BookA', uid: Number.NaN },
        { world: 'BookA', uid: 0 },
        { world: 'BookA', uid: '42' },
        { world: ' BookB ', uid: ' 7 ' },
        { world: 'BookA', uid: 0 },
    ]);

    const expected = [
        { world: 'BookA', uid: '0' },
        { world: 'BookA', uid: '42' },
        { world: 'BookB', uid: '7' },
    ];
    const peeked = wi.peekForcedWorldInfoRefs();
    expect(peeked).toEqual(expected);

    // Mutating the peeked copy must not affect internal queue state.
    peeked[0].world = 'Mutated';
    peeked.push({ world: 'Extra', uid: '99' });
    expect(wi.peekForcedWorldInfoRefs()).toEqual(expected);

    const consumed = wi.consumeForcedWorldInfoRefs();
    expect(consumed).toEqual(expected);
    expect(wi.peekForcedWorldInfoRefs()).toEqual([]);
    expect(wi.consumeForcedWorldInfoRefs()).toEqual([]);
});

test('timedWorldInfo helpers and /wi-get-timed-effect + /wi-set-timed-effect read and write consistently', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const main = await load('script.js');
    const wi = await load('scripts/world-info.js');
    const { SlashCommandParser } = await load('scripts/slash-commands/SlashCommandParser.js');

    // Pure helper contract: handles legacy { start, end, hash }, numeric turns, and canonical timed_world_info.
    const meta = {
        timed_world_info: {
            sticky: { 'TimedBook#10': 3, 'OtherBook#2': 4 },
            cooldown: { 'TimedBook#10': 2 },
        },
    };
    const timedEntry = { world: 'TimedBook', uid: 10, sticky: 3, cooldown: 2, delay: 4, content: 'Timed entry', key: ['timed'] };
    expect(wi.getTimedWorldInfoEffect(meta, 'sticky', timedEntry, 2)).toBe(3);
    expect(wi.getTimedWorldInfoEffect(meta, 'cooldown', timedEntry, 2)).toBe(2);
    expect(wi.getTimedWorldInfoEffect(meta, 'delay', timedEntry, 1)).toBe(3);
    expect(wi.getTimedWorldInfoEffect(meta, 'delay', timedEntry, 4)).toBe(0);

    // Mutating sticky migrates sibling entries from snake_case into camelCase and clears canonical shadow.
    wi.setTimedWorldInfoEffect(meta, 'sticky', timedEntry, true, 5);
    expect(meta.timed_world_info).toBeUndefined();
    expect(meta.timedWorldInfo.sticky['OtherBook.2']).toBe(4);
    expect(meta.timedWorldInfo.sticky['TimedBook.10']).toMatchObject({ start: 5, end: 8, protected: true });
    expect(wi.getTimedWorldInfoEffect(meta, 'sticky', timedEntry, 5)).toBe(3);
    expect(wi.getTimedWorldInfoEffect(meta, 'sticky', timedEntry, 7)).toBe(1);
    expect(wi.getTimedWorldInfoEffect(meta, 'sticky', timedEntry, 8)).toBe(0);

    // Unprotected legacy entries before start are treated as rewound (0).
    meta.timedWorldInfo.cooldown['TimedBook.10'] = { hash: 1, start: 5, end: 7, protected: false };
    expect(wi.getTimedWorldInfoEffect(meta, 'cooldown', timedEntry, 4)).toBe(0);
    expect(wi.getTimedWorldInfoEffect(meta, 'cooldown', timedEntry, 6)).toBe(1);

    // Slash command integration: /wi-set-timed-effect and /wi-get-timed-effect.
    main.characters.length = 0;
    main.characters.push({ name: 'Review', avatar: 'Review.png', chat: 'review-chat' });
    main.setCharacterId('0');
    main.chat.length = 0;
    main.chat.push(
        { name: 'User', mes: 'hi', is_system: false },
        { name: 'System', mes: 'sys note', is_system: true },
        { name: 'Review', mes: 'hello', is_system: false },
    );
    delete main.chat_metadata.timedWorldInfo;
    delete main.chat_metadata.timed_world_info;

    const bookEntries = {
        10: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 10, sticky: 3, cooldown: 2, content: 'Timed entry', key: ['timed'] },
    };
    wi.setWorldInfoSettings({ world_info: { globalSelect: ['TimedBook'] } }, { world_names: ['TimedBook'] });
    await wi.saveWorldInfo('TimedBook', { entries: bookEntries }, true);

    const getCmd = SlashCommandParser.commands['wi-get-timed-effect'];
    const setCmd = SlashCommandParser.commands['wi-set-timed-effect'];
    expect(typeof getCmd?.callback).toBe('function');
    expect(typeof setCmd?.callback).toBe('function');

    // Initially inactive (coreChatLen = 2, ignoring the 1 is_system message).
    expect(await getCmd.callback({ file: 'TimedBook', effect: 'sticky', format: 'boolean' }, '10')).toBe('false');
    expect(await getCmd.callback({ file: 'TimedBook', effect: 'sticky', format: 'number' }, '10')).toBe('0');

    await setCmd.callback({ file: 'TimedBook', uid: '10', effect: 'sticky' }, 'on');
    expect(main.chat_metadata.timedWorldInfo.sticky['TimedBook.10']).toMatchObject({ start: 2, end: 5, protected: true });
    expect(await getCmd.callback({ file: 'TimedBook', effect: 'sticky', format: 'boolean' }, '10')).toBe('true');
    expect(await getCmd.callback({ file: 'TimedBook', effect: 'sticky', format: 'number' }, '10')).toBe('3');

    // Adding 1 non-system + 1 system message advances coreChatLen from 2 -> 3 (remaining 3 -> 2).
    main.chat.push(
        { name: 'System', mes: 'another system msg', is_system: true },
        { name: 'User', mes: 'next turn', is_system: false },
    );
    expect(await getCmd.callback({ file: 'TimedBook', effect: 'sticky', format: 'number' }, '10')).toBe('2');

    // Toggle off removes entry cleanly.
    await setCmd.callback({ file: 'TimedBook', uid: '10', effect: 'sticky' }, 'toggle');
    expect(main.chat_metadata.timedWorldInfo.sticky['TimedBook.10']).toBeUndefined();
    expect(await getCmd.callback({ file: 'TimedBook', effect: 'sticky', format: 'boolean' }, '10')).toBe('false');
    expect(await getCmd.callback({ file: 'TimedBook', effect: 'sticky', format: 'number' }, '10')).toBe('0');

    // Cooldown on/off roundtrip.
    await setCmd.callback({ file: 'TimedBook', uid: '10', effect: 'cooldown' }, 'true');
    expect(main.chat_metadata.timedWorldInfo.cooldown['TimedBook.10']).toMatchObject({ start: 3, end: 5, protected: true });
    expect(await getCmd.callback({ file: 'TimedBook', effect: 'cooldown', format: 'number' }, '10')).toBe('2');
    await setCmd.callback({ file: 'TimedBook', uid: '10', effect: 'cooldown' }, 'off');
    expect(await getCmd.callback({ file: 'TimedBook', effect: 'cooldown', format: 'boolean' }, '10')).toBe('false');
});

test('R2-03: WorldInfo Mock tie-break ordering matches Rust UTF-8 / Unicode scalar order across BMP and supplementary planes', async () => {
    const { load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const wi = await load('scripts/world-info.js');

    // U+FF21 ('Ａ') precedes U+20000 ('𠀀') in UTF-8 / Unicode scalar order (Rust String::cmp),
    // whereas JS UTF-16 `<` would invert them because 0xD840 < 0xFF21.
    const bmpBook = '\uFF21';
    const suppBook = '\u{20000}';
    expect(suppBook < bmpBook).toBe(true);

    const bmpEntries = {
        1: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 1, constant: true, content: 'BMP book lore', order: 100, position: wi.world_info_position.before },
    };
    const suppEntries = {
        1: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 1, constant: true, content: 'Supplementary book lore', order: 100, position: wi.world_info_position.before },
    };

    // Pass supplementary-plane book first to guarantee sorting (not insertion order) decides output.
    wi.setWorldInfoSettings(
        { world_info: { globalSelect: [suppBook, bmpBook] } },
        { world_names: [suppBook, bmpBook] },
    );
    await wi.saveWorldInfo(suppBook, { entries: suppEntries }, true);
    await wi.saveWorldInfo(bmpBook, { entries: bmpEntries }, true);

    const activatedEvents = [];
    const onActivated = (list) => activatedEvents.push(list);
    eventSource.on(event_types.WORLD_INFO_ACTIVATED, onActivated);
    onTestFinished(() => eventSource.removeListener(event_types.WORLD_INFO_ACTIVATED, onActivated));

    const result = await wi.getWorldInfoPrompt(['hello'], 8192, false, { trigger: 'normal' });
    expect(result.allActivatedEntries.map((entry) => entry.world)).toEqual([bmpBook, suppBook]);
    expect(result.worldInfoBefore).toBe('BMP book lore\nSupplementary book lore');
    expect(activatedEvents).toHaveLength(1);
    expect(activatedEvents[0].map((entry) => entry.world)).toEqual([bmpBook, suppBook]);
});

test('R2-02: switching chats while flushWorldInfoSaves blocks prevents cross-chat timed state commit', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const main = await load('script.js');
    const { eventSource, event_types } = await load('scripts/events.js');
    const wi = await load('scripts/world-info.js');

    const chatRefA = { kind: 'character', characterId: 'Alice', fileName: 'chat-a' };
    const chatRefB = { kind: 'character', characterId: 'Bob', fileName: 'chat-b' };
    let activeRef = chatRefA;

    const origChatApi = window.__TAURITAVERN__?.api?.chat;
    window.__TAURITAVERN__.api.chat = {
        ...origChatApi,
        current: {
            ref: () => activeRef,
            handle: () => ({
                stableId: async () => (activeRef === chatRefA ? 'stable-chat-a' : 'stable-chat-b'),
            }),
        },
        open: (ref) => ({
            stableId: async () => (ref?.fileName === 'chat-a' ? 'stable-chat-a' : 'stable-chat-b'),
        }),
    };
    onTestFinished(() => {
        if (window.__TAURITAVERN__?.api) {
            window.__TAURITAVERN__.api.chat = origChatApi;
        }
    });

    const entries = {
        1: { ...structuredClone(wi.newWorldInfoEntryTemplate), uid: 1, constant: true, content: 'Flush race lore', order: 100, position: wi.world_info_position.before },
    };
    wi.setWorldInfoSettings({ world_info: { globalSelect: ['FlushRaceBook'] } }, { world_names: ['FlushRaceBook'] });
    await wi.saveWorldInfo('FlushRaceBook', { entries }, true);

    // Queue a pending non-immediate edit so getWorldInfoPrompt must await flushWorldInfoSaves.
    entries[1].content = 'Flush race lore updated';
    await wi.saveWorldInfo('FlushRaceBook', { entries }, false);

    const flushEntered = Promise.withResolvers();
    const flushGate = Promise.withResolvers();
    const activateRequests = [];
    const origInternalsInvoke = window.__TAURI_INTERNALS__.invoke.bind(window.__TAURI_INTERNALS__);
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        const isWorldInfoSaveFlush = (command === 'begin_chunked_commit' && args?.request?.domain === 'world_info')
            || (command === 'world_info_engine_handle' && args?.request?.action === 'upsert_raw_entries');
        if (isWorldInfoSaveFlush) {
            flushEntered.resolve();
            await flushGate.promise;
        }
        if (command === 'world_info_engine_handle' && args?.request?.action === 'activate') {
            activateRequests.push(structuredClone(args.request));
            const base = await origInternalsInvoke(command, args, options);
            return {
                ...base,
                timedStateCommitted: !args.request.isDryRun,
                nextTimedState: { sticky: { 'FlushRaceBook#1': 3 }, cooldown: {} },
            };
        }
        return origInternalsInvoke(command, args, options);
    };
    onTestFinished(() => {
        if (window.__TAURI_INTERNALS__) window.__TAURI_INTERNALS__.invoke = origInternalsInvoke;
    });

    wi.consumeForcedWorldInfoRefs();
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [{ world: 'FlushRaceBook', uid: 1 }]);

    const scanPromise = wi.getWorldInfoPrompt(['chat A message'], 8192, false, { trigger: 'normal' });
    await flushEntered.promise;

    // Switch active chat from Chat A to Chat B BEFORE flushWorldInfoSaves completes.
    activeRef = chatRefB;
    main.updateChatMetadata({ label: 'chat-b' }, true);
    delete main.chat_metadata.timed_world_info;
    delete main.chat_metadata.timedWorldInfo;

    flushGate.resolve();
    await scanPromise;

    expect(activateRequests).toHaveLength(1);
    // Must stay bound to original Chat A (never Chat B) and downgrade to read-only dry-run.
    expect(activateRequests[0].chatRef).toEqual(chatRefA);
    expect(activateRequests[0].stableChatId).toBe('stable-chat-a');
    expect(activateRequests[0].isDryRun).toBe(true);
    // Chat B's metadata must remain unpolluted and queued forced refs must not be lost.
    expect(main.chat_metadata.timed_world_info).toBeUndefined();
    expect(wi.peekForcedWorldInfoRefs()).toEqual([{ world: 'FlushRaceBook', uid: '1' }]);

    // R3-01: Switching chats while an async WORLDINFO_SCAN_DONE listener is awaited must prevent
    // emitting WORLD_INFO_ACTIVATED in the newly active chat's context.
    activeRef = chatRefA;
    main.updateChatMetadata({ label: 'chat-a-scan-done' }, true);
    const scanDoneEntered = Promise.withResolvers();
    const scanDoneGate = Promise.withResolvers();
    const activatedAfterScanDoneSwitch = [];
    const onScanDoneBlock = async () => {
        scanDoneEntered.resolve();
        await scanDoneGate.promise;
    };
    const onActivatedRecord = (list) => activatedAfterScanDoneSwitch.push(list);
    eventSource.on(event_types.WORLDINFO_SCAN_DONE, onScanDoneBlock);
    eventSource.on(event_types.WORLD_INFO_ACTIVATED, onActivatedRecord);
    onTestFinished(() => {
        eventSource.removeListener(event_types.WORLDINFO_SCAN_DONE, onScanDoneBlock);
        eventSource.removeListener(event_types.WORLD_INFO_ACTIVATED, onActivatedRecord);
    });

    const scanDoneRacePromise = wi.getWorldInfoPrompt(['chat A message'], 8192, false, { trigger: 'normal' });
    await scanDoneEntered.promise;
    activeRef = chatRefB;
    main.updateChatMetadata({ label: 'chat-b-scan-done' }, true);
    scanDoneGate.resolve();
    const scanDoneRaceResult = await scanDoneRacePromise;

    expect(scanDoneRaceResult.allActivatedEntries.length).toBeGreaterThan(0);
    expect(activatedAfterScanDoneSwitch).toHaveLength(0);
});
