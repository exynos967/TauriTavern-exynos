// @ts-check

import {
    OVERSWIPE_BEHAVIOR,
    SWIPE_DIRECTION,
    SWIPE_SOURCE,
    SWIPE_STATE,
} from '../constants.js';
import { t } from '../i18n.js';
import { event_types, eventSource } from '../events.js';
import { INTERACTABLE_CONTROL_CLASS } from '../keyboard.js';
import { formatGenerationTimer, updateMessageGenerationInfo } from '../message-generation-info.js';
import { replaceTransientMesTextHtmlWithRuntimePolicy } from '../tauri/message/mes-text-write.js';
import { getAgentGenerationOptions } from '../tauritavern/agent/agent-generation-router.js';
import { getScriptRuntime } from './script-runtime.js';
import {
    getProjectedChatStateId,
    restoreChatMetadataProjectionSnapshot,
    syncBranchStateProjectionForActiveSwipe,
} from './variable-projection.js';
import {
    getChatScrollHeight,
    getChatScrollTop,
    setChatScrollTop,
} from './chat-surface-proxies.js';

/** @returns {any} */
function getToastr() {
    return /** @type {any} */ (globalThis).toastr;
}

/**
 * Creates a message's `swipes`, `swipe_id` and `swipe_info` if necessary.
 * @param {any} message
 * @returns {boolean} true if the message was updated.
 */
export function ensureSwipes(message) {
    let updated = false;
    if (message?.tt_swipe_cold) return updated;

    if (!message || typeof message !== 'object') {
        console.trace(`[ensureSwipes] failed. '${message}' is not an object.`);
        return updated;
    }

    //Small system messages, Tool turns, and user messages should not have swipes.
    if (message?.is_user || message?.role === 'tool' || Array.isArray(message?.tool_calls) || message?.extra?.isSmallSys) {
        return updated;
    }

    if (!Array.isArray(message.swipes)) {
        message.swipes = [message.mes ?? ''];
        updated = true;
    }

    if (typeof message.swipe_id !== 'number') {
        message.swipe_id = 0;
        updated = true;
    }

    /** @type {(index: number) => Record<string, any>} */
    const createSwipeInfo = (index) => (index === message.swipe_id
        ? {
            send_date: message.send_date,
            gen_started: message.gen_started,
            gen_finished: message.gen_finished,
            extra: {},
        }
        : {
            extra: {},
        });

    if (!Array.isArray(message.swipe_info)) {
        message.swipe_info = message.swipes.map((/** @type {any} */ _, /** @type {number} */ index) => createSwipeInfo(index));
        updated = true;
    }

    for (let i = 0; i < message.swipes.length; i++) {
        if (typeof message.swipes[i] !== 'string') {
            updated = true;
            console.warn('The message had a swipe that is not a string. It has has been set to \'\'.', message);
            message.swipes[i] = '';
        }
        if (!message.swipe_info[i] || typeof message.swipe_info[i] !== 'object') {
            updated = true;
            console.warn('The message had missing or invalid swipe_info for a swipe. It has been backfilled.', message);
            message.swipe_info[i] = createSwipeInfo(i);
        }
    }

    return updated;
}

/**
 * Syncs the current message and all its data into the swipe data at the given message ID (or the last message if no ID is given).
 *
 * If the swipe data is invalid in some way, this function will exit out without doing anything.
 * @param {number | null} [messageId=null] - The ID of the message to sync with the swipe data. If no ID is given, the last message is used.
 * @returns {boolean} Whether the message was successfully synced
 */
export function syncMesToSwipe(messageId = null) {
    const rt = getScriptRuntime();
    const chat = rt.chat;
    if (!chat.length) {
        return false;
    }

    const targetMessageId = messageId ?? chat.length - 1;
    if (targetMessageId >= chat.length || targetMessageId < 0) {
        console.warn(`[syncMesToSwipe] Invalid message ID: ${messageId}`);
        return false;
    }

    const targetMessage = chat[targetMessageId];
    if (!targetMessage) {
        return false;
    }

    // No swipe data there yet, exit out
    if (typeof targetMessage.swipe_id !== 'number') {
        return false;
    }
    // If swipes structure is invalid, exit out (for now?)
    if (!Array.isArray(targetMessage.swipe_info) || !Array.isArray(targetMessage.swipes)) {
        return false;
    }
    // If the swipe is not present yet, exit out (will likely be copied later)
    // "" is falsy. An empty string is a valid message.
    if (typeof targetMessage.swipes[targetMessage.swipe_id] !== 'string' || !targetMessage.swipe_info[targetMessage.swipe_id]) {
        return false;
    }

    const targetSwipeInfo = targetMessage.swipe_info[targetMessage.swipe_id];
    if (typeof targetSwipeInfo !== 'object') {
        return false;
    }

    // Only sync swipes if the chat is not pristine, so that macros in the greeting can resolve again on swipe
    if (rt.chat_metadata.tainted || chat.length > 1) {
        targetMessage.swipes[targetMessage.swipe_id] = targetMessage.mes;
    }

    targetSwipeInfo.send_date = targetMessage.send_date;
    targetSwipeInfo.gen_started = targetMessage.gen_started;
    targetSwipeInfo.gen_finished = targetMessage.gen_finished;
    targetSwipeInfo.extra = structuredClone(targetMessage.extra);

    return true;
}

/**
 * Syncs swipe data back to the message data at the given message ID (or the last message if no ID is given).
 * If the swipe ID is not provided, the current swipe ID in the message object is used.
 *
 * If the swipe data is invalid in some way, this function will exit out without doing anything.
 * @param {number | null} [messageId=null] - The ID of the message to sync with the swipe data. If no ID is given, the last message is used.
 * @param {number | null} [swipeId=null] - The ID of the swipe to sync. If no ID is given, the current swipe ID in the message object is used.
 * @param {any} [targetMessage=null] - The message object to sync instead of resolving one from `chat`.
 * @returns {boolean} Whether the swipe data was successfully synced to the message
 */
export function syncSwipeToMes(messageId = null, swipeId = null, targetMessage = null) {
    const rt = getScriptRuntime();
    const chat = rt.chat;
    if (!targetMessage && !chat.length) {
        return false;
    }

    if (!targetMessage) {
        const targetMessageId = messageId ?? chat.length - 1;
        if (targetMessageId >= chat.length || targetMessageId < 0) {
            console.warn(`[syncSwipeToMes] Invalid message ID: ${messageId}`);
            return false;
        }

        targetMessage = chat[targetMessageId];
    }

    if (!targetMessage) {
        return false;
    }

    if (swipeId !== null) {
        if (isNaN(swipeId) || swipeId < 0) {
            console.warn(`[syncSwipeToMes] Invalid swipe ID: ${swipeId}`);
            return false;
        }
        targetMessage.swipe_id = swipeId;
    }

    // No swipe data there yet, exit out
    if (typeof targetMessage.swipe_id !== 'number') {
        return false;
    }
    // If swipes structure is invalid, exit out
    if (!Array.isArray(targetMessage.swipes)) {
        return false;
    }

    // Backfill swipe_info if missing without copying another swipe's send_date.
    if (!Array.isArray(targetMessage.swipe_info)) {
        targetMessage.swipe_info = targetMessage.swipes.map(() => ({
            send_date: void 0,
            gen_started: void 0,
            gen_finished: void 0,
            extra: {},
        }));
    }

    const targetSwipeId = targetMessage.swipe_id;
    if (typeof targetMessage.swipes[targetSwipeId] !== 'string') {
        console.warn(`[syncSwipeToMes] Invalid swipe ID: ${targetSwipeId}`);
        return false;
    }

    const targetSwipeInfo = targetMessage?.swipe_info?.[targetSwipeId];
    const hasSwipeInfoObject = Boolean(targetSwipeInfo && typeof targetSwipeInfo === 'object' && !Array.isArray(targetSwipeInfo));
    if (!hasSwipeInfoObject) {
        console.warn(`[syncSwipeToMes] Invalid swipe info: ${targetSwipeId}`);
    }

    targetMessage.mes = targetMessage.swipes[targetSwipeId];
    if (hasSwipeInfoObject && targetSwipeInfo.send_date != null) {
        targetMessage.send_date = targetSwipeInfo.send_date;
    } else {
        delete targetMessage.send_date;
    }
    if (hasSwipeInfoObject && targetSwipeInfo.gen_started != null) {
        targetMessage.gen_started = targetSwipeInfo.gen_started;
    } else {
        delete targetMessage.gen_started;
    }
    if (hasSwipeInfoObject && targetSwipeInfo.gen_finished != null) {
        targetMessage.gen_finished = targetSwipeInfo.gen_finished;
    } else {
        delete targetMessage.gen_finished;
    }
    targetMessage.extra = (hasSwipeInfoObject && targetSwipeInfo.extra && typeof targetSwipeInfo.extra === 'object' && !Array.isArray(targetSwipeInfo.extra))
        ? structuredClone(targetSwipeInfo.extra)
        : {};

    return true;
}

/**
 * Sets or removes an attribute only when its current value differs.
 * @param {Element} element
 * @param {string} name
 * @param {string | null} value
 */
function syncElementAttr(element, name, value) {
    if (value === null) {
        if (element.hasAttribute(name)) {
            element.removeAttribute(name);
        }
    } else if (element.getAttribute(name) !== value) {
        element.setAttribute(name, value);
    }
}

/**
 * Update the swipe counter for mesId.
 * By default, the swipe counter's opacity will appear greyed out. The opacity is changed with CSS.
 * @param {number} mesId
 * @param {object} [options] Options
 * @param {any} [options.message=undefined] Swipe numbers from this message will be used instead of mesId.
 * @param {any} [options.messageElement=undefined] Target Element. Passing in the message's element will save a DOM query.
 */
export async function updateSwipeCounter(mesId, { message = undefined, messageElement = undefined } = {}) {
    const rt = getScriptRuntime();
    message ??= rt.chat[mesId];
    const root = messageElement instanceof HTMLElement
        ? messageElement
        : (messageElement?.[0] ?? rt.chatSurface.getMessageElement(mesId) ?? rt.chatElement[0]?.querySelector(`:scope > .mes[mesid="${mesId}"]`));

    //If the message does not have swipes, create them.
    if (ensureSwipes(message)) {
        syncMesToSwipe(mesId);
    }

    if (!(root instanceof HTMLElement)) {
        return;
    }

    const swipeCounterText = formatSwipeCounter((message?.swipe_id + 1), message?.swipes?.length);
    const swipeCounter = root.querySelector('.swipes-counter');
    const swipePickerButton = root.querySelector('.mes_swipe_picker');
    const canOpenSwipePicker = rt.canOpenSwipePickerForMessage(mesId);
    const canJumpToSwipe = rt.canJumpToSwipeForMessage(mesId);
    const swipeAction = canJumpToSwipe ? t`Click to jump to a swipe` : canOpenSwipePicker ? t`Click to view swipe history` : null;

    if (swipeCounter instanceof HTMLElement) {
        if (swipeCounter.textContent !== swipeCounterText) {
            swipeCounter.textContent = swipeCounterText;
        }
        if (swipeCounter.hidden) {
            swipeCounter.hidden = false;
        }
        swipeCounter.classList.toggle('swipe-picker-enabled', canOpenSwipePicker);
        swipeCounter.classList.toggle(INTERACTABLE_CONTROL_CLASS, canOpenSwipePicker);
        syncElementAttr(swipeCounter, 'role', canOpenSwipePicker ? 'button' : null);
        syncElementAttr(swipeCounter, 'aria-label', swipeAction);
        syncElementAttr(swipeCounter, 'aria-description', canOpenSwipePicker ? swipeCounterText : null);
        syncElementAttr(swipeCounter, 'title', swipeAction);
        if (!canOpenSwipePicker && swipeCounter.hasAttribute('tabindex')) {
            swipeCounter.removeAttribute('tabindex');
        }
    }
    rt.setElementDisplayVisible(swipePickerButton, canOpenSwipePicker);
}

/**
 * Returns true if messages are generally swipeable.
 * @returns {boolean}
 */
export function isSwipingAllowed() {
    const rt = getScriptRuntime();
    return (
        //Swipe cannot be called on an empty chat.
        rt.chat.length !== 0 &&
        //The swipes setting must be enabled, and swipes can't be hidden.
        rt.swipes && !rt.swipesHidden &&
        //Cannot swipe while generating.
        !rt.isGenerating() &&
        //If mid-swipe, the message cannot be swiped.
        rt.swipeState === SWIPE_STATE.NONE
    );
}

/**
 * Returns true if the message is swipeable.
 * This does not check if messages are generally swipeable. See isSwipingAllowed().
 * This does not check if the swipes exist or are valid.
 * @param {number} messageId The message Id to check.
 * @param {any} [message=undefined] If undefined, then the message checks will be skipped.
 * @returns {boolean}
 */
export function isMessageSwipeable(messageId, message = undefined) {
    const rt = getScriptRuntime();
    message ??= rt.chat[messageId];

    //If the message does not have swipes, create them.
    if (ensureSwipes(message)) {
        syncMesToSwipe(messageId);
    }

    if (
        //Only messages below the currently edited message can be swiped, if it's not mid-swipe edit.
        ((messageId > (rt.this_edit_mes_id ?? -1)) && (rt.swipeState != SWIPE_STATE.EDITING)) &&

        //If the message is the last message, and it exists.
        (messageId === rt.chat.length - 1) &&
        (message &&
            message.role !== 'tool' &&
            !Array.isArray(message.tool_calls) &&
            //Small system messages cannot be swiped.
            !(message?.extra?.isSmallSys) &&
            //Some messages, like the welcome screen, are not swipeable.
            !(message?.extra?.swipeable === false) &&
            //User messages are not swipeable.
            !message.is_user
        )
    ) {
        // The message is swipeable.
        return true;
    } else {
        // The message is not swipeable.
        return false;
    }
}

/**
 * Returns the message's behavior when swiped past it's last branch.
 * This does not check if the message can currently be swiped. See isMessageSwipeable().
 * This does not check if messages are generally swipeable. See isSwipingAllowed().
 * This does not check if the swipes exist or are valid.
 * @param {number} messageId The message Id to check.
 * @param {any} [message=undefined] If defined, this will be used instead of chat[messageId].
 * @returns {string}
 */
export function getOverswipeBehavior(messageId, message = undefined) {
    const rt = getScriptRuntime();
    message ??= rt.chat[messageId];

    const isPristine = !rt.chat_metadata?.tainted;
    const isGreeting = messageId === 0;

    //Do not override explicitly set overswipe_behavior.
    if (typeof message?.extra?.overswipe_behavior == 'string') return message.extra.overswipe_behavior;
    //Some messages, like the welcome screen, are not swipeable.
    else if (message?.extra?.swipeable === false) return OVERSWIPE_BEHAVIOR.NONE;
    //Small System messages can't be swiped.
    else if (message?.extra?.isSmallSys) return OVERSWIPE_BEHAVIOR.NONE;
    //The first message in a priistine chat will loop. It's chevrons will always be visible https://github.com/SillyTavern/SillyTavern/pull/4712#issuecomment-3557893373
    else if (isGreeting && isPristine) return OVERSWIPE_BEHAVIOR.PRISTINE_GREETING;
    //Non-user and non-prompt hidden messages will regenerate.
    else if (!message?.is_user && !message?.is_system) return OVERSWIPE_BEHAVIOR.REGENERATE;
    //By default, all other messages will loop. Their swipe chevrons will only be shown if there is more than one swipe.
    else { return OVERSWIPE_BEHAVIOR.LOOP; }
}

/**
 * Refreshes all swipe buttons and updates their swipe counters.
 * This is the external compatibility and full-repair entry point. New internal callers must use refreshActiveSwipeButtons().
 * @param {boolean} [updateCounters=false] When true, the swipe counters will also be updated. Typically redundant because addOneMessage updates the counters.
 * @param {boolean} [fade=true] By default, the chevrons fade in and out.
 * @returns {boolean | undefined}
 */
export function refreshSwipeButtons(updateCounters = false, fade = true) {
    if (!syncSwipeButtonVisibility()) return false;

    const rt = getScriptRuntime();
    rt.swipeableMessageId = null;
    refreshSwipeButtonElements(rt.chatElement.children('.mes[mesid]'), updateCounters, fade);
}

/** @returns {boolean} Whether message-level swipe state should be refreshed. */
function syncSwipeButtonVisibility() {
    const rt = getScriptRuntime();
    //Never show swipe buttons on an empty chat.
    if (rt.chat?.length === 0) return false;

    const allowed = isSwipingAllowed();
    document.body.classList.toggle('hideAllSwipeButtons', !allowed);
    return allowed;
}

/**
 * @param {Iterable<HTMLElement>} messageElements
 * @param {boolean} updateCounters
 * @param {boolean} fade
 */
function refreshSwipeButtonElements(messageElements, updateCounters, fade) {
    const rt = getScriptRuntime();
    //Group each message.
    for (const div of messageElements) {
        const messageId = Number(div.getAttribute('mesid'));

        const message = rt.chat[messageId];

        //Chevrons should not fade-in during printMessages. //https://github.com/SillyTavern/SillyTavern/pull/4712#issuecomment-3539315919
        div.classList.toggle('fade', fade);

        if (isMessageSwipeable(messageId, message)) {
            rt.swipeableMessageId = messageId;

            //If a right swipe would trigger a generation or loop to the first swipe.
            const isLastSwipe = (message?.swipes?.length ?? 1) - 1 <= (message?.swipe_id ?? 0);
            const hasSwipes = (message?.swipes?.length > 1);
            const overswipe = getOverswipeBehavior(messageId, message);
            const swipePickerButton = div.querySelector('.mes_swipe_picker');
            const canOpenSwipePicker = rt.canOpenSwipePickerForMessage(messageId);

            // Chevrons should always be shown on pristine greetings: https://github.com/SillyTavern/SillyTavern/pull/4712#issuecomment-3557893373
            const pristineGreeting = overswipe == OVERSWIPE_BEHAVIOR.PRISTINE_GREETING;

            //The swipe button will be shown if an overswipe would trigger REGENERATE or EDIT_GENERATE.
            const isOverswipeable = isLastSwipe &&
                overswipe == OVERSWIPE_BEHAVIOR.REGENERATE ||
                overswipe == OVERSWIPE_BEHAVIOR.EDIT_GENERATE;

            div.classList.toggle('last_swipe', isOverswipeable);

            //If there's only one swipe, the left arrow should not be shown.
            div.classList.toggle('swipes_visible', hasSwipes || pristineGreeting);
            rt.setElementDisplayVisible(swipePickerButton, canOpenSwipePicker);

            //updateSwipeCounter does not need to be awaited, It can run a bit later.
            if (updateCounters) updateSwipeCounter(messageId, { message, messageElement: div });
        } else {
            if (rt.swipeableMessageId === messageId) rt.swipeableMessageId = null;

            //Hide all messages that are not swipeable.
            div.classList.remove('swipes_visible', 'last_swipe');
            rt.setElementDisplayVisible(div.querySelector('.mes_swipe_picker'), rt.canOpenSwipePickerForMessage(messageId));
        }
    }
}

/**
 * Refreshes the only messages whose swipe state can change during an incremental update.
 * @param {readonly number[]} [messageIds=[]] Additional changed message IDs.
 * @param {boolean} [fade=true] By default, the chevrons fade in and out.
 */
export function refreshActiveSwipeButtons(messageIds = [], fade = true) {
    if (!syncSwipeButtonVisibility()) return false;

    const rt = getScriptRuntime();
    /** @type {Set<number>} */
    const changedMessageIds = new Set();
    if (rt.swipeableMessageId !== null) changedMessageIds.add(rt.swipeableMessageId);
    changedMessageIds.add(rt.chat.length - 1);
    for (const messageId of messageIds) {
        changedMessageIds.add(messageId);
    }

    const messageElements = [...changedMessageIds]
        .map(messageId => rt.chatSurface.getMessageElement(messageId))
        .filter(Boolean);
    refreshSwipeButtonElements(messageElements, false, fade);
}

/**
 * This function is misleadingly named. It allows generation then refreshes the swipe buttons and counters.
 */
export function showSwipeButtons() {
    getScriptRuntime().swipesHidden = false;
    refreshActiveSwipeButtons();
}

/**
 * This function is misleadingly named. It blocks generation then refreshes the swipe buttons and counters.
 * @param {object} [options] Options
 * @param {boolean} [options.hideCounters=false] Also hide the swipes counter.
 */
export function hideSwipeButtons({ hideCounters = false } = {}) {
    const rt = getScriptRuntime();
    rt.swipesHidden = true;
    refreshActiveSwipeButtons();

    if (hideCounters === true) {
        rt.chatElement.find('.last_mes .swipes-counter').prop('hidden', true);
    }
}

/**
 * Deletes a swipe from the chat.
 *
 * @param {number | null} [swipeId = null] - The ID of the swipe to delete. If not provided, the current swipe will be deleted.
 * @param {number} [messageId] - The ID of the message to delete from. If not provided, the last message will be targeted.
 * @returns {Promise<number | undefined>} - The ID of the new swipe after deletion.
 */
export async function deleteSwipe(swipeId = null, messageId = getScriptRuntime().chat.length - 1) {
    const rt = getScriptRuntime();
    const toastr = getToastr();

    if (swipeId != null) {
        swipeId = Number(swipeId);
        if (!Number.isInteger(swipeId) || swipeId < 0) {
            toastr.warning(t`Invalid swipe ID.`);
            return;
        }
    }

    const message = rt.chat[messageId];
    if (!message || !Array.isArray(message.swipes) || !message.swipes.length) {
        toastr.warning(t`No messages to delete swipes from.`);
        return;
    }

    if (message.swipes.length <= 1) {
        toastr.warning(t`Can't delete the last swipe.`);
        return;
    }

    swipeId = Number(swipeId ?? message.swipe_id ?? 0);
    const currentSwipeId = rt.clamp(Number(message.swipe_id ?? 0), 0, message.swipes.length - 1);

    if (!Number.isInteger(swipeId) || swipeId < 0 || swipeId >= message.swipes.length) {
        toastr.warning(t`Invalid swipe ID: ${swipeId + 1}`);
        return;
    }

    const sessionGuard = rt.captureChatSessionGuard(message);
    if (!await rt.hydrateChatMessageSwipes(messageId)) return;
    if (!rt.isSameActiveChatSession(sessionGuard) || rt.chat[messageId] !== message) {
        return;
    }

    let newSwipeId;
    if (swipeId < currentSwipeId) {
        newSwipeId = currentSwipeId - 1;
    } else if (swipeId > currentSwipeId) {
        newSwipeId = currentSwipeId;
    } else {
        // Select the next swipe, or the one before if it was the last one.
        newSwipeId = Math.min(swipeId, message.swipes.length - 2);
        const replacementSwipeId = newSwipeId < swipeId ? newSwipeId : newSwipeId + 1;
        if (typeof message.swipes[replacementSwipeId] !== 'string') {
            toastr.warning(t`Invalid swipe ID: ${replacementSwipeId + 1}`);
            return;
        }
    }

    const preDeleteSnapshot = {
        swipes: structuredClone(message.swipes),
        swipe_info: message.swipe_info !== undefined ? structuredClone(message.swipe_info) : undefined,
        variables: message.variables !== undefined ? structuredClone(message.variables) : undefined,
        swipe_id: message.swipe_id,
        mes: message.mes,
        send_date: message.send_date,
        gen_started: message.gen_started,
        gen_finished: message.gen_finished,
        extra: structuredClone(message.extra),
        metaVariables: rt.chat_metadata.variables !== undefined ? structuredClone(rt.chat_metadata.variables) : undefined,
        projectedStateId: getProjectedChatStateId(rt.chat_metadata),
        timedSnake: rt.chat_metadata.timed_world_info !== undefined ? structuredClone(rt.chat_metadata.timed_world_info) : undefined,
        timedCamel: rt.chat_metadata.timedWorldInfo !== undefined ? structuredClone(rt.chat_metadata.timedWorldInfo) : undefined,
        tainted: rt.chat_metadata.tainted,
    };
    const restoreDeleteSwipeSnapshot = () => {
        if (!rt.isSameActiveChatSession(sessionGuard) || rt.chat[messageId] !== message) {
            return;
        }
        message.swipes = preDeleteSnapshot.swipes;
        if (preDeleteSnapshot.swipe_info === undefined) delete message.swipe_info;
        else message.swipe_info = preDeleteSnapshot.swipe_info;
        if (preDeleteSnapshot.variables === undefined) delete message.variables;
        else message.variables = preDeleteSnapshot.variables;
        message.swipe_id = preDeleteSnapshot.swipe_id;
        message.mes = preDeleteSnapshot.mes;
        message.send_date = preDeleteSnapshot.send_date;
        message.gen_started = preDeleteSnapshot.gen_started;
        message.gen_finished = preDeleteSnapshot.gen_finished;
        message.extra = preDeleteSnapshot.extra;
        restoreChatMetadataProjectionSnapshot({
            prevMetaVariables: preDeleteSnapshot.metaVariables,
            prevProjectedStateId: preDeleteSnapshot.projectedStateId,
            prevTimedSnake: preDeleteSnapshot.timedSnake,
            prevTimedCamel: preDeleteSnapshot.timedCamel,
        });
        rt.chat_metadata.tainted = preDeleteSnapshot.tainted;
        rt.bumpChatStateMutationEpoch();
    };

    const deletedSwipeExtra = message.swipe_info?.[swipeId]?.extra;
    const deletedAgentStateIds = rt.collectAgentPersistStateIdsFromExtra(deletedSwipeExtra);
    /** @type {string[]} */
    const deletedBranchStateIds = [];
    rt.collectBranchStateIdFromExtra(deletedSwipeExtra, deletedBranchStateIds);
    message.swipes.splice(swipeId, 1);

    if (Array.isArray(message.swipe_info) && message.swipe_info.length) {
        message.swipe_info.splice(swipeId, 1);
    }
    if (Array.isArray(message.variables) && swipeId < message.variables.length) {
        message.variables.splice(swipeId, 1);
    }

    rt.chat_metadata.tainted = true;

    messageId = Number(messageId);
    swipeId = Number(swipeId);
    message.swipe_id = newSwipeId;
    rt.bumpChatStateMutationEpoch();
    const deletedCurrentSwipe = swipeId === currentSwipeId;
    if (deletedCurrentSwipe && !syncSwipeToMes(messageId, newSwipeId, message)) {
        restoreDeleteSwipeSnapshot();
        throw new Error(`Failed to select swipe ${newSwipeId} after deleting swipe ${swipeId} from message ${messageId}`);
    }
    if (deletedCurrentSwipe) {
        try {
            await syncBranchStateProjectionForActiveSwipe(messageId, { throwOnError: true });
        } catch (error) {
            const err = /** @type {any} */ (error);
            if (rt.isSameActiveChatSession(sessionGuard) && rt.chat[messageId] === message) {
                restoreDeleteSwipeSnapshot();
                toastr.error(t`Failed to load branch state after deleting swipe: ${err?.message ?? err}`);
            } else {
                console.warn('Skipped rollback for failed swipe delete after chat switch', error);
            }
            return currentSwipeId;
        }
        if (!rt.isSameActiveChatSession(sessionGuard) || rt.chat[messageId] !== message) {
            return currentSwipeId;
        }
    }
    await eventSource.emit(event_types.MESSAGE_SWIPE_DELETED, { messageId, swipeId, newSwipeId });
    if (!rt.isSameActiveChatSession(sessionGuard) || rt.chat[messageId] !== message) {
        return newSwipeId;
    }

    if (deletedCurrentSwipe && rt.chatSurface.getMessageElement(messageId)) {
        const direction = (swipeId <= newSwipeId) ? SWIPE_DIRECTION.RIGHT : SWIPE_DIRECTION.LEFT;
        // Animate swipe and swap displayed message when the currently visible swipe was deleted.
        await swipe(null, direction, {
            source: SWIPE_SOURCE.DELETE,
            repeated: false,
            forceMesId: messageId,
            forceSwipeId: newSwipeId,
            sessionGuard,
        });
    } else {
        if (deletedCurrentSwipe) {
            await eventSource.emit(event_types.MESSAGE_SWIPED, messageId);
            if (!rt.isSameActiveChatSession(sessionGuard) || rt.chat[messageId] !== message) {
                return newSwipeId;
            }
        }
        await updateSwipeCounter(messageId);
        if (messageId !== rt.chat.length - 1) {
            await updateSwipeCounter(rt.chat.length - 1);
        }
        refreshActiveSwipeButtons([messageId]);
    }

    if (!rt.isSameActiveChatSession(sessionGuard) || rt.chat[messageId] !== message) {
        return newSwipeId;
    }
    await rt.saveChatConditional();
    try {
        const deleteSwipeStableChatId = await sessionGuard.stableChatIdPromise;
        const stateApi = /** @type {any} */ (window.__TAURITAVERN__?.api?.chat?.state);
        const allDeletedIds = Array.from(new Set([...deletedAgentStateIds, ...deletedBranchStateIds]));
        if (stateApi?.prunePersistedChatStates) {
            await rt.pruneBranchStatesAfterDeletion(allDeletedIds, sessionGuard.chatRef, deleteSwipeStableChatId);
        } else if (sessionGuard.chatRef?.kind === 'character') {
            await rt.pruneAgentPersistentStatesAfterDeletion(deletedAgentStateIds, sessionGuard.chatRef);
        }
    } catch (error) {
        // The swipe deletion is already persisted; GC refusal (e.g. active Agent run) must not mask success.
        console.warn('Skipped persistent-state cleanup for deleted swipe', error);
    }

    return newSwipeId;
}

/**
 * Formats a counter for a swipe view.
 * @param {number} current The current number of items.
 * @param {number} total The total number of items.
 * @returns {string} The formatted counter.
 */
function formatSwipeCounter(current, total) {
    if (isNaN(current) && isNaN(total)) {
        return '';
    }
    return `${!isNaN(current) ? current : '?'}\u200b/\u200b${!isNaN(total) ? total : '?'}`;
}

/**
 * Handles the swipe event.
 * @param {any} event Event.
 * @param {string} direction The direction to swipe.
 * @param {object} [params] Additional parameters.
 * @param {string} [params.source] The source of the swipe event.
 * @param {boolean} [params.repeated] Is the swipe event repeated.
 * @param {any} [params.message] The chat message to swipe.
 * @param {number} [params.forceMesId] The message id to swipe.
 * @param {number} [params.forceSwipeId] The target swipe_id. When out of range, it will be looped or clamped.
 * @param {number} [params.forceDuration] Overwrites the default swipe duration.
 * @param {any} [params.sessionGuard=null]
 */
export async function swipe(
    event,
    direction,
    {
        source,
        repeated,
        message = getScriptRuntime().chat[getScriptRuntime().chat.length - 1],
        forceMesId,
        forceSwipeId,
        forceDuration,
        sessionGuard: externalSessionGuard = null,
    } = {},
) {
    const rt = getScriptRuntime();
    const toastr = getToastr();

    if (rt.chat.length === 0) {
        console.warn('Swipe was called on an empty chat.');
        return;
    }

    let messageIndex;

    //Only set messageIndex if message exists because -1 is truthy.
    if (message) {
        messageIndex = rt.chat.indexOf(message);
        if (messageIndex === -1 && typeof (forceMesId) != 'number') {
            console.error(`The message must exist in chat. ${message};`);
            return;
        }
    }

    const mesId = Number(forceMesId ?? event?.currentTarget?.closest('.mes')?.getAttribute('mesid') ?? messageIndex ?? rt.chat.length - 1);
    const swipeTargetMessage = rt.chat[mesId] ?? null;
    const swipeSessionGuard = externalSessionGuard ?? rt.captureChatSessionGuard(swipeTargetMessage);
    const isSwipeSessionValid = () => rt.isSameActiveChatSession(swipeSessionGuard) && rt.chat[mesId] === swipeTargetMessage;

    if (source !== undefined && [SWIPE_SOURCE.DELETE, SWIPE_SOURCE.BACK, SWIPE_SOURCE.AUTO_SWIPE, SWIPE_SOURCE.SLASH_COMMAND, SWIPE_SOURCE.SWIPE_PICKER].includes(source)) {
        console.info(`The ${direction} swipe source on message #${mesId} is ${source}, Most checks have been bypassed. `);
    } else {
        //Only show an error if swipes are not hidden and a message is generating.
        if (rt.isGenerating() && (rt.swipes && !rt.swipesHidden && (rt.swipeState === SWIPE_STATE.NONE))) {
            toastr.warning(t`Cannot swipe while generating. Stop the request and try again.`, t`Swipe aborted`);
            return;
        }
        //Only allow one concurrent swipe.
        if (!isSwipingAllowed()) {
            console.info('The swipe has been ignored messages cannot currently be swiped.');
            return;
        }
        if (!isMessageSwipeable(mesId, message)) {
            console.info(`Message #${mesId} cannot be swiped. ${message}`);
            return;
        }
    }

    const thisMesDiv = rt.chatElement.children('.mes').filter(`[mesid="${mesId}"]`);
    const thisMesText = thisMesDiv.find('.mes_block .mes_text');
    const thisMesDivHeight = thisMesDiv[0]?.scrollHeight;
    const thisMesTextHeight = thisMesText[0]?.scrollHeight;
    if (![thisMesDiv.length, thisMesText.length].every(num => num > 0)) {
        console.error(`Message #${mesId}'s DOM element is not valid.`);
        return;
    }

    // Preserve knowledge of unrelated pending edits before cancelling debounced timer.
    const hadUnrelatedPendingDebouncedSave = Boolean(
        rt.chatSaveTimeout
        && rt.pendingChatSaveTask
        && !rt.isMatchingPendingChatSaveKind(rt.pendingChatSaveKind, { kind: 'swipe', msgIdx: mesId }),
    );
    const hadPersistedSwipes = Array.isArray(rt.chat[mesId]?.swipes)
        && rt.chat[mesId].swipes.length > 1
        && typeof rt.chat[mesId].swipe_id === 'number';
    const originalSwipeCount = hadPersistedSwipes ? rt.chat[mesId].swipes.length : 0;

    // Cancel pending save to prevent accidental swipe_id overwrites.
    rt.cancelDebouncedChatSave();

    /** @type {Promise<any> | undefined} */
    let generation;
    let saveSeqBeforeGen = rt.completedChatSaveSeq;
    const originalSwipeId = Number(rt.chat[mesId]?.swipe_id ?? 0);
    let newSwipeId = Number(forceSwipeId ?? originalSwipeId);

    /**
     * Calculates the next swipe duration with how many swipes have been repeated.
     * @param {number} animDuration
     * @returns {number} The adjusted swipe duration.
     */
    function getSwipeDuration(animDuration) {
        const now = performance.now();
        const resetTime = animDuration * 2 + 300;

        //Reset the counter if the last swipe was more than half a second ago.
        if (now - rt.lastSwipeInfo.now >= resetTime || direction !== rt.lastSwipeInfo.direction) rt.recentSwipes = 0;
        rt.recentSwipes = rt.recentSwipes + 1;
        rt.lastSwipeInfo = { now, direction };

        //At 4 swipes, animation_duration will be halved.
        const sigmoid = 1 / (1 + Math.exp(rt.recentSwipes - 4));

        return animDuration * sigmoid;
    }

    const swipeDuration = forceDuration ?? getSwipeDuration(rt.animation_duration);

    //The offscreen messages may be visible if the user resizes the viewport during a swipe.
    const thisMesDivWidth = thisMesDiv.width() + 30;
    let swipeRange = (direction === SWIPE_DIRECTION.RIGHT) ? -thisMesDivWidth : thisMesDivWidth;

    /**
     * Waits for the generation to end, reverts the swipe if swipe_id has not changed.
     * @param {boolean} [revert=false] Attept to revert the swipe without saving.
     * @param {{ skipSave?: boolean }} [options]
     */
    async function endSwipe(revert = false, { skipSave = false } = {}) {
        if (!isSwipeSessionValid()) {
            return;
        }
        //Wait for the generation to end.
        try {
            //`mes_buttons` need to be hidden until the animation completes.
            if (generation) {
                document.body.dataset.swiping = 'true';
                await generation;
            }
        } catch (error) {
            console.warn(`Swipe failed, Swiping back. ${error}`);
        }
        if (!isSwipeSessionValid()) {
            return;
        }

        //Clamp Id between swipes.
        let clampedId = rt.clamp(rt.chat[mesId].swipe_id, 0, Math.max(0, rt.chat[mesId].swipes.length - 1));

        await updateSwipeCounter(mesId);
        if (!isSwipeSessionValid()) {
            return;
        }
        //Fallback.
        if (mesId !== rt.chat.length - 1) {
            await updateSwipeCounter(rt.chat.length - 1);
            if (!isSwipeSessionValid()) {
                return;
            }
        }

        // If swipe_id has not changed, give the user feedback.
        if (clampedId == originalSwipeId && source != SWIPE_SOURCE.DELETE) {
            try {
                //Shake 700/140=5px
                rt.shakeElement(thisMesDiv, -swipeRange / 140, rt.animation_duration, 'ease-in');
                //Flash red.
                const flashTime = Math.max(rt.animation_duration * 2, 100);
                await Promise.race([thisMesDiv.find('.swipes-counter').animate({ color: 'red' }, flashTime).animate({ color: '' }).promise(), rt.createTimeout(flashTime * 4, `The shake animation did not end within ${flashTime * 4}ms`)].filter(Boolean));
            } catch (error) {
                console.warn(error);
            }
            if (!isSwipeSessionValid()) {
                return;
            }
        }

        //If the id is not within bounds, Swipe back.
        if (rt.chat[mesId]?.swipe_id !== clampedId || revert) {
            // Prevent recursion.
            if (source != SWIPE_SOURCE.BACK) {
                source = SWIPE_SOURCE.BACK;
                rt.chat[mesId].swipe_id = clampedId;

                //Update the chat.
                await loadFromSwipeId(mesId, rt.chat[mesId].swipe_id);
                if (!isSwipeSessionValid()) {
                    return;
                }
                await rt.redisplayChat({ startIndex: mesId });
            } else {
                await rt.Popup.show.confirm(
                    t`ERROR: <code>syncSwipeToMes</code> has failed to revert the failed ${direction} swipe on message #${mesId}.`,
                    t`<p>After you click OK, the chat will be reloaded to prevent data corruption.</p>`,
                    { okButton: 'OK', cancelButton: false },
                );
                console.trace(`Error! Recursion detected when reverting failed ${direction} swipe on message #${mesId}. Something has broken.`);
                if (isSwipeSessionValid()) {
                    await rt.reloadCurrentChat();
                }
            }
            //Out of bounds swipes should not be saved.
        } else if (source != SWIPE_SOURCE.BACK && !skipSave) {
            // Avoid scheduling a redundant debounced save when generation already committed a checkpoint.
            if (!generation || rt.completedChatSaveSeq === saveSeqBeforeGen) {
                const isExistingSwipeSwitch = !generation
                    && !hadUnrelatedPendingDebouncedSave
                    && source !== SWIPE_SOURCE.DELETE
                    && hadPersistedSwipes
                    && clampedId !== originalSwipeId
                    && clampedId >= 0
                    && clampedId < originalSwipeCount;
                if (isExistingSwipeSwitch) {
                    rt.scheduleDebouncedGranularChatSave(
                        { kind: 'swipe', msgIdx: mesId, swipeId: clampedId },
                        () => rt.saveChatSwipeSwitch(mesId, clampedId),
                    );
                } else {
                    rt.saveChatDebounced();
                }
            }
        }
    }

    /**
     * @param {number} targetSwipeId
     */
    async function standardSwipe(targetSwipeId) {
        //If swipe_id has changed, or the source is being deleted.
        if (targetSwipeId !== originalSwipeId || source == SWIPE_SOURCE.DELETE || source == SWIPE_SOURCE.BACK) {
            //Update the chat.
            if (await loadFromSwipeId(mesId, targetSwipeId) === false) {
                return;
            }
            //Transition to the new chat.
            await animateSwipe();
        }
        await endSwipe();
    }

    /**
     * Removes a message's extra and gen times.
     * @param {any} targetMessage
     */
    function clearMessageData(targetMessage) {
        if (targetMessage.extra && typeof targetMessage.extra === 'object') {
            delete targetMessage.extra.memory;
            delete targetMessage.extra.display_text;
            delete targetMessage.extra.media;
            delete targetMessage.extra.inline_image;
            delete targetMessage.extra.files;
            delete targetMessage.extra.fileLength;
            delete targetMessage.extra.generationType;
            delete targetMessage.extra.negative;
            delete targetMessage.extra.title;
            delete targetMessage.extra.append_title;
            if (targetMessage.extra.tauritavern && typeof targetMessage.extra.tauritavern === 'object') {
                delete targetMessage.extra.tauritavern.stateId;
                delete targetMessage.extra.tauritavern.messageVars;
                delete targetMessage.extra.tauritavern.agent;
                if (Object.keys(targetMessage.extra.tauritavern).length === 0) {
                    delete targetMessage.extra.tauritavern;
                }
            }
        }
        delete targetMessage.gen_started;
        delete targetMessage.gen_finished;
    }

    /**
     * Sets the message to the newSwipeId and loads it.
     * @param {number} targetMesId
     * @param {number} targetSwipeId
     */
    async function loadFromSwipeId(targetMesId, targetSwipeId) {
        const targetMessage = rt.chat[targetMesId];
        const sessionGuard = rt.captureChatSessionGuard(targetMessage);
        const snapshot = {
            swipe_id: targetMessage.swipe_id,
            mes: targetMessage.mes,
            send_date: targetMessage.send_date,
            gen_started: targetMessage.gen_started,
            gen_finished: targetMessage.gen_finished,
            extra: structuredClone(targetMessage.extra),
            variables: targetMessage.variables !== undefined ? structuredClone(targetMessage.variables) : undefined,
            metaVariables: rt.chat_metadata.variables !== undefined ? structuredClone(rt.chat_metadata.variables) : undefined,
            projectedStateId: getProjectedChatStateId(rt.chat_metadata),
            timedSnake: rt.chat_metadata.timed_world_info !== undefined ? structuredClone(rt.chat_metadata.timed_world_info) : undefined,
            timedCamel: rt.chat_metadata.timedWorldInfo !== undefined ? structuredClone(rt.chat_metadata.timedWorldInfo) : undefined,
        };

        //Update the swipe_id.
        targetMessage.swipe_id = targetSwipeId;

        clearMessageData(targetMessage);

        //Load from swipes.
        if (syncSwipeToMes(targetMesId, targetSwipeId) == false) {
            let errorMessage = t`When swiping ${direction} on message ${targetMesId}, syncSwipeToMes has returned false. Attempting to swipe back!`;
            toastr.error(errorMessage);

            targetMessage.swipe_id = originalSwipeId;
            await endSwipe(true);
            return false;
        }
        rt.bumpChatStateMutationEpoch();
        try {
            await syncBranchStateProjectionForActiveSwipe(targetMesId, { throwOnError: true });
        } catch (error) {
            const err = /** @type {any} */ (error);
            if (!rt.isSameActiveChatSession(sessionGuard) || rt.chat[targetMesId] !== targetMessage) {
                console.warn('Skipped swipe rollback after chat switch', error);
                return false;
            }
            // Roll back message and metadata snapshot so swipe text and branch state never diverge.
            targetMessage.swipe_id = snapshot.swipe_id;
            targetMessage.mes = snapshot.mes;
            targetMessage.send_date = snapshot.send_date;
            targetMessage.gen_started = snapshot.gen_started;
            targetMessage.gen_finished = snapshot.gen_finished;
            targetMessage.extra = snapshot.extra;
            if (snapshot.variables === undefined) {
                delete targetMessage.variables;
            } else {
                targetMessage.variables = snapshot.variables;
            }
            restoreChatMetadataProjectionSnapshot({
                prevMetaVariables: snapshot.metaVariables,
                prevProjectedStateId: snapshot.projectedStateId,
                prevTimedSnake: snapshot.timedSnake,
                prevTimedCamel: snapshot.timedCamel,
            });
            rt.bumpChatStateMutationEpoch();
            toastr.error(t`Failed to load branch state for swipe #${targetSwipeId + 1}: ${err?.message ?? err}`);
            await endSwipe(true);
            return false;
        }
        return true;
    }

    /**
     * Animates a swipe for all messages >= mesId.
     * @param {number} targetMesId
     * @param {object} [params]
     * @param {string} [params.xStart='0px']
     * @param {string} [params.xEnd='0px']
     * @param {number} [params.duration]
     * @param {string} [params.classes=''] Additional CSS classes to target during the swipe.
     * @param {boolean} [params.freeze=false] When true, do not remove the class from the animation, leaving it stuck at xEnd.
     * @returns {Promise<boolean | Function | undefined>} endSlide unfreezes the messages from xEnd.
     */
    async function animateSwipeTransition(targetMesId, { xStart = '0px', xEnd = '0px', duration = rt.animation_duration, classes = '', freeze = false } = {}) {
        // If the animation_duration is zero, the 'animationend' promise will never resolve.
        //Skip the animation if it's faster than 50ms.
        if (duration <= 50) return;

        //Select MAXIMUM_ANIMATED messages after mesId. Ideally, only visible messages would be animated.
        const MAXIMUM_ANIMATED = 100;

        const messages = rt.chatElement.children('.mes');
        const swipedMessagesDiv = messages.filter((/** @type {number} */ _index, /** @type {HTMLElement} */ div) => {
            const divMessageId = Number(div.getAttribute('mesid'));

            return (divMessageId < targetMesId + MAXIMUM_ANIMATED && divMessageId >= targetMesId);
        });
        if (swipedMessagesDiv.length > 0) {
            let swipeClasses = '.mes_block, .mesAvatarWrapper';
            swipeClasses += classes;

            //Select only the target classes.
            const swipedElementsDiv = swipedMessagesDiv.children(swipeClasses);
            if (swipedElementsDiv.length > 0) {
                //This is a global variable, only one swipe transition can occur concurrently.
                document.documentElement.style.setProperty('--slide-mes-x-start', xStart);
                document.documentElement.style.setProperty('--slide-mes-x-end', xEnd);
                document.documentElement.style.setProperty('--slide-mes-x-duration', `${duration}ms`);

                //The class must be removed to unfreze previous slides.
                swipedElementsDiv.removeClass('slide');
                //CSS starts the animation.
                void swipedElementsDiv[0].offsetWidth;
                swipedElementsDiv.addClass('slide');

                const endSlide = () => {
                    //Remove the style when done.
                    swipedElementsDiv.removeClass('slide');

                    document.documentElement.style.setProperty('--slide-mes-x-start', '');
                    document.documentElement.style.setProperty('--slide-mes-x-end', '');
                    document.documentElement.style.setProperty('--slide-mes-duration', '');
                    return true;
                };
                //Wait for the animation's end. https://developer.mozilla.org/en-US/docs/Web/API/Animation/finished
                const animations = swipedElementsDiv[0]?.getAnimations() ?? [];
                const animation = animations.filter((/** @type {Animation} */ a) => a instanceof globalThis.CSSAnimation && a.animationName == 'slide')[0];
                try {
                    await Promise.race([animation?.finished, rt.createTimeout(duration * 2, `The ${duration}ms swipe animation has not ended after ${duration * 2}ms. It has been skipped.`)].filter(Boolean));
                } catch (error) {
                    console.warn(error);
                }

                //If not frozen, end the slide now.
                return freeze ? endSlide : endSlide();
            }
        }
        console.warn(`No animatable messages were found after message #${targetMesId}.`);
        return false;
    }

    /** @param {any} mesDiv */
    function getMessageBottomHeight(mesDiv) {
        const thisMesRect = mesDiv[0].getBoundingClientRect();
        //Scroll position + Chat height = Bottom of chat height.
        const chatBottom = getChatScrollTop() - rt.chatElement.height();
        //Message offset from viewport top + height = Bottom of message offset.
        const messageBottom = thisMesRect.top + mesDiv.height();
        // Bottom of chat + Bottom of message offset = target scroll position.
        const scrollHeight = (chatBottom + messageBottom);
        return scrollHeight;
    }

    /** @param {any} mesDiv */
    function expandNewMessage(mesDiv) {
        //Only scroll if the view is not near the bottom.
        const is_animation_scroll = (getChatScrollTop() >= (getChatScrollHeight() - rt.chatElement.outerHeight()) - 10);

        let new_height = thisMesDivHeight - (thisMesTextHeight - thisMesText[0].scrollHeight);
        if (new_height < 103) new_height = 103;

        //Keep the swipe buttons at the same height when scrolling is finished.

        //Expand new message.
        mesDiv.animate({ height: new_height + 'px' }, {
            duration: 0, //used to be 100 //Disabled on Cohee's request. https://github.com/SillyTavern/SillyTavern/pull/4610/files#r2408731744
            queue: false,
            progress: function () {
                if (is_animation_scroll) setChatScrollTop(getMessageBottomHeight(mesDiv));
            },
            complete: function () {
                mesDiv.css('height', 'auto');
                //Correct height auto offset.
                if (is_animation_scroll) setChatScrollTop(getMessageBottomHeight(mesDiv));
            },
        });
    }

    /**
     * Anime a swipe, optionally running a generation.
     * @param {boolean} [run_generate=false]
     * @param {boolean} [skipSwipeOut=false]
     */
    async function animateSwipe(run_generate = false, skipSwipeOut = false) {
        if (!isSwipeSessionValid()) {
            return false;
        }
        if (!skipSwipeOut) {
            //Swipe out.
            await animateSwipeTransition(mesId, { xEnd: `${swipeRange}px`, duration: swipeDuration });
            if (!isSwipeSessionValid()) {
                return false;
            }
        }

        if (run_generate) {
            await updateSwipeCounter(mesId);
            if (!isSwipeSessionValid()) {
                return false;
            }
            //shows "..." while generating
            replaceTransientMesTextHtmlWithRuntimePolicy(
                /** @type {HTMLElement} */ (thisMesDiv[0]),
                '...',
            );
            // resets the timer
            thisMesDiv.find('.mes_timer').html('');
            thisMesDiv.find('.tokenCounterDisplay').text('');
            thisMesDiv.find('.mes_generation_info').empty();
            rt.updateReasoningUI(thisMesDiv, { reset: true });
        } else {
            //Only scroll when swiping the last message.
            const scroll = (mesId == rt.chat.length - 1);
            //The swipe buttons will be refreshed in endSwipe(), refreshing them now will cause flickering.
            rt.addOneMessage(rt.chat[mesId], { type: 'swipe', forceId: mesId, scroll: scroll, showSwipes: false });
            await rt.finalizeMessageContent(mesId);
            if (!isSwipeSessionValid()) {
                return false;
            }

            if (rt.shouldCountMessageTokens()) {
                if (!rt.chat[mesId].extra) {
                    rt.chat[mesId].extra = {};
                }

                const tokenCountText = (rt.chat[mesId]?.extra?.reasoning || '') + rt.chat[mesId].mes;
                const tokenCount = await rt.getTokenCountAsync(tokenCountText, 0);
                if (!isSwipeSessionValid()) {
                    return false;
                }
                rt.chat[mesId].extra.token_count = tokenCount;
                thisMesDiv.find('.tokenCounterDisplay').text(`${tokenCount}t`);
                const { tokenRate } = formatGenerationTimer(rt.chat[mesId].gen_started, rt.chat[mesId].gen_finished, tokenCount);
                updateMessageGenerationInfo(thisMesDiv[0], rt.chat[mesId], tokenRate);
            }
        }

        //Animate expanding to the new message height.
        thisMesDiv.css('height', thisMesDivHeight);
        expandNewMessage(thisMesDiv);

        if (run_generate) {
            rt.appendMediaToMessage(rt.chat[mesId], thisMesDiv);
        }

        await eventSource.emit(event_types.MESSAGE_SWIPED, (mesId));
        if (!isSwipeSessionValid()) {
            return false;
        }

        if (run_generate && !rt.is_send_press) {
            saveSeqBeforeGen = rt.completedChatSaveSeq;
            generation = (async () => {
                const agentOptions = await getAgentGenerationOptions(/** @type {any} */ ({
                    generationType: 'swipe',
                    mainApi: rt.main_api,
                    selectedGroup: rt.selected_group,
                }));
                if (!isSwipeSessionValid()) {
                    return;
                }
                rt.is_send_press = true;
                return rt.Generate('swipe', agentOptions);
            })();
        }

        //Swipe in from the opposite side.
        await animateSwipeTransition(mesId, { xStart: `${-swipeRange}px`, xEnd: `${0}px`, duration: swipeDuration });
        return isSwipeSessionValid();
    }

    rt.swipeState = SWIPE_STATE.SWIPING;
    try {
        if (!await rt.hydrateChatMessageSwipes(mesId)) return;
        if (!isSwipeSessionValid()) return;
        if (mesId === Number(rt.this_edit_mes_id)) {
            rt.closeMessageEditor();
        }
        if (rt.isStreamingEnabled() && rt.streamingProcessor) {
            rt.streamingProcessor.onStopStreaming();
        }

        if (rt.isHordeGenerationNotAllowed()) {
            return rt.unblockGeneration();
        }

        //If the swipe is not being deleted.
        if (source != SWIPE_SOURCE.DELETE && source != SWIPE_SOURCE.BACK) {
            // Make sure ad-hoc changes to extras are saved before swiping away
            syncMesToSwipe(mesId);

            if (rt.chat[mesId].swipe_id === undefined) {              // if there is no swipe-message in the last spot of the chat array
                rt.chat[mesId].swipe_id = 0;                        // set it to id 0
                rt.chat[mesId].swipes = [];                         // empty the array
                rt.chat[mesId].swipe_info = [];
                rt.chat[mesId].swipes[0] = rt.chat[mesId].mes;  //assign swipe array with last chat[mesId] from chat
                rt.chat[mesId].swipe_info[0] = {
                    'send_date': rt.chat[mesId].send_date,
                    'gen_started': rt.chat[mesId].gen_started,
                    'gen_finished': rt.chat[mesId].gen_finished,
                    'extra': structuredClone(rt.chat[mesId].extra),
                };
            }
            // If the user is holding down the key and we're at the last or first swipe, don't do anything.
            let isLastSwipe = (direction === SWIPE_DIRECTION.RIGHT) ? (rt.chat[mesId].swipe_id === Math.max(0, rt.chat[mesId].swipes.length - 1)) : rt.chat[mesId].swipe_id === 0;
            if (source === SWIPE_SOURCE.KEYBOARD && repeated && isLastSwipe) {
                await endSwipe();
                return;
            }
        } else if (source == SWIPE_SOURCE.DELETE || source == SWIPE_SOURCE.BACK) {
            //If the swipe is being deleted or reverted.
            await standardSwipe(newSwipeId);
            return;
        }

        //If swiping left.
        if (direction === SWIPE_DIRECTION.LEFT) {
            if (forceSwipeId == null) newSwipeId--;
            //Loop to last swipe if negative.
            if (newSwipeId < 0) {
                newSwipeId = Math.max(0, rt.chat[mesId].swipes.length - 1);
            }
            //Limit swipe_id to swipes.
            if (newSwipeId > rt.chat[mesId].swipes.length - 1) {
                toastr.warning(`The swipe_id for message #${mesId} was ${newSwipeId}. It has been reset to ${rt.chat[mesId].swipes.length - 1}.`);
                rt.chat[mesId].swipe_id = rt.chat[mesId].swipes.length - 1;
                await endSwipe();
                return;
            }
            await standardSwipe(newSwipeId);
            return;
        } else if (direction === SWIPE_DIRECTION.RIGHT) {
            //If swiping right.
            // make new slot in array
            if (forceSwipeId == null) newSwipeId++;

            //Minimum of zero.
            if (newSwipeId < 0) {
                toastr.warning(`The swipe_id for message #${mesId} was ${newSwipeId}. It has been reset to zero.`);
                rt.chat[mesId].swipe_id = 0;
                await endSwipe();
                return;
            }

            //If overswiping.
            if (newSwipeId >= rt.chat[mesId].swipes.length) {
                newSwipeId = rt.chat[mesId].swipes.length;

                //Update the swipe_id.
                rt.chat[mesId].swipe_id = newSwipeId;

                const overswipe = getOverswipeBehavior(mesId);

                //Cancel the generation.
                if (overswipe == OVERSWIPE_BEHAVIOR.NONE) {
                    //Cancel swipe.
                    rt.chat[mesId].swipe_id = originalSwipeId;
                    await endSwipe();
                    return;
                } else if (overswipe == OVERSWIPE_BEHAVIOR.REGENERATE) {
                    //Regenerate the message: clear previous sibling state and re-project the parent
                    // branch state (or clean root when no prior message carries a committed state).
                    const regenerateMessage = rt.chat[mesId];
                    const regenerateGuard = rt.captureChatSessionGuard(regenerateMessage);
                    const regenerateSnapshot = {
                        swipe_id: originalSwipeId,
                        extra: structuredClone(regenerateMessage.extra),
                        gen_started: regenerateMessage.gen_started,
                        gen_finished: regenerateMessage.gen_finished,
                        metaVariables: rt.chat_metadata.variables !== undefined ? structuredClone(rt.chat_metadata.variables) : undefined,
                        projectedStateId: getProjectedChatStateId(rt.chat_metadata),
                        timedSnake: rt.chat_metadata.timed_world_info !== undefined ? structuredClone(rt.chat_metadata.timed_world_info) : undefined,
                        timedCamel: rt.chat_metadata.timedWorldInfo !== undefined ? structuredClone(rt.chat_metadata.timedWorldInfo) : undefined,
                    };
                    clearMessageData(regenerateMessage);
                    rt.bumpChatStateMutationEpoch();
                    try {
                        await syncBranchStateProjectionForActiveSwipe(null, { throwOnError: true });
                    } catch (error) {
                        const err = /** @type {any} */ (error);
                        if (rt.isSameActiveChatSession(regenerateGuard) && rt.chat[mesId] === regenerateMessage) {
                            regenerateMessage.swipe_id = regenerateSnapshot.swipe_id;
                            regenerateMessage.extra = regenerateSnapshot.extra;
                            regenerateMessage.gen_started = regenerateSnapshot.gen_started;
                            regenerateMessage.gen_finished = regenerateSnapshot.gen_finished;
                            restoreChatMetadataProjectionSnapshot({
                                prevMetaVariables: regenerateSnapshot.metaVariables,
                                prevProjectedStateId: regenerateSnapshot.projectedStateId,
                                prevTimedSnake: regenerateSnapshot.timedSnake,
                                prevTimedCamel: regenerateSnapshot.timedCamel,
                            });
                            rt.bumpChatStateMutationEpoch();
                            toastr.error(t`Failed to restore parent branch state before regenerating swipe: ${err?.message ?? err}`);
                            await endSwipe(false, { skipSave: true });
                        }
                        return;
                    }
                    if (!rt.isSameActiveChatSession(regenerateGuard) || rt.chat[mesId] !== regenerateMessage) {
                        return;
                    }
                    let run_generate = true;
                    //Generate.
                    await animateSwipe(run_generate);
                    await endSwipe();
                    return;
                } else if (overswipe == OVERSWIPE_BEHAVIOR.LOOP || overswipe == OVERSWIPE_BEHAVIOR.PRISTINE_GREETING) {
                    // Loop to the first swipe.
                    newSwipeId = 0;
                }
            }
            await standardSwipe(newSwipeId);
            return;
        }
    } finally {
        rt.swipeState = SWIPE_STATE.NONE;
        delete document.body.dataset.swiping;
        showSwipeButtons();
    }
}

/**
 * @deprecated Use `swipe` instead.
 * Handles the swipe to the left event.
 * @this {any}
 * @param {any} [event] Event.
 * @param {object} [params] Additional parameters.
 * @param {string} [params.source] The source of the swipe event.
 * @param {boolean} [params.repeated] Is the swipe event repeated.
 * @param {any} [params.message] The chat message to swipe.
 */
export async function swipe_left(event, { source, repeated, message } = {}) {
    await swipe.call(this, event, SWIPE_DIRECTION.LEFT, /** @type {any} */ ({ source: source, repeated: repeated, message: message }));
}

/**
 * @deprecated Use `swipe` instead.
 * Handles the swipe to the right event.
 * @this {any}
 * @param {any} [event=null] Event.
 * @param {object} [params] Additional parameters.
 * @param {string} [params.source] The source of the swipe event.
 * @param {boolean} [params.repeated] Is the swipe event repeated.
 * @param {any} [params.message] The chat message to swipe.
 */
//MARK: swipe_right
export async function swipe_right(event = null, { source, repeated, message } = {}) {
    await swipe.call(this, event, SWIPE_DIRECTION.RIGHT, /** @type {any} */ ({ source: source, repeated: repeated, message: message }));
}
