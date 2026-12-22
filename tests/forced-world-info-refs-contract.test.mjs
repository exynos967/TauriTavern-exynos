import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import { registerHooks } from 'node:module';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

let mockInvokeHandler = async () => ({});
let mockFlushHandler = async () => {};
let mockChatMetadata = {};
const mockEventListeners = new Map();
const mockFlushCalls = [];

const worldInfoHook = registerHooks({
    resolve(specifier, context, nextResolve) {
        if (context.parentURL?.endsWith('/src/scripts/world-info.js')) {
            if (specifier === '../tauri-bridge.js') return { url: 'tt-forced-wi:tauri-bridge.js', shortCircuit: true };
            if (specifier === './events.js') return { url: 'tt-forced-wi:events.js', shortCircuit: true };
            if (specifier === '../script.js') return { url: 'tt-forced-wi:script.js', shortCircuit: true };
            if (specifier === './world-info-persistence.js') return { url: 'tt-forced-wi:world-info-persistence.js', shortCircuit: true };
            if (specifier === './power-user.js') return { url: 'tt-forced-wi:power-user.js', shortCircuit: true };
            if (specifier === './tauritavern/agent/world-info-activation.js') return { url: 'tt-forced-wi:world-info-activation.js', shortCircuit: true };
            if (specifier === './utils.js') return { url: 'tt-forced-wi:utils.js', shortCircuit: true };
            if (specifier === './constants.js') return { url: 'tt-forced-wi:constants.js', shortCircuit: true };
            if (specifier === './filters.js') return { url: 'tt-forced-wi:filters.js', shortCircuit: true };
            if (specifier === './tauri/ipc/world-info-import-ipc.js') return { url: 'tt-forced-wi:world-info-import-ipc.js', shortCircuit: true };
            if (specifier === './tauri/ipc/settings-ipc.js') return { url: 'tt-forced-wi:settings-ipc.js', shortCircuit: true };
            if (specifier === './tauri/ipc/character-ipc.js') return { url: 'tt-forced-wi:character-ipc.js', shortCircuit: true };
            if (specifier === './util/command-error-utils.js') return { url: 'tt-forced-wi:command-error-utils.js', shortCircuit: true };
            return { url: `tt-forced-wi:stub:${encodeURIComponent(specifier)}`, shortCircuit: true };
        }
        return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
        if (url === 'tt-forced-wi:tauri-bridge.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function invoke(...args) {
                        return globalThis.__ttForcedWiTestBridge.invoke(...args);
                    }
                `,
            };
        }
        if (url === 'tt-forced-wi:events.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const event_types = {
                        WORLDINFO_FORCE_ACTIVATE: 'worldinfo_force_activate',
                        WORLDINFO_SCAN_DONE: 'worldinfo_scan_done',
                        WORLD_INFO_ACTIVATED: 'world_info_activated',
                        CHAT_CHANGED: 'chat_changed',
                        WORLDINFO_SETTINGS_UPDATED: 'worldinfo_settings_updated',
                    };
                    export const eventSource = {
                        on(type, fn) {
                            const map = globalThis.__ttForcedWiTestBridge.listeners;
                            const list = map.get(type) ?? [];
                            list.push(fn);
                            map.set(type, list);
                        },
                        removeListener(type, fn) {
                            const map = globalThis.__ttForcedWiTestBridge.listeners;
                            const list = map.get(type) ?? [];
                            map.set(type, list.filter(item => item !== fn));
                        },
                        async emit(type, ...args) {
                            const map = globalThis.__ttForcedWiTestBridge.listeners;
                            for (const fn of [...(map.get(type) ?? [])]) {
                                await fn(...args);
                            }
                        },
                    };
                `,
            };
        }
        if (url === 'tt-forced-wi:script.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export let chat_metadata = globalThis.__ttForcedWiTestBridge.getChatMetadata();
                    export function __setMockChatMetadata(next) {
                        chat_metadata = next;
                    }
                    export let this_chid = undefined;
                    export let characters = [];
                    export let menu_type = '';
                    export let name1 = 'User';
                    export function saveSettings() {}
                    export function substituteParams(s) { return s; }
                    export function getRequestHeaders() { return {}; }
                    export function saveCharacterDebounced() {}
                    export function saveMetadata() {}
                    export function getCurrentChatId() { return null; }
                    export function create_save() {}
                    export function createOrEditCharacter() {}
                    export function getOneCharacter() { return null; }
                    export function select_selected_character() {}
                `,
            };
        }
        if (url === 'tt-forced-wi:world-info-persistence.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export async function flushWorldInfoSaves(reason, books) {
                        globalThis.__ttForcedWiTestBridge.flushCalls.push({ reason, books: [...books] });
                        await globalThis.__ttForcedWiTestBridge.onFlush(reason, books);
                    }
                    export const worldInfoCache = new Map();
                    export function deleteOriginalWorldEntry() {}
                    export function forceOverwriteWorldInfo() {}
                    export function deleteWorldInfoDocument() {}
                    export function deleteWorldInfoEntryMutation() {}
                    export function discardWorldInfoDocument() {}
                    export function getOriginalWorldEntry() {}
                    export function getWorldInfoConflict() {}
                    export function hasWorldInfoConflict() { return false; }
                    export function isWorldInfoConflictError() { return false; }
                    export function listWorldInfoConflicts() { return []; }
                    export async function loadWorldInfo() { return null; }
                    export function onWorldInfoConflict() {}
                    export async function prefetchWorldInfos() {}
                    export async function reloadWorldInfoFromDisk() {}
                    export async function saveWorldInfo() {}
                    export async function saveWorldInfoEntries() {}
                    export async function saveWorldInfoEntry() {}
                `,
            };
        }
        if (url === 'tt-forced-wi:power-user.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const power_user = { persona_description_lorebook: "" };',
            };
        }
        if (url === 'tt-forced-wi:world-info-activation.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function normalizeWorldInfoActivationBatch(batch) { return batch; }',
            };
        }
        if (url === 'tt-forced-wi:utils.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function debounce(fn) {
                        const wrapped = (...args) => fn(...args);
                        wrapped.cancel = () => {};
                        return wrapped;
                    }
                    export function cancelDebounce(fn) { fn?.cancel?.(); }
                    export function getStringHash(s) { return String(s ?? '').length; }
                    export function download() {}
                    export function initScrollHeight() {}
                    export function resetScrollHeight() {}
                    export function parseJsonFile() {}
                    export function extractDataFromPng() {}
                    export function getFileBuffer() {}
                    export function getCharaFilename() {}
                    export function getSortableDelay() { return 0; }
                    export const navigation_option = {};
                    export function isTrueBoolean() { return false; }
                    export function setValueByPath() {}
                    export function flashHighlight() {}
                    export function select2ModifyOptions() {}
                    export function getSelect2OptionId() {}
                    export function dynamicSelect2DataViaAjax() {}
                    export function highlightRegex() {}
                    export function select2ChoiceClickSubscribe() {}
                    export function isFalseBoolean() { return false; }
                    export function checkOverwriteExistingData() { return true; }
                    export function parseStringArray() { return []; }
                    export function findChar() { return null; }
                    export function onlyUnique() { return true; }
                    export function equalsIgnoreCaseAndAccents() { return false; }
                    export function uuidv4() { return 'uuid'; }
                    export function normalizeArray(v) { return Array.isArray(v) ? v : []; }
                    export function getUniqueName(n) { return n; }
                    export function logSlashCommandWarn() {}
                    export function addLongPressEvent() {}
                    export function escapeHtml(s) { return String(s ?? ''); }
                    export function setInfoBlock() {}
                    export function clearInfoBlock() {}
                `,
            };
        }
        if (url === 'tt-forced-wi:constants.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const debounce_timeout = { relaxed: 100 }; export const GENERATION_TYPE_TRIGGERS = {};',
            };
        }
        if (url === 'tt-forced-wi:filters.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const FILTER_TYPES = {}; export class FilterHelper { constructor() {} }',
            };
        }
        if (url === 'tt-forced-wi:world-info-import-ipc.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export async function normalizeWorldInfoName(name) { return String(name ?? ''); }
                    export async function importWorldInfoFile() { return { name: '' }; }
                `,
            };
        }
        if (url === 'tt-forced-wi:settings-ipc.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export async function getSillyTavernSettingsSnapshot() { return {}; }',
            };
        }
        if (url === 'tt-forced-wi:character-ipc.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export async function mergeCharacterAttributes() { return { updated: [], skipped: [], failed: [] }; }',
            };
        }
        if (url === 'tt-forced-wi:command-error-utils.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export function extractErrorText(err) { return String(err?.message ?? err ?? ""); }',
            };
        }
        if (url.startsWith('tt-forced-wi:stub:')) {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export const getPageForItem = () => 1;
                    export const initPagination = () => {};
                    export class Fuse {}
                    export const isInlineDrawerOpen = () => false;
                    export const subscribeDrawerState = () => () => {};
                    export const extension_prompt_roles = { SYSTEM: 0, USER: 1, ASSISTANT: 2 };
                    export const extension_settings = {};
                    export const getContext = () => ({ chat: [] });
                    export const saveMetadataDebounced = () => {};
                    export const isMobile = () => false;
                    export const getTokenCountAsync = async () => 0;
                    export const SlashCommandParser = { addCommandObject() {} };
                    export const SlashCommand = { fromProps: () => ({}) };
                    export const ARGUMENT_TYPE = {};
                    export class SlashCommandArgument {}
                    export class SlashCommandNamedArgument {}
                    export class SlashCommandEnumValue {}
                    export const enumTypes = {};
                    export const commonEnumProviders = {};
                    export const enumIcons = {};
                    export class SlashCommandClosure {}
                    export const callGenericPopup = async () => 0;
                    export class Popup {}
                    export const POPUP_RESULT = {};
                    export const POPUP_TYPE = {};
                    export const getRowTemplate = () => null;
                    export const queryTemplateElement = () => null;
                    export const renderTemplateAsync = async () => '';
                    export const t = (strings, ...values) => String.raw({ raw: strings }, ...values);
                    export const accountStorage = { getItem: () => null, setItem: () => {} };
                    export const getOrCreatePersonaDescriptor = () => ({});
                    export const setPersonaDescription = () => {};
                    export const user_avatar = '';
                    export class LorebookAdoptionConflictError extends Error {}
                    export const prepareWorldInfoEntries = (x) => x;
                    export const yieldIfNeeded = async () => {};
                    export const getMountedCodeMirrorEditor = () => null;
                    export const mountCodeMirrorEditor = () => null;
                    export const createWorldInfoVirtualList = () => ({ teardown() {} });
                    export const ensureDrawerHydrated = async () => {};
                    export const isDrawerHydrated = () => false;
                    export const onDrawerHydrated = () => {};
                    export const ensureJQueryUiLoaded = async () => {};
                `,
            };
        }
        return nextLoad(url, context);
    },
});

globalThis.__ttForcedWiTestBridge = {
    invoke: (...args) => mockInvokeHandler(...args),
    onFlush: (...args) => mockFlushHandler(...args),
    getChatMetadata: () => mockChatMetadata,
    listeners: mockEventListeners,
    flushCalls: mockFlushCalls,
};

const { eventSource, event_types } = await import('tt-forced-wi:events.js');
const mockScriptModule = await import('tt-forced-wi:script.js');
const wi = await import('../src/scripts/world-info.js');

test.after(() => {
    worldInfoHook.deregister();
    delete globalThis.__ttForcedWiTestBridge;
});

const originalWindow = globalThis.window;

test.beforeEach(() => {
    wi.consumeForcedWorldInfoRefs();
    mockFlushCalls.length = 0;
    mockChatMetadata = {};
    mockScriptModule.__setMockChatMetadata(mockChatMetadata);
    mockInvokeHandler = async () => ({ entries: [] });
    if (originalWindow === undefined) delete globalThis.window;
    else globalThis.window = originalWindow;
});

test.afterEach(() => {
    if (originalWindow === undefined) delete globalThis.window;
    else globalThis.window = originalWindow;
});

/**
 * Simulates the exact Generate() compilation lifecycle from src/script.js using
 * the real versioned snapshot/acknowledge queue in src/scripts/world-info.js.
 */
async function runCompileLifecycle({
    dryRun = false,
    skipWIAN = false,
    createToolData = async () => ({ tools: [] }),
    getTokenCountAsync = async () => 0,
    compileInvoke = async () => ({ compiled: true }),
}) {
    const forcedWorldInfoSnapshot = !skipWIAN ? wi.snapshotForcedWorldInfoRefs() : null;
    const forcedWorldInfoRefs = forcedWorldInfoSnapshot ? forcedWorldInfoSnapshot.refs : [];

    const toolData = await createToolData();
    if (Array.isArray(toolData?.tools) && toolData.tools.length > 0) {
        await getTokenCountAsync(JSON.stringify(toolData.tools));
    }

    const compiled = await compileInvoke({
        includeWorldInfo: !skipWIAN,
        readOnlyPreview: dryRun,
        forcedWorldInfoRefs,
    });

    if (!dryRun && !skipWIAN && forcedWorldInfoSnapshot) {
        wi.acknowledgeForcedWorldInfoRefs(forcedWorldInfoSnapshot);
    }

    return { compiled, sentForcedRefs: forcedWorldInfoRefs };
}

test('P1-01 scenario 1: compile IPC rejection retains forced refs and retry consumes them exactly once', async () => {
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'LoreBook', uid: 10 },
        { world: 'LoreBook', uid: 20 },
    ]);

    const seenPayloads = [];
    let shouldFail = true;

    await assert.rejects(
        () => runCompileLifecycle({
            compileInvoke: async (dto) => {
                seenPayloads.push(dto.forcedWorldInfoRefs);
                if (shouldFail) throw new Error('IPC compile rejected');
                return { ok: true };
            },
        }),
        /IPC compile rejected/,
    );
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [
        { world: 'LoreBook', uid: '10' },
        { world: 'LoreBook', uid: '20' },
    ]);

    shouldFail = false;
    await runCompileLifecycle({
        compileInvoke: async (dto) => {
            seenPayloads.push(dto.forcedWorldInfoRefs);
            return { ok: true };
        },
    });
    assert.deepEqual(seenPayloads, [
        [{ world: 'LoreBook', uid: '10' }, { world: 'LoreBook', uid: '20' }],
        [{ world: 'LoreBook', uid: '10' }, { world: 'LoreBook', uid: '20' }],
    ]);
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), []);

    // A subsequent compile must see an empty list (consumed exactly once).
    const third = await runCompileLifecycle({ compileInvoke: async () => ({ ok: true }) });
    assert.deepEqual(third.sentForcedRefs, []);
});

test('P1-01 scenario 2: createToolData or getTokenCountAsync failure preserves forced refs', async () => {
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'ToolBook', uid: 5 },
    ]);

    let invokeCalled = false;
    await assert.rejects(
        () => runCompileLifecycle({
            createToolData: async () => {
                throw new Error('tool schema construction failed');
            },
            compileInvoke: async () => {
                invokeCalled = true;
                return {};
            },
        }),
        /tool schema construction failed/,
    );
    assert.equal(invokeCalled, false);
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [{ world: 'ToolBook', uid: '5' }]);

    await assert.rejects(
        () => runCompileLifecycle({
            createToolData: async () => ({ tools: [{ function: { name: 'lookup' } }] }),
            getTokenCountAsync: async () => {
                throw new Error('tokenizer failed');
            },
            compileInvoke: async () => {
                invokeCalled = true;
                return {};
            },
        }),
        /tokenizer failed/,
    );
    assert.equal(invokeCalled, false);
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [{ world: 'ToolBook', uid: '5' }]);
});

test('P1-01 scenario 3: skipWIAN=true neither forwards nor consumes forced refs', async () => {
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'SkipBook', uid: 3 },
    ]);

    const captured = [];
    await runCompileLifecycle({
        skipWIAN: true,
        compileInvoke: async (dto) => {
            captured.push(dto);
            return {};
        },
    });

    assert.equal(captured.length, 1);
    assert.equal(captured[0].includeWorldInfo, false);
    assert.deepEqual(captured[0].forcedWorldInfoRefs, []);
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [{ world: 'SkipBook', uid: '3' }]);
});

test('P1-01 scenario 4: dryRun=true preserves forced refs and subsequent live compile consumes them once', async () => {
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'DryBook', uid: 11 },
    ]);

    const preview = await runCompileLifecycle({ dryRun: true });
    assert.deepEqual(preview.sentForcedRefs, [{ world: 'DryBook', uid: '11' }]);
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [{ world: 'DryBook', uid: '11' }]);

    const live = await runCompileLifecycle({ dryRun: false });
    assert.deepEqual(live.sentForcedRefs, [{ world: 'DryBook', uid: '11' }]);
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), []);
});

test('P1-01 scenario 5: re-queueing the same (world, uid) while compile IPC is in flight prevents stale snapshot acknowledgement from deleting it', async () => {
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'SameBook', uid: 42 },
        { world: 'SameBook', uid: 43 },
    ]);

    const gate = Promise.withResolvers();
    const entered = Promise.withResolvers();

    const compilePromise = runCompileLifecycle({
        compileInvoke: async () => {
            entered.resolve();
            await gate.promise;
            return { ok: true };
        },
    });

    await entered.promise;
    // Extension re-queues SameBook#42 (bumping its version) and queues a brand new entry SameBook#44.
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'SameBook', uid: 42 },
        { world: 'SameBook', uid: 44 },
    ]);
    gate.resolve();
    await compilePromise;

    // SameBook#43 matched snapshot version and was consumed; SameBook#42 (bumped version) & #44 remain.
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [
        { world: 'SameBook', uid: '42' },
        { world: 'SameBook', uid: '44' },
    ]);

    // Defensive check: invalid/null snapshots are safely ignored.
    wi.acknowledgeForcedWorldInfoRefs(null);
    wi.acknowledgeForcedWorldInfoRefs({});
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [
        { world: 'SameBook', uid: '42' },
        { world: 'SameBook', uid: '44' },
    ]);
});

test('P1-01 & P2-03: getWorldInfoPrompt uses versioned ack, forwards chatRef/stableChatId, and syncs committed timed state safely', async () => {
    const activeChatRef = { kind: 'character', characterId: 'Alice', fileName: 'session-1' };
    globalThis.window = {
        __TAURITAVERN__: {
            api: {
                chat: {
                    current: { ref: () => activeChatRef },
                    open: (ref) => ({
                        stableId: async () => (ref === activeChatRef ? 'stable-chat-uuid' : null),
                    }),
                },
            },
        },
    };

    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'StandaloneBook', uid: 1 },
        { world: 'StandaloneBook', uid: 2 },
    ]);

    // 1. IPC rejection retains all forced refs.
    mockInvokeHandler = async () => {
        throw new Error('activate IPC failed');
    };
    await assert.rejects(
        () => wi.getWorldInfoPrompt(['latest msg'], 8192, false, { trigger: 'normal' }),
        /activate IPC failed/,
    );
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [
        { world: 'StandaloneBook', uid: '1' },
        { world: 'StandaloneBook', uid: '2' },
    ]);

    // 2. Live scan with in-flight re-queue of #1 + committed timed state projection.
    mockChatMetadata.timedWorldInfo = { sticky: { 'Legacy.9': 4 }, cooldown: {} };
    const calls = [];
    const gate = Promise.withResolvers();
    const entered = Promise.withResolvers();
    mockInvokeHandler = async (command, payload) => {
        calls.push({ command, payload });
        entered.resolve();
        await gate.promise;
        return {
            entries: [],
            timedStateCommitted: true,
            nextTimedState: {
                sticky: { 'StandaloneBook#1': 3 },
                cooldown: { 'StandaloneBook#2': 2 },
            },
        };
    };

    const livePromise = wi.getWorldInfoPrompt(['latest', 'older'], 8192, false, { trigger: 'normal' });
    await entered.promise;
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'StandaloneBook', uid: 1 },
    ]);
    gate.resolve();
    await livePromise;

    assert.equal(calls.length, 1);
    assert.equal(calls[0].command, 'world_info_engine_handle');
    assert.deepEqual(calls[0].payload.request.chatRef, activeChatRef);
    assert.equal(calls[0].payload.request.stableChatId, 'stable-chat-uuid');
    assert.deepEqual(calls[0].payload.request.messages, ['older', 'latest']);
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [{ world: 'StandaloneBook', uid: '1' }]);
    assert.equal(mockChatMetadata.timedWorldInfo, undefined);
    assert.deepEqual(mockChatMetadata.timed_world_info, {
        sticky: { 'StandaloneBook#1': 3 },
        cooldown: { 'StandaloneBook#2': 2 },
    });

    // 3. If chat switches while getWorldInfoPrompt is in flight, committed timed state must NOT pollute the new chat's metadata.
    const nextChatMeta = { existing: true };
    const switchGate = Promise.withResolvers();
    const switchEntered = Promise.withResolvers();
    mockInvokeHandler = async () => {
        switchEntered.resolve();
        await switchGate.promise;
        return {
            entries: [],
            timedStateCommitted: true,
            nextTimedState: { sticky: { 'StandaloneBook#1': 99 }, cooldown: {} },
        };
    };
    const switchPromise = wi.getWorldInfoPrompt(['msg'], 8192, false, { trigger: 'normal' });
    await switchEntered.promise;
    mockChatMetadata = nextChatMeta;
    mockScriptModule.__setMockChatMetadata(nextChatMeta);
    switchGate.resolve();
    await switchPromise;
    assert.equal(nextChatMeta.timed_world_info, undefined);

    // 4. R2-02: If chat switches from A to B while flushWorldInfoSaves() is blocked BEFORE
    // invoke('world_info_engine_handle:activate'), getWorldInfoPrompt must keep binding to Chat A,
    // downgrade to isDryRun: true (never committing to B), leave B metadata untouched, and retain forced refs.
    const chatRefA = { kind: 'character', characterId: 'Alice', fileName: 'chat-a' };
    const chatRefB = { kind: 'character', characterId: 'Bob', fileName: 'chat-b' };
    let currentRef = chatRefA;
    const metaA = { chat: 'A' };
    const metaB = { chat: 'B' };
    mockChatMetadata = metaA;
    mockScriptModule.__setMockChatMetadata(metaA);
    globalThis.window = {
        __TAURITAVERN__: {
            api: {
                chat: {
                    current: {
                        ref: () => currentRef,
                        handle: () => ({
                            stableId: async () => (currentRef === chatRefA ? 'sid-a' : 'sid-b'),
                        }),
                    },
                    open: (ref) => ({
                        stableId: async () => (ref?.fileName === 'chat-a' ? 'sid-a' : 'sid-b'),
                    }),
                },
            },
        },
    };

    wi.consumeForcedWorldInfoRefs();
    await eventSource.emit(event_types.WORLDINFO_FORCE_ACTIVATE, [
        { world: 'StandaloneBook', uid: 77 },
    ]);

    const flushEntered = Promise.withResolvers();
    const flushGate = Promise.withResolvers();
    const flushSwitchCalls = [];
    mockFlushHandler = async () => {
        flushEntered.resolve();
        await flushGate.promise;
    };
    mockInvokeHandler = async (command, payload) => {
        flushSwitchCalls.push({ command, payload });
        return {
            entries: [],
            timedStateCommitted: !payload.request.isDryRun,
            nextTimedState: { sticky: { 'StandaloneBook#77': 5 }, cooldown: {} },
        };
    };

    try {
        const flushRacePromise = wi.getWorldInfoPrompt(['from chat A'], 8192, false, { trigger: 'normal' });
        await flushEntered.promise;
        currentRef = chatRefB;
        mockChatMetadata = metaB;
        mockScriptModule.__setMockChatMetadata(metaB);
        flushGate.resolve();
        await flushRacePromise;
    } finally {
        mockFlushHandler = async () => {};
    }

    assert.equal(flushSwitchCalls.length, 1);
    assert.deepEqual(flushSwitchCalls[0].payload.request.chatRef, chatRefA);
    assert.equal(flushSwitchCalls[0].payload.request.stableChatId, 'sid-a');
    assert.equal(flushSwitchCalls[0].payload.request.isDryRun, true);
    assert.equal(metaB.timed_world_info, undefined);
    assert.deepEqual(wi.peekForcedWorldInfoRefs(), [{ world: 'StandaloneBook', uid: '77' }]);

    // 5. R3-01: If chat switches from A to B while an async WORLDINFO_SCAN_DONE listener is awaited,
    // WORLD_INFO_ACTIVATED must NOT be emitted in Chat B's context.
    currentRef = chatRefA;
    mockChatMetadata = metaA;
    mockScriptModule.__setMockChatMetadata(metaA);
    const scanDoneEntered = Promise.withResolvers();
    const scanDoneGate = Promise.withResolvers();
    const activatedInSwitchRace = [];
    const onScanDoneBlock = async () => {
        scanDoneEntered.resolve();
        await scanDoneGate.promise;
    };
    const onActivatedRecord = (entries) => {
        activatedInSwitchRace.push(entries);
    };
    eventSource.on(event_types.WORLDINFO_SCAN_DONE, onScanDoneBlock);
    eventSource.on(event_types.WORLD_INFO_ACTIVATED, onActivatedRecord);
    mockInvokeHandler = async () => ({
        entries: [{ world: 'StandaloneBook', uid: 77, content: 'Active lore' }],
        worldInfoBefore: 'Active lore',
        worldInfoAfter: '',
        timedStateCommitted: false,
    });
    try {
        const scanDoneSwitchPromise = wi.getWorldInfoPrompt(['chat A'], 8192, false, { trigger: 'normal' });
        await scanDoneEntered.promise;
        currentRef = chatRefB;
        mockChatMetadata = metaB;
        mockScriptModule.__setMockChatMetadata(metaB);
        scanDoneGate.resolve();
        await scanDoneSwitchPromise;
    } finally {
        eventSource.removeListener(event_types.WORLDINFO_SCAN_DONE, onScanDoneBlock);
        eventSource.removeListener(event_types.WORLD_INFO_ACTIVATED, onActivatedRecord);
    }
    assert.equal(activatedInSwitchRace.length, 0);
});

test('src/script.js wires versioned forcedWorldInfoRefs snapshot/acknowledge strictly after compile IPC succeeds', async () => {
    const scriptSource = await fs.readFile(path.join(REPO_ROOT, 'src/script.js'), 'utf8');

    assert.match(scriptSource, /\bsnapshotForcedWorldInfoRefs\b/);
    assert.match(scriptSource, /\backnowledgeForcedWorldInfoRefs\b/);
    assert.doesNotMatch(scriptSource, /\bconsumeForcedWorldInfoRefs\s*\(/);

    const snapshotIdx = scriptSource.indexOf(
        'const forcedWorldInfoSnapshot = !skipWIAN ? snapshotForcedWorldInfoRefs() : null;',
    );
    const ackIdx = scriptSource.indexOf('acknowledgeForcedWorldInfoRefs(forcedWorldInfoSnapshot);');
    const createToolIdx = scriptSource.indexOf('let toolData = await createToolData({');
    const compileChatIdx = scriptSource.indexOf("await invoke('compile_chat_context',");
    const compileTextIdx = scriptSource.indexOf("await invoke('compile_text_completion_context',");
    const reconcileFnIdx = scriptSource.indexOf('async function reconcileCompiledContext(compiled)');

    assert.ok(snapshotIdx > 0, 'expected guarded snapshotForcedWorldInfoRefs() in src/script.js');
    assert.ok(reconcileFnIdx > snapshotIdx, 'expected reconcileCompiledContext after snapshot capture');
    assert.ok(ackIdx > reconcileFnIdx, 'expected acknowledgeForcedWorldInfoRefs inside reconcileCompiledContext');
    assert.ok(createToolIdx > ackIdx, 'expected Tier 1 compile block after reconcileCompiledContext definition');
    assert.ok(compileChatIdx > createToolIdx, 'expected compile_chat_context IPC after createToolData');
    assert.ok(compileTextIdx > compileChatIdx, 'expected compile_text_completion_context in Tier 2 branch');

    // Verify both compile paths call reconcileCompiledContext ONLY after their invoke completes.
    const tier1ReconcileIdx = scriptSource.indexOf('await reconcileCompiledContext(compiled)', compileChatIdx);
    const tier2ReconcileIdx = scriptSource.indexOf('await reconcileCompiledContext(compiled)', compileTextIdx);
    assert.ok(tier1ReconcileIdx > compileChatIdx && tier1ReconcileIdx < compileTextIdx);
    assert.ok(tier2ReconcileIdx > compileTextIdx);

    // Verify acknowledge is gated on !dryRun && !skipWIAN && forcedWorldInfoSnapshot.
    const ackRegion = scriptSource.slice(reconcileFnIdx, ackIdx + 120);
    assert.match(ackRegion, /if\s*\(!dryRun\s*&&\s*!skipWIAN\s*&&\s*forcedWorldInfoSnapshot\)/);
});
