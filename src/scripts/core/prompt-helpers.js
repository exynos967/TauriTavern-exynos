// @ts-check

import { Handlebars } from '../../lib.js';
import { shouldWIAddPrompt } from '../authors-note.js';
import { ChatInputFocusIntent, focusChatInput } from '../chat-input-focus.js';
import { eventSource, event_types } from '../events.js';
import { extension_prompt_types } from '../extension-prompts.js';
import {
    getGroupCharacterCardsLazy,
    getGroupCharacterCardsSource,
    groups,
    selected_group,
} from '../group-chats.js';
import { getInstructStoppingSequences } from '../instruct-mode.js';
import { MacroEnvBuilder } from '../macros/engine/MacroEnvBuilder.js';
import { evaluateMacroEnv, hasPotentialMacroSyntax } from '../macros/macro-system.js';
import { chat_completion_sources, oai_settings } from '../openai.js';
import {
    collapseNewlines,
    getCustomStoppingStrings,
    persona_description_positions,
    power_user,
} from '../power-user.js';
import { removeReasoningFromString } from '../reasoning.js';
import { executeSlashCommandsOnChatInput } from '../slash-commands.js';
import { textgenerationwebui_settings as textgen_settings } from '../textgen-settings.js';
import { escapeRegex, onlyUnique, trimToEndSentence } from '../utils.js';
import { getScriptRuntime } from './script-runtime.js';

/**
 * @deprecated Function is not needed anymore, as the new signature of substituteParams is more flexible.
 *
 * Substitutes {{macro}} parameters in a string.
 * @param {string} content - The string to substitute parameters in.
 * @param {Record<string, any>} [additionalMacro={}] - Additional dynamic macros.
 * @param {(x: string) => string} [postProcessFn=(x) => x] - Post-processing function.
 * @returns {string} The string with substituted parameters.
 */
export function substituteParamsExtended(content, additionalMacro = {}, postProcessFn = (x) => x) {
    return substituteParams(content, { dynamicMacros: additionalMacro, postProcessFn });
}

/**
 * Substitutes {{macro}} parameters in a string.
 * @param {string} content - The string to substitute parameters in.
 * @param {string | null | undefined} [_name1] - The name of the user. Uses global name1 if not provided.
 * @param {string | null | undefined} [_name2] - The name of the character. Uses global name2 if not provided.
 * @param {string | null | undefined} [_original] - The original message for {{original}} substitution.
 * @param {string | null | undefined} [_group] - The group members list for {{group}} substitution.
 * @param {boolean} [_replaceCharacterCard] - Whether to replace character card macros.
 * @param {Record<string, any>} [additionalMacro] - Additional environment variables for substitution.
 * @param {(x: string) => string} [postProcessFn] - Post-processing function for each substituted macro.
 * @returns {string} The string with substituted parameters.
 */
export function substituteParamsLegacy(content, _name1, _name2, _original, _group, _replaceCharacterCard = true, additionalMacro = {}, postProcessFn = (x) => x) {
    return substituteParams(content, {
        name1Override: _name1, name2Override: _name2, original: _original, groupOverride: _group,
        replaceCharacterCard: _replaceCharacterCard, dynamicMacros: additionalMacro, postProcessFn,
    });
}

/** @typedef {import('../macros/engine/MacroRegistry.js').MacroHandler} MacroHandler */

/**
 * Substitutes {{macros}} in a string using the macro engine.
 *
 * This will replace all registered macros and dynamic additional macros as environment context.
 *
 * @this {any}
 * @param {string} content - The string to substitute parameters in.
 * @param {Object} [options={}] - Options for the substitution.
 * @param {string | null | undefined} [options.name1Override] - The name of the user. Uses global name1 if not provided.
 * @param {string | null | undefined} [options.name2Override] - The name of the character. Uses global name2 if not provided.
 * @param {string | null | undefined} [options.original] - The original message for {{original}} substitution.
 * @param {string | null | undefined} [options.groupOverride] - The group members list for {{group}} substitution.
 * @param {boolean | undefined} [options.replaceCharacterCard=true] - Whether to replace character card macros.
 * @param {Record<string, import('../macros/engine/MacroEnv.types.js').DynamicMacroValue> | undefined} [options.dynamicMacros={}] - Additional environment variables as dynamic macros for substitution. Registered as macro functions.
 * @param {((x: string) => string) | undefined} [options.postProcessFn=(x) => x] - Post-processing function for each substituted macro.
 * @returns {string} The string with substituted parameters.
 */
export function substituteParams(content, options = {}) {
    if (!content) return '';
    if (typeof content !== 'string') {
        console.warn('substituteParams: content will be coerced to string', content);
        content = String(content);
    }
    const isOptionsObject = options && typeof options === 'object' && !Array.isArray(options);
    // An omitted user override is still a positional call when later arguments exist.
    if (!isOptionsObject || (arguments.length > 2 && arguments[1] === undefined)) {
        return /** @type {(...args: any[]) => string} */ (substituteParamsLegacy).apply(this, Array.from(arguments));
    }
    if (!hasPotentialMacroSyntax(content)) {
        return content;
    }
    const env = MacroEnvBuilder.buildFromRawEnv(/** @type {any} */ ({
        ...options, content, replaceCharacterCard: options.replaceCharacterCard ?? true,
    }));
    return evaluateMacroEnv(content, env);
}

/**
 * Gets stopping sequences for the prompt.
 * @param {boolean} isImpersonate A request is made to impersonate a user
 * @param {boolean} isContinue A request is made to continue the message
 * @param {string} [api] Optional API name to get API-specific stopping sequences for
 * @returns {string[]} Array of stopping strings
 */
export function getStoppingStrings(isImpersonate, isContinue, api = getScriptRuntime().main_api) {
    // Only custom stop strings apply to Chat Completion
    if (api === 'openai') {
        return getCustomStoppingStrings();
    }

    /** @type {string[]} */
    const result = [];

    if (power_user.context.names_as_stop_strings) {
        const rt = getScriptRuntime();
        const name1 = rt.name1;
        const name2 = rt.name2;
        const chat = rt.chat;
        const characters = rt.characters;

        const charString = `\n${name2}:`;
        const userString = `\n${name1}:`;
        result.push(isImpersonate ? charString : userString);

        result.push(userString);

        if (isContinue && Array.isArray(chat) && chat[chat.length - 1]?.is_user) {
            result.push(charString);
        }

        // Add group members as stopping strings if generating for a specific group member or user. (Allow slash commands to work around name stopping string restrictions)
        if (selected_group && (name2 || isImpersonate)) {
            const group = groups.find((/** @type {any} */ x) => x.id === selected_group);

            if (group && Array.isArray(group.members)) {
                const names = group.members
                    .map((/** @type {any} */ x) => characters.find((/** @type {any} */ y) => y.avatar == x))
                    .filter((/** @type {any} */ x) => x && x.name && x.name !== name2)
                    .map((/** @type {any} */ x) => `\n${x.name}:`);
                result.push(...names);
            }
        }
    }

    result.push(...getInstructStoppingSequences());
    result.push(...getCustomStoppingStrings());

    if (power_user.single_line) {
        result.unshift('\n');
    }

    return result.filter(x => Boolean(x)).filter(onlyUnique);
}

/**
 * Background generation based on the provided prompt.
 * @typedef {object} GenerateQuietPromptParams
 * @prop {string | undefined} [quietPrompt] Instruction prompt for the AI
 * @prop {boolean | undefined} [quietToLoud] Whether the message should be sent in a foreground (loud) or background (quiet) mode
 * @prop {boolean | undefined} [skipWIAN] Whether to skip addition of World Info and Author's Note into the prompt
 * @prop {string | null | undefined} [quietImage] Image to use for the quiet prompt
 * @prop {string | null | undefined} [quietName] Name to use for the quiet prompt (defaults to "System:")
 * @prop {number | null | undefined} [responseLength] Maximum response length. If unset, the global default value is used.
 * @prop {number | null | undefined} [forceChId] Character ID to use for this generation run. Works in groups only.
 * @prop {object | null | undefined} [jsonSchema] JSON schema to use for the structured generation. Usually requires a special instruction.
 * @prop {boolean | undefined} [removeReasoning] Parses and removes the reasoning block according to reasoning format preferences
 * @prop {boolean | undefined} [trimToSentence] Whether to trim the response to the last complete sentence
 * @param {GenerateQuietPromptParams} [params] Parameters for the quiet prompt generation
 * @returns {Promise<string>} Generated text. If using structured output, will contain a serialized JSON object.
 */
export async function generateQuietPrompt({ quietPrompt = '', quietToLoud = false, skipWIAN = false, quietImage = null, quietName = null, responseLength = null, forceChId = null, jsonSchema = null, removeReasoning = true, trimToSentence = false } = {}) {
    if (arguments.length > 0 && typeof arguments[0] !== 'object') {
        console.trace('generateQuietPrompt called with positional arguments. Please use an object instead.');
        const positionalArgs = /** @type {any[]} */ (Array.from(arguments));
        [quietPrompt, quietToLoud, skipWIAN, quietImage, quietName, responseLength, forceChId, jsonSchema] = positionalArgs;
    }

    const rt = getScriptRuntime();
    const responseLengthCustomized = typeof responseLength === 'number' && responseLength > 0;
    /** @type {any} */
    let eventHook = () => { };
    try {
        const generateOptions = {
            quiet_prompt: quietPrompt ?? '',
            quietToLoud: quietToLoud ?? false,
            skipWIAN: skipWIAN ?? false,
            force_name2: true,
            quietImage: quietImage ?? null,
            quietName: quietName ?? null,
            force_chid: forceChId ?? null,
            jsonSchema: jsonSchema ?? null,
        };
        if (responseLengthCustomized) {
            rt.TempResponseLength.save(rt.main_api, responseLength);
            eventHook = rt.TempResponseLength.setupEventHook(rt.main_api);
        }
        let result = await rt.Generate('quiet', generateOptions);
        result = trimToSentence ? trimToEndSentence(result) : result;
        result = removeReasoning ? removeReasoningFromString(result) : result;
        return result;
    } finally {
        if (responseLengthCustomized && rt.TempResponseLength.isCustomized()) {
            rt.TempResponseLength.restore(rt.main_api);
            rt.TempResponseLength.removeEventHook(rt.main_api, eventHook);
        }
    }
}

/**
 * Executes slash commands and returns the new text and whether the generation was interrupted.
 * @param {string} message Text to be sent
 * @returns {Promise<boolean>} Whether the message sending was interrupted
 */
export async function processCommands(message) {
    if (!message || !message.trim().startsWith('/')) {
        return false;
    }
    await executeSlashCommandsOnChatInput(message, {
        clearChatInput: true,
    });
    return true;
}

/**
 * Extracts the contents of bias macros from a message.
 * @param {string} message Message text
 * @returns {string} Message bias extracted from the message (or an empty string if not found)
 */
export function extractMessageBias(message) {
    if (!message) {
        return '';
    }

    try {
        const biasHandlebars = Handlebars.create();
        /** @type {string[]} */
        const biasMatches = [];
        biasHandlebars.registerHelper('bias', function (/** @type {string} */ text) {
            biasMatches.push(text);
            return '';
        });
        const template = biasHandlebars.compile(message);
        template({});

        if (biasMatches && biasMatches.length > 0) {
            return ` ${biasMatches.join(' ')}`;
        }

        return '';
    } catch {
        return '';
    }
}

/**
 * Removes impersonated group member lines from the group member messages.
 * Doesn't do anything if group reply trimming is disabled.
 * @param {string} getMessage Group message
 * @returns {string} Cleaned-up group message
 */
export function cleanGroupMessage(getMessage) {
    if (power_user.disable_group_trimming) {
        return getMessage;
    }

    const rt = getScriptRuntime();
    const characters = rt.characters;
    const name2 = rt.name2;
    const group = groups.find((/** @type {any} */ x) => x.id == selected_group);

    if (group && Array.isArray(group.members) && group.members) {
        for (const member of group.members) {
            const character = characters.find((/** @type {any} */ x) => x.avatar == member);

            if (!character) {
                continue;
            }

            const name = character.name;

            // Skip current speaker.
            if (name === name2) {
                continue;
            }

            const regex = new RegExp(`(^|\n)${escapeRegex(name)}:`);
            const nameMatch = getMessage.match(regex);
            if (nameMatch && nameMatch.index !== undefined) {
                getMessage = getMessage.substring(0, nameMatch.index);
            }
        }
    }
    return getMessage;
}

/**
 * Syncs persona description into extension prompts and returns Author's Note placement overrides if applicable.
 * @returns {{ before: string, after: string } | null}
 */
export function preparePersonaDescriptionExtensionPrompt() {
    const rt = getScriptRuntime();
    const INJECT_TAG = 'PERSONA_DESCRIPTION';
    rt.setExtensionPrompt(INJECT_TAG, '', extension_prompt_types.IN_PROMPT, 0);

    if (!power_user.persona_description || power_user.persona_description_position === persona_description_positions.NONE) {
        return null;
    }

    const promptPositions = [persona_description_positions.BOTTOM_AN, persona_description_positions.TOP_AN];
    let authorsNote = null;
    if (promptPositions.includes(power_user.persona_description_position) && shouldWIAddPrompt) {
        authorsNote = {
            before: power_user.persona_description_position === persona_description_positions.TOP_AN ? power_user.persona_description : '',
            after: power_user.persona_description_position === persona_description_positions.BOTTOM_AN ? power_user.persona_description : '',
        };
    }

    if (power_user.persona_description_position === persona_description_positions.AT_DEPTH) {
        rt.setExtensionPrompt(INJECT_TAG, power_user.persona_description, extension_prompt_types.IN_CHAT, power_user.persona_description_depth, true, power_user.persona_description_role);
    }
    return authorsNote;
}

/**
 * Returns all extension prompts combined.
 * @returns {Promise<string>} Combined extension prompts
 */
export async function getAllExtensionPrompts() {
    const rt = getScriptRuntime();
    /** @type {string[]} */
    const values = [];

    for (const prompt of /** @type {any[]} */ (Object.values(rt.extension_prompts))) {
        const value = prompt?.value?.trim();

        if (!value) {
            continue;
        }

        const hasFilter = typeof prompt.filter === 'function';
        if (hasFilter && !await prompt.filter()) {
            continue;
        }

        values.push(value);
    }

    return substituteParams(values.join('\n'));
}

/**
 * Wrapper to fetch extension prompts by module name
 * @param {string} moduleName Module name
 * @returns {Promise<string>} Extension prompt
 */
export async function getExtensionPromptByName(moduleName) {
    if (!moduleName) {
        return '';
    }

    const prompt = getScriptRuntime().extension_prompts[moduleName];

    if (!prompt) {
        return '';
    }

    const hasFilter = typeof prompt.filter === 'function';

    if (hasFilter && !await prompt.filter()) {
        return '';
    }

    return substituteParams(prompt.value);
}

/**
 * Gets the maximum depth of extension prompts.
 * @returns {number} Maximum depth of extension prompts
 */
export function getExtensionPromptMaxDepth() {
    return getScriptRuntime().MAX_INJECTION_DEPTH;
    /*
    const prompts = Object.values(extension_prompts);
    const maxDepth = Math.max(...prompts.map(x => x.depth ?? 0));
    // Clamp to 1 <= depth <= MAX_INJECTION_DEPTH
    return Math.max(Math.min(maxDepth, MAX_INJECTION_DEPTH), 1);
    */
}

/**
 * Gets the depths, in ascending order, at which in-chat prompts can be injected.
 * @param {Record<string, any> | null} prompts Extension prompts by key
 * @param {Iterable<unknown>} [depths] Depths of other prompts that are injected
 * @returns {number[]} Depths from 0 to the maximum depth
 */
export function getInChatInjectionDepths(prompts, depths = []) {
    const maxDepth = getExtensionPromptMaxDepth();
    const usedDepths = new Set(depths);
    for (const prompt of Object.values(prompts ?? {})) {
        if (prompt.position != extension_prompt_types.IN_CHAT || !prompt.value) continue;
        // A prompt without a depth matches every depth.
        if (prompt.depth === undefined) return Array.from({ length: maxDepth + 1 }, (_, depth) => depth);
        usedDepths.add(prompt.depth);
    }
    return [...usedDepths]
        .filter(/** @returns {depth is number} */ (depth) => Number.isInteger(depth) && /** @type {number} */ (depth) >= 0 && /** @type {number} */ (depth) <= maxDepth)
        .sort((a, b) => a - b);
}

/**
 * Returns the extension prompt for the given position, depth, and role.
 * If multiple prompts are found, they are joined with a separator.
 * @param {number} [position] Position of the prompt
 * @param {number | undefined} [depth] Depth of the prompt
 * @param {string} [separator] Separator for joining multiple prompts
 * @param {number | undefined} [role] Role of the prompt
 * @param {boolean} [wrap] Wrap start and end with a separator
 * @returns {Promise<string>} Extension prompt
 */
export async function getExtensionPrompt(position = extension_prompt_types.IN_PROMPT, depth = undefined, separator = '\n', role = undefined, wrap = true) {
    const extension_prompts = getScriptRuntime().extension_prompts;
    const filterByFunction = async (/** @type {any} */ prompt) => {
        const hasFilter = typeof prompt.filter === 'function';
        if (hasFilter && !await prompt.filter()) {
            return false;
        }
        return true;
    };
    const promptPromises = Object.keys(extension_prompts)
        .sort()
        .map((x) => extension_prompts[x])
        .filter((/** @type {any} */ x) => x.position == position && x.value)
        .filter((/** @type {any} */ x) => depth === undefined || x.depth === undefined || x.depth === depth)
        .filter((/** @type {any} */ x) => role === undefined || x.role === undefined || x.role === role)
        .filter(filterByFunction);
    const prompts = await Promise.all(promptPromises);

    let values = prompts.map((/** @type {any} */ x) => x.value.trim()).join(separator);
    if (wrap && values.length && !values.startsWith(separator)) {
        values = separator + values;
    }
    if (wrap && values.length && !values.endsWith(separator)) {
        values = values + separator;
    }
    if (values.length) {
        values = substituteParams(values);
    }
    return values;
}

/**
 * Base chat replacement function for character card fields.
 * 1. Substitutes macros using substituteParams.
 * 2. Collapses newlines if enabled in power user settings.
 * 3. Removes carriage return characters.
 * @param {string} value Input string
 * @param {string | null} [name1Override] Override for name1
 * @param {string | null} [name2Override] Override for name2
 * @returns {string} Processed string
 */
export function baseChatReplace(value, name1Override = null, name2Override = null) {
    if (typeof value === 'string' && value.length > 0) {
        value = substituteParams(value, { name1Override, name2Override, replaceCharacterCard: false });

        if (power_user.collapse_newlines) {
            value = collapseNewlines(value);
        }

        value = value.replace(/\r/g, '');
    }
    return value;
}

/**
 * @typedef {Object} CharacterCardFields
 * @property {string} system System prompt
 * @property {string} mesExamples Message examples
 * @property {string} description Description
 * @property {string} personality Personality
 * @property {string} persona Persona
 * @property {string} scenario Scenario
 * @property {string} jailbreak Jailbreak instructions
 * @property {string} version Character version
 * @property {string} charDepthPrompt Character depth note
 * @property {string} creatorNotes Character creator notes
 * @property {string} firstMessage Character first message / greeting
 * @property {string[]} alternateGreetings Character alternate greetings
 */

/**
 * Helper to create an object with lazy, memoized getters from a map of field resolvers.
 * @param {Record<string, () => string | string[]>} resolvers Map of field names to resolver functions
 * @returns {CharacterCardFields} Object with lazy getters
 */
export function createLazyFields(resolvers) {
    const result = /** @type {CharacterCardFields} */ ({});
    for (const [key, resolver] of Object.entries(resolvers)) {
        /** @type {any} */
        let cached;
        let resolved = false;
        Object.defineProperty(result, key, {
            get() {
                if (!resolved) {
                    cached = resolver();
                    resolved = true;
                }
                return cached;
            },
            enumerable: true,
            configurable: true,
        });
    }
    return result;
}

/**
 * Select raw character inputs without expanding their macros.
 * @param {Object} [options={}]
 * @param {number | undefined} [options.chid] Optional character index
 */
export function getCharacterCardFieldsSource({ chid = undefined } = {}) {
    const rt = getScriptRuntime();
    const currentChid = chid ?? rt.this_chid;
    const character = rt.characters[currentChid];
    const chat_metadata = rt.chat_metadata;
    return {
        persona: power_user.persona_description?.trim() ?? '',
        system: character && power_user.prefer_character_prompt
            ? (chat_metadata.system_prompt || character.data?.system_prompt || '').trim() : '',
        jailbreak: character && power_user.prefer_character_jailbreak
            ? character.data?.post_history_instructions?.trim() ?? '' : '',
        version: character?.data?.character_version ?? '',
        charDepthPrompt: character?.data?.extensions?.depth_prompt?.prompt?.trim() ?? '',
        creatorNotes: character?.data?.creator_notes?.trim() ?? '',
        description: character?.description?.trim() ?? '',
        personality: character?.personality?.trim() ?? '',
        scenario: character ? (chat_metadata.scenario || character.scenario || '').trim() : '',
        mesExamples: character ? (chat_metadata.mes_example || character.mes_example || '').trim() : '',
        firstMessage: character?.first_mes?.trim() ?? '',
        alternateGreetings: Array.isArray(character?.data?.alternate_greetings)
            ? character.data.alternate_greetings.map((/** @type {any} */ value) => value?.trim() ?? '') : [],
        groupCards: selected_group && character ? getGroupCharacterCardsSource(selected_group, Number(currentChid)) : null,
    };
}

/**
 * Interpret selected card inputs lazily, using the caller's text evaluator.
 * @param {ReturnType<typeof getCharacterCardFieldsSource>} source
 * @param {(value: string, name1Override?: string | null, name2Override?: string | null) => string} [replace=baseChatReplace]
 * @returns {CharacterCardFields}
 */
export function createCharacterCardFields(source, replace = baseChatReplace) {
    const groupCards = /** @type {Record<string, string> | null} */ (getGroupCharacterCardsLazy(/** @type {any} */ (null), /** @type {any} */ (null), /** @type {any} */ ({ source: source.groupCards, replace })));
    /** @type {Record<string, () => string | string[]>} */
    const resolvers = {};
    const directKeys = /** @type {const} */ (['system', 'jailbreak', 'persona', 'charDepthPrompt', 'creatorNotes', 'firstMessage']);
    for (const key of directKeys) {
        resolvers[key] = () => replace(source[key]);
    }
    const groupAwareKeys = /** @type {const} */ (['description', 'personality', 'scenario', 'mesExamples']);
    for (const key of groupAwareKeys) {
        resolvers[key] = () => groupCards ? (groupCards[key] ?? '') : replace(source[key]);
    }
    resolvers.version = () => source.version;
    resolvers.alternateGreetings = () => source.alternateGreetings.map((/** @type {string} */ value) => replace(value));
    return createLazyFields(resolvers);
}

/**
 * @param {Object} [options={}]
 * @param {number | undefined} [options.chid] Optional character index
 * @returns {CharacterCardFields}
 */
export function getCharacterCardFieldsLazy({ chid = undefined } = {}) {
    return createCharacterCardFields(getCharacterCardFieldsSource({ chid }));
}

/**
 * Returns the character card fields for the current character.
 * @param {Object} [options={}]
 * @param {number | undefined} [options.chid] Optional character index
 * @returns {CharacterCardFields} Character card fields
 */
export function getCharacterCardFields({ chid = undefined } = {}) {
    const lazy = getCharacterCardFieldsLazy({ chid });

    // Resolve all lazy fields into a plain object
    return {
        system: lazy.system,
        mesExamples: lazy.mesExamples,
        description: lazy.description,
        personality: lazy.personality,
        persona: lazy.persona,
        scenario: lazy.scenario,
        jailbreak: lazy.jailbreak,
        version: lazy.version,
        charDepthPrompt: lazy.charDepthPrompt,
        creatorNotes: lazy.creatorNotes,
        firstMessage: lazy.firstMessage,
        alternateGreetings: lazy.alternateGreetings,
    };
}

/**
 * Parses an examples string.
 * @param {string} examplesStr
 * @param {boolean} [isInstruct]
 * @param {Object} [options]
 * @param {any} [options.settings]
 * @param {string} [options.api]
 * @param {(content: string) => string} [options.substitute]
 * @returns {string[]} Examples array with block heading
 */
export function parseMesExamples(examplesStr, isInstruct, { settings = power_user, api = getScriptRuntime().main_api, substitute = substituteParams } = {}) {
    if (!examplesStr || examplesStr.length === 0 || examplesStr === '<START>') {
        return [];
    }

    if (!examplesStr.startsWith('<START>')) {
        examplesStr = '<START>\n' + examplesStr.trim();
    }

    const exampleSeparator = settings.context.example_separator ? `${substitute(settings.context.example_separator)}\n` : '';
    const blockHeading = (api === 'openai' || isInstruct) ? '<START>\n' : exampleSeparator;
    const splitExamples = examplesStr.split(/<START>/gi).slice(1).map(block => `${blockHeading}${block.trim()}\n`);

    return splitExamples;
}

/**
 * Checks whether response streaming is enabled for the active API.
 * @returns {boolean}
 */
export function isStreamingEnabled() {
    const main_api = getScriptRuntime().main_api;
    return Boolean(
        (main_api == 'openai' &&
            oai_settings.stream_openai &&
            !(oai_settings.chat_completion_source == chat_completion_sources.OPENAI && ['o1-2024-12-17', 'o1'].includes(oai_settings.openai_model))
        )
        || (main_api == 'textgenerationwebui' && textgen_settings.streaming),
    );
}

let isStopButtonVisible = false;

/**
 * Shows the message generation stop button.
 */
export function showStopButton() {
    isStopButtonVisible = true;
    const stopButton = document.getElementById('mes_stop');
    if (stopButton) {
        stopButton.style.display = 'flex';
    }
}

/**
 * Hides the message generation stop button and emits GENERATION_ENDED when transitioning from visible.
 */
export function hideStopButton() {
    const stopButton = document.getElementById('mes_stop');
    // prevent NOOP, because hideStopButton() gets called multiple times
    if (isStopButtonVisible || (stopButton && stopButton.style.display && stopButton.style.display !== 'none')) {
        isStopButtonVisible = false;
        const restoreFocus = document.activeElement === stopButton;
        if (stopButton) {
            stopButton.style.display = 'none';
        }
        if (restoreFocus) focusChatInput(ChatInputFocusIntent.RESTORATION);
        eventSource.emit(event_types.GENERATION_ENDED, getScriptRuntime().chat.length);
    }
}
