/**
 * Shared live and explicit-context macro entry points.
 *
 * Exposes the MacroEngine / MacroRegistry singletons and provides a
 * single registerMacros() function that wires up all built-in macro
 * definition sets (core, env, state, chat, time, variables).
 */

// Engine singletons and enums
import { Handlebars } from '../../lib.js';
import { substituteParams } from '../../script.js';
import { MacroEngine } from './engine/MacroEngine.js';
import { MacroRegistry, MacroCategory, MacroValueType } from './engine/MacroRegistry.js';
import { MacroLexer } from './engine/MacroLexer.js';
import { MacroParser } from './engine/MacroParser.js';
import { MacroCstWalker } from './engine/MacroCstWalker.js';
import { MacroEnvBuilder } from './engine/MacroEnvBuilder.js';

// Register any macro that you want to leave in the compiled story string
Handlebars.registerHelper('trim', () => '{{trim}}');
// Catch-all helper for any macro that is not defined for story strings
Handlebars.registerHelper('helperMissing', function () {
    const options = arguments[arguments.length - 1];
    const macroName = options.name;
    return substituteParams(`{{${macroName}}}`);
});

// Macro definition groups
import { ELSE_MARKER, registerCoreMacros } from './definitions/core-macros.js';
import { registerEnvMacros } from './definitions/env-macros.js';
import { registerStateMacros } from './definitions/state-macros.js';
import { registerChatMacros } from './definitions/chat-macros.js';
import { registerTimeMacros } from './definitions/time-macros.js';
import { registerVariableMacros } from './definitions/variable-macros.js';

// Re-export the category enum for external use
export { MacroCategory, MacroValueType };

// Re-export most-used jsdoc definitions
/** @typedef {import('./engine/MacroRegistry.js').MacroDefinitionOptions} MacroDefinitionOptions */
/** @typedef {import('./engine/MacroRegistry.js').MacroDefinition} MacroDefinition */
/** @typedef {import('./engine/MacroRegistry.js').MacroUnnamedArgDef} MacroUnnamedArgDef */
/** @typedef {import('./engine/MacroRegistry.js').MacroListSpec} MacroListSpec */
/** @typedef {import('./engine/MacroRegistry.js').MacroHandler} MacroHandler */
/** @typedef {import('./engine/MacroRegistry.js').MacroExecutionContext} MacroExecutionContext */

/** @typedef {import('chevrotain').CstNode} CstNode */
/** @typedef {import('./engine/MacroEnv.types.js').MacroEnv} MacroEnv */
/** @typedef {import('./engine/MacroEnv.types.js').MacroEnvNames} MacroEnvNames */
/** @typedef {import('./engine/MacroEnv.types.js').MacroEnvCharacter} MacroEnvCharacter */
/** @typedef {import('./engine/MacroEnv.types.js').MacroEnvSystem} MacroEnvSystem */
/** @typedef {import('./engine/MacroEnv.types.js').MacroEnvFunctions} MacroEnvFunctions */

/**
 * Capture reusable input data without evaluating any character templates.
 * @returns {import('./engine/MacroEnv.types.js').MacroContext}
 */
export function captureContext() {
    return MacroEnvBuilder.captureContext();
}

const LEGACY_ANGLE_MACRO_RE = /<(?:user|bot|char|group|charifnotgroup)>/i;

/**
 * O(1) fast-path check for whether `content` may contain any macro syntax or pre/post-processor target.
 * @param {string} content
 * @returns {boolean}
 */
export function hasPotentialMacroSyntax(content) {
    if (!content) {
        return false;
    }
    if (content.includes('{{')) {
        return true;
    }
    if (content.includes('<') && LEGACY_ANGLE_MACRO_RE.test(content)) {
        return true;
    }
    if (MacroEngine.hasCustomProcessors()) {
        return true;
    }
    if (content.includes('\\{') || content.includes('\\}') || content.includes(ELSE_MARKER)) {
        return true;
    }
    return false;
}

/**
 * Evaluate one top-level text; repeated calls share the caller's variable data.
 * @param {string} content
 * @param {import('./engine/MacroEnv.types.js').MacroContext} context
 * @param {import('./engine/MacroEnv.types.js').MacroEvaluationOptions} [options]
 * @returns {string}
 */
export function evaluateWithContext(content, context, options = {}) {
    if (typeof content !== 'string') throw new TypeError('Macro input must be a string');
    if (!content) return '';
    if (!context?.character || !context.names || !context.variables || !context.settings || !context.chat) {
        throw new Error('macro.context_required: Explicit evaluation requires a complete macro context');
    }
    if (!hasPotentialMacroSyntax(content)) {
        return content;
    }
    const env = MacroEnvBuilder.buildFromContext({ ...options, content }, context);
    return evaluateMacroEnv(content, env);
}

/** Evaluates macros using the unified Chevrotain macro engine. */
export function evaluateMacroEnv(content, env) {
    return MacroEngine.evaluate(content, env);
}

export const macros = {
    captureContext,
    evaluateWithContext,
    // engine singletons
    engine: MacroEngine,
    registry: MacroRegistry,
    envBuilder: MacroEnvBuilder,
    lexer: MacroLexer,
    parser: MacroParser,
    cstWalker: MacroCstWalker,

    // enums
    category: MacroCategory,
    valueType: MacroValueType,

    // shorthand functions
    register: MacroRegistry.registerMacro.bind(MacroRegistry),
    registerAlias: MacroRegistry.registerMacroAlias.bind(MacroRegistry),
};

const LEGACY_EMPTY_PROMPT_MACROS = [
    'instructStoryStringPrefix', 'instructStoryStringSuffix',
    'instructUserPrefix', 'instructInput', 'instructUserSuffix',
    'instructAssistantPrefix', 'instructOutput', 'instructAssistantSuffix', 'instructSeparator',
    'instructSystemPrefix', 'instructSystemSuffix',
    'instructFirstAssistantPrefix', 'instructFirstOutputPrefix',
    'instructLastAssistantPrefix', 'instructLastOutputPrefix',
    'instructStop', 'instructUserFiller', 'instructSystemInstructionPrefix',
    'instructFirstUserPrefix', 'instructFirstInput',
    'instructLastUserPrefix', 'instructLastInput',
    'defaultSystemPrompt', 'instructSystem', 'instructSystemPrompt',
    'exampleSeparator', 'chatSeparator', 'chatStart',
];

function registerLegacyPromptMacros() {
    for (const name of LEGACY_EMPTY_PROMPT_MACROS) {
        MacroRegistry.registerMacro(name, { category: MacroCategory.PROMPTS, hidden: true, handler: () => '' });
    }
    MacroRegistry.registerMacro('systemPrompt', {
        category: MacroCategory.PROMPTS,
        hidden: true,
        handler: ({ env }) => env.character.charPrompt || '',
    });
}

/**
 * Registers all built-in macros in a well-defined order.
 * Intended to be called once during app initialization.
 */
export function initRegisterMacros() {
    // Core utilities and generic helpers
    registerCoreMacros();

    // Env / character / system / extras
    registerEnvMacros();

    // Runtime state tracking (eventSource etc.)
    registerStateMacros();

    // Chat/history inspection macros
    registerChatMacros();

    // Time / date / durations
    registerTimeMacros();

    // Variable macros and legacy Text Completion no-op fallbacks
    registerVariableMacros();
    registerLegacyPromptMacros();
}
