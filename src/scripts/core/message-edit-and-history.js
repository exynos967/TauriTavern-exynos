// @ts-check

import { debounce_timeout } from '../constants.js';
import { t } from '../i18n.js';
import { event_types, eventSource } from '../events.js';
import { cloneTemplateElement } from '../templates.js';
import { isMobileHost } from '../util/host-identity.js';
import { extractErrorText } from '../util/command-error-utils.js';
import { loadCharacterChatPayload, loadGroupChatPayload } from '../chat-payload-transport.js';
import { getCharacterChats } from '../tauri/ipc/character-ipc.js';
import { searchCharacterChats } from '../tauri/ipc/chat-ops-ipc.js';
import {
    replaceMesTextHtmlWithRuntimePolicy,
    replaceTransientMesTextHtmlWithRuntimePolicy,
} from '../tauri/message/mes-text-write.js';
import { getScriptRuntime } from './script-runtime.js';
import {
    getChatScrollTop,
    setChatScrollTop,
    syncChatSurfaceProjectionHold,
    syncMountedDeleteState,
    updateViewMessageIds,
} from './chat-surface-proxies.js';
import {
    ensureSwipes,
    hideSwipeButtons,
    refreshActiveSwipeButtons,
    showSwipeButtons,
    syncMesToSwipe,
} from './swipe-controller.js';

/** @returns {any} */
function getJQuery() {
    return /** @type {any} */ (globalThis).$;
}

/** @returns {any} */
function getToastr() {
    return /** @type {any} */ (globalThis).toastr;
}

/**
 * Common code for message editor done and auto-save.
 * @param {any} div
 */
function updateMessage(div) {
    const rt = getScriptRuntime();
    const mesBlock = div.closest('.mes_block');
    let text = mesBlock.find('.edit_textarea').val();
    if (text === undefined) {
        throw new Error('The message editor is no longer open');
    }
    const mesElement = div.closest('.mes');
    const messageId = Number(mesElement.attr('mesid'));
    const mes = rt.chat[messageId];

    // editing old messages
    mes.extra ??= {};

    let regexPlacement;
    if (mes?.is_user) {
        regexPlacement = rt.regex_placement.USER_INPUT;
    } else if (mes.extra?.type === 'narrator') {
        regexPlacement = rt.regex_placement.SLASH_COMMAND;
    } else {
        regexPlacement = rt.regex_placement.AI_OUTPUT;
    }

    // Ignore character override if sent as system
    text = rt.getRegexedString(
        text,
        regexPlacement,
        {
            characterOverride: mes.extra?.type === 'narrator' ? undefined : mes.name,
            isEdit: true,
        },
    );

    if (rt.power_user.trim_spaces) {
        text = text.trim();
    }

    const bias = rt.substituteParams(rt.extractMessageBias(text));
    text = rt.substituteParams(text);
    if (bias) {
        text = rt.removeMacros(text);
    }
    if (mes?.is_system || mes?.is_user || mes.extra?.type === rt.system_message_types.NARRATOR) {
        mes.extra.bias = bias ?? null;
    } else {
        mes.extra.bias = null;
    }

    setMessageText(messageId, text);

    return { mesBlock, text, mes, bias, messageId };
}

/**
 * @param {number} messageId
 * @param {string} text
 */
export function setMessageText(messageId, text) {
    const rt = getScriptRuntime();
    const message = rt.chat[messageId];
    message.extra ??= {};
    if (message.mes !== text) {
        delete message.extra.reasoning_signature;
        delete message.extra.native;
    }
    message.mes = text;
    rt.chat_metadata.tainted = true;
    if (message.swipe_id !== undefined) {
        ensureSwipes(message);
        syncMesToSwipe(messageId);
    }
}

/**
 * @param {boolean} [fromSlashCommand]
 */
export function openMessageDelete(fromSlashCommand) {
    const rt = getScriptRuntime();
    const $ = getJQuery();
    closeMessageEditor();
    if (fromSlashCommand || (!rt.is_send_press) || (rt.selected_group && !rt.is_group_generating)) {
        hideSwipeButtons();
        rt.this_del_mes = -1;
        rt.is_delete_mode = true;
        $('#dialogue_del_mes').css('display', 'block');
        $('#send_form').css('display', 'none');
        syncMountedDeleteState(rt.chatSurface.getMountedMessageIds());
        const target = /** @type {HTMLElement | null} */ (
            rt.chatElement[0].querySelector('.del_checkbox') ?? document.getElementById('dialogue_del_mes_cancel')
        );
        target?.focus({ preventScroll: true });
    } else {
        console.debug(`
            ERR -- could not enter del mode
            this_chid: ${rt.this_chid}
            is_send_press: ${rt.is_send_press}
            selected_group: ${rt.selected_group}
            is_group_generating: ${rt.is_group_generating}`);
    }
}

/**
 * @param {Element} message
 * @param {boolean} expanded
 */
export function setMessageActionsExpanded(message, expanded) {
    const actions = message.querySelector('.extraMesButtons');
    const trigger = /** @type {HTMLElement | null} */ (message.querySelector('.extraMesButtonsHint'));
    actions?.classList.toggle('visible', expanded);
    trigger?.setAttribute('aria-expanded', String(expanded));
    if (!expanded && actions?.contains(document.activeElement)) trigger?.focus({ preventScroll: true });
}

/**
 * Removes the message editor from its `.mes`. The edit session ends with the editor.
 * @param {any} message
 * @param {number} messageId
 */
function removeMessageEditor(message, messageId) {
    const rt = getScriptRuntime();
    message.find('.mes_edit_buttons').css('display', 'none');
    message.find('.mes_buttons').css('display', '');
    message.find('.edit_textarea').remove();
    if (messageId === rt.this_edit_mes_id) {
        rt.this_edit_mes_id = undefined;
        syncChatSurfaceProjectionHold();
    }
}

/**
 * @param {HTMLElement} element
 * @param {boolean} ownedFocus
 */
function restoreMessageEditFocus(element, ownedFocus) {
    if (ownedFocus && element.isConnected
        && (document.activeElement === document.body || element.contains(document.activeElement))) {
        /** @type {HTMLElement | null} */ (element.querySelector('.mes_edit'))?.focus({ preventScroll: true });
    }
}

/**
 * @param {any} div
 */
export function messageEditAuto(div) {
    const rt = getScriptRuntime();
    const { mesBlock, text, mes, bias, messageId } = updateMessage(div);

    mesBlock.find('.mes_text').val('');
    mesBlock.find('.mes_text').val(rt.messageFormatting(
        text,
        rt.this_edit_mes_chname,
        mes.is_system,
        mes.is_user,
        rt.this_edit_mes_id,
        {},
        false,
    ));
    mesBlock.find('.mes_bias').empty();
    mesBlock.find('.mes_bias').append(rt.messageFormatting(bias, '', false, false, -1, {}, false));
    rt.scheduleDebouncedGranularChatSave(
        { kind: 'update', msgIdx: messageId },
        () => rt.saveChatMessageUpdate(messageId),
    );
}

/**
 * Create the message edit UI.
 * @param {number} editMessageId The ID of the message to edit
 */
export async function messageEdit(editMessageId) {
    const rt = getScriptRuntime();
    const $ = getJQuery();
    const editMessage = rt.chat[editMessageId];
    if (!editMessage) {
        console.warn(`Message with id ${editMessageId} not found in chat array.`);
        return;
    }
    const messageElement = rt.chatElement.find(`.mes[mesid="${editMessageId}"]`);
    if (messageElement.length === 0) {
        console.warn(`Message element with id ${editMessageId} not found in DOM.`);
        return;
    }

    rt.this_edit_mes_id = editMessageId;
    syncChatSurfaceProjectionHold();
    rt.this_edit_mes_chname = editMessage.name || (editMessage.is_user ? rt.name1 : rt.name2);

    refreshActiveSwipeButtons();

    const chatScrollPosition = getChatScrollTop();
    const messageBlock = messageElement.find('.mes_block');
    const messageText = messageBlock.find('.mes_text');

    const messageTextDom = messageText.get(0);
    if (!messageTextDom) {
        throw new Error(`messageEdit: .mes_text missing for message ${editMessageId}`);
    }

    replaceTransientMesTextHtmlWithRuntimePolicy(
        /** @type {HTMLElement} */ (messageElement[0]),
        '<textarea id="curEditTextarea" class="edit_textarea mdHotkeys" data-macros=""></textarea>',
    );
    messageBlock.find('.mes_buttons').css('display', 'none');
    messageBlock.find('.mes_edit_buttons').css('display', 'inline-flex');

    // Also edit reasoning, if it exists
    const reasoningEdit = messageBlock.find('.mes_reasoning_edit:visible');
    if (reasoningEdit.length > 0) {
        reasoningEdit.trigger('click');
    }

    const editTextArea = messageTextDom.querySelector('#curEditTextarea');
    if (!(editTextArea instanceof HTMLTextAreaElement)) {
        throw new Error(`messageEdit: edit textarea missing for message ${editMessageId}`);
    }
    editTextArea.setAttribute('aria-label', t`Edit Message`);
    editTextArea.dataset.i18n = '[aria-label]Edit Message';
    editTextArea.setAttribute('aria-describedby', /** @type {string} */ (messageElement[0].getAttribute('aria-labelledby')));

    const text = rt.trimSpaces(editMessage.mes || '');
    const $editTextArea = $(editTextArea);
    $editTextArea.val(text);

    const cssAutofit = CSS.supports('field-sizing', 'content');
    if (!cssAutofit) {
        $editTextArea.height(0);
        $editTextArea.height(editTextArea.scrollHeight);
    }

    $editTextArea.trigger('focus');

    // Sets the cursor at the end of the text
    editTextArea.setSelectionRange(text.length, text.length);

    if (Number(rt.this_edit_mes_id) === rt.chat.length - 1) {
        setChatScrollTop(chatScrollPosition);
    }

    updateEditArrowClasses();
}

/**
 * Close the open message editor.
 * This deletes the user's unsaved changes.
 * @this {any}
 * @param {number} [messageId]
 */
export async function messageEditCancel(messageId = getScriptRuntime().this_edit_mes_id) {
    const rt = getScriptRuntime();
    const $ = getJQuery();
    let thisMesDiv;
    // If this is the button then select it's parent. Otherwise, select by messageId.
    if (this?.classList?.contains('mes_edit_cancel')) {
        thisMesDiv = $(this).closest('.mes');
    } else {
        thisMesDiv = rt.chatElement.children('.mes').filter(`[mesid="${messageId}"]`);
    }

    const thisMesBlock = thisMesDiv.find('.mes_block');
    const ownedFocus = thisMesDiv[0].contains(document.activeElement);
    removeMessageEditor(thisMesDiv, messageId);

    replaceMesTextHtmlWithRuntimePolicy(
        /** @type {HTMLElement} */ (thisMesDiv[0]),
        rt.getMessageTextHTML(rt.chat[messageId], { messageId }),
    );
    rt.appendMediaToMessage(rt.chat[messageId], thisMesDiv);

    const reasoningEditDone = thisMesBlock.find('.mes_reasoning_edit_cancel:visible');
    if (reasoningEditDone.length > 0) {
        reasoningEditDone.trigger('click');
    }

    await rt.finalizeMessageContent(messageId, event_types.MESSAGE_UPDATED);
    showSwipeButtons();
    restoreMessageEditFocus(thisMesDiv[0], ownedFocus);
}

/**
 * Swaps chat[sourceId] with chat[targetId]. They must be adjacent.
 * @param {number} sourceId Index of the message to move
 * @param {number} targetId Index of the target message
 * @returns {Promise<boolean>} True if the messages were moved, false otherwise
 */
export async function messageEditMove(sourceId, targetId) {
    const rt = getScriptRuntime();
    if (rt.is_send_press) {
        console.warn(`The message #${sourceId} was not moved to #${targetId} because a generation is in progress.`);
        return false;
    }

    if (Math.abs(sourceId - targetId) !== 1) {
        console.error(`Message #${sourceId} and #${targetId} are not adjacent.`);
        return false;
    }

    const sourceElement = rt.chatSurface.getMessageElement(sourceId);
    const targetElement = rt.chatSurface.getMessageElement(targetId);

    if (!rt.chat[sourceId] || !rt.chat[targetId] || !sourceElement || !targetElement) {
        console.error(`Message #${sourceId} or #${targetId} is unavailable for move.`);
        return false;
    }
    /** @param {string} selector */
    const captureTextarea = (selector) => {
        const textarea = sourceElement.querySelector(selector);
        if (!(textarea instanceof HTMLTextAreaElement)) {
            return null;
        }
        return {
            value: textarea.value,
            selectionStart: textarea.selectionStart,
            selectionEnd: textarea.selectionEnd,
            selectionDirection: textarea.selectionDirection,
            scrollTop: textarea.scrollTop,
            focused: document.activeElement === textarea,
        };
    };
    const editorState = {
        message: captureTextarea('#curEditTextarea'),
        reasoning: captureTextarea('.reasoning_edit_textarea'),
        chatScrollTop: getChatScrollTop(),
    };

    // Swap chat array entries.
    [rt.chat[sourceId], rt.chat[targetId]] = [rt.chat[targetId], rt.chat[sourceId]];

    // Update edited message id
    if (rt.this_edit_mes_id === sourceId) {
        rt.this_edit_mes_id = targetId;
    }

    rt.swapItemizedPrompts(sourceId, targetId);
    updateViewMessageIds();

    const movedElement = rt.chatSurface.getMessageElement(targetId);
    if (editorState.message && movedElement && !movedElement.querySelector('#curEditTextarea')) {
        await messageEdit(targetId);

        /**
         * @param {string} selector
         * @param {ReturnType<typeof captureTextarea>} state
         */
        const restoreTextarea = (selector, state) => {
            if (!state) {
                return;
            }
            const textarea = movedElement.querySelector(selector);
            if (!(textarea instanceof HTMLTextAreaElement)) {
                return;
            }
            textarea.value = state.value;
            if (!CSS.supports('field-sizing', 'content')) {
                textarea.style.height = '0px';
                textarea.style.height = `${textarea.scrollHeight}px`;
            }
            textarea.scrollTop = state.scrollTop;
            textarea.setSelectionRange(state.selectionStart, state.selectionEnd, state.selectionDirection);
            if (state.focused) {
                textarea.focus({ preventScroll: true });
            }
        };

        restoreTextarea('#curEditTextarea', editorState.message);
        restoreTextarea('.reasoning_edit_textarea', editorState.reasoning);
        setChatScrollTop(editorState.chatScrollTop);
    }

    refreshActiveSwipeButtons([sourceId, targetId]);
    await rt.saveChatConditional();
    return true;
}

/**
 * @param {any} div
 */
export async function messageEditDone(div) {
    const rt = getScriptRuntime();
    const messageId = rt.this_edit_mes_id;
    if (!(messageId >= 0)) {
        console.trace('this_edit_mes_id cannot be blank when calling messageEditDone.');
        return;
    }

    const element = div.closest('.mes')[0];
    const ownedFocus = element.contains(document.activeElement);
    const { mesBlock, bias } = updateMessage(div);
    const editedMessage = rt.chat[messageId];

    await eventSource.emit(event_types.MESSAGE_EDITED, messageId);
    const mes = rt.chat[messageId];
    removeMessageEditor(div.closest('.mes'), messageId);

    replaceMesTextHtmlWithRuntimePolicy(
        /** @type {HTMLElement} */ (div.closest('.mes')[0]),
        rt.getMessageTextHTML(mes, { messageId }),
    );
    mesBlock.find('.mes_bias').empty();
    mesBlock.find('.mes_bias').append(rt.messageFormatting(bias, '', false, false, -1, {}, false));
    rt.appendMediaToMessage(mes, div.closest('.mes'));

    const reasoningEditDone = mesBlock.find('.mes_reasoning_edit_done:visible');
    if (reasoningEditDone.length > 0) {
        reasoningEditDone.trigger('click');
    }

    await rt.finalizeMessageContent(messageId, event_types.MESSAGE_UPDATED);
    try {
        if (rt.chat[messageId] === editedMessage) {
            await rt.saveChatMessageUpdate(messageId);
        } else {
            await rt.saveChatConditional();
        }
    } finally {
        showSwipeButtons();
        restoreMessageEditFocus(element, ownedFocus);
    }
}

/**
 * Loads each chat file through the internal payload transport and compiles them into a dictionary.
 * The function handles either individual or group chats based on the context.
 *
 * @param {any} data - An array containing metadata about each chat such as file_name.
 * @param {boolean} isGroupChat - A flag indicating if the chat is a group chat.
 * @returns {Promise<Record<string, any>>} chat_dict - A dictionary where each key is a file_name and the value is the
 * corresponding chat content fetched from the server.
 */
export async function getChatsFromFiles(data, isGroupChat) {
    const rt = getScriptRuntime();
    const context = rt.getContext();
    /** @type {Record<string, any>} */
    const chat_dict = {};
    const chat_list = Object.values(data).sort((/** @type {any} */ a, /** @type {any} */ b) => a.file_name.localeCompare(b.file_name)).reverse();

    const chat_promise = chat_list.map(async (/** @type {any} */ { file_name }) => {
        try {
            const character = rt.characters[context.characterId];
            const currentChat = isGroupChat
                ? await loadGroupChatPayload({ id: file_name })
                : await loadCharacterChatPayload({
                    characterName: character.name,
                    avatarUrl: character.avatar,
                    fileName: file_name.replace('.jsonl', ''),
                });

            if (!isGroupChat) {
                // remove the first message, which is metadata, only for individual chats
                currentChat.shift();
            }
            chat_dict[file_name] = currentChat;
        } catch (error) {
            console.error(error);
        }
    });

    await Promise.all(chat_promise);

    return chat_dict;
}

/**
 * Fetches the metadata of all past chats related to a specific character based on its avatar URL.
 * The function sends a POST request to the server to retrieve all chats for the character. It then
 * processes the received data, sorts it by the file name, and returns the sorted data.
 *
 * @param {null | number} [characterId=null] - When set, the function will use this character id instead of this_chid.
 *
 * @returns {Promise<any[]>} - An array containing metadata of all past chats of the character, sorted
 * in descending order by file name. Returns an empty array if the fetch request is unsuccessful or the
 * response is an object with an `error` property set to `true`.
 */
export async function getPastCharacterChats(characterId = null) {
    const rt = getScriptRuntime();
    const resolvedCharacterId = characterId ?? parseInt(rt.this_chid);
    if (!rt.characters[resolvedCharacterId]) return [];

    let data;
    try {
        data = await getCharacterChats({ avatar_url: rt.characters[resolvedCharacterId].avatar });
    } catch (error) {
        console.error('Failed to get past character chats:', error);
        return [];
    }

    if (data && typeof data === 'object' && !Array.isArray(data) && /** @type {any} */ (data).error === true) {
        return [];
    }

    const chats = Array.isArray(data) ? [...data] : Object.values(data ?? {});
    return chats.sort((a, b) => a.file_name.localeCompare(b.file_name)).reverse();
}

/**
 * Helper for `displayPastChats`, to make the same info consistently available for other functions
 */
export function getCurrentChatDetails() {
    const rt = getScriptRuntime();
    if (!rt.characters[rt.this_chid] && !rt.selected_group) {
        return { sessionName: '', group: null, characterName: '', avatarImgURL: '' };
    }

    const group = rt.selected_group ? rt.groups.find((/** @type {any} */ x) => x.id === rt.selected_group) : null;
    const currentChat = rt.selected_group ? group?.chat_id : rt.characters[rt.this_chid].chat;
    const displayName = rt.selected_group ? group?.name : rt.characters[rt.this_chid].name;
    const avatarImg = rt.selected_group ? group?.avatar_url : rt.getThumbnailUrl('avatar', rt.characters[rt.this_chid].avatar);
    return { sessionName: currentChat, group: group, characterName: displayName, avatarImgURL: avatarImg };
}

/** @type {Element | null} */
let chatHistoryOpener = null;
/** @type {AbortController | null} */
let chatHistoryRequest = null;
/** @type {((...args: any[]) => any) | null} */
let debouncedChatSearch = null;

/** @returns {(...args: any[]) => any} */
function getDebouncedChatSearch() {
    if (!debouncedChatSearch) {
        debouncedChatSearch = getScriptRuntime().debounce(displayChats);
    }
    return /** @type {(...args: any[]) => any} */ (debouncedChatSearch);
}

function cancelChatHistorySearch() {
    if (debouncedChatSearch) {
        getScriptRuntime().cancelDebounce(debouncedChatSearch);
    }
    chatHistoryRequest?.abort();
    chatHistoryRequest = null;
}

function beginChatHistorySearch() {
    cancelChatHistorySearch();
    chatHistoryRequest = new AbortController();
    return chatHistoryRequest.signal;
}

/**
 * Refresh the open character or group history after a rename, deletion or import.
 * @param {string[]} [highlightNames=[]]
 * @param {{ focus?: boolean }} [options]
 */
export async function displayPastChats(highlightNames = [], { focus = false } = {}) {
    const shadow = document.getElementById('shadow_select_chat_popup');
    if (!shadow || shadow.style.display !== 'block') return;
    const rt = getScriptRuntime();
    const $ = getJQuery();
    const { characterName, sessionName } = getCurrentChatDetails();
    const groupId = rt.selected_group;
    const avatar = groupId ? null : rt.characters[rt.this_chid]?.avatar;
    $('#ChatHistoryCharName').text(`${characterName} `);
    const search = /** @type {HTMLInputElement} */ (document.getElementById('select_chat_search'));
    const debouncedSearch = getDebouncedChatSearch();
    $(search).off('input.chatHistory').on('input.chatHistory', () => {
        debouncedSearch(search.value, sessionName, avatar, groupId, [], beginChatHistorySearch());
    });

    rt.addChatBackupsBrowser();
    const signal = beginChatHistorySearch();
    await displayChats(search.value, sessionName, avatar, groupId, highlightNames, signal);
    if (focus && !signal.aborted) {
        const focusTarget = isMobileHost() ? document.getElementById('select_chat_popup') : search;
        focusTarget?.focus();
    }
}

/**
 * Own the nonmodal history panel's visibility and initial focus.
 * @param {boolean} open
 */
export async function setChatHistoryOpen(open) {
    const rt = getScriptRuntime();
    const $ = getJQuery();
    const panel = document.getElementById('select_chat_popup');
    const shadow = document.getElementById('shadow_select_chat_popup');
    if (!panel || !shadow) return;
    if (open === (shadow.style.display === 'block')) return;
    const focusInside = panel.contains(document.activeElement);
    shadow.style.display = open ? 'block' : 'none';
    if (open) {
        chatHistoryOpener = document.activeElement;
        $('#select_chat_search').val('');
        await displayPastChats([], { focus: true });
    } else {
        cancelChatHistorySearch();
        $('#select_chat_search').off('input.chatHistory');
        $('#select_chat_div').empty();
        rt.releaseChatBackups();
        if (focusInside && chatHistoryOpener?.isConnected && typeof /** @type {any} */ (chatHistoryOpener).focus === 'function') {
            /** @type {any} */ (chatHistoryOpener).focus();
        }
        chatHistoryOpener = null;
    }
}

/**
 * @param {string} searchQuery
 * @param {string} currentChat
 * @param {string | null | undefined} avatar
 * @param {string | null | undefined} groupId
 * @param {string[]} highlightNames
 * @param {AbortSignal} signal
 */
async function displayChats(searchQuery, currentChat, avatar, groupId, highlightNames, signal) {
    const rt = getScriptRuntime();
    const $ = getJQuery();
    const toastr = getToastr();
    try {
        if (signal?.aborted) return;
        let filteredData;
        try {
            filteredData = await searchCharacterChats({
                query: searchQuery,
                avatar_url: avatar,
                group_id: groupId || null,
            });
        } catch (error) {
            if (signal?.aborted) return;
            const err = /** @type {any} */ (error);
            const reason = extractErrorText(error) || (err?.status ? String(err.status) : 'Unknown error');
            throw new Error(`Could not search chats: ${reason}`, { cause: error });
        }

        if (signal?.aborted || rt.selected_group !== groupId || (!groupId && rt.characters[rt.this_chid]?.avatar !== avatar)) return;
        const date = rt.timestampsForList(filteredData.length);
        filteredData.sort((/** @type {any} */ a, /** @type {any} */ b) => rt.sortMoments(date(a.last_mes), date(b.last_mes)));

        /** @type {HTMLElement[]} */
        const items = filteredData.map((/** @type {any} */ chatItem) => {
            const isSelected = currentChat === chatItem.file_name;
            const template = cloneTemplateElement('#past_chat_template', '.select_chat_block_wrapper');
            template.attr({ 'data-avatar': avatar ?? '', 'data-group': groupId ?? '', 'data-file': chatItem.file_name });
            template.find('.select_chat_block').attr('file_name', chatItem.file_name);
            template.find('.select_chat_block_filename').text(chatItem.file_name);
            const primary = template.find('.select_chat_block')[0]?.querySelector(':scope > .sr-only') ?? null;
            const name = template.find('.select_chat_block_filename')[0];
            rt.setAriaRelation(primary, 'labelledby', name);
            rt.setAriaRelation(primary, 'describedby', template.find('.select_chat_info')[0]);
            template.find('button:not(.sr-only)').each((/** @type {number} */ _, /** @type {HTMLElement} */ button) => rt.setAriaRelation(button, 'labelledby', button, name));
            if (isSelected && primary) primary.setAttribute('aria-current', 'true');
            template.find('.chat_file_size').text(`(${chatItem.file_size},`);
            template.find('.chat_messages_num').empty().append(
                $('<span>', { 'aria-hidden': 'true', text: `${chatItem.message_count} 💬` }),
                $('<span>', { class: 'sr-only', text: t`Messages: ${chatItem.message_count}` }),
                ')',
            );
            template.find('.select_chat_block_mes').text(chatItem.preview_message);
            template.find('.PastChat_cross').attr('file_name', chatItem.file_name);
            template.find('.chat_messages_date').text(date(chatItem.last_mes).format('lll'));

            if (isSelected) {
                template.find('.select_chat_block').attr('highlight', String(true));
            }

            return /** @type {HTMLElement} */ (template[0]);
        });
        const retained = rt.keepFocus(
            () => document.querySelectorAll('#select_chat_div > .select_chat_block_wrapper'),
            (/** @type {HTMLElement} */ item) => item.dataset.file,
            () => document.getElementById('select_chat_div')?.replaceChildren(...items),
        );
        if (!retained) document.getElementById('select_chat_search')?.focus();
        for (const item of items) {
            const template = $(item);
            const fileName = item.dataset.file;
            if (typeof fileName === 'string' && Array.isArray(highlightNames) && highlightNames.includes(fileName)) {
                const templateOffset = template.offset().top - template.parent().offset().top;
                $('#select_chat_div').scrollTop(templateOffset);
                rt.flashHighlight(template, debounce_timeout.extended);
            }
        }
    } catch (error) {
        if (signal.aborted) return;
        const err = /** @type {any} */ (error);
        console.error('Error loading chats:', error);
        toastr.error(err?.message, t`Chat history could not be loaded.`);
    }
}

export function updateEditArrowClasses() {
    const rt = getScriptRuntime();
    if (!(rt.this_edit_mes_id >= 0)) {
        return;
    }

    const message = rt.chatElement.children('.mes').filter(`.mes[mesid="${rt.this_edit_mes_id}"]`);

    const downButton = message.find('.mes_edit_down');
    const upButton = message.find('.mes_edit_up');
    const copyButton = message.find('.mes_edit_copy');
    const deleteButton = message.find('.mes_edit_delete');
    copyButton.removeClass('disabled');
    deleteButton.removeClass('disabled');

    const messageId = Number(rt.this_edit_mes_id);
    const mountedIds = new Set(rt.chatSurface.getMountedMessageIds());
    const downDisabled = !mountedIds.has(messageId + 1);
    const upDisabled = !mountedIds.has(messageId - 1);
    downButton.toggleClass('disabled', downDisabled).attr('aria-disabled', String(downDisabled));
    upButton.toggleClass('disabled', upDisabled).attr('aria-disabled', String(upDisabled));
}

/**
 * Closes the message editor.
 * @param {'message' | 'reasoning' | 'all'} [what='all'] What to close. Default is 'all'.
 */
export function closeMessageEditor(what = 'all') {
    const rt = getScriptRuntime();
    if (what === 'message' || what === 'all') {
        if (rt.this_edit_mes_id >= 0) {
            rt.chatElement.find(`.mes[mesid="${rt.this_edit_mes_id}"] .mes_edit_cancel`).trigger('click');
        }
    }
    if (what === 'reasoning' || what === 'all') {
        document.querySelectorAll('.reasoning_edit_textarea').forEach((el) => {
            const cancelButton = el.closest('.mes')?.querySelector('.mes_reasoning_edit_cancel');
            if (cancelButton instanceof HTMLElement) {
                cancelButton.click();
            }
        });
    }
}
