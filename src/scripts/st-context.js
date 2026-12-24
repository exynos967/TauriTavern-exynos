import {
    activateSendButtons,
    addOneMessage,
    appendMediaToMessage,
    callPopup,
    characters,
    chat,
    chat_metadata,
    CONNECT_API_MAP,
    create_save,
    deactivateSendButtons,
    event_types,
    eventSource,
    extension_prompts,
    extractMessageFromData,
    Generate,
    generateQuietPrompt,
    getCharacters,
    getCurrentChatId,
    getRequestHeaders,
    getThumbnailUrl,
    getMaxContextTokens,
    main_api,
    menu_type,
    messageFormatting,
    name1,
    name2,
    online_status,
    openCharacterChat,
    reloadCurrentChat,
    renameChat,
    saveChatConditional,
    saveMetadata,
    saveReply,
    saveSettingsDebounced,
    selectCharacterById,
    sendGenerationRequest,
    sendStreamingRequest,
    sendSystemMessage,
    setExtensionPrompt,
    stopGeneration,
    streamingProcessor,
    substituteParams,
    substituteParamsExtended,
    this_chid,
    updateChatMetadata,
    updateMessageBlock,
    printMessages,
    clearChat,
    unshallowCharacter,
    deleteLastMessage,
    getCharacterCardFields,
    swipe_right,
    swipe_left,
    generateRaw,
    generateRawData,
    showSwipeButtons,
    hideSwipeButtons,
    deleteMessage,
    refreshSwipeButtons,
    swipe,
    isSwipingAllowed,
    swipeState,
    ensureMessageMediaIsArray,
    getMediaDisplay,
    getMediaIndex,
    scrollChatToBottom,
    scrollChatSurfaceTo,
    scrollOnMediaLoad,
    getOneCharacter,
    getCharacterSource,
    waitForGenerationIdle,
} from '../script.js';
import {
    extension_settings,
    getExtensionManifest,
    isPromptTemplateDelegatedToThirdParty,
    ModuleWorkerWrapper,
    openThirdPartyExtensionMenu,
    renderExtensionTemplate,
    renderExtensionTemplateAsync,
    saveMetadataDebounced,
    UNSET_VALUE,
    writeExtensionField,
    writeExtensionFieldBulk,
} from './extensions.js';
import { groups, openGroupChat, selected_group, unshallowGroupMembers } from './group-chats.js';
import { addLocaleData, getCurrentLocale, t, translate } from './i18n.js';
import { hideLoader, showLoader } from './loader.js';
import { loader } from './action-loader.js';
import { MacrosParser } from './macros.js';
import { getChatCompletionModel, oai_settings } from './openai.js';
import { callGenericPopup, Popup, POPUP_RESULT, POPUP_TYPE } from './popup.js';
import { power_user, registerDebugFunction } from './power-user.js';
import { getPresetManager } from './preset-manager.js';
import { humanizedDateTime, isMobile, shouldSendOnEnter } from './RossAscends-mods.js';
import { ScraperManager } from './scrapers.js';
import { executeSlashCommands, executeSlashCommandsWithOptions, registerSlashCommand } from './slash-commands.js';
import { SlashCommand } from './slash-commands/SlashCommand.js';
import { ARGUMENT_TYPE, SlashCommandArgument, SlashCommandNamedArgument } from './slash-commands/SlashCommandArgument.js';
import { SlashCommandEnumValue } from './slash-commands/SlashCommandEnumValue.js';
import { SlashCommandParser } from './slash-commands/SlashCommandParser.js';
import { tag_map, tags, importTags } from './tags.js';
import { tokenizers, getTextTokens, getTokenCount, getTokenCountAsync, getTokenizerModel } from './tokenizers.js';
import { ToolManager } from './tool-calling.js';
import { accountStorage } from './util/AccountStorage.js';
import { timestampToMoment, uuidv4, importFromExternalUrl } from './utils.js';
import { addGlobalVariable, addLocalVariable, decrementGlobalVariable, decrementLocalVariable, deleteGlobalVariable, deleteLocalVariable, existsGlobalVariable, existsLocalVariable, getGlobalVariable, getLocalVariable, incrementGlobalVariable, incrementLocalVariable, setGlobalVariable, setLocalVariable } from './variables.js';
import { convertCharacterBook, getWorldInfoPrompt, loadWorldInfo, reloadEditor, saveWorldInfo, updateWorldInfoList, world_names } from './world-info.js';
import { ChatCompletionService } from './custom-request.js';
import { ConnectionManagerRequestService } from './extensions/shared.js';
import { updateReasoningUI, parseReasoningFromString, getReasoningTemplateByName } from './reasoning.js';
import { IGNORE_SYMBOL } from './constants.js';
import { macros } from './macros/macro-system.js';
import { MessageFormatter } from './message-formatter.js';
import { createSafeGenerate } from './util/safe-generate.js';

const generateSafely = createSafeGenerate({
    waitForIdle: waitForGenerationIdle,
    generate: Generate,
});

const noopRegisterHelper = () => { };
const getSwipeState = () => swipeState;
const getWorldInfoNames = () => Array.isArray(world_names) ? [...world_names] : [];

/**
 * Lazily initialized on first `getContext()` call so circular ESM imports (`script.js` /
 * `extensions.js` / `tool-calling.js`) are never touched during module evaluation (TDZ-safe).
 * @type {{
 *   registerMacro: typeof MacrosParser.registerMacro;
 *   unregisterMacro: typeof MacrosParser.unregisterMacro;
 *   registerFunctionTool: typeof ToolManager.registerFunctionTool;
 *   unregisterFunctionTool: typeof ToolManager.unregisterFunctionTool;
 *   isToolCallingSupported: typeof ToolManager.isToolCallingSupported;
 *   canPerformToolCalls: typeof ToolManager.canPerformToolCalls;
 *   registerDataBankScraper: typeof ScraperManager.registerDataBankScraper;
 *   swipe: Record<string, unknown>;
 *   variables: { local: Record<string, unknown>; global: Record<string, unknown> };
 *   symbols: { ignore: symbol };
 *   constants: { unset: string };
 * } | null}
 */
let staticContextBindings = null;

function getStaticContextBindings() {
    if (staticContextBindings === null) {
        staticContextBindings = Object.freeze({
            registerMacro: MacrosParser.registerMacro.bind(MacrosParser),
            unregisterMacro: MacrosParser.unregisterMacro.bind(MacrosParser),
            registerFunctionTool: ToolManager.registerFunctionTool.bind(ToolManager),
            unregisterFunctionTool: ToolManager.unregisterFunctionTool.bind(ToolManager),
            isToolCallingSupported: ToolManager.isToolCallingSupported.bind(ToolManager),
            canPerformToolCalls: ToolManager.canPerformToolCalls.bind(ToolManager),
            registerDataBankScraper: ScraperManager.registerDataBankScraper.bind(ScraperManager),
            swipe: Object.freeze({
                left: swipe_left,
                right: swipe_right,
                to: swipe,
                show: showSwipeButtons,
                hide: hideSwipeButtons,
                refresh: refreshSwipeButtons,
                isAllowed: isSwipingAllowed,
                state: getSwipeState,
            }),
            variables: Object.freeze({
                local: Object.freeze({
                    get: getLocalVariable,
                    set: setLocalVariable,
                    del: deleteLocalVariable,
                    add: addLocalVariable,
                    inc: incrementLocalVariable,
                    dec: decrementLocalVariable,
                    has: existsLocalVariable,
                }),
                global: Object.freeze({
                    get: getGlobalVariable,
                    set: setGlobalVariable,
                    del: deleteGlobalVariable,
                    add: addGlobalVariable,
                    inc: incrementGlobalVariable,
                    dec: decrementGlobalVariable,
                    has: existsGlobalVariable,
                }),
            }),
            symbols: Object.freeze({
                ignore: IGNORE_SYMBOL,
            }),
            constants: Object.freeze({
                unset: UNSET_VALUE,
            }),
        });
    }
    return staticContextBindings;
}

export function getContext() {
    const shared = getStaticContextBindings();
    return {
        accountStorage,
        chat,
        characters,
        groups,
        name1,
        name2,
        characterId: this_chid,
        groupId: selected_group,
        chatId: selected_group
            ? groups.find(x => x.id == selected_group)?.chat_id
            : (characters[this_chid]?.chat),
        getCurrentChatId,
        getRequestHeaders,
        reloadCurrentChat,
        renameChat,
        saveSettingsDebounced,
        onlineStatus: online_status,
        maxContext: Number(getMaxContextTokens()),
        chatMetadata: chat_metadata,
        saveMetadataDebounced,
        streamingProcessor,
        eventSource,
        eventTypes: event_types,
        addOneMessage,
        deleteLastMessage,
        deleteMessage,
        generate: generateSafely,
        sendStreamingRequest,
        sendGenerationRequest,
        stopGeneration,
        tokenizers,
        getTextTokens,
        /** @deprecated Use getTokenCountAsync instead */
        getTokenCount,
        getTokenCountAsync,
        extensionPrompts: extension_prompts,
        setExtensionPrompt,
        updateChatMetadata,
        saveChat: saveChatConditional,
        openCharacterChat,
        openGroupChat,
        saveMetadata,
        sendSystemMessage,
        activateSendButtons,
        deactivateSendButtons,
        saveReply,
        substituteParams,
        substituteParamsExtended,
        SlashCommandParser,
        SlashCommand,
        SlashCommandArgument,
        SlashCommandNamedArgument,
        SlashCommandEnumValue,
        ARGUMENT_TYPE,
        executeSlashCommandsWithOptions,
        /** @deprecated Use SlashCommandParser.addCommandObject() instead */
        registerSlashCommand,
        /** @deprecated Use executeSlashCommandWithOptions instead */
        executeSlashCommands,
        timestampToMoment,
        /** @deprecated Handlebars for extensions are no longer supported. */
        registerHelper: noopRegisterHelper,
        /** @deprecated Use `macros.register(name, { handler, description })` from scripts/macros/macro-system.js instead. */
        registerMacro: shared.registerMacro,
        /** @deprecated Use `macros.registry.unregisterMacro(name)` from scripts/macros/macro-system.js instead. */
        unregisterMacro: shared.unregisterMacro,
        registerFunctionTool: shared.registerFunctionTool,
        unregisterFunctionTool: shared.unregisterFunctionTool,
        isToolCallingSupported: shared.isToolCallingSupported,
        canPerformToolCalls: shared.canPerformToolCalls,
        ToolManager,
        registerDebugFunction,
        /** @deprecated Use renderExtensionTemplateAsync instead. */
        renderExtensionTemplate,
        renderExtensionTemplateAsync,
        registerDataBankScraper: shared.registerDataBankScraper,
        /** @deprecated Use callGenericPopup or Popup instead. */
        callPopup,
        callGenericPopup,
        /** @deprecated Use loader.show instead. */
        showLoader,
        /** @deprecated Use loader.hide instead. */
        hideLoader,
        mainApi: main_api,
        extensionSettings: extension_settings,
        isPromptTemplateDelegatedToThirdParty,
        ModuleWorkerWrapper,
        getTokenizerModel,
        generateQuietPrompt,
        generateRaw,
        generateRawData,
        writeExtensionField,
        writeExtensionFieldBulk,
        getThumbnailUrl,
        selectCharacterById,
        messageFormatting,
        shouldSendOnEnter,
        isMobile,
        t,
        translate,
        getCurrentLocale,
        addLocaleData,
        tags,
        tagMap: tag_map,
        menuType: menu_type,
        createCharacterData: create_save,
        /** @deprecated Legacy snake-case naming, compatibility with old extensions */
        event_types: event_types,
        Popup,
        POPUP_TYPE,
        POPUP_RESULT,
        chatCompletionSettings: oai_settings,
        powerUserSettings: power_user,
        getCharacters,
        getOneCharacter,
        getCharacterCardFields,
        getCharacterSource,
        importFromExternalUrl,
        importTags,
        uuidv4,
        humanizedDateTime,
        updateMessageBlock,
        appendMediaToMessage,
        ensureMessageMediaIsArray,
        getMediaDisplay,
        getMediaIndex,
        scrollChatToBottom,
        scrollChatSurfaceTo, // TT Project Contract: FrontendHostContract §3.7.
        scrollOnMediaLoad,
        macros,
        messageFormatter: MessageFormatter,
        loader,
        swipe: { ...shared.swipe },
        variables: {
            local: { ...shared.variables.local },
            global: { ...shared.variables.global },
        },
        loadWorldInfo,
        saveWorldInfo,
        reloadWorldInfoEditor: reloadEditor,
        updateWorldInfoList,
        convertCharacterBook,
        getWorldInfoPrompt,
        getWorldInfoNames,
        CONNECT_API_MAP,
        extractMessageFromData,
        getPresetManager,
        getChatCompletionModel,
        printMessages,
        clearChat,
        ChatCompletionService,
        ConnectionManagerRequestService,
        updateReasoningUI,
        parseReasoningFromString,
        getReasoningTemplateByName,
        unshallowCharacter,
        unshallowGroupMembers,
        getExtensionManifest,
        openThirdPartyExtensionMenu,
        symbols: { ...shared.symbols },
        constants: { ...shared.constants },
    };
}

export default getContext;
