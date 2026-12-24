import assert from 'node:assert/strict';
import test from 'node:test';

import {
    normalizeAgentContextPolicy,
    projectAgentPromptInputs,
} from '../src/scripts/tauritavern/agent/agent-context-policy.js';
import {
    NOTE_MODULE_NAME,
    extension_prompt_roles,
    extension_prompt_types,
} from '../src/scripts/extension-prompts.js';
import { inject_ids } from '../src/scripts/constants.js';

function createBasePromptInputs(overrides = {}) {
    return {
        messages: [
            { role: 'assistant', content: 'latest reply' },
            { role: 'user', content: 'latest ask' },
            { role: 'assistant', content: 'older reply' },
            { role: 'user', content: 'oldest ask' },
        ],
        messageExamples: ['<START>\nChar: base example'],
        worldInfoBefore: 'WI before narrative',
        worldInfoAfter: 'WI after narrative',
        worldInfoExamples: {
            before: ['<START>\nWI example before'],
            after: ['<START>\nWI example after'],
        },
        extensionPrompts: {
            '1_memory': { value: 'Persistent summary', position: 0, depth: 0, role: 0 },
            [NOTE_MODULE_NAME]: { value: 'Base author note', position: 1, depth: 4, role: 0 },
            [inject_ids.CUSTOM_WI_DEPTH_ROLE(2, 0)]: { value: 'Depth lore', position: 1, depth: 2, role: 0 },
            [inject_ids.CUSTOM_WI_OUTLET('codex')]: { value: 'Outlet lore', position: 0, depth: 0, role: 0 },
            [inject_ids.DEPTH_PROMPT]: { value: 'Character depth prompt', position: 1, depth: 4, role: 0 },
            custom_extension_prompt: { value: 'Keep me intact', position: 0, depth: 0, role: 0 },
        },
        authorsNoteAdditions: {
            position: extension_prompt_types.IN_CHAT,
            depth: 3,
            role: extension_prompt_roles.SYSTEM,
            worldInfo: { before: 'WI-AN-BEFORE', after: 'WI-AN-AFTER' },
            persona: { before: 'PERSONA-BEFORE', after: 'PERSONA-AFTER' },
        },
        ...overrides,
    };
}

test('projectAgentPromptInputs never mutates caller inputs even when returned working copy is mutated', () => {
    const inputs = createBasePromptInputs({
        sessionHistory: [
            [{ role: 'user', content: 'turn 1' }],
            [{ role: 'assistant', content: 'turn 2' }],
        ],
    });
    const snapshot = structuredClone(inputs);

    const projected = projectAgentPromptInputs(inputs, {
        initialChatHistoryMessages: 1,
        includeActivatedWorldInfo: false,
    });

    // Mutate projected output deeply to verify complete clone isolation.
    projected.messages.push({ role: 'user', content: 'mutated' });
    projected.messages[0].agentMessages[0].content = 'mutated-turn';
    projected.messageExamples.push('mutated-example');
    projected.extensionPrompts['1_memory'].value = 'mutated-memory';
    projected.extensionPrompts.injected = { value: 'extra' };

    assert.deepEqual(inputs, snapshot);
    assert.equal('sessionHistory' in projected, false);
    assert.equal('worldInfoExamples' in projected, false);
    assert.equal('authorsNoteAdditions' in projected, false);
});

test('projectAgentPromptInputs inverts sessionHistory instead of windowing, and windows raw latest-first chat history when no sessionHistory is present', () => {
    // 1. Session history is grouped and inverted to latest-first regardless of initialChatHistoryMessages.
    const sessionHistory = [
        [{ role: 'user', content: 'first ask' }],
        [
            { role: 'assistant', content: 'tool call' },
            { role: 'tool', content: 'tool result' },
            { role: 'assistant', content: 'final answer' },
        ],
        [{ role: 'user', content: 'follow-up' }],
    ];
    const withSession = projectAgentPromptInputs(
        createBasePromptInputs({ sessionHistory }),
        { initialChatHistoryMessages: 1, includeActivatedWorldInfo: true },
    );

    assert.deepEqual(withSession.messages, [
        { role: 'user', content: '', agentMessages: sessionHistory[2], sourceCount: 1 },
        { role: 'assistant', content: '', agentMessages: sessionHistory[1], sourceCount: 3 },
        { role: 'user', content: '', agentMessages: sessionHistory[0], sourceCount: 1 },
    ]);

    // 2. Without sessionHistory: negative keeps full history, 0 drops all, positive truncates to recent N (latest-first prefix).
    const base = createBasePromptInputs();
    const full = projectAgentPromptInputs(base, { initialChatHistoryMessages: -5 });
    assert.deepEqual(full.messages, base.messages);

    const empty = projectAgentPromptInputs(base, { initialChatHistoryMessages: 0 });
    assert.deepEqual(empty.messages, []);

    const windowed = projectAgentPromptInputs(base, { initialChatHistoryMessages: 2 });
    assert.deepEqual(windowed.messages, base.messages.slice(0, 2));

    // 3. Invalid policy or non-array messages fail fast with explicit errors.
    assert.throws(
        () => normalizeAgentContextPolicy({ initialChatHistoryMessages: 1.5 }),
        /agent\.context_history_invalid/,
    );
    assert.throws(
        () => normalizeAgentContextPolicy({ initialChatHistoryMessages: 'not-an-int' }),
        /agent\.context_history_invalid/,
    );
    assert.throws(
        () => projectAgentPromptInputs(createBasePromptInputs({ messages: null }), { initialChatHistoryMessages: 2 }),
        /agent\.context_history_messages_invalid/,
    );
});

test('projectAgentPromptInputs with includeActivatedWorldInfo: false strips world-info injections while preserving persona and non-WI extension prompts', () => {
    const base = createBasePromptInputs();

    // Enabled: includes WI before/after, WI message examples, WI extension injections, and both WI + persona in Author's Note.
    const withWi = projectAgentPromptInputs(base, { includeActivatedWorldInfo: true });
    assert.equal(withWi.worldInfoBefore, 'WI before narrative');
    assert.equal(withWi.worldInfoAfter, 'WI after narrative');
    assert.deepEqual(withWi.messageExamples, [
        '<START>\nWI example before',
        '<START>\nChar: base example',
        '<START>\nWI example after',
    ]);
    assert.ok(withWi.extensionPrompts[inject_ids.CUSTOM_WI_DEPTH_ROLE(2, 0)]);
    assert.ok(withWi.extensionPrompts[inject_ids.CUSTOM_WI_OUTLET('codex')]);
    assert.equal(
        withWi.extensionPrompts[NOTE_MODULE_NAME].value,
        'PERSONA-BEFORE\nWI-AN-BEFORE\nBase author note\nWI-AN-AFTER\nPERSONA-AFTER',
    );

    // Disabled: clears WI before/after, omits WI examples, deletes WI extension prompts, keeps persona + other prompts.
    const withoutWi = projectAgentPromptInputs(base, { includeActivatedWorldInfo: false });
    assert.equal(withoutWi.worldInfoBefore, '');
    assert.equal(withoutWi.worldInfoAfter, '');
    assert.deepEqual(withoutWi.messageExamples, ['<START>\nChar: base example']);
    assert.equal(inject_ids.CUSTOM_WI_DEPTH_ROLE(2, 0) in withoutWi.extensionPrompts, false);
    assert.equal(inject_ids.CUSTOM_WI_OUTLET('codex') in withoutWi.extensionPrompts, false);
    assert.deepEqual(withoutWi.extensionPrompts['1_memory'], base.extensionPrompts['1_memory']);
    assert.deepEqual(withoutWi.extensionPrompts[inject_ids.DEPTH_PROMPT], base.extensionPrompts[inject_ids.DEPTH_PROMPT]);
    assert.deepEqual(withoutWi.extensionPrompts.custom_extension_prompt, base.extensionPrompts.custom_extension_prompt);
    assert.deepEqual(withoutWi.extensionPrompts[NOTE_MODULE_NAME], {
        value: 'PERSONA-BEFORE\nBase author note\nPERSONA-AFTER',
        position: extension_prompt_types.IN_CHAT,
        depth: 3,
        role: extension_prompt_roles.SYSTEM,
    });

    // Disabled when authorsNoteAdditions has ONLY worldInfo (no persona): preserves base note without WI additions.
    const withoutPersona = projectAgentPromptInputs(
        createBasePromptInputs({
            authorsNoteAdditions: {
                position: extension_prompt_types.IN_CHAT,
                depth: 3,
                role: extension_prompt_roles.SYSTEM,
                worldInfo: { before: 'WI-ONLY-BEFORE', after: 'WI-ONLY-AFTER' },
                persona: null,
            },
        }),
        { includeActivatedWorldInfo: false },
    );
    assert.deepEqual(
        withoutPersona.extensionPrompts[NOTE_MODULE_NAME],
        base.extensionPrompts[NOTE_MODULE_NAME],
    );
});
