import test from 'node:test';
import assert from 'node:assert/strict';

import { installPromptTemplateApi } from '../src/tauri/main/api/prompt-template.js';
import { mergePersistentStateExtraIntoMessage } from '../src/tauri/main/api/agent-chat-message.js';

function createPromptTemplateHarness(handler, extraContext = {}) {
    const invocations = [];
    const api = /** @type {any} */ ({});
    installPromptTemplateApi(api, {
        safeInvoke: async (cmd, args) => {
            invocations.push({ cmd, args });
            return handler(cmd, args);
        },
        ...extraContext,
    });
    return { api, invocations };
}

test('mergePersistentStateExtraIntoMessage writes stateId and swipe-synced messageVars onto committed message', () => {
    const chat = [{
        mes: 'Victory!',
        swipe_id: 1,
        swipes: ['Old', 'Victory!'],
        swipe_info: [
            { extra: { tauritavern: { stateId: 'state-swipe-0', messageVars: { mood: 'calm' } } } },
            { extra: {} },
        ],
        extra: {
            tauritavern: {
                agent: { runId: 'run-42' },
            },
        },
    }];

    mergePersistentStateExtraIntoMessage(
        chat,
        0,
        {
            runId: 'run-42',
            baseStateId: 'state-0',
            changeCount: 0,
            messageVars: { mood: 'alert', turnTag: 'boss' },
        },
        'state-ejs-1',
    );

    assert.equal(chat[0].extra.tauritavern.stateId, 'state-ejs-1');
    assert.deepEqual(chat[0].extra.tauritavern.messageVars, { mood: 'alert', turnTag: 'boss' });
    assert.equal(chat[0].swipe_info[1].extra.tauritavern.stateId, 'state-ejs-1');
    assert.deepEqual(chat[0].swipe_info[1].extra.tauritavern.messageVars, { mood: 'alert', turnTag: 'boss' });
    // Swipe 0 stays completely isolated.
    assert.equal(chat[0].swipe_info[0].extra.tauritavern.stateId, 'state-swipe-0');
    assert.deepEqual(chat[0].swipe_info[0].extra.tauritavern.messageVars, { mood: 'calm' });
});

test('api.promptTemplate forwards previewTemplate and reconciles settingsRevisionTransition and nextGlobalVariables on applyOutputSideEffects', async (t) => {
    const synced = [];
    let nextApplyResponse;
    const { api, invocations } = createPromptTemplateHarness(
        (cmd, args) => {
            assert.equal(cmd, 'prompt_template_handle');
            if (args.request.action === 'preview_template') {
                return { renderedText: 'Hello Hero', errors: [] };
            }
            if (args.request.action === 'apply_output_side_effects') {
                return nextApplyResponse;
            }
            throw new Error(`unexpected action: ${args.request.action}`);
        },
        {
            onSettingsRevisionTransition: (transition, nextGlobals) => {
                synced.push({ transition, nextGlobals });
            },
        },
    );

    const preview = await api.promptTemplate.previewTemplate({ template: 'Hello <%= name %>' });
    assert.deepEqual(preview, { renderedText: 'Hello Hero', errors: [] });
    assert.deepEqual(invocations[0].args.request, {
        action: 'preview_template',
        request: { template: 'Hello <%= name %>' },
    });

    nextApplyResponse = {
        applied: true,
        nextGlobalVariables: { rank: 'SSS' },
        committedScopes: [{ scope: 'global', scopeKey: 'global', revision: 9, variables: { rank: 'SSS' } }],
        settingsRevisionTransition: { fromRevision: 6, toRevision: 7 },
    };
    const resWithGlobals = await api.promptTemplate.applyOutputSideEffects({
        stableChatId: 'c1',
        messageIndex: 0,
        swipeId: 0,
        content: 'ok',
    });
    assert.equal(resWithGlobals.applied, true);

    nextApplyResponse = {
        applied: true,
        settingsRevisionTransition: { fromRevision: 7, toRevision: 8 },
    };
    await api.promptTemplate.applyOutputSideEffects({
        stableChatId: 'c1',
        messageIndex: 1,
        swipeId: 0,
        content: 'ok-2',
    });

    nextApplyResponse = { applied: true, nextGlobalVariables: { leak: 'must-not-dispatch-without-transition' } };
    await api.promptTemplate.applyOutputSideEffects({
        stableChatId: 'c1',
        messageIndex: 2,
        swipeId: 0,
        content: 'no-transition',
    });

    assert.deepEqual(synced, [
        { transition: { fromRevision: 6, toRevision: 7 }, nextGlobals: { rank: 'SSS' } },
        { transition: { fromRevision: 7, toRevision: 8 }, nextGlobals: null },
    ]);

    // Fallback to window.__tauritavernSettingsPersistence.reconcileNativeSettingsWrite +
    // captureGlobalVariablesSnapshot captures pre-IPC state BEFORE awaiting IPC.
    const prevWin = globalThis.window;
    t.after(() => {
        if (prevWin === undefined) delete globalThis.window;
        else globalThis.window = prevWin;
    });
    let liveEpoch = 4;
    let liveGlobals = { world: 'Heian', keep: 'before' };
    const gate = Promise.withResolvers();
    const reconciled = [];
    globalThis.window = /** @type {any} */ ({
        __tauritavernSettingsPersistence: {
            captureGlobalVariablesSnapshot: () => ({
                preIpcGlobalEpoch: liveEpoch,
                preIpcGlobalVars: structuredClone(liveGlobals),
            }),
            reconcileNativeSettingsWrite: (transition, nextGlobals, preIpcSnapshot) => {
                reconciled.push({ transition, nextGlobals, preIpcSnapshot });
            },
        },
    });
    const { api: fallbackApi } = createPromptTemplateHarness(async (cmd, args) => {
        assert.equal(cmd, 'prompt_template_handle');
        assert.equal(args.request.action, 'apply_output_side_effects');
        await gate.promise;
        return {
            applied: true,
            nextGlobalVariables: { world: 'Edo' },
            settingsRevisionTransition: { fromRevision: 8, toRevision: 9 },
        };
    });

    const pending = fallbackApi.promptTemplate.applyOutputSideEffects({
        stableChatId: 'c1',
        messageIndex: 3,
        swipeId: 0,
        content: 'fallback-sync',
    });
    // Mutate globals while IPC is in flight; forwarded snapshot must reflect pre-IPC values.
    liveEpoch = 5;
    liveGlobals = { world: 'Heian', keep: 'concurrent-edit' };
    gate.resolve();
    await pending;

    assert.deepEqual(reconciled, [
        {
            transition: { fromRevision: 8, toRevision: 9 },
            nextGlobals: { world: 'Edo' },
            preIpcSnapshot: {
                preIpcGlobalEpoch: 4,
                preIpcGlobalVars: { world: 'Heian', keep: 'before' },
            },
        },
    ]);
});

test('applyNativeOutputSideEffects reconciles settings revision once without pendingNativeTransitions leak or transitionless overwrite', async (t) => {
    const prevWin = globalThis.window;
    t.after(() => {
        if (prevWin === undefined) delete globalThis.window;
        else globalThis.window = prevWin;
    });

    const { registerScriptRuntime } = await import('../src/scripts/core/script-runtime.js');
    const {
        advanceSettingsRevisionAfterNativeGlobalWrite,
        captureSettingsSaveState,
        getCommittedSettingsGlobalVariables,
    } = await import('../src/scripts/tauri/setting/settings-persistence.js');
    const { applyNativeOutputSideEffects } = await import('../src/scripts/core/variable-projection.js');

    const chatRef = { kind: 'character', characterId: 'Hero', fileName: 'Chap1' };
    const message = { mes: 'Hello', swipe_id: 0, swipes: ['Hello'], swipe_info: [{ extra: {} }], extra: {} };
    const runtime = {
        hostSupportsNativeChatCompiler: true,
        isPromptTemplateDelegatedToThirdParty: () => false,
        main_api: 'openai',
        chat: [message],
        chat_metadata: {},
        selected_world_info: [],
        name1: 'User',
        this_chid: '0',
        characters: [{ avatar: 'Hero.png', name: 'Hero' }],
        activeChatSessionEpoch: 1,
        chatStateMutationEpoch: 1,
        globalVariablesMutationEpoch: 1,
        settingsSavePending: false,
        extension_settings: { variables: { global: { hp: 100 } } },
        captureActiveChatStableTarget: () => ({
            chatRef,
            stableChatIdPromise: Promise.resolve('stable-chat-1'),
        }),
        tryGetActiveChatRef: () => chatRef,
        getPresetManager: () => null,
        saveChatConditional: async () => {},
        flushPendingWorldInfoSettings: () => Promise.resolve(),
        flushPendingSettingsSave: async () => true,
        saveSettingsDebounced: () => {},
        bumpChatStateMutationEpoch() {
            this.chatStateMutationEpoch += 1;
        },
        notifyGlobalVariablesMutated() {
            this.globalVariablesMutationEpoch += 1;
        },
    };
    registerScriptRuntime(runtime);

    const revA = { hash_algorithm: 'sha256', settings_hash: 'rev-a' };
    const revB = { hash_algorithm: 'sha256', settings_hash: 'rev-b' };
    captureSettingsSaveState({ extension_settings: { variables: { global: { hp: 100 } } } }, revA);

    let nextIpcResponse = null;
    const hostApi = /** @type {any} */ ({
        chat: {
            current: {
                ref: () => chatRef,
                handle: () => ({}),
            },
        },
    });
    const settingsPersistenceBridge = /** @type {any} */ (globalThis).__tauritavernSettingsPersistence;
    globalThis.window = /** @type {any} */ ({
        __TAURITAVERN__: { api: hostApi },
        __tauritavernSettingsPersistence: settingsPersistenceBridge,
    });
    installPromptTemplateApi(hostApi, {
        safeInvoke: async () => nextIpcResponse,
        captureGlobalVariablesSnapshot: () => settingsPersistenceBridge.captureGlobalVariablesSnapshot(),
        onSettingsRevisionTransition: (transition, reconciledGlobals = null, preIpcSnapshot = null) =>
            settingsPersistenceBridge.reconcileNativeSettingsWrite(transition, reconciledGlobals, preIpcSnapshot),
    });

    // 1. Single-path reconciliation advances revA -> revB once without leaking into pendingNativeTransitions.
    nextIpcResponse = {
        applied: true,
        stateId: 'state-1',
        nextVariables: {},
        nextMessageVars: {},
        nextGlobalVariables: { hp: 80 },
        settingsRevisionTransition: { previous: revA, current: revB },
    };
    await applyNativeOutputSideEffects(0, 'normal', { alreadySaved: true });
    assert.deepEqual(runtime.extension_settings.variables.global, { hp: 80 });
    assert.deepEqual(getCommittedSettingsGlobalVariables(), { hp: 80 });

    // Reverting revB -> revA must NOT replay a leaked revA -> revB transition.
    const revertOutcome = advanceSettingsRevisionAfterNativeGlobalWrite(
        { previous: revB, current: revA },
        { hp: 100 },
    );
    assert.equal(revertOutcome.applied, true);
    assert.deepEqual(getCommittedSettingsGlobalVariables(), { hp: 100 });

    // 2. Direct call without transition or pre-IPC snapshot never overwrites concurrent edits.
    runtime.extension_settings.variables.global = { hp: 100, userEdit: 'keep' };
    settingsPersistenceBridge.reconcileNativeSettingsWrite(null, { hp: 1 });
    assert.deepEqual(runtime.extension_settings.variables.global, { hp: 100, userEdit: 'keep' });

    // 3. Response lacking settingsRevisionTransition does not bypass guard via handler(null, ...).
    nextIpcResponse = {
        applied: true,
        stateId: 'state-2',
        nextVariables: {},
        nextMessageVars: {},
        nextGlobalVariables: { hp: 1 },
        settingsRevisionTransition: null,
    };
    await applyNativeOutputSideEffects(0, 'normal', { alreadySaved: true });
    assert.deepEqual(runtime.extension_settings.variables.global, { hp: 100, userEdit: 'keep' });
});
