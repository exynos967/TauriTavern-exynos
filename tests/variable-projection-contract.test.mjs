import assert from 'node:assert/strict';
import test from 'node:test';

import {
    createVariableProjectionCommitContext,
    reconcileCommittedVariableProjection,
} from '../src/tauri/main/kernel/variable-projection.js';

function createHarness(initialMessages, initialVariables = {}) {
    const chat = initialMessages;
    const chatMetadata = {
        variables: structuredClone(initialVariables),
    };
    const chatRef = {
        kind: 'character',
        characterId: 'hero.png',
        fileName: 'session-1.jsonl',
    };
    let sessionEpoch = 1;
    let stateMutationEpoch = 10;

    const setProjectedChatStateId = (meta, stateId) => {
        if (stateId) {
            meta.extensions ??= {};
            meta.extensions.tauritavern = { ...meta.extensions.tauritavern, projectedStateId: stateId };
        } else if (meta.extensions?.tauritavern) {
            delete meta.extensions.tauritavern.projectedStateId;
        }
    };

    const projectTimedWorldInfoToMetadata = (meta, timedWorldInfo) => {
        delete meta.timedWorldInfo;
        const sticky = timedWorldInfo?.sticky ?? {};
        const cooldown = timedWorldInfo?.cooldown ?? {};
        if (Object.keys(sticky).length === 0 && Object.keys(cooldown).length === 0) {
            delete meta.timed_world_info;
        } else {
            meta.timed_world_info = {
                sticky: structuredClone(sticky),
                cooldown: structuredClone(cooldown),
            };
        }
    };

    const capture = () => createVariableProjectionCommitContext({
        messages: chat,
        sessionEpoch,
        stateMutationEpoch,
        chatRef,
        chatArray: chat,
        committedVariablesJson: JSON.stringify(chatMetadata.variables ?? null),
    });

    const apply = (projection, commitContext, overrides = {}) => reconcileCommittedVariableProjection({
        projection,
        commitContext,
        activeSessionEpoch: overrides.activeSessionEpoch ?? sessionEpoch,
        currentStateMutationEpoch: overrides.currentStateMutationEpoch ?? stateMutationEpoch,
        activeChatRef: overrides.activeChatRef ?? chatRef,
        liveChat: overrides.liveChat ?? chat,
        chatMetadata,
        liveVariablesJson: JSON.stringify(chatMetadata.variables ?? null),
        setProjectedChatStateId,
        projectTimedWorldInfoToMetadata,
    });

    return {
        chat,
        chatMetadata,
        chatRef,
        bumpSession: () => { sessionEpoch += 1; },
        bumpMutation: () => { stateMutationEpoch += 1; },
        capture,
        apply,
    };
}

test('full projection applies variables, watermark, timedWorldInfo, and stateId when no concurrent edits happened', () => {
    const msg = { mes: 'hello', swipe_id: 0, swipe_info: [{ extra: {} }], extra: {} };
    const h = createHarness([msg], { hp: 10 });
    const ctx = h.capture();

    const outcome = h.apply({
        stateId: 'state-v1',
        variables: { hp: 10 },
        timedWorldInfo: { sticky: { entry1: 2 }, cooldown: {} },
        messageIndex: 0,
        swipeId: 0,
        pointerWritten: true,
    }, ctx);

    assert.equal(outcome.status, 'full');
    assert.equal(outcome.pointerBackfilled, true);
    assert.equal(outcome.needsBackendRealignment, false);
    assert.equal(h.chatMetadata.extensions.tauritavern.projectedStateId, 'state-v1');
    assert.deepEqual(h.chatMetadata.timed_world_info, { sticky: { entry1: 2 }, cooldown: {} });
    assert.equal(msg.extra.tauritavern.stateId, 'state-v1');
    assert.equal(msg.swipe_info[0].extra.tauritavern.stateId, 'state-v1');
});

test('concurrent variable and text edits preserve user edits while backfilling missing stateId pointer', () => {
    const msg = { mes: 'before', swipe_id: 0, swipe_info: [{ extra: {} }], extra: {} };
    const h = createHarness([msg], { hp: 10 });
    const ctx = h.capture();

    // Concurrent user edits during in-flight saveChat:
    msg.mes = 'user edited text';
    h.chatMetadata.variables.hp = 99;
    h.bumpMutation();

    const outcome = h.apply({
        stateId: 'state-v1',
        variables: { hp: 10 },
        messageIndex: 0,
        swipeId: 0,
        pointerWritten: true,
    }, ctx);

    assert.equal(outcome.status, 'pointer-backfilled');
    assert.equal(outcome.pointerBackfilled, true);
    assert.equal(outcome.backfilledDirect, true);
    assert.equal(outcome.backfilledSwipe, true);
    assert.equal(outcome.needsBackendRealignment, false);
    // User's concurrent edits are preserved intact:
    assert.equal(msg.mes, 'user edited text');
    assert.equal(h.chatMetadata.variables.hp, 99);
    // Newly committed backend pointer is NOT lost:
    assert.equal(msg.extra.tauritavern.stateId, 'state-v1');
    assert.equal(msg.swipe_info[0].extra.tauritavern.stateId, 'state-v1');
});

test('concurrent new message appended during save still backfills committed floor stateId without touching new tail', () => {
    const first = { mes: 'floor 0', swipe_id: 0, swipe_info: [{ extra: {} }], extra: {} };
    const h = createHarness([first], { score: 1 });
    const ctx = h.capture();

    // New message appended while saveChat for floor 0 is in flight:
    const second = { mes: 'floor 1', swipe_id: 0, extra: {} };
    h.chat.push(second);

    const outcome = h.apply({
        stateId: 'state-floor-0',
        variables: { score: 1 },
        messageIndex: 0,
        swipeId: 0,
        pointerWritten: true,
    }, ctx);

    assert.equal(outcome.status, 'pointer-backfilled');
    assert.equal(first.extra.tauritavern.stateId, 'state-floor-0');
    assert.equal(first.swipe_info[0].extra.tauritavern.stateId, 'state-floor-0');
    assert.equal(second.extra.tauritavern, undefined);
});

test('concurrent swipe change backfills only committed swipe_info slot and never pollutes active swipe extra', () => {
    const msg = {
        mes: 'swipe 0 text',
        swipe_id: 0,
        swipe_info: [{ extra: {} }, { extra: { tauritavern: { stateId: 'state-swipe-1' } } }],
        extra: {},
    };
    const h = createHarness([msg], { step: 0 });
    const ctx = h.capture();

    // User switches to swipe 1 while save for swipe 0 is in flight:
    msg.swipe_id = 1;
    msg.mes = 'swipe 1 text';
    msg.extra = { tauritavern: { stateId: 'state-swipe-1' } };
    h.bumpMutation();

    const outcome = h.apply({
        stateId: 'state-swipe-0',
        variables: { step: 0 },
        messageIndex: 0,
        swipeId: 0,
        pointerWritten: true,
    }, ctx);

    assert.equal(outcome.status, 'pointer-backfilled');
    assert.equal(outcome.backfilledDirect, false);
    assert.equal(outcome.backfilledSwipe, true);
    assert.equal(msg.swipe_info[0].extra.tauritavern.stateId, 'state-swipe-0');
    // Active swipe 1 top-level extra and swipe_info[1] stay untouched:
    assert.equal(msg.extra.tauritavern.stateId, 'state-swipe-1');
    assert.equal(msg.swipe_info[1].extra.tauritavern.stateId, 'state-swipe-1');
});

test('concurrent newer stateId pointer written in flight is never regressed by older projection', () => {
    const msg = {
        mes: 'hello',
        swipe_id: 0,
        swipe_info: [{ extra: { tauritavern: { stateId: 'state-v1' } } }],
        extra: { tauritavern: { stateId: 'state-v1' } },
    };
    const h = createHarness([msg], { count: 1 });
    const ctx = h.capture();

    // Native output side-effect already advanced the pointer to state-v3 while save was in flight:
    msg.extra.tauritavern.stateId = 'state-v3';
    msg.swipe_info[0].extra.tauritavern.stateId = 'state-v3';
    h.bumpMutation();

    const outcome = h.apply({
        stateId: 'state-v2',
        variables: { count: 1 },
        messageIndex: 0,
        swipeId: 0,
        pointerWritten: true,
    }, ctx);

    assert.equal(outcome.status, 'ignored');
    assert.equal(outcome.reason, 'pointer_already_bound_or_superseded');
    assert.equal(outcome.needsBackendRealignment, false);
    assert.equal(msg.extra.tauritavern.stateId, 'state-v3');
    assert.equal(msg.swipe_info[0].extra.tauritavern.stateId, 'state-v3');
});

test('advances unchanged pre-commit stateId during concurrent variable edit so next save does not roll back pointer', () => {
    const msg = {
        mes: 'hello',
        swipe_id: 0,
        swipe_info: [{ extra: { tauritavern: { stateId: 'state-v1' } } }],
        extra: { tauritavern: { stateId: 'state-v1' } },
    };
    const h = createHarness([msg], { count: 2 });
    const ctx = h.capture();

    // User edits variable again during save of count=2:
    h.chatMetadata.variables.count = 3;
    h.bumpMutation();

    const outcome = h.apply({
        stateId: 'state-v2',
        variables: { count: 2 },
        messageIndex: 0,
        swipeId: 0,
        pointerWritten: true,
    }, ctx);

    assert.equal(outcome.status, 'pointer-backfilled');
    assert.equal(msg.extra.tauritavern.stateId, 'state-v2');
    assert.equal(msg.swipe_info[0].extra.tauritavern.stateId, 'state-v2');
    assert.equal(h.chatMetadata.variables.count, 3);
});

test('replaced or deleted committed message explicitly marks backend realignment without stamping wrong object', () => {
    const original = { mes: 'original', swipe_id: 0, extra: {} };
    const h = createHarness([original], { k: 'v' });
    const ctx = h.capture();

    // Replace message object in-place:
    const replacement = { mes: 'replaced', swipe_id: 0, extra: {} };
    h.chat[0] = replacement;

    const replacedOutcome = h.apply({
        stateId: 'state-lost-candidate',
        variables: { k: 'v' },
        messageIndex: 0,
        swipeId: 0,
        pointerWritten: true,
    }, ctx);

    assert.equal(replacedOutcome.status, 'needs-realignment');
    assert.equal(replacedOutcome.reason, 'committed_message_replaced');
    assert.equal(replacedOutcome.needsBackendRealignment, true);
    assert.equal(replacedOutcome.realignmentInfo?.committedStateId, 'state-lost-candidate');
    assert.equal(replacement.extra.tauritavern, undefined);

    // Delete message completely:
    h.chat.length = 0;
    const deletedOutcome = h.apply({
        stateId: 'state-deleted-floor',
        variables: { k: 'v' },
        messageIndex: 0,
        swipeId: 0,
        pointerWritten: true,
    }, ctx);

    assert.equal(deletedOutcome.status, 'needs-realignment');
    assert.equal(deletedOutcome.reason, 'committed_message_deleted');
    assert.equal(deletedOutcome.needsBackendRealignment, true);
});

test('chat session switch strictly ignores stale projection and never touches new chat', () => {
    const msg = { mes: 'old chat', swipe_id: 0, extra: {} };
    const h = createHarness([msg], { a: 1 });
    const ctx = h.capture();

    h.bumpSession();
    const outcome = h.apply({
        stateId: 'state-stale',
        variables: { a: 1 },
        messageIndex: 0,
        swipeId: 0,
        pointerWritten: true,
    }, ctx);

    assert.equal(outcome.status, 'ignored');
    assert.equal(outcome.reason, 'stale_session');
    assert.equal(outcome.needsBackendRealignment, false);
    assert.equal(msg.extra.tauritavern, undefined);
});

test('A-07: deleting a preceding swipe while B (index 1) is in flight never stamps stateId onto shifted swipe C', () => {
    const infoA = { extra: { label: 'A' } };
    const infoB = { extra: { label: 'B' } };
    const infoC = { extra: { label: 'C' } };
    const msg = {
        mes: 'B',
        swipe_id: 1,
        swipes: ['A', 'B', 'C'],
        swipe_info: [infoA, infoB, infoC],
        extra: {},
    };
    const h = createHarness([msg], { branch: 'B' });
    const ctx = h.capture();

    // Preceding swipe A is deleted while B's commit is in flight; swipe C shifts into index 1.
    msg.swipes.splice(0, 1);
    msg.swipe_info.splice(0, 1);
    msg.mes = 'C';
    // Even if swipe_id remains 1 (now pointing at C) and even without bumping mutation epoch,
    // slot identity verification must reject backfilling B's stateId into C.
    const outcomeWithoutBump = h.apply({
        stateId: 'state-B',
        variables: { branch: 'B' },
        messageIndex: 0,
        swipeId: 1,
        pointerWritten: true,
    }, ctx);

    assert.equal(outcomeWithoutBump.status, 'needs-realignment');
    assert.equal(outcomeWithoutBump.reason, 'committed_swipe_shifted');
    assert.equal(outcomeWithoutBump.pointerBackfilled, false);
    assert.equal(outcomeWithoutBump.backfilledDirect, false);
    assert.equal(outcomeWithoutBump.backfilledSwipe, false);
    assert.equal(outcomeWithoutBump.needsBackendRealignment, true);
    assert.equal(outcomeWithoutBump.realignmentInfo?.committedStateId, 'state-B');
    assert.equal(infoC.extra.tauritavern, undefined);
    assert.equal(msg.extra.tauritavern, undefined);

    // Same guarantee when mutation epoch was bumped and swipe_id moved to 0 (B's new index):
    msg.swipe_id = 0;
    msg.mes = 'B';
    h.bumpMutation();
    const outcomeAfterBump = h.apply({
        stateId: 'state-B',
        variables: { branch: 'B' },
        messageIndex: 0,
        swipeId: 1,
        pointerWritten: true,
    }, ctx);

    assert.equal(outcomeAfterBump.status, 'needs-realignment');
    assert.equal(outcomeAfterBump.reason, 'committed_swipe_shifted');
    assert.equal(outcomeAfterBump.pointerBackfilled, false);
    assert.equal(outcomeAfterBump.needsBackendRealignment, true);
    assert.equal(infoC.extra.tauritavern, undefined);
    assert.equal(msg.extra.tauritavern, undefined);
});

test('A-07 (slot replacement & missing swipe_info): replaced slot or mutated swipes array rejects blind backfill', () => {
    // 1. Same index, different swipe_info object reference:
    const originalSlot = { extra: {} };
    const replacedSlot = { extra: {} };
    const msgWithInfo = {
        mes: 'B',
        swipe_id: 1,
        swipes: ['A', 'B'],
        swipe_info: [{ extra: {} }, originalSlot],
        extra: {},
    };
    const h1 = createHarness([msgWithInfo], { v: 1 });
    const ctx1 = h1.capture();
    msgWithInfo.swipe_info[1] = replacedSlot;
    h1.bumpMutation();

    const replacedOutcome = h1.apply({
        stateId: 'state-B',
        variables: { v: 1 },
        messageIndex: 0,
        swipeId: 1,
        pointerWritten: true,
    }, ctx1);
    assert.equal(replacedOutcome.status, 'needs-realignment');
    assert.equal(replacedOutcome.reason, 'committed_swipe_replaced');
    assert.equal(replacedOutcome.needsBackendRealignment, true);
    assert.equal(replacedSlot.extra.tauritavern, undefined);
    assert.equal(msgWithInfo.extra.tauritavern, undefined);

    // 2. No swipe_info object at commit time, preceding swipe deleted from swipes array:
    const msgWithoutInfo = {
        mes: 'B',
        swipe_id: 1,
        swipes: ['A', 'B', 'C'],
        extra: {},
    };
    const h2 = createHarness([msgWithoutInfo], { v: 2 });
    const ctx2 = h2.capture();
    msgWithoutInfo.swipes.splice(0, 1);
    msgWithoutInfo.mes = 'C';
    h2.bumpMutation();

    const shiftedWithoutInfo = h2.apply({
        stateId: 'state-B-no-info',
        variables: { v: 2 },
        messageIndex: 0,
        swipeId: 1,
        pointerWritten: true,
    }, ctx2);
    assert.equal(shiftedWithoutInfo.status, 'needs-realignment');
    assert.equal(shiftedWithoutInfo.needsBackendRealignment, true);
    assert.equal(shiftedWithoutInfo.pointerBackfilled, false);
    assert.equal(msgWithoutInfo.extra.tauritavern, undefined);
});
