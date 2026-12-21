import { moment } from '../../lib.js';
import { chat, chat_metadata, getCurrentChatId } from '../../script.js';
import { timestampToMoment, getStringHash } from '../utils.js';
import {
    findLastMessageId,
    getLastSwipeId as getChatLastSwipeId,
    getCurrentSwipeId as getChatCurrentSwipeId,
} from './chat-state.js';

/**
 * Gets a hashed id of the current chat from the metadata.
 * If no metadata exists, creates a new hash and saves it.
 * @returns {number} The hashed chat id
 */
export function getChatIdHash() {
    const cachedIdHash = chat_metadata.chat_id_hash;

    if (typeof cachedIdHash !== 'number') {
        const chatId = chat_metadata.main_chat ?? getCurrentChatId();
        const chatIdHash = getStringHash(chatId);
        chat_metadata.chat_id_hash = chatIdHash;
        return chatIdHash;
    }

    return cachedIdHash;
}

/**
 * Returns the ID of the last message in the chat.
 * @param {object} [param0]
 * @param {boolean} [param0.exclude_swipe_in_propress=true]
 * @param {function(object):boolean} [param0.filter]
 * @returns {number|null}
 */
export function getLastMessageId({ exclude_swipe_in_propress = true, filter = null } = {}) {
    return findLastMessageId(chat, { excludePendingSwipe: exclude_swipe_in_propress, filter });
}

/**
 * Returns the ID of the first message included in the context.
 * @returns {number|null}
 */
export function getFirstIncludedMessageId() {
    return chat_metadata.lastInContextMessageId;
}

/**
 * Returns the ID of the first displayed message in the chat.
 * @returns {number|null}
 */
export function getFirstDisplayedMessageId() {
    const mesId = Number(document.querySelector('#chat .mes')?.getAttribute('mesid'));

    if (!isNaN(mesId) && mesId >= 0) {
        return mesId;
    }

    return null;
}

/**
 * Returns the last message in the chat.
 * @returns {string}
 */
export function getLastMessage() {
    const mid = getLastMessageId();
    return chat[mid]?.mes ?? '';
}

/**
 * Returns the last message from the user.
 * @returns {string}
 */
export function getLastUserMessage() {
    const mid = getLastMessageId({ filter: m => m.is_user && !m.is_system });
    return chat[mid]?.mes ?? '';
}

/**
 * Returns the last message from the bot.
 * @returns {string}
 */
export function getLastCharMessage() {
    const mid = getLastMessageId({ filter: m => !m.is_user && !m.is_system });
    return chat[mid]?.mes ?? '';
}

/**
 * Returns the number of existing swipes on the last message.
 * @returns {number|null}
 */
export function getLastSwipeId() {
    return getChatLastSwipeId(chat);
}

/**
 * Returns the 1-based ID (number) of the current swipe.
 * @returns {number|null}
 */
export function getCurrentSwipeId() {
    return getChatCurrentSwipeId(chat);
}

export function getTimeSinceLastMessage(now = moment()) {
    if (Array.isArray(chat) && chat.length > 0) {
        let lastMessage;
        let takeNext = false;

        for (let i = chat.length - 1; i >= 0; i--) {
            const message = chat[i];

            if (message.is_system) {
                continue;
            }

            if (message.is_user && takeNext) {
                lastMessage = message;
                break;
            }

            takeNext = true;
        }

        if (lastMessage?.send_date) {
            const lastMessageDate = timestampToMoment(lastMessage.send_date);
            const duration = moment.duration(now.diff(lastMessageDate));
            return duration.humanize();
        }
    }

    return 'just now';
}
