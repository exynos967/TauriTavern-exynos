// @ts-check

import { getRegexedString, regex_placement } from '../extensions/regex/engine.js';
import { selected_group } from '../group-chats.js';
import { saveLogprobsForActiveMessage } from '../logprobs.js';
import { chat_completion_sources, isVertexAiClaudeModelId, oai_settings } from '../openai.js';
import { collapseNewlines, fixMarkdown, power_user } from '../power-user.js';
import { PromptReasoning, removeReasoningFromString } from '../reasoning.js';
import {
    parseTabbyLogprobs,
    parseTextgenLogprobs,
    textgen_types,
    textgenerationwebui_settings as textgen_settings,
} from '../textgen-settings.js';
import { escapeRegex, isDataURL, onlyUnique, saveBase64AsFile, trimToEndSentence } from '../utils.js';
import { cleanGroupMessage, getStoppingStrings, substituteParams } from './prompt-helpers.js';
import { getScriptRuntime } from './script-runtime.js';

/**
 * Placeholder title extractor kept for response-pipeline compatibility.
 * @param {any} [_data]
 * @returns {string | undefined}
 */
export function extractTitleFromData(_data) {
    return undefined;
}

/**
 * Extracts the image from the response data.
 * @param {any} data Response data
 * @param {object} [options] Extraction options
 * @param {string | null | undefined} [options.mainApi] Main API to use
 * @param {string | null | undefined} [options.chatCompletionSource] Chat completion source
 * @returns {string[]} Extracted images or empty array
 */
export function extractImagesFromData(data, { mainApi = null, chatCompletionSource = null } = {}) {
    switch (mainApi ?? getScriptRuntime().main_api) {
        case 'openai': {
            switch (chatCompletionSource ?? oai_settings.chat_completion_source) {
                case chat_completion_sources.VERTEXAI:
                case chat_completion_sources.MAKERSUITE: {
                    const inlineData = data?.responseContent?.parts?.filter((/** @type {any} */ x) => x.inlineData && !x.thought)?.map((/** @type {any} */ x) => x.inlineData);
                    if (Array.isArray(inlineData) && inlineData.length > 0) {
                        return inlineData.map((/** @type {any} */ x) => `data:${x.mimeType};base64,${x.data}`).filter(isDataURL);
                    }
                } break;
                case chat_completion_sources.OPENROUTER: {
                    const imageUrl = data?.choices[0]?.message?.images?.filter((/** @type {any} */ x) => x.type === 'image_url')?.map((/** @type {any} */ x) => x?.image_url?.url);
                    if (Array.isArray(imageUrl) && imageUrl.length > 0) {
                        return imageUrl.filter(isDataURL);
                    }
                    // TODO: Handle remote URLs
                }
            }
        } break;
    }

    return [];
}

/**
 * parseAndSaveLogprobs receives the full data response for a non-streaming
 * generation, parses logprobs for all tokens in the message, and saves them
 * to the currently active message.
 * @param {any} data - response data containing all tokens/logprobs
 * @param {string} continueFrom - for 'continue' generations, the prompt
 */
export function parseAndSaveLogprobs(data, continueFrom) {
    /** @type {import('../logprobs.js').TokenLogprobs[] | null} */
    let logprobs = null;

    switch (getScriptRuntime().main_api) {
        case 'openai':
            // OAI and other chat completion APIs must handle this earlier in
            // `sendOpenAIRequest`. `data` for these APIs is just a string with
            // the text of the generated message, logprobs are not included.
            return;
        case 'textgenerationwebui':
            switch (textgen_settings.type) {
                case textgen_types.LLAMACPP: {
                    logprobs = data?.completion_probabilities?.map((/** @type {any} */ x) => parseTextgenLogprobs(x.content, [x])) || null;
                } break;
                case textgen_types.KOBOLDCPP:
                case textgen_types.VLLM:
                case textgen_types.INFERMATICAI:
                case textgen_types.APHRODITE:
                case textgen_types.MANCER:
                case textgen_types.TABBY: {
                    logprobs = parseTabbyLogprobs(data) || null;
                } break;
            } break;
        default:
            return;
    }

    if (logprobs) {
        saveLogprobsForActiveMessage(logprobs, continueFrom);
    }
}

/**
 * Extracts the message from the response data.
 * @param {any} data Response data
 * @param {string | null} [activeApi] If it's set, ignores active API
 * @returns {string} Extracted message
 */
export function extractMessageFromData(data, activeApi = null) {
    function getResult() {
        if (typeof data === 'string') {
            return data;
        }

        switch (activeApi ?? getScriptRuntime().main_api) {
            case 'textgenerationwebui':
                return data.choices?.[0]?.text ?? data.choices?.[0]?.message?.content ?? data.content ?? data.response ?? data[0]?.content ?? '';
            case 'openai':
                return data?.content?.filter((/** @type {any} */ p) => p.type === 'text')?.map((/** @type {any} */ p) => p.text)?.join('\n\n') ?? data?.choices?.[0]?.message?.content ?? data?.choices?.[0]?.text ?? data?.text ?? (Array.isArray(data?.message?.content) ? data.message.content.find((/** @type {any} */ p) => p?.type === 'text')?.text : (typeof data?.message?.content === 'string' ? data.message.content : undefined)) ?? data?.message?.tool_plan ?? '';
            default:
                return '';
        }
    }

    const result = getResult();
    return Array.isArray(result) ? result.map((/** @type {any} */ x) => x.text).filter((/** @type {any} */ x) => x).join('') : result;
}

/**
 * Extracts JSON from the response data.
 * @param {any} data Response data
 * @param {object} [options] Extraction options
 * @param {string | null | undefined} [options.mainApi] Main API to use
 * @param {string | null | undefined} [options.chatCompletionSource] Chat completion source
 * @param {string | null | undefined} [options.model] Chat completion model
 * @param {boolean | undefined} [options.returnInvalidJson=false] Whether to return the raw JSON string even if it fails to parse
 * @returns {string} Extracted JSON string from the response data
 */
export function extractJsonFromData(data, { mainApi = null, chatCompletionSource = null, model = null, returnInvalidJson = false } = {}) {
    mainApi = mainApi ?? getScriptRuntime().main_api;
    chatCompletionSource = chatCompletionSource ?? oai_settings.chat_completion_source;

    const tryParse = (/** @type {string} */ value) => {
        try {
            return JSON.parse(value);
        } catch (e) {
            console.debug('Failed to parse content as JSON.', e);
        }
    };

    /** @type {any} */
    let result = {};

    switch (mainApi) {
        case 'openai': {
            const text = extractMessageFromData(data, mainApi);
            switch (chatCompletionSource) {
                case chat_completion_sources.CLAUDE:
                    result = data?.content?.find((/** @type {any} */ x) => x.type === 'tool_use')?.input;
                    break;
                case chat_completion_sources.PERPLEXITY:
                    result = tryParse(removeReasoningFromString(text));
                    if (!result && returnInvalidJson) {
                        return text;
                    }
                    break;
                case chat_completion_sources.VERTEXAI:
                    if (isVertexAiClaudeModelId((model ?? data?.model) || null)) {
                        result = tryParse(data?.choices?.[0]?.message?.tool_calls?.[0]?.function?.arguments ?? '');
                        if (result) {
                            break;
                        }
                    }
                    // fall through
                case chat_completion_sources.MAKERSUITE:
                case chat_completion_sources.DEEPSEEK:
                case chat_completion_sources.AI21:
                case chat_completion_sources.GROQ:
                case chat_completion_sources.POLLINATIONS:
                case chat_completion_sources.AIMLAPI:
                case chat_completion_sources.OPENAI:
                case chat_completion_sources.OPENROUTER:
                case chat_completion_sources.MISTRALAI:
                case chat_completion_sources.CUSTOM:
                case chat_completion_sources.COHERE:
                case chat_completion_sources.XAI:
                case chat_completion_sources.ELECTRONHUB:
                case chat_completion_sources.CHUTES:
                case chat_completion_sources.AZURE_OPENAI:
                case chat_completion_sources.ZAI:
                default:
                    result = tryParse(text);
                    if (!result && returnInvalidJson) {
                        return text;
                    }
                    break;
            }
        } break;
    }

    return JSON.stringify(result ?? {});
}

/**
 * Extracts multiswipe swipes from the response data.
 * @param {any} data Response data
 * @param {string} type Type of generation
 * @returns {string[]} Array of extra swipes
 */
export function extractMultiSwipes(data, type) {
    /** @type {string[]} */
    const swipes = [];

    if (!data) {
        return swipes;
    }

    if (type === 'continue' || type === 'impersonate' || type === 'quiet') {
        return swipes;
    }

    const main_api = getScriptRuntime().main_api;

    if (main_api === 'textgenerationwebui' && textgen_settings.type === textgen_types.LLAMACPP) {
        if (!Array.isArray(data)) {
            return swipes;
        }

        const multiSwipeCount = data.length - 1;
        if (multiSwipeCount <= 0) {
            return swipes;
        }

        for (let i = 1; i < data.length; i++) {
            const text = data?.[i]?.content ?? '';
            swipes.push(text);
        }
    }

    if (main_api === 'openai' || (main_api === 'textgenerationwebui' && [textgen_types.MANCER, textgen_types.VLLM, textgen_types.APHRODITE, textgen_types.TABBY, textgen_types.INFERMATICAI].includes(textgen_settings.type))) {
        if (!Array.isArray(data.choices)) {
            return swipes;
        }

        const multiSwipeCount = data.choices.length - 1;

        if (multiSwipeCount <= 0) {
            return swipes;
        }

        for (let i = 1; i < data.choices.length; i++) {
            const text = data?.choices[i]?.message?.content ?? data?.choices[i]?.text ?? '';
            swipes.push(text);
        }
    }

    const cleanedSwipes = swipes.map(text => cleanUpMessage({
        getMessage: text,
        isImpersonate: false,
        isContinue: false,
        displayIncompleteSentences: false,
    }));

    return cleanedSwipes;
}

/**
 * Formats a message according to user settings
 * @param {object} [options] - Additional options.
 * @param {string | undefined} [options.getMessage] The message to clean up
 * @param {boolean | undefined} [options.isImpersonate] Whether this is an impersonated message
 * @param {boolean | undefined} [options.isContinue] Whether this is a continued message
 * @param {boolean | undefined} [options.displayIncompleteSentences] Whether to keep incomplete sentences at the end.
 * @param {string[] | null | undefined} [options.stoppingStrings] Array of stopping strings.
 * @param {boolean | undefined} [options.includeUserPromptBias] Whether to permit prepending the user prompt bias at the beginning.
 * @param {boolean | undefined} [options.trimNames] Whether to allow trimming "{{char}}:" or "{{user}}:" from the beginning.
 * @param {boolean | undefined} [options.trimWrongNames] Whether to allow deleting responses prefixed by the incorrect name, depending on isImpersonate
 *
 * @returns {string} The formatted message
 */
export function cleanUpMessage({ getMessage, isImpersonate, isContinue, displayIncompleteSentences = false, stoppingStrings = null, includeUserPromptBias = true, trimNames = true, trimWrongNames = true } = {}) {
    if (arguments.length > 0 && typeof arguments[0] !== 'object') {
        console.trace('cleanUpMessage called with positional arguments. Please use an object instead.');
        const positionalArgs = /** @type {any[]} */ (Array.from(arguments));
        [getMessage, isImpersonate, isContinue, displayIncompleteSentences, stoppingStrings, includeUserPromptBias, trimNames, trimWrongNames] = positionalArgs;
    }

    if (!getMessage) {
        return '';
    }

    let message = getMessage;
    const rt = getScriptRuntime();
    const main_api = rt.main_api;
    const name1 = rt.name1;
    const name2 = rt.name2;

    // Add the prompt bias before anything else
    if (
        includeUserPromptBias &&
        power_user.user_prompt_bias &&
        !isImpersonate &&
        !isContinue &&
        power_user.user_prompt_bias.length !== 0
    ) {
        message = substituteParams(power_user.user_prompt_bias) + message;
    }

    // Allow for caching of stopping strings. getStoppingStrings is an expensive function, especially with macros
    // enabled, so for streaming, we call it once and then pass it into each cleanUpMessage call.
    if (!stoppingStrings) {
        stoppingStrings = getStoppingStrings(Boolean(isImpersonate), Boolean(isContinue), main_api);
    }

    for (const stoppingString of stoppingStrings) {
        if (stoppingString.length) {
            for (let j = stoppingString.length; j > 0; j--) {
                if (message.slice(-j) === stoppingString.slice(0, j)) {
                    message = message.slice(0, -j);
                    break;
                }
            }
        }
    }

    // Regex uses vars, so add before formatting
    message = getRegexedString(message, isImpersonate ? regex_placement.USER_INPUT : regex_placement.AI_OUTPUT);

    if (power_user.collapse_newlines) {
        message = collapseNewlines(message);
    }

    // trailing invisible whitespace before every newlines, on a multiline string
    // "trailing whitespace on newlines       \nevery line of the string    \n?sample text" ->
    // "trailing whitespace on newlines\nevery line of the string\nsample text"
    message = message.replace(/[^\S\r\n]+$/gm, '');

    if (trimWrongNames) {
        // If this is an impersonation, delete the entire response if it starts with "{{char}}:"
        // If this isn't an impersonation, delete the entire response if it starts with "{{user}}:"
        // Also delete any trailing text that starts with the wrong name.
        // This only occurs if the corresponding "power_user.allow_nameX_display" is false.

        const wrongName = isImpersonate
            ? (!power_user.allow_name2_display ? name2 : '')  // char
            : (!power_user.allow_name1_display ? name1 : '');  // user

        if (wrongName) {
            // If the message starts with the wrong name, delete the entire response
            let startIndex = message.indexOf(`${wrongName}:`);
            if (startIndex === 0) {
                message = '';
                console.debug(`Message started with the wrong name: "${wrongName}" - response was deleted.`);
            }

            // If there is trailing text starting with the wrong name, trim it off.
            startIndex = message.indexOf(`\n${wrongName}:`);
            if (startIndex >= 0) {
                message = message.substring(0, startIndex);
            }
        }
    }

    if (message.indexOf('<|endoftext|>') != -1) {
        message = message.substring(0, message.indexOf('<|endoftext|>'));
    }
    const isInstruct = power_user.instruct.enabled && main_api !== 'openai';
    const isNotEmpty = (/** @type {string | null | undefined} */ str) => Boolean(str && str.trim() !== '');
    if (isInstruct && power_user.instruct.stop_sequence) {
        if (message.indexOf(power_user.instruct.stop_sequence) != -1) {
            message = message.substring(0, message.indexOf(power_user.instruct.stop_sequence));
        }
    }
    // Hana: Only use the first sequence (should be <|model|>)
    // of the prompt before <|user|> (as KoboldAI Lite does it).
    if (isInstruct && isNotEmpty(power_user.instruct.input_sequence)) {
        if (message.indexOf(power_user.instruct.input_sequence) != -1) {
            message = message.substring(0, message.indexOf(power_user.instruct.input_sequence));
        }
    }

    // Remove instruct sequences leaking to the output
    if (isInstruct && power_user.instruct.sequences_as_stop_strings) {
        const sequences = [
            { value: power_user.instruct.input_sequence, apply: Boolean(isImpersonate) && isNotEmpty(power_user.instruct.input_sequence) },
            { value: power_user.instruct.output_sequence, apply: !isImpersonate && isNotEmpty(power_user.instruct.output_sequence) },
            { value: power_user.instruct.last_output_sequence, apply: !isImpersonate && isNotEmpty(power_user.instruct.last_output_sequence) },
        ];
        for (const seq of sequences.filter(s => s.apply)) {
            seq.value.split('\n').filter(line => line.trim() !== '').forEach(line => { message = message.replaceAll(line, ''); });
        }
    }

    // clean-up group message from excessive generations
    if (selected_group) {
        message = cleanGroupMessage(message);
    }

    if (!power_user.allow_name2_display) {
        const name2Escaped = escapeRegex(name2);
        message = message.replace(new RegExp(`(^|\n)${name2Escaped}:\\s*`, 'g'), '$1');
    }

    if (isImpersonate) {
        message = message.trim();
    }

    if (power_user.auto_fix_generated_markdown) {
        message = fixMarkdown(message, false);
    }

    if (trimNames) {
        // If this is an impersonation, trim "{{user}}:" from the beginning
        // If this isn't an impersonation, trim "{{char}}:" from the beginning.
        // Only applied when the corresponding "power_user.allow_nameX_display" is false.
        const nameToTrim2 = isImpersonate
            ? (!power_user.allow_name1_display ? name1 : '')  // user
            : (!power_user.allow_name2_display ? name2 : '');  // char

        if (nameToTrim2 && message.startsWith(nameToTrim2 + ':')) {
            message = message.replace(nameToTrim2 + ':', '');
            message = message.trimStart();
        }
    }

    if (isImpersonate) {
        message = message.trim();
    }

    if (!displayIncompleteSentences && power_user.trim_sentences) {
        message = trimToEndSentence(message);
    }

    if (power_user.trim_spaces && !PromptReasoning.getLatestPrefix()) {
        message = message.trim();
    }

    return message;
}

/**
 * Adds an image to the message.
 * @param {any} message Message object
 * @param {object} sources Image sources
 * @param {string[] | undefined} [sources.imageUrls] Image URLs
 *
 * @returns {Promise<void>}
 */
export async function processImageAttachment(message, { imageUrls }) {
    if (!Array.isArray(imageUrls) || imageUrls.length === 0) {
        return;
    }

    const rt = getScriptRuntime();

    for (const [index, imageUrl] of imageUrls.filter(onlyUnique).entries()) {
        if (!imageUrl) {
            continue;
        }

        let url = imageUrl;
        if (isDataURL(url)) {
            const fileName = `inline_image_${Date.now().toString()}_${index}`;
            const [mime = '', base64 = ''] = /** @type {RegExpExecArray} */ (/^data:(.*?);base64,(.*)$/.exec(imageUrl)).slice(1);
            url = await saveBase64AsFile(base64, message.name, fileName, mime.split('/')[1] ?? '');
        }
        rt.saveImageToMessage({ image: url, inline: true }, message);
    }
}
