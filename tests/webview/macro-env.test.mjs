import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

const { load, startHost } = await createFrontend();

await startHost();
await load('script.js');
const { macros, initRegisterMacros } = (await load('scripts/macros/macro-system.js'));
const { MacrosParser } = (await load('scripts/macros.js'));
const { power_user } = (await load('scripts/power-user.js'));
const app = (await load('script.js'));
power_user.experimental_macro_engine = true;
initRegisterMacros();

test('named and shorthand macros share detached variable operations', () => {
    const context = macros.captureContext();
    context.variables = { local: { score: '2', items: '["first"]' }, global: { code: '007' } };
    const text = '{{setvar::score::3}}{{.score += 4}}{{incvar::score}}|{{getglobalvar::code}}'
        + '|{{setvarkey::items::1::second}}{{getvarkey::items::1}}';
    expect(macros.evaluateWithContext(text, context)).toBe('8|7|second');

    const original = app.chat_metadata.variables;
    try {
        app.chat_metadata.variables = { current: '41' };
        expect(app.substituteParams('{{getvar::current}}|{{replaceVariables}}|{{getvar::current}}', {
            replaceCharacterCard: false,
            dynamicMacros: { replaceVariables: () => { app.chat_metadata.variables = { current: '42' }; return ''; } },
        })).toBe('41||42');
    } finally {
        app.chat_metadata.variables = original;
    }
});

test('dynamic definitions govern delayed arguments and scoped arity before evaluation', () => {
    const context = macros.captureContext();
    context.variables.local.counter = 0;
    const hold = { unnamedArgs: 1, delayArgResolution: true, handler: () => 'held' };
    for (const [text, dynamicMacros] of [
        ['{{hold::{{incvar::counter}}}}', { hold }],
        // random normally takes a list and cannot accept scoped content.
        ['{{random}}{{incvar::counter}}{{/random}}', { random: hold }],
        ['{{if::true}}{{random}}{{incvar::counter}}{{/random}}{{/if}}', { random: hold }],
    ]) {
        expect(macros.evaluateWithContext(text, context, { dynamicMacros })).toBe('held');
        expect(context.variables.local.counter).toBe(0);
    }
});

test('MacrosParser compatibility bridge registers and passes explicit environment after nonce', () => {
    const context = macros.captureContext();
    context.names.char = 'Frozen';
    const nonces = [];
    const callback = (nonce, suppliedEnv) => {
        nonces.push(nonce);
        return suppliedEnv.names.char;
    };
    MacrosParser.registerMacro('legacyenvprobe', callback);
    try {
        expect(macros.evaluateWithContext('{{legacyenvprobe}}', context)).toBe('Frozen');
        expect(typeof nonces[0]).toBe('string');
    } finally {
        MacrosParser.unregisterMacro('legacyenvprobe');
    }
});

test('group name overrides retain participant rules', () => {
    const context = macros.captureContext();
    context.names.user = 'User';
    context.settings.isGroup = true;
    context.settings.groupNames = ['Alice', 'Bob', 'Muted'];
    context.settings.groupNamesNotMuted = ['Alice', 'Bob'];
    expect(macros.evaluateWithContext('{{notChar}}', context, { name2Override: 'Bob' })).toBe('Alice');
    expect(macros.evaluateWithContext('{{notChar}}|{{group}}', context,
        { name2Override: 'Bob', groupOverride: 'Explicit group' })).toBe('Explicit group|Explicit group');
});

test('explicit evaluations retain captured names and reset per-text fields', () => {
    const previousPersona = power_user.persona_description;
    const previousVariables = app.chat_metadata.variables;
    let nickname = 'Captured';
    macros.envBuilder.registerProvider(env => {
        env.names.char = nickname;
    });
    try {
        power_user.persona_description = '{{incvar::frameCounter}}';
        app.chat_metadata.variables = { frameCounter: 0 };
        const context = macros.captureContext();
        nickname = 'Different live chat';

        const text = '{{char}}: {{persona}} {{persona}}|{{original}}/{{original}}';
        expect(macros.evaluateWithContext(text, context, { original: 'first' })).toBe('Captured: 1 1|first/');
        expect(macros.evaluateWithContext(text, context, { original: 'second' })).toBe('Captured: 2 2|second/');
        context.character.description = '{{char}}';
        expect(macros.evaluateWithContext('{{char}}|{{description}}', context, { name2Override: 'Other' }), "An outer name override does not replace the card's own default name").toBe('Other|Captured');
    } finally {
        power_user.persona_description = previousPersona;
        app.chat_metadata.variables = previousVariables;
    }
});

test('static macro lexer and parser grammars pass full Chevrotain validation', async () => {
    const { validateMacroLexerDefinition } = await load('scripts/macros/engine/MacroLexer.js');
    const { validateMacroParserGrammar } = await load('scripts/macros/engine/MacroParser.js');
    expect(validateMacroLexerDefinition()).toEqual([]);
    expect(validateMacroParserGrammar()).toEqual([]);
});

test('text without a macro still passes through the processors around the parser', () => {
    const context = macros.captureContext();
    context.character.alternateGreetings = ['{{incvar::greetings}}'];
    context.variables.local.greetings = 2;
    expect(macros.evaluateWithContext('a \\{ b \\}', context)).toBe('a { b }');
    expect(macros.evaluateWithContext('<USER> waves', context)).toBe(`${context.names.user} waves`);
    // Text without a macro must return itself without evaluating card macros.
    expect(macros.evaluateWithContext('keyword', context)).toBe('keyword');
    expect(context.variables.local.greetings).toBe(2);
});

test('captureContext and createSessionContext copy Proxy-backed variables via JSON', async () => {
    const { extension_settings } = (await load('scripts/extensions.js'));
    const previousLocal = app.chat_metadata.variables;
    const previousGlobal = extension_settings.variables?.global;
    try {
        app.chat_metadata.variables = new Proxy({ phase: 'before', count: 1 }, {});
        extension_settings.variables = {
            ...extension_settings.variables,
            global: new Proxy({ token: 'before-global' }, {}),
        };

        const context = macros.captureContext();
        const sessionContext = macros.envBuilder.createSessionContext({
            messageCount: 0,
            lastMessage: null,
            lastUserMessage: null,
            lastAssistantMessage: null,
        }, { sessionId: 'proxy-session' });

        app.chat_metadata.variables.phase = 'edited-after-capture';
        extension_settings.variables.global.token = 'edited-after-capture';

        expect(context.variables.local).toEqual({ phase: 'before', count: 1 });
        expect(context.variables.global).toEqual({ token: 'before-global' });
        expect(sessionContext.variables.local).toEqual({});
        expect(sessionContext.variables.global).toEqual({ token: 'before-global' });
    } finally {
        app.chat_metadata.variables = previousLocal;
        if (extension_settings.variables) {
            extension_settings.variables.global = previousGlobal;
        }
    }
});
