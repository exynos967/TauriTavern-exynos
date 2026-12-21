// @ts-check

import { sanitizeEventArg } from './scoped-script-utils.js';

/**
 * Builds the canonical 16 SillyTavern event names forwarded into the native TavernHelper sandbox bus.
 * @param {Record<string, string>} eventTypes
 * @returns {string[]}
 */
export function getForwardedTavernEvents(eventTypes) {
    return [
        eventTypes.MESSAGE_RECEIVED,
        eventTypes.MESSAGE_SENT,
        eventTypes.MESSAGE_EDITED,
        eventTypes.MESSAGE_DELETED,
        eventTypes.MESSAGE_SWIPED,
        eventTypes.MESSAGE_UPDATED,
        eventTypes.CHAT_CHANGED,
        eventTypes.GENERATION_STARTED,
        eventTypes.GENERATION_AFTER_COMMANDS,
        eventTypes.GENERATION_STOPPED,
        eventTypes.GENERATION_ENDED,
        eventTypes.CHARACTER_EDITED,
        eventTypes.CHARACTER_DELETED,
        eventTypes.OAI_PRESET_CHANGED_AFTER,
        eventTypes.WORLDINFO_UPDATED,
        eventTypes.WORLDINFO_SETTINGS_UPDATED,
    ].filter(/** @returns {evt is string} */ (evt) => typeof evt === 'string' && evt.length > 0);
}

/**
 * Attaches the 16 forwarded ST event listeners to `eventSource` and returns a retryable disposer.
 * @param {{
 *   eventSource: {
 *     on: (evt: string, fn: (...args: unknown[]) => void) => void;
 *     removeListener?: (evt: string, fn: (...args: unknown[]) => void) => void;
 *   };
 *   eventTypes: Record<string, string>;
 *   emitEvent: (evt: string, ...args: unknown[]) => void;
 * }} params
 * @returns {() => void}
 */
export function attachForwardedTavernEvents({ eventSource, eventTypes, emitEvent }) {
    const events = getForwardedTavernEvents(eventTypes);
    /** @type {Array<{ evt: string; handler: (...args: unknown[]) => void }>} */
    const attached = [];
    for (const evt of events) {
        /** @param {...unknown} args */
        const handler = (...args) => { emitEvent(evt, ...args.map((arg) => sanitizeEventArg(arg))); };
        eventSource.on(evt, handler);
        attached.push({ evt, handler });
    }
    return () => {
        /** @type {unknown[]} */
        const errors = [];
        /** @type {Array<{ evt: string; handler: (...args: unknown[]) => void }>} */
        const remaining = [];
        for (const entry of attached) {
            try { eventSource.removeListener?.(entry.evt, entry.handler); }
            catch (error) { errors.push(error); remaining.push(entry); }
        }
        attached.length = 0;
        attached.push(...remaining);
        if (errors.length === 1) throw errors[0];
        if (errors.length > 1) throw new AggregateError(errors, 'TauriTavern: Failed to detach forwarded Tavern events');
    };
}
