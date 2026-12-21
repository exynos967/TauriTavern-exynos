import { lodash } from '../lib.js';
import { addOneMessage, chat, displayVersion, setSendButtonState, system_avatar, systemUserName } from '../script.js';
import { t } from './i18n.js';
import { getMessageTimeStamp } from './RossAscends-mods.js';
import { getSlashCommandsHelp } from './slash-commands.js';
import { SlashCommandBrowser } from './slash-commands/SlashCommandBrowser.js';
import { MacroBrowser, getMacrosHelp } from './macros/engine/MacroBrowser.js';
import { renderTemplate, renderTemplateAsync } from './templates.js';

/** @type {Record<string, ChatMessage>} */
export const system_messages = {};
/** @type {ChatMessage[]} */
export const SAFETY_CHAT = [];

/**
 * @enum {string} System message types
 */
export const system_message_types = {
    HELP: 'help',
    WELCOME: 'welcome',
    EMPTY: 'empty',
    GENERIC: 'generic',
    NARRATOR: 'narrator',
    COMMENT: 'comment',
    SLASH_COMMANDS: 'slash_commands',
    FORMATTING: 'formatting',
    HOTKEYS: 'hotkeys',
    MACROS: 'macros',
    WELCOME_PROMPT: 'welcome_prompt',
    ASSISTANT_NOTE: 'assistant_note',
    ASSISTANT_MESSAGE: 'assistant_message',
};

/** @type {Record<string, { templateId: string, data?: () => Record<string, any>, extra?: Record<string, any> }>} */
const LAZY_TEMPLATE_MESSAGES = {
    help: { templateId: 'help' },
    hotkeys: { templateId: 'hotkeys' },
    formatting: { templateId: 'formatting' },
    welcome: {
        templateId: 'welcome',
        data: () => ({ displayVersion }),
        extra: { uses_system_ui: true },
    },
    welcome_prompt: {
        templateId: 'welcomePrompt',
        extra: { uses_system_ui: true, isSmallSys: true },
    },
    assistant_note: {
        templateId: 'assistantNote',
        extra: { uses_system_ui: true, isSmallSys: true },
    },
};

/** @type {Map<string, ChatMessage>} */
const resolvedTemplateMessages = new Map();
/** @type {Map<string, Promise<ChatMessage | undefined>>} */
const inflightTemplateMessages = new Map();

function buildDefaultSystemMessage() {
    /** @type {ChatMessage} */
    return {
        name: systemUserName,
        force_avatar: system_avatar,
        is_user: false,
        is_system: true,
        extra: { swipeable: false },
    };
}

function buildTemplateSystemMessage(type, mes) {
    const spec = LAZY_TEMPLATE_MESSAGES[type];
    const message = lodash.merge(buildDefaultSystemMessage(), {
        mes: mes ?? '',
        ...(spec?.extra ? { extra: spec.extra } : {}),
    });
    resolvedTemplateMessages.set(type, message);
    return message;
}

/**
 * Preloads a template-backed system message asynchronously so callers in async flows
 * avoid synchronous XHR while keeping startup free of unused template rendering.
 * @param {string} type
 * @returns {Promise<ChatMessage | undefined>}
 */
export async function ensureSystemMessageLoaded(type) {
    const spec = LAZY_TEMPLATE_MESSAGES[type];
    if (!spec) {
        return system_messages[type];
    }
    const existing = resolvedTemplateMessages.get(type);
    if (existing) {
        return existing;
    }
    let inflight = inflightTemplateMessages.get(type);
    if (!inflight) {
        inflight = renderTemplateAsync(spec.templateId, spec.data ? spec.data() : {})
            .then((mes) => buildTemplateSystemMessage(type, mes))
            .finally(() => {
                inflightTemplateMessages.delete(type);
            });
        inflightTemplateMessages.set(type, inflight);
    }
    return inflight;
}

function resolveTemplateSystemMessageSync(type) {
    const existing = resolvedTemplateMessages.get(type);
    if (existing) {
        return existing;
    }
    const spec = LAZY_TEMPLATE_MESSAGES[type];
    if (!spec) {
        return undefined;
    }
    const mes = renderTemplate(spec.templateId, spec.data ? spec.data() : {});
    return buildTemplateSystemMessage(type, mes);
}

export async function initSystemMessages() {
    resolvedTemplateMessages.clear();
    inflightTemplateMessages.clear();

    const defaultMessage = buildDefaultSystemMessage();
    const staticMessages = {
        slash_commands: lodash.merge(structuredClone(defaultMessage), {
            mes: '',
        }),
        macros: lodash.merge(structuredClone(defaultMessage), {
            mes: '',
        }),
        empty: lodash.merge(structuredClone(defaultMessage), {
            mes: 'No one hears you. <b>Hint&#58;</b> add more members to the group!',
        }),
        generic: lodash.merge(structuredClone(defaultMessage), {
            mes: 'Generic system message. User `text` parameter to override the contents',
        }),
    };

    Object.assign(system_messages, staticMessages);

    for (const type of Object.keys(LAZY_TEMPLATE_MESSAGES)) {
        Object.defineProperty(system_messages, type, {
            configurable: true,
            enumerable: true,
            get() {
                return resolveTemplateSystemMessageSync(type);
            },
            set(value) {
                resolvedTemplateMessages.set(type, value);
            },
        });
    }

    /** @type {ChatMessage} */
    const safetyMessage = {
        name: systemUserName,
        force_avatar: system_avatar,
        is_system: true,
        is_user: false,
        send_date: getMessageTimeStamp(),
        mes: t`You deleted a character/chat and arrived back here for safety reasons! Pick another character!`,
    };
    SAFETY_CHAT.splice(0, SAFETY_CHAT.length, safetyMessage);
}

function createMessageFromTemplate(systemMessage, type, text, extra) {
    const newMessage = { ...systemMessage, send_date: getMessageTimeStamp() };

    if (text) {
        newMessage.mes = text;
    }

    if (type === system_message_types.SLASH_COMMANDS) {
        newMessage.mes = getSlashCommandsHelp();
    }

    if (type === system_message_types.MACROS) {
        newMessage.mes = getMacrosHelp();
    }

    if (!newMessage.extra || typeof newMessage.extra !== 'object') {
        newMessage.extra = {};
    } else {
        newMessage.extra = { ...newMessage.extra };
    }

    newMessage.extra = Object.assign(newMessage.extra, extra);
    newMessage.extra.type = type;
    return newMessage;
}

/**
 * Gets a system message by type.
 * By default system messages are not swipeable.
 * This can be overridden by setting extra.swipeable to true.
 * @param {string} type Type of system message
 * @param {string} [text] Text to be sent
 * @param {ChatMessageExtra} [extra] Additional data to be added to the message
 * @returns {ChatMessage} System message object
 */
export function getSystemMessageByType(type, text, extra = {}) {
    const systemMessage = system_messages[type];

    if (!systemMessage) {
        return;
    }

    return createMessageFromTemplate(systemMessage, type, text, extra);
}

function appendSystemMessageToChat(newMessage, type) {
    chat.push(newMessage);
    addOneMessage(newMessage);
    setSendButtonState(false);
    if (type === system_message_types.SLASH_COMMANDS) {
        const browser = new SlashCommandBrowser();
        const spinner = document.querySelector('#chat .last_mes .custom-slashHelp');
        const parent = spinner.parentElement;
        spinner.remove();
        browser.renderInto(parent);
        browser.search.focus();
    }

    if (type === system_message_types.MACROS) {
        const browser = new MacroBrowser();
        const spinner = document.querySelector('#chat .last_mes .custom-macroHelp');
        if (spinner) {
            const parent = spinner.parentElement;
            spinner.remove();
            browser.renderInto(parent);
            browser.searchInput?.focus();
        }
    }
}

/**
 * Sends a system message to the chat.
 * @param {string} type Type of system message
 * @param {string} [text] Text to be sent
 * @param {ChatMessageExtra} [extra] Additional data to be added to the message
 */
export function sendSystemMessage(type, text, extra = {}) {
    if (LAZY_TEMPLATE_MESSAGES[type] && !resolvedTemplateMessages.has(type) && !text) {
        void ensureSystemMessageLoaded(type).then((loaded) => {
            if (!loaded) {
                return;
            }
            appendSystemMessageToChat(createMessageFromTemplate(loaded, type, text, extra), type);
        });
        return;
    }

    const newMessage = getSystemMessageByType(type, text, extra);
    if (!newMessage) {
        return;
    }
    appendSystemMessageToChat(newMessage, type);
}
