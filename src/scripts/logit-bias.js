import { saveSettingsDebounced } from '../script.js';
import { getTextTokens, getTextTokensAsync } from './tokenizers.js';
import { getSortableDelay, uuidv4 } from './utils.js';
import { cloneTemplateElement } from './templates.js';

export const BIAS_CACHE = new Map();

/**
 * Displays the logit bias list in the specified container.
 * @param {object} logitBias Logit bias object
 * @param {string} containerSelector Container element selector
 * @returns
 */
export function displayLogitBias(logitBias, containerSelector) {
    if (!Array.isArray(logitBias)) {
        console.log('Logit bias set not found');
        return;
    }

    const list = $(containerSelector).find('.logit_bias_list');
    list.empty();

    for (const entry of logitBias) {
        if (entry) {
            createLogitBiasListItem(entry, logitBias, containerSelector);
        }
    }

    if (!list.length || typeof list.sortable !== 'function') {
        return;
    }

    // Check if a sortable instance exists
    if (list.sortable('instance') !== undefined) {
        // Destroy the instance
        list.sortable('destroy');
    }

    // Make the list sortable
    list.sortable({
        delay: getSortableDelay(),
        handle: '.drag-handle',
        stop: function () {
            const order = [];
            list.children().each(function () {
                order.unshift($(this).data('id'));
            });
            logitBias.sort((a, b) => order.indexOf(a.id) - order.indexOf(b.id));
            console.log('Logit bias reordered:', logitBias);
            saveSettingsDebounced();
        },
    });

    BIAS_CACHE.delete(containerSelector);
}

/**
 * Creates a new logit bias entry
 * @param {object[]} logitBias Array of logit bias objects
 * @param {string} containerSelector Container element ID
 */
export function createNewLogitBiasEntry(logitBias, containerSelector) {
    const entry = { id: uuidv4(), text: '', value: 0 };
    logitBias.push(entry);
    BIAS_CACHE.delete(containerSelector);
    createLogitBiasListItem(entry, logitBias, containerSelector);
    saveSettingsDebounced();
}

/**
 * Creates a logit bias list item.
 * @param {object} entry Logit bias entry
 * @param {object[]} logitBias Array of logit bias objects
 * @param {string} containerSelector Container element ID
 */
function createLogitBiasListItem(entry, logitBias, containerSelector) {
    const id = entry.id;
    const template = cloneTemplateElement('#logit_bias_template', '.logit_bias_form');
    template.data('id', id);
    template.find('.logit_bias_text').val(entry.text).on('input', function () {
        entry.text = $(this).val();
        BIAS_CACHE.delete(containerSelector);
        saveSettingsDebounced();
    });
    template.find('.logit_bias_value').val(entry.value).on('input', function () {
        entry.value = Number($(this).val());
        BIAS_CACHE.delete(containerSelector);
        saveSettingsDebounced();
    });
    template.find('.logit_bias_remove').on('click', function () {
        $(this).closest('.logit_bias_form').remove();
        $(containerSelector).find('[id$="_logit_bias_new_entry"]').first().trigger('focus');
        const index = logitBias.indexOf(entry);
        if (index > -1) {
            logitBias.splice(index, 1);
        }
        BIAS_CACHE.delete(containerSelector);
        saveSettingsDebounced();
    });
    $(containerSelector).find('.logit_bias_list').prepend(template);
}

/**
 * Parses a raw JSON-serialized integer token id list such as "[1, 2, 3]".
 * @param {string} text Trimmed bias entry text
 * @returns {number[] | null} Parsed token id array, or null if invalid
 */
function parseRawLogitBiasTokenList(text) {
    try {
        const tokens = JSON.parse(text);

        if (Array.isArray(tokens) && tokens.every(t => Number.isInteger(t))) {
            return tokens;
        }
        throw new Error('Not an array of integers');
    } catch (err) {
        console.log(`Failed to parse logit bias token list: ${text}`, err);
        return null;
    }
}

/**
 * Classifies a logit bias preset entry into either raw token ids or text to tokenize.
 * @param {object} entry Bias preset entry
 * @returns {{ kind: 'raw', tokens: number[] } | { kind: 'text', text: string } | null}
 */
function parseLogitBiasEntry(entry) {
    if (!(entry?.text?.length > 0)) {
        return null;
    }

    const text = entry.text.trim();

    // Skip empty lines
    if (text.length === 0) {
        return null;
    }

    // Verbatim text
    if (text.startsWith('{') && text.endsWith('}')) {
        return { kind: 'text', text: text.slice(1, -1) };
    }

    // Raw token ids, JSON serialized
    if (text.startsWith('[') && text.endsWith(']')) {
        const tokens = parseRawLogitBiasTokenList(text);
        return tokens ? { kind: 'raw', tokens } : null;
    }

    // Text with a leading space
    return { kind: 'text', text: ` ${text}` };
}

/**
 * Populate logit bias list from preset.
 * @param {object[]} biasPreset Bias preset
 * @param {number} tokenizerType Tokenizer type (see tokenizers.js)
 * @param {(bias: number, sequence: number[]) => object} getBiasObject Transformer function to create bias object
 * @returns {object[]} Array of logit bias objects
 * @deprecated Use getLogitBiasListResultAsync instead.
 */
export function getLogitBiasListResult(biasPreset, tokenizerType, getBiasObject) {
    const result = [];

    for (const entry of biasPreset) {
        const parsed = parseLogitBiasEntry(entry);
        if (!parsed) {
            continue;
        }

        const tokens = parsed.kind === 'raw'
            ? parsed.tokens
            : getTextTokens(tokenizerType, parsed.text);
        result.push(getBiasObject(entry.value, tokens));
    }
    return result;
}

/**
 * Populate logit bias list from preset asynchronously.
 * @param {object[]} biasPreset Bias preset
 * @param {number} tokenizerType Tokenizer type (see tokenizers.js)
 * @param {(bias: number, sequence: number[]) => object} getBiasObject Transformer function to create bias object
 * @returns {Promise<object[]>} Array of logit bias objects
 */
export async function getLogitBiasListResultAsync(biasPreset, tokenizerType, getBiasObject) {
    const result = [];

    for (const entry of biasPreset) {
        const parsed = parseLogitBiasEntry(entry);
        if (!parsed) {
            continue;
        }

        if (parsed.kind === 'raw') {
            result.push(getBiasObject(entry.value, parsed.tokens));
            continue;
        }

        try {
            const tokens = await getTextTokensAsync(tokenizerType, parsed.text);
            result.push(getBiasObject(entry.value, Array.isArray(tokens) ? tokens : []));
        } catch (err) {
            console.log(`Failed to tokenize logit bias entry: ${entry.text}`, err);
            result.push(getBiasObject(entry.value, []));
        }
    }
    return result;
}
