import { uuidv4 } from './utils.js';
import { initRegisterMacros, macros as macroSystem } from './macros/macro-system.js';
export {
    getChatIdHash,
    getLastMessageId,
    getFirstIncludedMessageId,
    getFirstDisplayedMessageId,
    getLastMessage,
    getLastUserMessage,
    getLastCharMessage,
    getLastSwipeId,
    getCurrentSwipeId,
    getTimeSinceLastMessage,
} from './macros/chat-helpers.js';

/**
 * @typedef {Object<string, *>} EnvObject
 * @typedef {(nonce: string, env?: import('./macros/engine/MacroEnv.types.js').MacroEnv) => string} MacroFunction
 */

/**
 * @typedef {Object} CustomMacro
 * @property {string} key - Macro name (key)
 * @property {string} description - Optional description of the macro
 */

/**
 * Thin compatibility facade forwarding legacy `MacrosParser` APIs to `macroSystem.registry`.
 * @deprecated Use `macros.registry` (from scripts/macros/macro-system.js) instead.
 */
export class MacrosParser {
    static #logDeprecated(method, replacement, methodArgs = null) {
        console.warn(`[DEPRECATED] MacrosParser.${method} is deprecated and will be removed in a future version. Use ${replacement} instead. Arguments:`, (methodArgs ?? 'none'));
    }

    /**
     * Returns an iterator over all registered macros.
     * @returns {IterableIterator<CustomMacro>}
     */
    static [Symbol.iterator] = function* () {
        for (const def of macroSystem.registry.getAllMacros({ excludeHiddenAliases: true })) {
            yield { key: def.name, description: def.description || '' };
        }
    };

    /**
     * Checks if a macro is registered.
     * @param {string} key Macro name (key)
     * @returns {boolean}
     */
    static has(key) {
        MacrosParser.#logDeprecated('has', 'macros.registry.hasMacro (from scripts/macros/macro-system.js)', arguments);
        return macroSystem.registry.hasMacro(key);
    }

    /**
     * Registers a global 0-arg macro in `macroSystem.registry`.
     * @param {string} key Macro name (key)
     * @param {string|MacroFunction} value A string or a function that returns a string
     * @param {string} [description] Optional description of the macro
     */
    static registerMacro(key, value, description = '') {
        MacrosParser.#logDeprecated('registerMacro', 'macros.registry.registerMacro (from scripts/macros/macro-system.js) or substituteParams({ dynamicMacros })', arguments);
        if (typeof key !== 'string') {
            throw new Error('Macro key must be a string');
        }

        key = key.trim();

        if (!key) {
            throw new Error('Macro key must not be empty or whitespace only');
        }

        if (key.startsWith('{{') || key.endsWith('}}')) {
            throw new Error('Macro key must not include the surrounding braces');
        }

        if (typeof value !== 'string' && typeof value !== 'function') {
            console.warn(`Macro value for "${key}" will be converted to a string`);
            value = this.sanitizeMacroValue(value);
        }

        if (macroSystem.registry.hasMacro(key)) {
            console.warn(`Macro ${key} is already registered`);
        }

        const legacyValue = value;
        macroSystem.registry.registerMacro(key, {
            category: 'legacy',
            description: typeof description === 'string' ? description : 'Automatically registered macro from MacrosParser',
            handler: ({ env }) => {
                let stored = legacyValue;
                if (typeof stored === 'function') {
                    try {
                        stored = stored(uuidv4(), env);
                    } catch (e) {
                        console.warn(`Macro "${key}" function threw an error.`, e);
                        stored = '';
                    }
                }
                return stored;
            },
        });
    }

    /**
     * Unregisters a global macro with the given key.
     * @param {string} key Macro name (key)
     */
    static unregisterMacro(key) {
        MacrosParser.#logDeprecated('unregisterMacro', 'macros.registry.unregisterMacro (from scripts/macros/macro-system.js)', arguments);
        if (typeof key !== 'string') {
            throw new Error('Macro key must be a string');
        }

        key = key.trim();

        if (!key) {
            throw new Error('Macro key must not be empty or whitespace only');
        }

        macroSystem.registry.unregisterMacro(key);
    }

    /**
     * Performs a type-check on the macro value and returns a sanitized version of it.
     * @param {any} value Value returned by a macro
     * @returns {string}
     */
    static sanitizeMacroValue(value) {
        if (typeof value === 'string') return value;
        if (value === null || value === undefined) return '';
        if (value instanceof Promise) {
            console.warn('Promises are not supported as macro values');
            return '';
        }
        if (typeof value === 'function') {
            console.warn('Functions are not supported as macro values');
            return '';
        }
        if (value instanceof Date) return value.toISOString();
        if (typeof value === 'object') return JSON.stringify(value);
        return String(value);
    }
}

export function initMacros() {
    initRegisterMacros();
}
