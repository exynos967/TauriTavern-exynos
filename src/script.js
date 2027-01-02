import { getPageForItem, initPagination } from './scripts/pagination.js';
import { hostPlatform } from './scripts/util/host-identity.js';
import {
    showdown,
    DOMPurify,
    Popper,
    initLibraryShims,
    default as libs,
    lodash,
} from './lib.js';
import { getClientVersion as getBridgeClientVersion, getTauriTavernSettings, invoke, updateTauriTavernSettings } from './tauri-bridge.js';
import { SILLYTAVERN_COMPAT_VERSION } from './compat-version.js';
import { getPromptCacheUsage } from './scripts/util/prompt-cache-usage.js';
import { registerLifecycleFlushHandler } from './tauri/main/services/lifecycle/lifecycle-flush-service.js';
import { ensureIzoomifyLoaded, ensureSelect2Loaded } from './tauri/main/services/asset-loader/lazy-assets.js';
import {
    prepareMesTextHtmlWithRuntimePolicy,
} from './scripts/tauri/message/mes-text-write.js';
import { getCodeHighlightCoordinator } from './scripts/tauri/perf/code-highlight-coordinator.js';
import { installModalSelectionRelease } from './scripts/tauri/perf/modal-selection.js';
import { assertRequiredChatSurfaceParticipants, ChatSurfaceMissingParticipantError } from './tauri/main/services/chat-surface/capability-gate.js';
import { createChatScrollGestureTracker } from './tauri/main/adapters/chat-surface/chat-scroll-gesture-tracker.js';
import { installChatSurfaceRuntime } from './tauri/main/services/chat-surface/install.js';
import {
    initializeChatVirtualization,
    isChatVirtualizationEnabled,
} from './tauri/main/services/chat-surface/chat-virtualization-state.js';
import { initDrawers, getTopLevelDrawerPanel, isTopLevelDrawerOpen, setTopLevelDrawerOpen, toggleInlineDrawer } from './scripts/drawers.js';
import { initializeCodeMirrorEditor } from './scripts/tauri/codemirror-editor.js';
import { getListThumbnailUrl, initializeListThumbnails } from './scripts/tauri/list-thumbnails.js';
import {
    CHAT_COMMIT_REASON,
    initializeColdSwipes,
    coldSwipesEnabled,
    acceptActiveChatRevision,
    watchChatSnapshot,
    advanceActiveChatRevision,
    getActiveChatRevision,
    captureActiveChatRevisionSession,
    isActiveChatRevisionSession,
    markActiveChatRevisionSupersededBySync,
    isActiveChatRevisionSupersededBySync,
    clearActiveChatRevision,
    acceptColdChatPayload,
    discardColdChatPayload,
    releaseCurrentSwipeSource,
    hydrateMessageSwipes,
    readColdSwipeRecord,
    buildCharacterChatTarget,
    buildGroupChatTarget,
    resolveCharacterDirectoryId,
    loadCharacterChatPayload,
    normalizeChatFileName,
    saveCharacterChatPayload,
    saveCharacterChatMetadata,
    saveGroupChatPayload,
    appendChatMessageCommit,
    deleteChatMessagesCommit,
    switchChatSwipeCommit,
    updateChatMessageCommit,
    updateChatMetadataDirect,
} from './scripts/chat-payload-transport.js';
import {
    fetchBootstrapMetadata as fetchBootstrapMetadataIpc,
    getCsrfToken,
    pingBackend,
} from './scripts/tauri/ipc/system-ipc.js';
import { getSillyTavernSettingsSnapshot } from './scripts/tauri/ipc/settings-ipc.js';
import {
    CHARACTER_CREATE_WARNINGS,
    createCharacter,
    deleteCharacterByAvatar,
    duplicateCharacterByAvatar,
    editCharacter,
    exportCharacterCard,
    getAllCharactersList,
    getCharacterByAvatar,
    getCharacterChats,
    importCharacterFromForm,
    mergeCharacterAttributes,
    renameCharacterByAvatar,
} from './scripts/tauri/ipc/character-ipc.js';
import {
    deleteCharacterChatFile,
    exportChatPayload,
    importCharacterChatFromForm,
    renameCharacterChatFile,
} from './scripts/tauri/ipc/chat-ops-ipc.js';
import { extractErrorText, getCommandErrorMessage, isCommandCancelled } from './scripts/util/command-error-utils.js';
import { getActiveChatSnapshot } from './tauri/main/adapters/st/active-chat-ref.js';
import { chatCompletionSources } from './tauri/main/adapters/st/host-availability.js';
import { extension_prompt_roles, extension_prompt_types, isWorldInfoInjection } from './scripts/extension-prompts.js';
import {
    ChatInputFocusIntent,
    focusChatInput,
    installChatInputFocusKeeper,
    installChatInputYield,
} from './scripts/chat-input-focus.js';
import { getActiveIosPolicyCapabilities } from './scripts/tauritavern/ios-policy.js';
import { applyIosPolicyUiProjection } from './scripts/tauritavern/ios-policy-ui.js';
import { onDocumentInput } from './scripts/tauri/document-input-dispatch.js';
import {
    registerMessageStyleDedupParticipant,
} from './scripts/tauri/message/style-dedup.js';
import {
    createLegacyMcpGenerationContext,
    createUnavailableLegacyMcpGenerationContext,
} from './scripts/tauritavern/legacy-mcp-tools.js';
import { applyOutputPatches, buildOutputRevisionRequest } from './scripts/tauritavern/legacy-output-revision.js';
import { getAgentGenerationOptions } from './scripts/tauritavern/agent/agent-generation-router.js';
import {
    AGENT_RUN_STATE_CHANGED_EVENT,
    cancelActiveAgentRun,
    hasActiveAgentRun,
    resumeAndWaitForAgentRun,
    startAndWaitForAgentRun,
    submitGuidanceToActiveAgentRun,
    subscribeAgentRunState,
} from './scripts/tauritavern/agent/agent-run-controller.js';
import { agentErrorMessage } from './scripts/tauritavern/agent/agent-error-presenter.js';
import {
    enqueueImportedCharacterAgentAssetScan,
    pauseImportedCharacterAgentAssetQueue,
    resumeImportedCharacterAgentAssetQueue,
} from './scripts/tauri/agent-import-postprocess.js';
import { StagedFile } from './tauri/main/services/files/staged-file.js';
import { isAbortError } from './tauri/main/kernel/abort-error.js';
import { isRemoteSource } from './tauri/main/kernel/remote-source.js';
import { buildThumbnailUrl } from './tauri/main/context/asset-path-helpers.js';
import {
    cancelPendingGlobalVariablesSaves,
    captureSettingsSaveState,
    isSettingsConflictError,
    saveSettingsSnapshot,
} from './scripts/tauri/setting/settings-persistence.js';

import { humanizedDateTime, favsToHotswap, getMessageTimeStamp, dragElement, isMobile, initRossMods, autoloadLastChat } from './scripts/RossAscends-mods.js';
import { userStatsHandler, statMesProcess, initStats } from './scripts/stats.js';

import {
    METADATA_KEY,
    world_info,
    snapshotForcedWorldInfoRefs,
    acknowledgeForcedWorldInfoRefs,
    projectTimedWorldInfoToMetadata,
    getWorldInfoSettings,
    setWorldInfoSettings,
    world_names,
    selected_world_info,
    flushWorldInfoSaves,
    deleteWorldInfo,
    importEmbeddedWorldInfo,
    completeCharacterLorebookAdoption,
    checkEmbeddedWorld,
    setWorldInfoButtonClass,
    initWorldInfo,
    charUpdatePrimaryWorld,
    charSetAuxWorlds,
    cancelPendingWorldInfoSettingsSave,
    flushPendingWorldInfoSettings,
} from './scripts/world-info.js';

import {
    groups,
    group_generation_mode,
    selected_group,
    saveGroupChat,
    saveGroupMetadata,
    getGroups,
    applyGroupsSnapshot,
    generateGroupWrapper,
    is_group_generating,
    resetSelectedGroup,
    select_group_chats,
    regenerateGroup,
    group_generation_id,
    getGroupChat,
    renameGroupMember,
    createNewGroupChat,
    getGroupAvatar,
    deleteGroupChat,
    renameGroupChat,
    importGroupChat,
    getGroupBlock,
    getGroupDepthPrompts,
} from './scripts/group-chats.js';

import {
    loadPowerUserSettings,
    playMessageSound,
    power_user,
    persona_description_positions,
    loadMovingUIState,
    loadCharListState,
    sortEntitiesList,
    registerDebugFunction,
    flushEphemeralStoppingStrings,
    resetMovableStyles,
    forceCharacterEditorTokenize,
    applyPowerUserSettings,
    prepareGenerationControls,
    generatedTextFiltered,
    applyStylePins,
} from './scripts/power-user.js';

import {
    createToolData,
    getEnabledPresetToolDefinitions,
    isImageInliningSupported,
    setupChatCompletionPromptManager,
    sendOpenAIRequest,
    syncPromptManagerFromProvenance,
    loadOpenAISettings,
    oai_settings,
    getChatCompletionModel,
    proxies,
    loadProxyPresets,
    selected_proxy,
    initOpenAI,
} from './scripts/openai.js';

import {
    initBookmarks,
    showBookmarksButtons,
} from './scripts/bookmarks.js';

import {
    cancelDebounce,
    debounce,
    delay,
    countOccurrences,
    isOdd,
    sortMoments,
    timestampToMoment,
    timestampsForList,
    download,
    isDataURL,
    getCharaFilename,
    waitUntilCondition,
    resetScrollHeight,
    getBase64Async,
    isValidUrl,
    ensureImageFormatSupported,
    flashHighlight,
    toggleDrawer,
    isElementInViewport,
    copyText,
    escapeHtml,
    uuidv4,
    equalsIgnoreCaseAndAccents,
    importFromExternalUrl,
    trimSpaces,
    clamp,
    shakeElement,
    createTimeout,
} from './scripts/utils.js';
import { debounce_timeout, IGNORE_SYMBOL, inject_ids, MEDIA_SOURCE, MEDIA_TYPE, SCROLL_BEHAVIOR, SWIPE_DIRECTION, SWIPE_SOURCE, SWIPE_STATE } from './scripts/constants.js';

import { activateDeferredThirdPartyExtensions, activateRequiredChatSurfaceExtensions, activateStartupSystemExtensions, applyExtensionSettings, cancelDebouncedMetadataSave, ChatSurfaceRendererConflictError, doDailyExtensionUpdatesCheck, extension_settings, flushPendingMetadataSave, initExtensions, isCodeRenderDelegatedToThirdPartyRenderer, isPromptTemplateDelegatedToThirdParty, primeQuickReplySets, runGenerationInterceptors, startOfflineExtensionsDiscovery } from './scripts/extensions.js';
import { CONNECT_API_MAP, initDefaultSlashCommands, initSlashCommandAutoComplete, isExecutingCommandsFromChatInput, pauseScriptExecution, stopScriptExecution, UNIQUE_APIS } from './scripts/slash-commands.js';
import { initMacroAutoComplete } from './scripts/autocomplete/MacroAutoComplete.js';
import {
    tag_map,
    tags,
    createTagStateContext,
    filterByTagState,
    isBogusFolder,
    isBogusFolderOpen,
    chooseBogusFolder,
    getTagBlock,
    loadTagsSettings,
    printTagFiltersBatch,
    getTagKeyForEntity,
    printTagList,
    createTagMapFromList,
    renameTagKey,
    importTags,
    tag_filter_type,
    compareTagsForSort,
    initTags,
    applyTagsOnCharacterSelect,
    applyTagsOnGroupSelect,
    tag_import_setting,
    applyCharacterTagsToMessageDivs,
} from './scripts/tags.js';
import { initSecrets, primeSecretStateSnapshot, readSecretState, secret_state } from './scripts/secrets.js';
import { markdownExclusionExt } from './scripts/showdown-exclusion.js';
import { markdownUnderscoreExt } from './scripts/showdown-underscore.js';
import { initAuthorsNote, setFloatingPrompt } from './scripts/authors-note.js';
import { registerPromptManagerMigration } from './scripts/PromptManager.js';
import { getRegexedString, regex_placement } from './scripts/extensions/regex/engine.js';
import { initLogprobs } from './scripts/logprobs.js';
import { FILTER_STATES, FILTER_TYPES, FilterHelper, isFilterState } from './scripts/filters.js';
import { getCurrentLocale, initLocales, populateLanguageSelect, t, translate } from './scripts/i18n.js';
import { ensureDrawerHydrated, isDrawerHydrated, onDrawerHydrated } from './tauri/main/services/drawer-runtime/drawer-hydrator.js';
import { getFriendlyTokenizerName, getTokenCount, getTokenCountAsync, initTokenizers, saveTokenCache } from './scripts/tokenizers.js';
import {
    user_avatar,
    primeUserAvatarsSnapshot,
    getUserAvatars,
    getUserAvatar,
    setUserAvatar,
    initPersonas,
    setPersonaDescription,
    initUserAvatar,
    updatePersonaConnectionsAvatarList,
    isPersonaPanelOpen,
} from './scripts/personas.js';
import { getBackgrounds, initBackgrounds, loadBackgroundSettings, background_settings, prefetchBackgrounds } from './scripts/backgrounds.js';
import { hideLoader, showLoader, removePreloader } from './scripts/loader.js';
import { loader } from './scripts/action-loader.js';
import { BulkEditOverlay } from './scripts/BulkEditOverlay.js';
import { initModelProviders } from './scripts/model-providers.js';
import { hasPendingFileAttachment, populateFileAttachment, isExternalMediaAllowed, preserveNeutralChat, restoreNeutralChat, formatCreatorNotes, initChatUtilities, addDOMPurifyHooks } from './scripts/chats.js';
import {
    canReuseMessageDisplay,
    registerHtmlCodePreviewParticipant,
} from './scripts/html-code-preview.js';
import { getPresetManager, initPresetManager } from './scripts/preset-manager.js';
import { getLastMessageId } from './scripts/macros/chat-helpers.js';
import { initRegisterMacros } from './scripts/macros/macro-system.js';
import { currentUser, setUserControls } from './scripts/user.js';
import { POPUP_RESULT, POPUP_TYPE, Popup, callGenericPopup, fixToastrForDialogs } from './scripts/popup.js';
import { cloneTemplateElement, getRowTemplate, renderTemplate, renderTemplateAsync } from './scripts/templates.js';
import { initScrapers } from './scripts/scrapers.js';
import { DragAndDropHandler } from './scripts/dragdrop.js';
import { initializeShareTargetImport } from './scripts/share-target-import.js';
import { INTERACTABLE_CONTROL_CLASS, initKeyboard } from './scripts/keyboard.js';
import { CONTROL_SHELL_CLASS, preinitializeLegacyControlsSubtree } from './scripts/legacy-controls.js';
import { initDynamicStyles } from './scripts/dynamic-styles.js';
import { initInputMarkdown } from './scripts/input-md-formatting.js';
import { AbortReason } from './scripts/util/AbortReason.js';
import { registerExtensionSlashCommands as initExtensionSlashCommands } from './scripts/extensions-slashcommands.js';
import { ToolManager } from './scripts/tool-calling.js';
import { addShowdownPatch } from './scripts/util/showdown-patch.js';
import { applyBrowserFixes } from './scripts/browser-fixes.js';
import {
    isMobileImmersiveFullscreenSupported,
    setMobileImmersiveFullscreenEnabled,
} from './scripts/mobile-system-ui.js';
import { initServerHistory } from './scripts/server-history.js';
import { initSettingsSearch } from './scripts/setting-search.js';
import { initBulkEdit } from './scripts/bulk-edit.js';
import { getContext } from './scripts/st-context.js';
import { extractReasoningFromData, extractReasoningSignatureFromData, initReasoning, parseReasoningInSwipes, PromptReasoning, updateReasoningUI } from './scripts/reasoning.js';
import { accountStorage } from './scripts/util/AccountStorage.js';
import { initWelcomeScreen, openPermanentAssistantChat, openPermanentAssistantCard, getPermanentAssistantAvatar, hasAssignedPermanentAssistant } from './scripts/welcome-screen.js';
import { initDataMaid } from './scripts/data-maid.js';
import { captureItemizedPromptsSaveSnapshot, clearItemizedPrompts, deleteItemizedPromptForMessage, deleteItemizedPrompts, findItemizedPromptSet, initItemizedPrompts, itemizedParams, itemizedPrompts, loadItemizedPrompts, promptItemize, replaceItemizedPromptText, saveItemizedPrompts, swapItemizedPrompts, unloadItemizedPrompts, upsertItemizedPromptRecord } from './scripts/itemized-prompts.js';
import { getSystemMessageByType, initSystemMessages, SAFETY_CHAT, sendSystemMessage, system_message_types, system_messages } from './scripts/system-messages.js';
import { event_types, eventSource } from './scripts/events.js';
import { initAccessibility } from './scripts/a11y.js';
import { initSortableList } from './scripts/sortable-list.js';
import { initDomHandlers, setAriaRelation, keepFocus, ensureElementId } from './scripts/dom-handlers.js';
import { makeKeyboardInteractable } from './scripts/legacy-controls.js';
import { SimpleMutex } from './scripts/util/SimpleMutex.js';
import { yieldIfNeeded } from './scripts/util/main-thread-yield.js';
import { initPopupMenu } from './scripts/popup-menu.js';
import { createGenerationIdleGate } from './scripts/util/generation-idle-gate.js';
import { shouldEmitCharacterMessageEvents, shouldUnblockGenerationAfterUnhandledError } from './scripts/util/generation-lifecycle.js';
import { GenerationError, appendApiError } from './scripts/util/generation-error.js';
import { addChatBackupsBrowser, releaseChatBackups } from './scripts/chat-backups.js';
import { createStartupStatusOverlay, showStartupFailure } from './scripts/tauri/startup/startup-status-overlay.js';
import { loadUserStylesheet, settleSafeModePrompt } from './scripts/tauri/startup/safe-mode.js';
import { canJumpToSwipeForMessage, canOpenSwipePickerForMessage, initSwipePicker } from './scripts/swipe-picker.js';

import { registerScriptRuntime } from './scripts/core/script-runtime.js';
import {
    invalidateMessageDepths,
    getNonSystemDepth,
    messageFormatting,
    formattedMessageHtmlCache,
    invalidateMessageFormattingCache,
    setLastFinalFormattedMessage,
    createStreamingBlockPlanFormatter,
    createStreamingMessageFormatter,
    createStreamingMesTextWriter,
    balanceStreamingMarkup,
    createModelIcon,
    addCopyToCodeBlocks,
    getMessageTextHTML,
    prepareMessageContent,
} from './scripts/core/message-formatting.js';
import {
    setElementDisplayVisible,
    updateMessageBlock,
    ensureMessageMediaIsArray,
    getMediaDisplay,
    getMediaIndex,
    appendMediaToMessage,
    showPendingToolCalls,
    completePendingToolCall,
    clearPendingToolCalls,
    handleToolInvocationError,
    addOneMessage,
    updateMessageElement,
    getCharacterAvatar,
    formatCharacterAvatar,
    shouldCountMessageTokens,
    cancelChatBottomFrame,
    scrollChatToBottom,
} from './scripts/core/message-render.js';
import {
    substituteParamsExtended,
    substituteParamsLegacy,
    substituteParams,
    getStoppingStrings,
    generateQuietPrompt,
    processCommands,
    extractMessageBias,
    preparePersonaDescriptionExtensionPrompt,
    getExtensionPromptByName,
    getExtensionPromptMaxDepth,
    getInChatInjectionDepths,
    getExtensionPrompt,
    baseChatReplace,
    createLazyFields,
    getCharacterCardFieldsSource,
    createCharacterCardFields,
    getCharacterCardFieldsLazy,
    getCharacterCardFields,
    parseMesExamples,
    isStreamingEnabled,
    showStopButton,
    hideStopButton,
} from './scripts/core/prompt-helpers.js';
import { StreamingProcessor } from './scripts/core/streaming-processor.js';
import { installSyncAppliedReconciler } from './scripts/core/sync-applied-reconciler.js';
import {
    isSyncReloadPending,
    registerSyncReloadPreparer,
} from './scripts/tauri/setting/setting-panel/sync-reload-state.js';
import {
    extractTitleFromData,
    extractImagesFromData,
    parseAndSaveLogprobs,
    extractMessageFromData,
    extractJsonFromData,
    extractMultiSwipes,
    cleanUpMessage,
    processImageAttachment,
} from './scripts/core/response-extractors.js';
import {
    isSameChatRef,
    getProjectedChatStateId,
    setProjectedChatStateId,
    restoreChatMetadataProjectionSnapshot,
    safeSnapshotVariablesJson,
    snapshotGlobalVariablesObject,
    applyReconciledGlobalVariablesUpdate,
    reconcileNativeGlobalVariablesWrite,
    captureVariableProjectionCommitContext,
    applyCommittedVariableProjection,
    extractBranchStateIdFromExtra,
    syncBranchStateProjectionForActiveSwipe,
    resolveFrozenTurnSpeakerAndPreset,
    syncAuthoritativeGlobalWorldbooks,
    applyNativeOutputSideEffects,
} from './scripts/core/variable-projection.js';
import {
    updateViewMessageIds,
    syncMountedDeleteState,
    syncMountedChatViewState,
    shouldUseBoundedChatSurface,
    reconcileMountedChatSurface,
    resetChatSurfaceView,
    rerenderChatMessage,
    isBoundedChatSurfaceView,
    jumpBoundedChatSurfaceToMessage,
    syncChatSurfaceProjectionHold,
    withChatSurfaceStructureMutation,
    withChatSurfaceRuntimeAdmissionSuspended,
    getChatScrollTop,
    getChatScrollHeight,
    setChatScrollTop,
    offsetChatScrollTop,
    scrollChatSurfaceTo,
    animateChatScrollTop,
    getFirstDisplayedMessageId,
} from './scripts/core/chat-surface-proxies.js';
import {
    ensureSwipes,
    syncMesToSwipe,
    syncSwipeToMes,
    updateSwipeCounter,
    isSwipingAllowed,
    isMessageSwipeable,
    getOverswipeBehavior,
    refreshSwipeButtons,
    refreshActiveSwipeButtons,
    showSwipeButtons,
    hideSwipeButtons,
    deleteSwipe,
    swipe,
    swipe_left,
    swipe_right,
} from './scripts/core/swipe-controller.js';
import {
    setMessageText,
    openMessageDelete,
    setMessageActionsExpanded,
    messageEditAuto,
    messageEdit,
    messageEditCancel,
    messageEditMove,
    messageEditDone,
    getChatsFromFiles,
    getPastCharacterChats,
    getCurrentChatDetails,
    displayPastChats,
    setChatHistoryOpen,
    updateEditArrowClasses,
    closeMessageEditor,
} from './scripts/core/message-edit-and-history.js';

export {
    invalidateMessageDepths,
    messageFormatting,
    invalidateMessageFormattingCache,
    createStreamingBlockPlanFormatter,
    createStreamingMessageFormatter,
    createStreamingMesTextWriter,
    balanceStreamingMarkup,
    createModelIcon,
    addCopyToCodeBlocks,
    updateMessageBlock,
    ensureMessageMediaIsArray,
    getMediaDisplay,
    getMediaIndex,
    appendMediaToMessage,
    addOneMessage,
    updateMessageElement,
    getCharacterAvatar,
    formatCharacterAvatar,
    scrollChatToBottom,
    substituteParamsExtended,
    substituteParamsLegacy,
    substituteParams,
    getStoppingStrings,
    generateQuietPrompt,
    processCommands,
    extractMessageBias,
    getExtensionPromptByName,
    getExtensionPromptMaxDepth,
    getInChatInjectionDepths,
    getExtensionPrompt,
    baseChatReplace,
    createLazyFields,
    getCharacterCardFieldsSource,
    createCharacterCardFields,
    getCharacterCardFieldsLazy,
    getCharacterCardFields,
    parseMesExamples,
    isStreamingEnabled,
    extractMessageFromData,
    extractJsonFromData,
    cleanUpMessage,
    captureVariableProjectionCommitContext,
    applyCommittedVariableProjection,
    updateViewMessageIds,
    resetChatSurfaceView,
    rerenderChatMessage,
    isBoundedChatSurfaceView,
    jumpBoundedChatSurfaceToMessage,
    syncChatSurfaceProjectionHold,
    withChatSurfaceStructureMutation,
    withChatSurfaceRuntimeAdmissionSuspended,
    getChatScrollTop,
    getChatScrollHeight,
    setChatScrollTop,
    offsetChatScrollTop,
    scrollChatSurfaceTo,
    animateChatScrollTop,
    getFirstDisplayedMessageId,
    ensureSwipes,
    syncMesToSwipe,
    syncSwipeToMes,
    updateSwipeCounter,
    isSwipingAllowed,
    isMessageSwipeable,
    getOverswipeBehavior,
    refreshSwipeButtons,
    refreshActiveSwipeButtons,
    showSwipeButtons,
    hideSwipeButtons,
    deleteSwipe,
    swipe,
    swipe_left,
    swipe_right,
    messageEdit,
    getChatsFromFiles,
    getPastCharacterChats,
    getCurrentChatDetails,
    displayPastChats,
    setChatHistoryOpen,
    updateEditArrowClasses,
    closeMessageEditor,
};

registerScriptRuntime({
    // Mutable state (read + write)
    get is_delete_mode() { return is_delete_mode; },
    set is_delete_mode(v) { is_delete_mode = v; },
    get is_send_press() { return is_send_press; },
    set is_send_press(v) { is_send_press = v; },
    set lastFinalFormattedMessage(v) { setLastFinalFormattedMessage(v); },
    get lastSwipeInfo() { return lastSwipeInfo; },
    set lastSwipeInfo(v) { lastSwipeInfo = v; },
    get mesForShowdownParse() { return mesForShowdownParse; },
    set mesForShowdownParse(v) { mesForShowdownParse = v; },
    get pendingBranchStateRealignment() { return pendingBranchStateRealignment; },
    set pendingBranchStateRealignment(v) { pendingBranchStateRealignment = v; },
    get recentSwipes() { return recentSwipes; },
    set recentSwipes(v) { recentSwipes = v; },
    get isChatScrollUserInteracting() { return isChatScrollUserInteracting; },
    get scrollLock() { return scrollLock; },
    get swipeState() { return swipeState; },
    set swipeState(v) { swipeState = v; },
    get swipeableMessageId() { return swipeableMessageId; },
    set swipeableMessageId(v) { swipeableMessageId = v; },
    get swipesHidden() { return swipesHidden; },
    set swipesHidden(v) { swipesHidden = v; },
    get this_del_mes() { return this_del_mes; },
    set this_del_mes(v) { this_del_mes = v; },
    get this_edit_mes_chname() { return this_edit_mes_chname; },
    set this_edit_mes_chname(v) { this_edit_mes_chname = v; },
    get this_edit_mes_id() { return this_edit_mes_id; },
    set this_edit_mes_id(v) { this_edit_mes_id = v; },

    // Live state & callbacks (read-only getters avoid any TDZ across script.js)
    get Generate() { return Generate; },
    get MAX_INJECTION_DEPTH() { return MAX_INJECTION_DEPTH; },
    get Popup() { return Popup; },
    get TempResponseLength() { return TempResponseLength; },
    get activeChatSessionEpoch() { return activeChatSessionEpoch; },
    get addChatBackupsBrowser() { return addChatBackupsBrowser; },
    get addOneMessage() { return addOneMessage; },
    get animation_duration() { return animation_duration; },
    get appendMediaToMessage() { return appendMediaToMessage; },
    get applyCharacterTagsToMessageDivs() { return applyCharacterTagsToMessageDivs; },
    get applyNativeOutputSideEffects() { return applyNativeOutputSideEffects; },
    get applyStylePins() { return applyStylePins; },
    get balanceStreamingMarkup() { return balanceStreamingMarkup; },
    get bumpChatStateMutationEpoch() { return bumpChatStateMutationEpoch; },
    get canJumpToSwipeForMessage() { return canJumpToSwipeForMessage; },
    get canOpenSwipePickerForMessage() { return canOpenSwipePickerForMessage; },
    get cancelChatBottomFrame() { return cancelChatBottomFrame; },
    get cancelDebounce() { return cancelDebounce; },
    get cancelDebouncedChatSave() { return cancelDebouncedChatSave; },
    get stopOpeningLayoutFollow() { return stopOpeningLayoutFollow; },
    get captureActiveChatStableTarget() { return captureActiveChatStableTarget; },
    get captureChatSessionGuard() { return captureChatSessionGuard; },
    get characters() { return characters; },
    get chat() { return chat; },
    get chatElement() { return chatElement; },
    get chatSaveTimeout() { return chatSaveTimeout; },
    get chatStateMutationEpoch() { return chatStateMutationEpoch; },
    get chatSurface() { return chatSurface; },
    get chat_metadata() { return chat_metadata; },
    get clamp() { return clamp; },
    get clearPendingBranchStateRealignment() { return clearPendingBranchStateRealignment; },
    get closeMessageEditor() { return closeMessageEditor; },
    get collectAgentPersistStateIdsFromExtra() { return collectAgentPersistStateIdsFromExtra; },
    get collectBranchStateIdFromExtra() { return collectBranchStateIdFromExtra; },
    get completedChatSaveSeq() { return completedChatSaveSeq; },
    get converter() { return converter; },
    get createStreamingMesTextWriter() { return createStreamingMesTextWriter; },
    get createTimeout() { return createTimeout; },
    get deactivateSendButtons() { return deactivateSendButtons; },
    get debounce() { return debounce; },
    get default_avatar() { return default_avatar; },
    get extension_prompts() { return extension_prompts; },
    get extension_settings() { return extension_settings; },
    get extractMessageBias() { return extractMessageBias; },
    get finalizeMessageContent() { return finalizeMessageContent; },
    get flashHighlight() { return flashHighlight; },
    get flushPendingSettingsSave() { return flushPendingSettingsSave; },
    get flushPendingWorldInfoSettings() { return flushPendingWorldInfoSettings; },
    get formattedMessageHtmlCache() { return formattedMessageHtmlCache; },
    get getChatScrollHeight() { return getChatScrollHeight; },
    get getChatScrollTop() { return getChatScrollTop; },
    get getContext() { return getContext; },
    get getMessageTextHTML() { return getMessageTextHTML; },
    get getNonSystemDepth() { return getNonSystemDepth; },
    get getPresetManager() { return getPresetManager; },
    get getRegexedString() { return getRegexedString; },
    get getThumbnailUrl() { return getThumbnailUrl; },
    get getTokenCountAsync() { return getTokenCountAsync; },
    get globalVariablesMutationEpoch() { return globalVariablesMutationEpoch; },
    get groups() { return groups; },
    get hideSwipeButtons() { return hideSwipeButtons; },
    get isPromptTemplateDelegatedToThirdParty() { return isPromptTemplateDelegatedToThirdParty; },
    get hostSupportsNativeChatCompiler() { return hostSupportsNativeChatCompiler; },
    get hydrateChatMessageSwipes() { return hydrateChatMessageSwipes; },
    get invalidateMessageDepths() { return invalidateMessageDepths; },
    get invalidateMessageFormattingCache() { return invalidateMessageFormattingCache; },
    get isGenerating() { return isGenerating; },
    get isMatchingPendingChatSaveKind() { return isMatchingPendingChatSaveKind; },
    get isPendingBranchStateRealignmentForActiveSession() { return isPendingBranchStateRealignmentForActiveSession; },
    get isSameActiveChatSession() { return isSameActiveChatSession; },
    get isStreamingEnabled() { return isStreamingEnabled; },
    get is_group_generating() { return is_group_generating; },
    get keepFocus() { return keepFocus; },
    get main_api() { return main_api; },
    get messageFormatting() { return messageFormatting; },
    get messageTemplate() { return messageTemplate; },
    get name1() { return name1; },
    get name2() { return name2; },
    get notifyGlobalVariablesMutated() { return notifyGlobalVariablesMutated; },
    get oai_settings() { return oai_settings; },
    get pendingChatSaveKind() { return pendingChatSaveKind; },
    get pendingChatSaveTask() { return pendingChatSaveTask; },
    get power_user() { return power_user; },
    get projectTimedWorldInfoToMetadata() { return projectTimedWorldInfoToMetadata; },
    get pruneAgentPersistentStatesAfterDeletion() { return pruneAgentPersistentStatesAfterDeletion; },
    get pruneBranchStatesAfterDeletion() { return pruneBranchStatesAfterDeletion; },
    get reconcileMountedChatSurface() { return reconcileMountedChatSurface; },
    get redisplayChat() { return redisplayChat; },
    get refreshActiveSwipeButtons() { return refreshActiveSwipeButtons; },
    get regex_placement() { return regex_placement; },
    get releaseChatBackups() { return releaseChatBackups; },
    get reloadCurrentChat() { return reloadCurrentChat; },
    get removeMacros() { return removeMacros; },
    get saveChatConditional() { return saveChatConditional; },
    get saveChatDebounced() { return saveChatDebounced; },
    get saveChatMessageAppend() { return saveChatMessageAppend; },
    get saveChatMessageUpdate() { return saveChatMessageUpdate; },
    get saveChatSwipeSwitch() { return saveChatSwipeSwitch; },
    get saveImageToMessage() { return saveImageToMessage; },
    get saveReply() { return saveReply; },
    get saveSettingsDebounced() { return saveSettingsDebounced; },
    get scheduleDebouncedGranularChatSave() { return scheduleDebouncedGranularChatSave; },
    get scrollChatToBottom() { return scrollChatToBottom; },
    get selected_group() { return selected_group; },
    get selected_world_info() { return selected_world_info; },
    get setAriaRelation() { return setAriaRelation; },
    get setChatScrollTop() { return setChatScrollTop; },
    get setElementDisplayVisible() { return setElementDisplayVisible; },
    get setExtensionPrompt() { return setExtensionPrompt; },
    get settings() { return settings; },
    get settingsReady() { return settingsReady; },
    get settingsSavePending() { return settingsSavePending; },
    get settingsSavePromise() { return settingsSavePromise; },
    get shakeElement() { return shakeElement; },
    get shouldCountMessageTokens() { return shouldCountMessageTokens; },
    get sortMoments() { return sortMoments; },
    get streamingProcessor() { return streamingProcessor; },
    get substituteParams() { return substituteParams; },
    get swapItemizedPrompts() { return swapItemizedPrompts; },
    get swipe() { return swipe; },
    get swipes() { return swipes; },
    get syncLastInContextMessageMarker() { return syncLastInContextMessageMarker; },
    get syncMesToSwipe() { return syncMesToSwipe; },
    get systemUserName() { return systemUserName; },
    get system_avatar() { return system_avatar; },
    get system_message_types() { return system_message_types; },
    get this_chid() { return this_chid; },
    get timestampsForList() { return timestampsForList; },
    get trimSpaces() { return trimSpaces; },
    get tryGetActiveChatRef() { return tryGetActiveChatRef; },
    get unblockGeneration() { return unblockGeneration; },
    get updateEditArrowClasses() { return updateEditArrowClasses; },
    get updateReasoningUI() { return updateReasoningUI; },
    get updateSwipeCounter() { return updateSwipeCounter; },
    get world_info() { return world_info; },
});

// API OBJECT FOR EXTERNAL WIRING
globalThis.SillyTavern = {
    libs,
    getContext,
    i18n: {
        t,
        translate,
    },
};

export {
    user_avatar,
    setUserAvatar,
    getUserAvatars,
    getUserAvatar,
    isOdd,
    countOccurrences,
    renderTemplate,
    promptItemize,
    itemizedPrompts,
    saveItemizedPrompts,
    loadItemizedPrompts,
    itemizedParams,
    clearItemizedPrompts,
    replaceItemizedPromptText,
    deleteItemizedPrompts,
    findItemizedPromptSet,
    UNIQUE_APIS,
    CONNECT_API_MAP,
    system_messages,
    system_message_types,
    sendSystemMessage,
    getSystemMessageByType,
    event_types,
    eventSource,
    /** @deprecated Use setCharacterSettingsOverrides instead. */
    setCharacterSettingsOverrides as setScenarioOverride,
    /** @deprecated Use appendMediaToMessage instead. */
    appendMediaToMessage as appendImageToMessage,
    /** @deprecated Use getMaxPromptTokens instead. */
    getMaxPromptTokens as getMaxContextSize,
};

/**
 * Wait for page to load before continuing the app initialization.
 */
await new Promise((resolve) => {
    if (document.readyState === 'complete') {
        resolve();
    } else {
        window.addEventListener('load', resolve);
    }
});

// Configure toast library:
toastr.options = {
    positionClass: 'toast-top-center',
    closeButton: false,
    progressBar: false,
    showDuration: 250,
    hideDuration: 250,
    timeOut: 4000,
    extendedTimeOut: 10000,
    showEasing: 'linear',
    hideEasing: 'linear',
    showMethod: 'fadeIn',
    hideMethod: 'fadeOut',
    escapeHtml: true,
    onHidden: function () {
        // If we have any dialog still open, the last "hidden" toastr will remove the toastr-container. We need to keep it alive inside the dialog though
        // so the toasts still show up inside there.
        fixToastrForDialogs();
    },
};

// Run once during startup
toastr.subscribe(function (args) {
    if (args.state !== 'visible') {
        return;
    }

    const $container = toastr.getContainer(args.options, false);
    if (!$container || !$container.length) {
        return;
    }

    // toastr has already inserted the element at this point
    const $toast = args.options.newestOnTop
        ? $container.children().first()
        : $container.children().last();

    // Meaning of "clickable":
    // Interactable unless tapToDismiss was explicitly false
    const isInteractable = args.options.tapToDismiss !== false;
    $toast.toggleClass('interactable', isInteractable);
    if (isInteractable) {
        $toast.attr('title', t`Tap to close`);
    } else {
        $toast.removeAttr('title');
        $toast.addClass('toast-non-interactable');
    }
});

const TAURI_BACKEND_ERROR_EVENT = 'tauritavern:backend-error';
const TAURI_BACKEND_ERROR_QUEUE_KEY = '__TAURITAVERN_BACKEND_ERROR_QUEUE__';
const TAURI_BACKEND_ERROR_READY_KEY = '__TAURITAVERN_BACKEND_ERROR_CONSUMER_READY__';
const BACKEND_ERROR_DEDUPE_WINDOW_MS = 1200;
const backendErrorToastTimestamps = new Map();
let hostSupportsNativeChatCompiler = true;

function normalizeBackendErrorMessage(payload) {
    if (typeof payload === 'string') {
        return payload.trim();
    }

    if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
        return '';
    }

    return typeof payload.message === 'string' ? payload.message.trim() : '';
}

function shouldDisplayBackendErrorToast(message) {
    const now = Date.now();
    const lastTimestamp = backendErrorToastTimestamps.get(message) || 0;
    if (now - lastTimestamp < BACKEND_ERROR_DEDUPE_WINDOW_MS) {
        return false;
    }

    backendErrorToastTimestamps.set(message, now);

    if (backendErrorToastTimestamps.size > 128) {
        for (const [cachedMessage, timestamp] of backendErrorToastTimestamps.entries()) {
            if (now - timestamp > BACKEND_ERROR_DEDUPE_WINDOW_MS * 5) {
                backendErrorToastTimestamps.delete(cachedMessage);
            }
        }
    }

    return true;
}

function showBackendErrorToast(payload) {
    const message = normalizeBackendErrorMessage(payload);
    if (!message || !shouldDisplayBackendErrorToast(message)) {
        return;
    }

    toastr.error(message, t`Backend Error`, {
        timeOut: 10000,
        extendedTimeOut: 15000,
        preventDuplicates: true,
    });
}

function installBackendErrorToasts() {
    window.addEventListener(TAURI_BACKEND_ERROR_EVENT, (event) => {
        showBackendErrorToast(event?.detail);
    });

    window[TAURI_BACKEND_ERROR_READY_KEY] = true;

    const queuedErrors = window[TAURI_BACKEND_ERROR_QUEUE_KEY];
    if (Array.isArray(queuedErrors) && queuedErrors.length > 0) {
        for (const payload of queuedErrors) {
            showBackendErrorToast(payload);
        }
    }
    window[TAURI_BACKEND_ERROR_QUEUE_KEY] = [];
}

installBackendErrorToasts();

export const characterGroupOverlay = new BulkEditOverlay();

// Markdown converter
export let mesForShowdownParse; //intended to be used as a context to compare showdown strings against
/** @type {import('showdown').Converter} */
export let converter;

// array for prompt token calculations

export const systemUserName = 'SillyTavern System';
export const neutralCharacterName = 'Assistant';
let default_user_name = 'User';
export let name1 = default_user_name;
export let name2 = systemUserName;
/** @type {ChatMessage[]} */
export let chat = [];

let activeChatSessionEpoch = 0;
let chatStateMutationEpoch = 0;
let globalVariablesMutationEpoch = 0;
let completedChatSaveSeq = 0;
let nativeGenerationTurnSeq = 0;
let chatNavigationSeq = 0;
let activeCharacterChatLoadSeq = 0;
/** @type {AbortController | null} */
let activeCharacterChatLoadController = null;
/** @type {import('./tauri/main/kernel/variable-projection.js').PendingBranchStateRealignment | null} */
let pendingBranchStateRealignment = null;

function abortActiveCharacterChatLoad() {
    const controller = activeCharacterChatLoadController;
    activeCharacterChatLoadController = null;
    controller?.abort();
}

// Chat lists and pending saves can resolve out of order before a reader exists.
export function beginChatNavigation() {
    const seq = ++chatNavigationSeq;
    return () => seq === chatNavigationSeq;
}

function bumpActiveChatSessionEpoch() {
    activeChatSessionEpoch += 1;
    chatStateMutationEpoch += 1;
    pendingBranchStateRealignment = null;
    abortActiveCharacterChatLoad();
}

function isPendingBranchStateRealignmentForActiveSession() {
    return Boolean(
        pendingBranchStateRealignment
        && pendingBranchStateRealignment.sessionEpoch === activeChatSessionEpoch
        && isSameChatRef(tryGetActiveChatRef(), pendingBranchStateRealignment.chatRef),
    );
}

function clearPendingBranchStateRealignment() {
    pendingBranchStateRealignment = null;
}

export function getPendingBranchStateRealignment() {
    return isPendingBranchStateRealignmentForActiveSession()
        ? { ...pendingBranchStateRealignment }
        : null;
}

function bumpChatStateMutationEpoch() {
    chatStateMutationEpoch += 1;
}

/** Called by live local variable writers so in-flight commit projections cannot clobber newer edits. */
export function notifyLocalVariablesMutated() {
    bumpChatStateMutationEpoch();
}

/** Called by live global variable writers so in-flight compile/output results cannot clobber newer edits. */
export function notifyGlobalVariablesMutated() {
    globalVariablesMutationEpoch += 1;
}

function matchesEditorChatRecords(records) {
    if (records.length !== chat.length + 1) return false;
    const { chat_metadata: metadata = {}, user_name, character_name, ...other } = JSON.parse(records[0]);
    if (Object.keys(other).length || !lodash.isEqual(metadata, persistedChatMetadata())) return false;
    return chat.every((message, index) => {
        const saved = records[index + 1];
        const live = JSON.stringify(message);
        return saved === live || lodash.isEqual(JSON.parse(saved), JSON.parse(live));
    });
}

/**
 * Keeps the canonical array without expanding the history into function arguments.
 * @param {ChatMessage[]} messages
 * @param {{ chatTarget?: object, preserveRevision?: boolean }} [options]
 */
export function replaceChatContents(messages, { chatTarget = undefined, preserveRevision = false } = {}) {
    bumpActiveChatSessionEpoch();
    if (chatTarget) {
        acceptActiveChatRevision(chatTarget, messages, matchesEditorChatRecords);
    } else if (!preserveRevision) {
        clearActiveChatRevision();
    }
    acceptColdChatPayload(messages);
    invalidateMessageDepths();
    for (let index = 0; index < messages.length; index++) {
        chat[index] = messages[index];
    }
    chat.length = messages.length;
    captureTrackedChatMetadataBaseline();
}

/**
 * @type {import('./scripts/constants.js').SWIPE_STATE}
 */
export let swipeState = SWIPE_STATE.NONE;
let chatSaveTimeout;
let pendingChatSaveTask = null;
/** @type {{ kind: 'full' } | { kind: 'update', msgIdx: number } | { kind: 'delete', msgIndices: number[] } | { kind: 'swipe', msgIdx: number, swipeId: number } | null} */
let pendingChatSaveKind = null;
/** JSON fingerprint of the last loaded or persisted `persistedChatMetadata()` baseline. */
let trackedChatMetadataSnapshotJson = null;
let importFlashTimeout;
export let isChatSaving = false;
let chatSaveQueue = Promise.resolve();
let pendingChatSaveTasks = 0;

function serializePersistedChatMetadataSnapshot(metadata = persistedChatMetadata()) {
    try {
        const text = JSON.stringify(metadata);
        return typeof text === 'string' && text[0] === '{' ? text : null;
    } catch {
        return null;
    }
}

function captureTrackedChatMetadataBaseline(metadata = persistedChatMetadata()) {
    trackedChatMetadataSnapshotJson = serializePersistedChatMetadataSnapshot(metadata);
}

function buildCommittedMetadataBaseline(committedMetadata, projection) {
    const source = committedMetadata && typeof committedMetadata === 'object'
        ? committedMetadata
        : persistedChatMetadata();
    let base;
    try {
        base = structuredClone(source);
    } catch {
        const fallbackJson = serializePersistedChatMetadataSnapshot(source);
        if (fallbackJson === null) {
            return null;
        }
        base = JSON.parse(fallbackJson);
    }
    delete base.lastInContextMessageId;
    if (projection && typeof projection === 'object' && typeof projection.stateId === 'string' && projection.stateId) {
        if (projection.variables && typeof projection.variables === 'object' && !Array.isArray(projection.variables)) {
            base.variables = structuredClone(projection.variables);
        }
        setProjectedChatStateId(base, projection.stateId);
        projectTimedWorldInfoToMetadata(base, projection.timedWorldInfo);
    }
    return serializePersistedChatMetadataSnapshot(base);
}

function updateChatSaveBusyFlag() {
    isChatSaving = pendingChatSaveTasks > 0;
}

/**
 * Serialize all chat save operations (core + extensions) so older snapshots
 * cannot finish after and overwrite newer snapshots.
 *
 * Errors are propagated to the caller. The internal queue continues even if a
 * task fails (callers should handle/observe the rejection).
 *
 * @template T
 * @param {() => Promise<T>} task
 * @returns {Promise<T>}
 */
/** @type {Map<string, unknown>} */
const failedChatSavesByScope = new Map();
/** @type {Set<number>} */
const failedChatSaveSessionTokens = new Set();
/** @type {Set<Promise<unknown>>} */
const activeTrackedChatSaves = new Set();

function serializeChatRefKey(chatRef) {
    if (!chatRef || typeof chatRef !== 'object') {
        return 'anonymous';
    }
    if (chatRef.kind === 'group') {
        return `group:${String(chatRef.chatId ?? '').replace(/\.jsonl$/i, '')}`;
    }
    if (chatRef.kind === 'character') {
        return `character:${String(chatRef.characterId ?? '')}:${String(chatRef.fileName ?? '').replace(/\.jsonl$/i, '')}`;
    }
    return 'anonymous';
}

function normalizeChatSaveScope(scope) {
    if (scope === 'metadata') return 'metadata';
    if (scope === 'message') return 'message';
    return 'full';
}

function chatSaveFailureKey(chatRef, scope) {
    return `${serializeChatRefKey(chatRef)}::${normalizeChatSaveScope(scope)}`;
}

export function enqueueChatSave(
    task,
    {
        trackFailure = true,
        scope = 'full',
        chatRef = undefined,
        revisionSession = undefined,
        includesMetadata = undefined,
        committedMetadata = undefined,
        saveOutcome = undefined,
    } = {},
) {
    pendingChatSaveTasks += 1;
    updateChatSaveBusyFlag();
    const resolvedScope = normalizeChatSaveScope(scope);
    const resolvedChatRef = chatRef === undefined ? tryGetActiveChatRef() : chatRef;
    const resolvedRevisionSession = revisionSession === undefined
        ? captureActiveChatRevisionSession(resolvedChatRef)
        : revisionSession;
    const failureKey = chatSaveFailureKey(resolvedChatRef, resolvedScope);

    const run = chatSaveQueue
        .catch(() => {})
        .then(async () => {
            try {
                const result = await task(resolvedRevisionSession);
                if (trackFailure) {
                    const effectiveScope = saveOutcome?.fullFallbackCommitted ? 'full' : resolvedScope;
                    const effectiveIncludesMetadata = Boolean(
                        saveOutcome?.fullFallbackCommitted
                        || includesMetadata
                        || effectiveScope === 'full'
                        || effectiveScope === 'metadata',
                    );
                    if (effectiveScope === 'full' || effectiveScope === 'message') {
                        completedChatSaveSeq += 1;
                    }
                    if (
                        effectiveIncludesMetadata
                        && (!resolvedRevisionSession || isActiveChatRevisionSession(resolvedRevisionSession))
                    ) {
                        const nextBaseline = buildCommittedMetadataBaseline(
                            saveOutcome?.committedMetadata ?? committedMetadata,
                            result,
                        );
                        if (nextBaseline !== null) {
                            trackedChatMetadataSnapshotJson = nextBaseline;
                        }
                    }
                    // Scope failure clearing semantics:
                    // - 'full' covers both message history and metadata -> clears full, message, metadata.
                    // - 'message' with metadataJson atomically covers message + metadata -> clears message, metadata.
                    // - pure 'message' (no metadataJson) -> ONLY clears message, NEVER clears metadata or full.
                    // - 'metadata' -> ONLY clears metadata, NEVER clears full or message.
                    failedChatSavesByScope.delete(failureKey);
                    if (effectiveScope === 'full') {
                        failedChatSavesByScope.delete(chatSaveFailureKey(resolvedChatRef, 'full'));
                        failedChatSavesByScope.delete(chatSaveFailureKey(resolvedChatRef, 'message'));
                        failedChatSavesByScope.delete(chatSaveFailureKey(resolvedChatRef, 'metadata'));
                        if (resolvedRevisionSession?.sessionToken != null) {
                            failedChatSaveSessionTokens.delete(resolvedRevisionSession.sessionToken);
                        }
                    } else if (effectiveScope === 'message' && effectiveIncludesMetadata) {
                        failedChatSavesByScope.delete(chatSaveFailureKey(resolvedChatRef, 'metadata'));
                    }
                }
                return result;
            } catch (error) {
                if (trackFailure) {
                    failedChatSavesByScope.set(failureKey, error);
                    if (
                        (resolvedScope === 'full' || resolvedScope === 'message')
                        && resolvedRevisionSession?.sessionToken != null
                    ) {
                        failedChatSaveSessionTokens.add(resolvedRevisionSession.sessionToken);
                    }
                }
                throw error;
            } finally {
                pendingChatSaveTasks -= 1;
                updateChatSaveBusyFlag();
            }
        });

    if (trackFailure) {
        activeTrackedChatSaves.add(run);
        const cleanup = () => {
            activeTrackedChatSaves.delete(run);
        };
        run.then(cleanup, cleanup);
    }

    chatSaveQueue = run.catch(() => {});
    return run;
}
let firstRun = false;
export let settingsReady = false;
let currentVersion = '0.0.0';
export let displayVersion = 'LumenTavern';

let generation_started = new Date();
/** @type {Character[]} */
export let characters = [];
/**
 * Stringified index of a currently chosen entity in the characters array.
 * @type {string|undefined} Yes, we hate it as much as you do.
 */
export let this_chid;
export const default_avatar = 'img/ai4.png';
export const system_avatar = 'img/five.png';
export const comment_avatar = 'img/quill.png';
export const default_user_avatar = 'img/user-default.png';
export let CLIENT_VERSION = 'SillyTavern:UNKNOWN:TauriTavern'; // For Horde header
let optionsPopper = Popper.createPopper(document.getElementById('options_button'), document.getElementById('options'), {
    placement: 'top-start',
});
let exportPopper = Popper.createPopper(document.getElementById('export_button'), document.getElementById('export_format_popup'), {
    placement: 'left',
});

// Saved here for performance reasons
const messageTemplate = getRowTemplate('#message_template .mes', '.mes, .flex-container, .mes_buttons, .extraMesButtons, .mes_edit_buttons');
messageTemplate[0]?.querySelector('.mes_reasoning_details')?.setAttribute('data-state', 'none');
preinitializeLegacyControlsSubtree(messageTemplate[0]);
export const chatElement = $('#chat');

/** @type {Promise<boolean> | null} */
let chatVirtualizationRecoveryPromise = null;

/**
 * Explains a ChatSurface fault through what the user can change; any other fault comes with details for a report.
 * @param {unknown} fault
 */
function describeChatVirtualizationFault(fault) {
    if (fault instanceof ChatSurfaceRendererConflictError) {
        return `<p>${t`Multiple extensions have code block rendering enabled: ${escapeHtml(fault.displayNames.join(', '))}. Chat DOM Virtualization cannot support multiple renderers at once. Please enable rendering in only one extension.`}</p>`;
    }
    const help = fault instanceof ChatSurfaceMissingParticipantError
        ? `<p>${t`Chat DOM Virtualization requires renderer extensions that support ChatSurface. Use the official versions listed below or later:`}</p>
            <div>${t`JS-Slash-Runner 4.9.1 or later:`} <a href="https://github.com/N0VI028/JS-Slash-Runner" target="_blank" rel="noopener noreferrer">N0VI028/JS-Slash-Runner</a></div>
            <div>${t`LittleWhiteBox 3.0.4 or later:`} <a href="https://github.com/RT15548/LittleWhiteBox" target="_blank" rel="noopener noreferrer">RT15548/LittleWhiteBox</a></div>
            <p>${t`If an extension was installed from another repository, reinstall it from the official repository to receive upstream updates.`}</p>`
        : `<p>${t`Include the details below when you report this problem.`}</p>`;
    const details = [];
    for (let error = fault; error !== undefined; error = error instanceof Error ? error.cause : undefined) {
        details.push(error instanceof Error ? error.message : String(error));
    }
    return `${help}<pre><code>${escapeHtml(details.join('\n'))}</code></pre>`;
}

/** @param {unknown} fault @param {{ startup?: boolean }} [options] */
function offerChatVirtualizationRecovery(fault, { startup = false } = {}) {
    if (chatVirtualizationRecoveryPromise) {
        return chatVirtualizationRecoveryPromise;
    }

    chatVirtualizationRecoveryPromise = (async () => {
        try {
            const result = await Popup.show.confirm(
                t`Chat DOM Virtualization stopped`,
                `${describeChatVirtualizationFault(fault)}<p>${t`Your chat history is not affected.`}</p>`,
                {
                    okButton: t`Disable virtualization and reload`,
                    cancelButton: startup ? t`Abort startup` : t`Keep stopped`,
                    allowVerticalScrolling: true,
                },
            );
            if (result !== POPUP_RESULT.AFFIRMATIVE) {
                return false;
            }
            await updateTauriTavernSettings({ chat_virtualization_enabled: false });
            window.location.reload();
            return true;
        } catch (error) {
            console.error('Failed to recover from Chat DOM Virtualization fault:', error);
            toastr.error(t`Could not disable Chat DOM Virtualization. Check the console for details.`);
            return false;
        }
    })().finally(() => {
        chatVirtualizationRecoveryPromise = null;
    });
    return chatVirtualizationRecoveryPromise;
}

registerHtmlCodePreviewParticipant({
    decorateCodeBlocks: addCopyToCodeBlocks,
    releaseCodeBlocks: element => getCodeHighlightCoordinator().releaseSubtree(element),
    isEnabled: () => !extension_settings.disabledExtensions.includes('code-render')
        && extension_settings.code_render?.enabled === true,
    isSuppressed: () => isCodeRenderDelegatedToThirdPartyRenderer(),
    shouldReplaceLastMessageByDefault: () => extension_settings.code_render?.replace_last_message_by_default === true,
});

registerMessageStyleDedupParticipant();

const chatSurface = installChatSurfaceRuntime({
    root: /** @type {HTMLElement} */ (chatElement[0]),
    getMessages: () => chat,
    getMessageDepth: getNonSystemDepth,
    prepareMaterializeOptions: prepareMessageContent,
    formatMessageContent: (message, messageId) => getMessageTextHTML(message, { messageId }),
    refreshMessageDetails: updateReasoningUI,
    prepareContentTransaction: prepareMesTextHtmlWithRuntimePolicy,
    canReuseMessageDisplay,
    emitEvent: eventSource.emit.bind(eventSource),
    materializeMessage: ({ message, messageId, materializeOptions }) => updateMessageElement(message, {
        messageId,
        adjustMediaScroll: materializeOptions?.adjustMediaScroll ?? SCROLL_BEHAVIOR.NONE,
        messageHtml: materializeOptions?.messageHtml,
        preparedReasoning: materializeOptions?.preparedReasoning,
        transient: materializeOptions?.transient,
    }),
    syncMountedViewState: syncMountedChatViewState,
    onFault: error => {
        console.error('Bounded ChatSurface faulted:', error);
        void offerChatVirtualizationRecovery(error);
    },
});

export const finalizeMessageContent = chatSurface.finishContent;
export function refreshChatContent(...args) {
    invalidateMessageFormattingCache();
    return chatSurface.refreshContent(...args);
}

let dialogueResolve = null;
let dialogueCloseStop = false;
/** @type {ChatMetadata} */
export let chat_metadata = {};
/** @type {StreamingProcessor} */
export let streamingProcessor = null;
let crop_data = undefined;
let is_delete_mode = false;
let fav_ch_checked = false;
let scrollLock = false;
let isChatScrollUserInteracting = false;
export let abortStatusCheck = new AbortController();
// Automatic status checks are UI side effects; batch connection updates suspend them until the final state is coherent.
let connectionValidationSuspensionDepth = 0;
export let charDragDropHandler = null;
export let chatDragDropHandler = null;

/** @type {debounce_timeout} The debounce timeout used for chat/settings save. debounce_timeout.long: 1.000 ms */
export const DEFAULT_SAVE_EDIT_TIMEOUT = debounce_timeout.relaxed;
/** @type {debounce_timeout} The debounce timeout used for printing. debounce_timeout.quick: 100 ms */
export const DEFAULT_PRINT_TIMEOUT = debounce_timeout.quick;

let settingsSavePending = false;
let pendingSettingsLoopCounter = 0;
let settingsSavePromise = null;
let settingsSaveQueued = false;
let settingsSaveAttemptSeq = 0;
let activeSettingsSaveSeq = 0;
let lastFailedSettingsSaveSeq = 0;
/** @type {WeakSet<Promise<boolean>>} */
const deferredSettingsSavePromises = new WeakSet();
const scheduleSettingsSave = debounce((loopCounter = 0) => {
    settingsSavePending = false;
    return saveSettings(loopCounter);
}, DEFAULT_SAVE_EDIT_TIMEOUT);

export function saveSettingsDebounced(loopCounter = 0) {
    settingsSavePending = true;
    pendingSettingsLoopCounter = loopCounter;
    scheduleSettingsSave(loopCounter);
}

export function cancelPendingSettingsSave() {
    settingsSavePending = false;
    pendingSettingsLoopCounter = 0;
    cancelDebounce(scheduleSettingsSave);
}

export const saveCharacterDebounced = debounce(() => $('#create_button').trigger('click'), DEFAULT_SAVE_EDIT_TIMEOUT);

let sessionStateFlushPromise = null;
let sessionFlushStartedWithChatSave = false;

function flushPendingSettingsSave(force = false) {
    if (!force && !settingsSavePending && !settingsSavePromise) {
        return null;
    }

    const observedSeqStart = activeSettingsSaveSeq > 0
        ? activeSettingsSaveSeq
        : (settingsSaveAttemptSeq + 1);

    return (async () => {
        let shouldForce = force;
        let lastResult = true;

        while (shouldForce || settingsSavePending || settingsSavePromise) {
            // Always drain an already-running save before waiting on TempResponseLength so
            // a failure in that in-flight save is never missed while waiting for restore.
            if (settingsSavePromise) {
                const inFlight = settingsSavePromise;
                const saved = await inFlight;
                if (lastFailedSettingsSaveSeq >= observedSeqStart) {
                    return false;
                }
                if (saved === false) {
                    // Per-promise deferral marker avoids shared-flag races across concurrent flush waiters.
                    if (deferredSettingsSavePromises.has(inFlight)) {
                        continue;
                    }
                    return false;
                }
                lastResult = saved;
                continue;
            }

            if (TempResponseLength.isCustomized()) {
                await TempResponseLength.waitForRestore();
                if (lastFailedSettingsSaveSeq >= observedSeqStart) {
                    return false;
                }
                continue;
            }

            if (shouldForce || settingsSavePending) {
                const loopCounter = pendingSettingsLoopCounter;
                cancelPendingSettingsSave();
                shouldForce = false;
                const saveTask = saveSettings(loopCounter);
                const saved = await saveTask;
                if (lastFailedSettingsSaveSeq >= observedSeqStart) {
                    return false;
                }
                if (saved === false) {
                    if (deferredSettingsSavePromises.has(saveTask)) {
                        continue;
                    }
                    return false;
                }
                lastResult = saved;
            }
        }

        if (lastFailedSettingsSaveSeq >= observedSeqStart) {
            return false;
        }
        return lastResult;
    })();
}

function flushSessionState() {
    if (sessionStateFlushPromise) {
        return sessionStateFlushPromise;
    }

    sessionFlushStartedWithChatSave = isChatSaving;
    const worldInfoSettingsPending = flushPendingWorldInfoSettings();
    const settingsTask = flushPendingSettingsSave(worldInfoSettingsPending);
    // Wait for current writes without consuming earlier failures tracked for
    // generation. A pending full save takes its metadata timer synchronously.
    const saveTasks = [...activeTrackedChatSaves];
    const chatTask = flushDebouncedChatSave();
    if (chatTask) saveTasks.push(chatTask);
    saveTasks.push(flushPendingMetadataSave());

    if (settingsTask) {
        saveTasks.push(Promise.resolve(settingsTask).then(saved => {
            if (saved === false) {
                throw new Error('Settings could not be flushed during app lifecycle change');
            }
        }));
    }

    sessionStateFlushPromise = Promise.allSettled(saveTasks).then(results => {
        const failure = results.find(result => result.status === 'rejected');
        if (failure) throw failure.reason;
    }).finally(() => {
        sessionStateFlushPromise = null;
        sessionFlushStartedWithChatSave = false;
    });
    return sessionStateFlushPromise;
}

registerLifecycleFlushHandler('session-state', flushSessionState, { priority: -100 });

/** @type {{ resetPage?: boolean, focus?: string }} */
let characterListRenderIntent = {};

/** Merge pending navigation with the next debounced list render. */
export function requestCharacterListRender(intent) {
    Object.assign(characterListRenderIntent, intent);
    printCharactersDebounced();
}

/**
 * Prints the character list in a debounced fashion without blocking, with a delay of 100 milliseconds.
 * Use this function instead of a direct `printCharacters()` whenever the reprinting of the character list is not the primary focus.
 *
 * The printing will also always reprint all filter options of the global list, to keep them up to date.
 */
export const printCharactersDebounced = debounce(() => { printCharacters(); }, DEFAULT_PRINT_TIMEOUT);

export { extension_prompt_types, extension_prompt_roles };

export const MAX_INJECTION_DEPTH = 10000;

function syncMobileImmersiveFullscreenUi() {
    const option = $('#option_toggle_fullscreen');
    const supported = isMobileImmersiveFullscreenSupported();
    option.toggleClass('displayNone', !supported);

    if (!supported) {
        return;
    }

    setMobileImmersiveFullscreenEnabled(power_user.mobile_immersive_fullscreen);
}

async function getClientVersion() {
    try {
        const data = await getBridgeClientVersion();
        CLIENT_VERSION = data.agent || `SillyTavern:${SILLYTAVERN_COMPAT_VERSION}:TauriTavern`;
        const tauriVersion = data.tauriVersion || data.pkgVersion;
        displayVersion = `LumenTavern ${tauriVersion || 'UNKNOWN'}`;
        currentVersion = tauriVersion || '0.0.0';

        if (data.gitRevision && data.gitBranch) {
            displayVersion += ` '${data.gitBranch}' (${data.gitRevision})`;
        }

        $('#version_display').text(displayVersion);
        $('#version_display_welcome').text(displayVersion);
        onDrawerHydrated('user-settings-block', () => {
            $('#version_display').text(displayVersion);
        });
    } catch (err) {
        console.error('Couldn\'t get client version', err);
    }
}

export function reloadMarkdownProcessor() {
    converter = new showdown.Converter({
        emoji: true,
        literalMidWordUnderscores: true,
        parseImgDimensions: true,
        tables: true,
        underline: true,
        simpleLineBreaks: true,
        strikethrough: true,
        disableForced4SpacesIndentedSublists: true,
        extensions: [markdownUnderscoreExt()],
    });

    // Inject the dinkus extension after creating the converter
    // Maybe move this into power_user init?
    converter.addExtension(markdownExclusionExt(), 'exclusion');
    invalidateMessageFormattingCache();

    return converter;
}

export function getCurrentChatId() {
    if (selected_group) {
        return groups.find(x => x.id == selected_group)?.chat_id;
    } else if (this_chid !== undefined) {
        return characters[this_chid]?.chat;
    }
}

/** Whether this owner's specific chat file is currently open. */
export function isChatOpen({ avatar, groupId }, fileName) {
    const ownerSelected = groupId
        ? selected_group === groupId
        : !selected_group && characters[this_chid]?.avatar === avatar;
    return ownerSelected && getCurrentChatId() === fileName;
}

export const talkativeness_default = 0.5;
export const depth_prompt_depth_default = 4;
export const depth_prompt_role_default = 'system';
const characterPagination = { storageKey: 'Characters_PerPage', defaultPageSize: 50 };

let characterPopupOpener = null;

/**
 * The type of the right menu
 * @typedef {'characters' | 'character_edit' | 'create' | 'group_edit' | 'group_create' | '' } MenuType
 */

/**
 * The type of the right menu that is currently open
 * @type {MenuType}
 */
export let menu_type = '';

export let selected_button = ''; //which button pressed

//create pole save
export let create_save = {
    name: '',
    description: '',
    creator_notes: '',
    post_history_instructions: '',
    character_version: '',
    system_prompt: '',
    tags: '',
    creator: '',
    personality: '',
    first_message: '',
    /** @type {FileList|null} */
    avatar: null,
    scenario: '',
    mes_example: '',
    world: '',
    talkativeness: talkativeness_default,
    alternate_greetings: [],
    depth_prompt_prompt: '',
    depth_prompt_depth: depth_prompt_depth_default,
    depth_prompt_role: depth_prompt_role_default,
    extensions: {},
    extra_books: [],
};

//animation right menu
export const ANIMATION_DURATION_DEFAULT = 125;
export let animation_duration = ANIMATION_DURATION_DEFAULT;
export let animation_easing = 'ease-in-out';
let popup_type = '';
export let online_status = 'no_connection';

export let is_send_press = false; //Send generation
export const isGenerating = () => (is_send_press || is_group_generating);
let syncAppliedReconciler = null;

let this_del_mes = -1;

/** @type {string} */
let this_edit_mes_chname = '';
/** @type {number|undefined} */
let this_edit_mes_id = undefined;

//settings
export let settings;

/** User preference for swipeable messages */
let swipes = true;
/** Forcefully hide swipes. */
export let swipesHidden = false;
/** Message whose DOM swipe state was last synchronized as swipeable. */
let swipeableMessageId = null;
/** @type {{ now: number, direction: string }} */
export let lastSwipeInfo = { now: performance.now(), direction: SWIPE_DIRECTION.RIGHT };
export let recentSwipes = 0;

export let extension_prompts = {};

export let main_api = 'openai';
// Retired NovelAI Text Completion placeholders for third-party extension static imports.
export const novelai_settings = Object.freeze([]);
export const novelai_setting_names = Object.freeze({});
export const nai_settings = Object.freeze({});
let abortController = new AbortController();
let activeForegroundGenerationToken = 0;
const liveForegroundGenerationTokens = new Set();

/**
 * Returns whether a foreground generation token has been superseded by a newer foreground turn.
 * Non-foreground calls (`quiet` / `dryRun`) use `null` and never claim or supersede foreground turns.
 * @param {number | null} foregroundTurnToken
 * @returns {boolean}
 */
function isForegroundTurnSuperseded(foregroundTurnToken) {
    return foregroundTurnToken !== null && activeForegroundGenerationToken !== foregroundTurnToken;
}

//css
var css_send_form_display = $('<div id=send_form></div>').css('display');

export let token;


/** The tag of the active character. (NOT the id) */
export let active_character = '';
/** The tag of the active group. (Coincidentally also the id) */
export let active_group = '';

export const entitiesFilter = new FilterHelper(() => {
    requestCharacterListRender({ resetPage: true });
});

export function getRequestHeaders({ omitContentType = false } = {}) {
    const headers = {
        'Content-Type': 'application/json',
        'X-CSRF-Token': token,
    };

    if (omitContentType) {
        delete headers['Content-Type'];
    }

    return headers;
}

export function getSlideToggleOptions() {
    return {
        miliseconds: animation_duration * 1.5,
        transitionFunction: animation_duration > 0 ? 'ease-in-out' : 'step-start',
    };
}

$.ajaxPrefilter((options, originalOptions, xhr) => {
    xhr.setRequestHeader('X-CSRF-Token', token);
});

/**
 * Pings the STserver to check if it is reachable.
 * @returns {Promise<boolean>} True if the server is reachable, false otherwise.
 */
export async function pingServer() {
    try {
        const result = await pingBackend();
        return result?.result === 'ok';
    } catch (error) {
        console.error('Error pinging server', error);
        return false;
    }
}

/** The startup failure dialog shows only this message, so it carries the host's reason. */
function startupRequestError(name, error) {
    const status = typeof error?.status === 'number' ? error.status : 500;
    const reason = extractErrorText(error) || 'Unknown error';
    return new Error(`${name} request failed with status ${status}: ${reason}`, { cause: error });
}

async function fetchBootstrapMetadata() {
    try {
        return await fetchBootstrapMetadataIpc();
    } catch (error) {
        throw startupRequestError('Bootstrap metadata', error);
    }
}

async function fetchSettingsSnapshot() {
    try {
        return await getSillyTavernSettingsSnapshot();
    } catch (error) {
        throw startupRequestError('Settings', error);
    }
}

//MARK: firstLoadInit
async function firstLoadInit() {
    const startupStatus = createStartupStatusOverlay();
    const perfEnabled = globalThis.__TAURITAVERN_PERF_ENABLED__ === true;
    const perfMark = (name) => perfEnabled && globalThis.performance?.mark?.(name);

    const setStage = (stage, message) => {
        globalThis.__TAURITAVERN_STARTUP_STAGE__ = stage;
        startupStatus.setText(message);
        perfMark(`tt:startup:${stage}`);
    };

    const nextPaint = () => new Promise((resolve) => requestAnimationFrame(resolve));

    perfMark('tt:startup:start');

    try {
        await initLocales();
        setStage('shell', t`Starting: rendering the interface… (extensions load later)`);
        removePreloader();
        // Settings and user styles load only once the safe mode prompt is settled. An offer is
        // answered before startup waits on a paint or the backend, a report after the rescue.
        await settleSafeModePrompt();
        await nextPaint();

        registerPromptManagerMigration();
        initDomHandlers();
        initStandaloneMode();
        initLibraryShims();
        addShowdownPatch(showdown);
        addDOMPurifyHooks();
        reloadMarkdownProcessor();
        applyBrowserFixes();
        installModalSelectionRelease();

        // Ensure bridge/interceptors are installed before first /api/* calls.
        setStage('core', t`Starting: connecting to the backend…`);
        const applyBackendStartupStage = (backendStage) => {
            switch (backendStage) {
                case 'migrating_schema':
                    setStage('core', t`Starting: upgrading database schema…`);
                    break;
                case 'migrating_compact':
                    setStage('core', t`Starting: compacting database storage…`);
                    break;
                case 'migrating_backup':
                    setStage('core', t`Starting: backing up existing data before migration…`);
                    break;
                case 'migrating_data':
                    setStage('core', t`Starting: migrating data to local database (first run may take a moment)…`);
                    break;
                case 'migrating_index':
                    setStage('core', t`Starting: rebuilding search index…`);
                    break;
                case 'migrating_cleanup':
                    setStage('core', t`Starting: finalizing database migration…`);
                    break;
                default:
                    break;
            }
        };
        const onBackendStartupStatus = (event) => applyBackendStartupStage(event?.detail?.stage);
        window.addEventListener('tauritavern:startup-status', onBackendStartupStatus);
        if (typeof window.__TAURITAVERN_STARTUP_BACKEND_STAGE__ === 'string') {
            applyBackendStartupStage(window.__TAURITAVERN_STARTUP_BACKEND_STAGE__);
        }
        try {
            await window.__TAURITAVERN_MAIN_READY__;
        } finally {
            window.removeEventListener('tauritavern:startup-status', onBackendStartupStatus);
        }
        await settleSafeModePrompt();
        await loadUserStylesheet();
        const tauriTavernSettings = await getTauriTavernSettings();
        initializeChatVirtualization(tauriTavernSettings);
        initializeColdSwipes(tauriTavernSettings);
        initializeCodeMirrorEditor(tauriTavernSettings);
        initializeListThumbnails(tauriTavernSettings);

        let tokenData;
        try {
            tokenData = await getCsrfToken();
        } catch (error) {
            throw startupRequestError('CSRF', error);
        }
        if (typeof tokenData?.token !== 'string' || !tokenData.token) {
            throw new Error('CSRF token is missing');
        }
        token = tokenData.token;

        const startupDataPromise = Promise.all([
            fetchBootstrapMetadata(),
            fetchSettingsSnapshot(),
        ]);

        setStage('core', t`Starting: loading core data…`);
        const clientVersionPromise = getClientVersion();
        await initSecrets();
        const [bootstrapMetadata, settingsSnapshot] = await startupDataPromise;
        if (bootstrapMetadata?.ios_policy?.scope === 'ios') {
            if (!window.__TAURITAVERN__ || typeof window.__TAURITAVERN__ !== 'object') {
                throw new Error('[TauriTavern][iOSPolicy] Host ABI is unavailable (window.__TAURITAVERN__).');
            }
            window.__TAURITAVERN__.iosPolicy = bootstrapMetadata.ios_policy;
        } else if (window.__TAURITAVERN__ && typeof window.__TAURITAVERN__ === 'object') {
            window.__TAURITAVERN__.iosPolicy = bootstrapMetadata.ios_policy;
        }
        chatCompletionSources.install(bootstrapMetadata.available_chat_completion_sources);
        hostSupportsNativeChatCompiler = bootstrapMetadata?.supports_native_chat_compiler !== false;
        applyIosPolicyUiProjection();
        const extensionsEnabled = Boolean(settingsSnapshot?.enable_extensions)
            && settingsSnapshot?.result != 'file not find'
            && Boolean(settingsSnapshot?.settings);
        const extensionsDiscoveryPromise = extensionsEnabled ? startOfflineExtensionsDiscovery() : null;
        primeSecretStateSnapshot(bootstrapMetadata.secret_state);
        await readSecretState();
        await clientVersionPromise;
        initChatUtilities();
        initDefaultSlashCommands();
        initModelProviders();
        initOpenAI();

        setStage('full', t`Starting: loading extensions and optional modules…`);
        initExtensions();
        initExtensionSlashCommands();
        ToolManager.initToolSlashCommands();
        await initPresetManager();
        await initSystemMessages();
        await applySettingsSnapshot(settingsSnapshot);
        primeQuickReplySets(settingsSnapshot.quickReplyPresets);
        void prefetchBackgrounds();
        syncMobileImmersiveFullscreenUi();
        initKeyboard();
        initDrawers();
        initDynamicStyles();
        initTags();
        initBookmarks();
        primeUserAvatarsSnapshot(bootstrapMetadata.avatars);
        await getUserAvatars(isDrawerHydrated('PersonaManagement'), user_avatar);
        const appliedCharacters = await applyCharactersSnapshot(bootstrapMetadata.characters);
        if (!appliedCharacters) {
            return;
        }
        applyGroupsSnapshot(bootstrapMetadata.groups);
        if (isTopLevelDrawerOpen(document.getElementById('right-nav-panel'))) {
            await printCharacters(true);
        } else {
            characterListNeedsInitialPrint = true;
        }
        await getBackgrounds();
        initBackgrounds();
        initAuthorsNote();
        await initPersonas();
        await initSlashCommandAutoComplete();
        initMacroAutoComplete();
        initWorldInfo();
        initRossMods();
        initStats();
        initLogprobs();
        initInputMarkdown();
        initServerHistory();
        initSettingsSearch();
        initBulkEdit();
        initReasoning();
        initWelcomeScreen();
        initDataMaid();
        initItemizedPrompts();
        initAccessibility();
        initSwipePicker();
        addDebugFunctions();

        let deferThirdPartyExtensions = false;
        if (extensionsEnabled) {
            await extensionsDiscoveryPromise;
            const enableAutoUpdate = Boolean(settingsSnapshot?.enable_extensions_auto_update);
            const isVersionChanged = settings.currentVersion !== currentVersion;

            const isAndroid = hostPlatform() === 'android';
            const startupExtensionParallelism = isAndroid ? 1 : 2;

            deferThirdPartyExtensions = await activateStartupSystemExtensions({
                versionChanged: isVersionChanged,
                enableAutoUpdate,
                parallelism: startupExtensionParallelism,
            });

            if (!deferThirdPartyExtensions) {
                await eventSource.emit(event_types.EXTENSION_SETTINGS_LOADED);
                doDailyExtensionUpdatesCheck();
            }
        }

        if (isChatVirtualizationEnabled()) {
            try {
                const requirements = extensionsEnabled
                    ? await activateRequiredChatSurfaceExtensions()
                    : [];
                assertRequiredChatSurfaceParticipants(requirements);
                chatSurface.enableMutationGuard();
            } catch (error) {
                await offerChatVirtualizationRecovery(error, { startup: true });
                throw error;
            }
        }

        // Register pending auto-load synchronously so APP_READY welcome-screen checks
        // know a chat open is queued, hold managed runtime admission across the full
        // APP_INITIALIZED -> APP_READY lifecycle (covering chats opened by startup
        // listeners such as QuickReply auto-execute), and only release auto-load once
        // startup events complete without throwing.
        let settleAppReady;
        const appReadyBarrier = new Promise((resolve) => {
            settleAppReady = resolve;
        });
        const initialChatLoad = autoloadLastChat({ waitFor: appReadyBarrier }).catch((error) => {
            console.error('Failed to auto-load the last chat:', error);
            toastr.error(t`Failed to auto-load the last chat. Check the console for details.`);
        });
        let appReadySucceeded = false;
        try {
            await withChatSurfaceRuntimeAdmissionSuspended(async () => {
                await eventSource.emit(event_types.APP_INITIALIZED);
                await eventSource.emit(event_types.APP_READY);
            });
            appReadySucceeded = true;
        } finally {
            settleAppReady(appReadySucceeded);
        }

        startupStatus.remove();
        perfMark('tt:startup:ready');

        void (async () => {
            await nextPaint();
            await initTokenizers();
            await nextPaint();
            await initScrapers();

            if (extensionsEnabled && deferThirdPartyExtensions) {
                await nextPaint();
                try {
                    await activateDeferredThirdPartyExtensions({ parallelism: 1 });
                } catch (error) {
                    console.error('Failed to activate deferred third-party extensions:', error);
                    toastr.error(t`Failed to initialize third-party extensions. Check the console for details.`);
                    return;
                }
                await eventSource.emit(event_types.EXTENSION_SETTINGS_LOADED);
                await initialChatLoad;
                try {
                    await refreshChatContent();
                } catch (error) {
                    console.error('Failed to refresh messages after extension initialization:', error);
                    toastr.error(t`Could not refresh message contents. Reopen the chat to try again.`);
                }
                doDailyExtensionUpdatesCheck();
            }
        })();

    } catch (error) {
        showStartupFailure(error);
        throw error;
    } finally {
        startupStatus.remove();
    }
}

function initStandaloneMode() {
    const isPwaMode = window.matchMedia('(display-mode: standalone)').matches;
    if (isPwaMode) {
        $('body').addClass('PWA');
    }
}

export function cancelStatusCheck(reason = 'Manually cancelled status check') {
    abortStatusCheck?.abort(new AbortReason(reason));
    abortStatusCheck = new AbortController();
    setOnlineStatus('no_connection');
}

/**
 * Returns whether automatic connection validation is temporarily suspended.
 * @returns {boolean}
 */
export function isConnectionValidationSuspended() {
    return connectionValidationSuspensionDepth > 0;
}

/**
 * Suspends automatic connection validation while a batch of connection settings is applied.
 * @template T
 * @param {string} reason Reason used to cancel the current status check
 * @param {() => Promise<T>|T} callback Work to run while validation is suspended
 * @returns {Promise<T>}
 */
export async function withConnectionValidationSuspended(reason, callback) {
    connectionValidationSuspensionDepth += 1;
    cancelStatusCheck(reason);

    try {
        return await callback();
    } finally {
        // Keep this scoped so failed profile applications cannot leave connection validation disabled.
        connectionValidationSuspensionDepth -= 1;
    }
}

export function displayOnlineStatus() {
    if (online_status == 'no_connection') {
        $('.online_status_indicator').removeClass('success');
        $('.online_status_text').text($('#API-status-top').attr('no_connection_text'));
    } else {
        $('.online_status_indicator').addClass('success');
        $('.online_status_text').text(online_status);
    }
}

/**
 * Sets the duration of JS animations.
 * @param {number} ms Duration in milliseconds. Resets to default if null.
 */
export function setAnimationDuration(ms = null) {
    animation_duration = ms ?? ANIMATION_DURATION_DEFAULT;
    // Set CSS variable to document
    document.documentElement.style.setProperty('--animation-duration', `${animation_duration}ms`);
}

/**
 * Sets the currently active character
 * @param {object|number|string} [entityOrKey] - An entity with id property (character, group, tag), or directly an id or tag key. If not provided, the active character is reset to `null`.
 */
export function setActiveCharacter(entityOrKey) {
    active_character = entityOrKey ? getTagKeyForEntity(entityOrKey) : null;
    if (active_character) active_group = null;
}

/**
 * Sets the currently active group.
 * @param {object|number|string} [entityOrKey] - An entity with id property (character, group, tag), or directly an id or tag key. If not provided, the active group is reset to `null`.
 */
export function setActiveGroup(entityOrKey) {
    active_group = entityOrKey ? getTagKeyForEntity(entityOrKey) : null;
    if (active_group) active_character = null;
}

export function startStatusLoading() {
    const connect = document.activeElement.closest('.api_button');
    $('.api_loading').removeClass('displayNone');
    $('.api_button').addClass('disabled').attr({ 'aria-disabled': 'true', 'aria-busy': 'true' });
    if (connect) connect.parentElement.querySelector('.api_loading')?.focus();
}

export function stopStatusLoading() {
    const cancel = document.activeElement.closest('.api_loading');
    const connect = cancel?.parentElement.querySelector('.api_button');
    $('.api_loading').addClass('displayNone');
    $('.api_button').removeClass('disabled').attr('aria-disabled', 'false').removeAttr('aria-busy');
    if (connect) {
        makeKeyboardInteractable(connect);
        connect.focus();
    }
}

export function resultCheckStatus() {
    displayOnlineStatus();
    stopStatusLoading();
}

/**
 * Lists a character's persisted chats. A simple listing carries file names only and reads no chat content.
 * @param {string} avatar Avatar file name
 * @param {{ simple: boolean }} options
 * @returns {Promise<any[]>}
 */
async function listPersistedCharacterChats(avatar, { simple }) {
    const character = characters.find(character => character.avatar === avatar);
    if (!character) {
        return [];
    }

    let data;
    try {
        data = await getCharacterChats({ avatar_url: character.avatar, ch_name: character.name, simple });
    } catch (error) {
        throw new Error('Character chat list could not be loaded', { cause: error });
    }

    if (data && typeof data === 'object' && !Array.isArray(data) && data.error === true) {
        throw new Error('Character chat list could not be loaded');
    }

    return Array.isArray(data) ? data : Object.values(data ?? {});
}

async function getPersistedCharacterChats(avatar) {
    const chats = await listPersistedCharacterChats(avatar, { simple: false });
    const date = timestampsForList(chats.length);
    chats.sort((a, b) => sortMoments(date(a.last_mes), date(b.last_mes)));
    return chats;
}

/**
 * Resolves the chat a character opens: its current chat while it still exists, otherwise its most recent one.
 * A character without persisted chats keeps its current chat name so a new chat can be created under it.
 * @param {string} avatar Avatar file name
 * @param {{ file_name: string }[]} chatFiles Persisted chat files in any order
 * @param {string} currentChat Chat name stored in the character
 * @returns {Promise<string>} Chat name to open
 */
async function resolvePersistedChat(avatar, chatFiles, currentChat) {
    if (chatFiles.length === 0 || chatFiles.some(chat => normalizeChatFileName(chat.file_name) === currentChat)) {
        return currentChat;
    }
    const [latest] = await getPersistedCharacterChats(avatar);
    return normalizeChatFileName(latest.file_name);
}

/**
 * Switches the currently selected character to the one with the given ID. (character index, not the character key!)
 *
 * If the character ID doesn't exist, if the chat is being saved, or if a group is being generated, this function does nothing.
 * Switching characters or explicitly opening a chat clears the chat and resets any selected character or group.
 * @param {number} id The ID of the character to switch to.
 * @param {object} [options] Options for the switch.
 * @param {boolean} [options.switchMenu=true] Whether to switch the right menu to the character edit menu if the character is already selected.
 * @param {string} [options.chatFile] Existing chat to open instead of the character's current chat.
 * @returns {Promise<void>} A promise that resolves when the character is switched.
 */
export async function selectCharacterById(id, { switchMenu = true, chatFile } = {}) {
    if (characters[id] === undefined) {
        return;
    }
    const avatar = characters[id].avatar;

    if (isChatSaving) {
        toastr.info(t`Please wait until the chat is saved before switching characters.`, t`Your chat is still saving...`);
        return;
    }

    if (selected_group && is_group_generating) {
        return;
    }

    const isCurrent = beginChatNavigation();
    if (selected_group || String(this_chid) !== String(id) || chatFile !== undefined) {
        if (!is_send_press) {
            const chatFiles = chatFile === undefined ? await listPersistedCharacterChats(avatar, { simple: true }) : [];
            if (!isCurrent() || characters[id]?.avatar !== avatar) return;
            const allowNewChat = chatFile === undefined && chatFiles.length === 0;
            setCharacterId(undefined);
            setCharacterName('');
            resetSelectedGroup();
            if (!await clearChatForNavigation() || characters[id]?.avatar !== avatar) return;
            cancelTtsPlay();
            this_edit_mes_id = undefined;
            selected_button = 'character_edit';
            setCharacterId(id);
            bumpActiveChatSessionEpoch();
            const selectionEpoch = activeChatSessionEpoch;
            chat_metadata = {};

            await unshallowCharacter(id);
            if (selectionEpoch !== activeChatSessionEpoch || selected_group || String(this_chid) !== String(id)) {
                return;
            }

            // After each await, this switch goes on only while the group, the character and the chat it last saw are unchanged.
            const superseded = seenChat => selected_group || String(this_chid) !== String(id) || characters[id]?.chat !== seenChat;
            const previousChat = characters[id].chat;
            const targetChat = chatFile ?? await resolvePersistedChat(avatar, chatFiles, previousChat);
            if (selectionEpoch !== activeChatSessionEpoch || superseded(previousChat)) {
                return;
            }
            characters[id].chat = targetChat;
            await getChat({ allowNewChat });

            if (superseded(targetChat)) {
                return;
            }
            if (chatFile !== undefined || targetChat !== previousChat) {
                await updateRemoteChatName(characters.findIndex(character => character.avatar === avatar), targetChat).catch(error => {
                    console.error('Chat opened, but its current-chat record could not be saved:', error);
                    toastr.warning(error.message, t`Chat opened, but the character's current chat could not be saved.`);
                });
            }
            requestAnimationFrame(() => {
                if (!selected_group && String(this_chid) === String(id)) {
                    focusChatInput(ChatInputFocusIntent.NAVIGATION);
                }
            });
        }
    } else {
        //if clicked on character that was already selected
        switchMenu && (selected_button = 'character_edit');
        await unshallowCharacter(this_chid);
        if (!isCurrent() || selected_group || String(this_chid) !== String(id)) return;
        select_selected_character(this_chid, { switchMenu });
    }

    if (!selected_group && String(this_chid) === String(id)) {
        setActiveCharacter(characters[id]);
    }
}

export function setSelectedCharacterName(name) {
    const header = document.getElementById('rm_button_selected_ch');
    header.querySelector('h2').textContent = name;
    header.querySelector(':scope > .sr-only').hidden = !name;
}

function getBackBlock() {
    const template = cloneTemplateElement('#bogus_folder_back_template', '.bogus_folder_select');
    setAriaRelation(template[0].querySelector(':scope > .sr-only'), 'labelledby', template.find('.ch_name')[0]);
    return template;
}

async function getEmptyBlock() {
    const icons = ['fa-dragon', 'fa-otter', 'fa-kiwi-bird', 'fa-crow', 'fa-frog'];
    const texts = [t`Here be dragons`, t`Otterly empty`, t`Kiwibunga`, t`Pump-a-Rum`, t`Croak it`];
    const roll = new Date().getMinutes() % icons.length;
    const params = {
        text: texts[roll],
        icon: icons[roll],
    };
    const emptyBlock = await renderTemplateAsync('emptyBlock', params);
    return $(emptyBlock);
}

/**
 * @param {number} hidden Number of hidden characters
 */
async function getHiddenBlock(hidden) {
    const params = {
        text: (hidden > 1 ? t`${hidden} characters hidden.` : t`${hidden} character hidden.`),
    };
    const hiddenBlock = await renderTemplateAsync('hiddenBlock', params);
    return $(hiddenBlock);
}

function getCharacterBlock(item, id) {
    let this_avatar = default_avatar;
    if (item.avatar != 'none') {
        this_avatar = getListThumbnailUrl('avatar', item.avatar);
    }
    // Populate the template
    const template = cloneTemplateElement('#character_template', '.character_select');
    template.attr({ 'data-chid': id, 'data-avatar': item.avatar, 'id': `CharID${id}` });
    template.find('img').attr('src', this_avatar);
    template.find('.avatar').attr('title', `[Character] ${item.name}\nFile: ${item.avatar}`);
    template.find('.ch_name').text(item.name).attr('title', `[Character] ${item.name}`);
    if (power_user.show_card_avatar_urls) {
        template.find('.ch_avatar_url').text(item.avatar);
    }
    template.find('.ch_fav_icon').css('display', 'none');
    template.toggleClass('is_fav', item.fav || item.fav == 'true');
    template.find('.ch_fav').val(item.fav);

    const isAssistant = item.avatar === getPermanentAssistantAvatar();
    if (!isAssistant) {
        template.find('.ch_assistant').remove();
    }

    const description = item.data?.creator_notes || '';
    if (description) {
        template.find('.ch_description').text(description);
    } else {
        template.find('.ch_description').hide();
    }

    const auxFieldName = power_user.aux_field || 'character_version';
    const auxFieldValue = (item.data && item.data[auxFieldName]) || '';
    if (auxFieldValue) {
        template.find('.character_version').text(auxFieldValue);
    } else {
        template.find('.character_version').hide();
    }

    const primary = template[0].querySelector(':scope > .sr-only');
    setAriaRelation(primary, 'labelledby', template.find('.ch_name')[0]);
    if (auxFieldValue) setAriaRelation(primary, 'describedby', template.find('.character_version')[0]);

    // Display inline tags
    const tagsElement = template.find('.tags');
    printTagList(tagsElement, { forEntityOrKey: id, tagOptions: { isCharacterList: true } });

    // Add to the list
    return template;
}

/**
 * Prints the global character list, optionally doing a full refresh of the list
 * Use this function whenever the reprinting of the character list is the primary focus, otherwise using `printCharactersDebounced` is preferred for a cleaner, non-blocking experience.
 *
 * The printing will also always reprint all filter options of the global list, to keep them up to date.
 *
 * @param {boolean} fullRefresh - If true, the list is fully refreshed and the navigation is being reset
 */
let characterListNeedsInitialPrint = false;

export async function printCharacters(fullRefresh = false) {
    characterListNeedsInitialPrint = false;
    const renderIntent = characterListRenderIntent;
    characterListRenderIntent = {};
    fullRefresh ||= renderIntent.resetPage;
    const listId = '#rm_print_characters_block';

    let currentScrollTop = $(listId).scrollTop();

    if (fullRefresh) {
        currentScrollTop = 0;
        await delay(1);
    }

    // Before printing the personas, we check if we should enable/disable search sorting
    verifyCharactersSearchSortRule();

    // We are actually always reprinting filters, as it "doesn't hurt", and this way they are always up to date
    printTagFiltersBatch([
        tag_filter_type.character,
        tag_filter_type.group_members_list,
        tag_filter_type.group_candidates_list,
    ]);

    // We are also always reprinting the lists on character/group edit window, as these ones doesn't get updated otherwise
    applyTagsOnCharacterSelect();
    applyTagsOnGroupSelect(null, { refreshFilters: false });

    const entities = getEntitiesList({ doFilter: true });

    initPagination($('#rm_print_characters_pagination'), {
        ...characterPagination,
        sizeChangerOptions: [10, 25, 50, 100, 250, 500, 1000],
        dataSource: entities,
        pageNumber: fullRefresh ? 1 : undefined,
        callback: async function (/** @type {Entity[]} */ data) {
            const focusTarget = renderIntent.focus;
            delete renderIntent.focus;
            const displayCount = data.filter(entity => entity.type !== 'tag').length;
            const hidden = (characters.length + groups.length) - displayCount;
            const emptyBlock = !data.length ? await getEmptyBlock() : null;
            const hiddenBlock = hidden > 0 && entitiesFilter.hasAnyFilter() ? await getHiddenBlock(hidden) : null;
            const write = () => {
                $(listId).empty();
                if (power_user.bogus_folders && isBogusFolderOpen()) $(listId).append(getBackBlock());
                if (emptyBlock) $(listId).append(emptyBlock);
                for (const entity of data) {
                    switch (entity.type) {
                        case 'character': $(listId).append(getCharacterBlock(entity.item, entity.id)); break;
                        case 'group': $(listId).append(getGroupBlock(entity.item)); break;
                        case 'tag': $(listId).append(getTagBlock(entity.item, entity.entities, entity.hidden, entity.isUseless)); break;
                    }
                }
                if (hiddenBlock) $(listId).append(hiddenBlock);
            };
            if (focusTarget) {
                write();
                const target = document.querySelector(`${listId} > ${focusTarget} > .sr-only`)
                    ?? document.querySelector(`${listId} > .${CONTROL_SHELL_CLASS} > .sr-only`)
                    ?? document.getElementById('rm_button_search');
                target.focus();
            } else {
                const retained = keepFocus(
                    () => document.querySelectorAll(`${listId} > .${CONTROL_SHELL_CLASS}`),
                    item => item.dataset.avatar ?? item.id,
                    write,
                );
                if (!retained) document.getElementById('rm_button_search').focus();
            }

            eventSource.emit(event_types.CHARACTER_PAGE_LOADED);
        },
        afterRender: function () {
            $(listId).scrollTop(currentScrollTop);
        },
    });

    favsToHotswap();
    updatePersonaConnectionsAvatarList();
}

/** Checks the state of the current search, and adds/removes the search sorting option accordingly */
function verifyCharactersSearchSortRule() {
    const searchTerm = entitiesFilter.getFilterData(FILTER_TYPES.SEARCH);
    const searchOption = $('#character_sort_order option[data-field="search"]');
    const selector = $('#character_sort_order');
    const isHidden = searchOption.attr('hidden') !== undefined;

    // If we have a search term, we are displaying the sorting option for it
    if (searchTerm && isHidden) {
        searchOption.removeAttr('hidden');
        searchOption.prop('selected', true);
        flashHighlight(selector);
    }
    // If search got cleared, we make sure to hide the option and go back to the one before
    if (!searchTerm && !isHidden) {
        searchOption.attr('hidden', '');
        $(`#character_sort_order option[data-order="${power_user.sort_order}"][data-field="${power_user.sort_field}"]`).prop('selected', true);
    }
}

/**
 * @typedef {object} Entity - Object representing a display entity
 * @property {Character|Group|import('./scripts/tags.js').Tag|*} item - The item
 * @property {string|number} id - The id
 * @property {'character'|'group'|'tag'} type - The type of this entity (character, group, tag)
 * @property {Entity[]?} [entities=null] - An optional list of entities relevant for this item
 * @property {number?} [hidden=null] - An optional number representing how many hidden entities this entity contains
 * @property {boolean?} [isUseless=null] - Specifies if the entity is useless (not relevant, but should still be displayed for consistency) and should be displayed greyed out
 */

/**
 * Converts the given character to its entity representation
 *
 * @param {Character} character - The character
 * @param {string|number} id - The id of this character
 * @returns {Entity} The entity for this character
 */
export function characterToEntity(character, id) {
    return { item: character, id, type: 'character' };
}

/**
 * Converts the given group to its entity representation
 *
 * @param {Group} group - The group
 * @returns {Entity} The entity for this group
 */
export function groupToEntity(group) {
    return { item: group, id: group.id, type: 'group' };
}

/**
 * Converts the given tag to its entity representation
 *
 * @param {import('./scripts/tags.js').Tag} tag - The tag
 * @returns {Entity} The entity for this tag
 */
export function tagToEntity(tag) {
    return { item: structuredClone(tag), id: tag.id, type: 'tag', entities: [] };
}

/**
 * Builds the full list of all entities available
 *
 * They will be correctly marked and filtered.
 *
 * @param {object} param0 - Optional parameters
 * @param {boolean} [param0.doFilter] - Whether this entity list should already be filtered based on the global filters
 * @param {boolean} [param0.doSort] - Whether the entity list should be sorted when returned
 * @returns {Entity[]} All entities
 */
export function getEntitiesList({ doFilter = false, doSort = true } = {}) {
    let entities = [
        ...characters.map((item, index) => characterToEntity(item, index)),
        ...groups.map(item => groupToEntity(item)),
        ...(power_user.bogus_folders ? tags.filter(isBogusFolder).sort(compareTagsForSort).map(item => tagToEntity(item)) : []),
    ];

    // We need to do multiple filter runs in a specific order, otherwise different settings might override each other
    // and screw up tags and search filter, sub lists or similar.
    // The specific filters are written inside the "filterByTagState" method and its different parameters.
    // Generally what we do is the following:
    //   1. First swipe over the list to remove the most obvious things
    //   2. Build sub entity lists for all folders, filtering them similarly to the second swipe
    //   3. We do the last run, where global filters are applied, and the search filters last

    // First run filters, that will hide what should never be displayed
    if (doFilter) {
        entities = filterByTagState(entities);
    }

    // Precompute folder sub-entity buckets and active closed-folder membership once for this pass
    const tagStateContext = createTagStateContext(entities);
    if (tagStateContext.folderBuckets.size > 0) {
        // Run over all entities between first and second filter to save some states
        for (const entity of entities) {
            // For folders, we remember the sub entities so they can be displayed later, even if they might be filtered
            // Those sub entities should be filtered and have the search filters applied too
            if (entity.type === 'tag') {
                const bucket = tagStateContext.folderBuckets.get(entity.id);
                const subCount = bucket.unhiddenCount;
                let subEntities = bucket.visibleEntities;
                if (doFilter) {
                    // sub entities filter "hacked" because folder filter should not be applied there, so even in "only folders" mode characters show up
                    subEntities = entitiesFilter.applyFilters(subEntities, { clearScoreCache: false, tempOverrides: { [FILTER_TYPES.FOLDER]: FILTER_STATES.UNDEFINED }, clearFuzzySearchCaches: false });
                }
                if (doSort) {
                    sortEntitiesList(subEntities, false);
                }
                entity.entities = subEntities;
                entity.hidden = subCount - subEntities.length;
            }
        }
    }

    // Second run filters, hiding whatever should be filtered later
    if (doFilter) {
        const beforeFinalEntities = filterByTagState(entities, { globalDisplayFilters: true, tagStateContext });
        entities = entitiesFilter.applyFilters(beforeFinalEntities, { clearFuzzySearchCaches: false });

        // Magic for folder filter. If that one is enabled, and no folders are display anymore, we remove that filter to actually show the characters.
        if (isFilterState(entitiesFilter.getFilterData(FILTER_TYPES.FOLDER), FILTER_STATES.SELECTED) && entities.filter(x => x.type == 'tag').length == 0) {
            entities = entitiesFilter.applyFilters(beforeFinalEntities, { tempOverrides: { [FILTER_TYPES.FOLDER]: FILTER_STATES.UNDEFINED }, clearFuzzySearchCaches: false });
        }
    }

    // Final step, updating some properties after the last filter run
    const nonTagEntitiesCount = entities.filter(entity => entity.type !== 'tag').length;
    for (const entity of entities) {
        if (entity.type === 'tag') {
            if (entity.entities?.length == nonTagEntitiesCount) entity.isUseless = true;
        }
    }

    // Sort before returning if requested
    if (doSort) {
        sortEntitiesList(entities, false);
    }
    entitiesFilter.clearFuzzySearchCaches();
    return entities;
}

const MAX_UNSHALLOWED_CHARACTERS = 4;
/** @type {string[]} */
const unshallowedCharacterAvatars = [];

/**
 * Projects a hydrated character back to the lightweight shallow shape matching
 * `tt-domain::models::character::Character::into_shallow()`, dropping heavy card payloads
 * (`json_data`, prompts, greetings, embedded lorebook, and extension blobs) from `characters[]`.
 * @param {Character} character
 * @returns {Character}
 */
export function projectCharacterToShallow(character) {
    const pickNonEmpty = (primary, fallback) => {
        if (typeof primary === 'string' && primary.trim().length > 0) {
            return primary;
        }
        return typeof fallback === 'string' ? fallback : '';
    };
    const isFavFlag = (value) => value === true || value === 'true';

    const name = pickNonEmpty(character.name, character.data?.name);
    const creator = pickNonEmpty(character.creator, character.data?.creator);
    const creator_notes = pickNonEmpty(
        character.creator_notes,
        pickNonEmpty(character.data?.creator_notes, character.creatorcomment),
    );
    const creatorcomment = pickNonEmpty(character.creatorcomment, creator_notes);
    const character_version = pickNonEmpty(character.character_version, character.data?.character_version);
    const tags = Array.isArray(character.tags) && character.tags.length > 0
        ? [...character.tags]
        : (Array.isArray(character.data?.tags) ? [...character.data.tags] : []);
    const primaryTalkativeness = character.talkativeness;
    const talkativeness = (
        primaryTalkativeness !== undefined
        && primaryTalkativeness !== null
        && primaryTalkativeness !== ''
        && Number(primaryTalkativeness) !== 0
    )
        ? primaryTalkativeness
        : (character.data?.extensions?.talkativeness ?? primaryTalkativeness ?? 0);
    const fav = isFavFlag(character.fav) || isFavFlag(character.data?.extensions?.fav);
    const world = character.data?.extensions?.world;
    const shallowExtensions = {
        talkativeness,
        fav,
        ...(world !== undefined ? { world } : {}),
    };

    return {
        avatar: character.avatar,
        chat: character.chat,
        create_date: character.create_date,
        date_added: character.date_added,
        date_last_chat: character.date_last_chat,
        chat_size: character.chat_size,
        data_size: character.data_size,
        name,
        description: '',
        personality: '',
        scenario: '',
        first_mes: '',
        mes_example: '',
        creator,
        creator_notes,
        creatorcomment,
        character_version,
        tags,
        talkativeness,
        fav,
        data: {
            name,
            description: '',
            personality: '',
            scenario: '',
            first_mes: '',
            mes_example: '',
            creator,
            creator_notes,
            character_version,
            tags: [...tags],
            system_prompt: '',
            post_history_instructions: '',
            alternate_greetings: [],
            group_only_greetings: [],
            character_book: null,
            extensions: shallowExtensions,
        },
        shallow: true,
    };
}

function isProtectedFromReShallow(character) {
    if (!character || !character.avatar) {
        return true;
    }
    if (this_chid !== undefined && characters[this_chid]?.avatar === character.avatar) {
        return true;
    }
    if (selected_group && Array.isArray(groups)) {
        const activeGroup = groups.find(g => g.id == selected_group);
        if (activeGroup?.members?.includes(character.avatar)) {
            return true;
        }
    }
    if (typeof $ === 'function') {
        const editorAvatar = String($('#avatar_url_pole').val() || '');
        if (editorAvatar !== '' && editorAvatar === character.avatar) {
            return true;
        }
    }
    return false;
}

function recordUnshallowedCharacterAndTrim(avatarUrl) {
    if (!avatarUrl) {
        return;
    }

    const existingIdx = unshallowedCharacterAvatars.indexOf(avatarUrl);
    if (existingIdx !== -1) {
        unshallowedCharacterAvatars.splice(existingIdx, 1);
    }
    unshallowedCharacterAvatars.push(avatarUrl);

    for (let i = unshallowedCharacterAvatars.length - 1; i >= 0; i--) {
        const candidate = characters.find(c => c?.avatar === unshallowedCharacterAvatars[i]);
        if (!candidate || candidate.shallow) {
            unshallowedCharacterAvatars.splice(i, 1);
        }
    }

    while (unshallowedCharacterAvatars.length > MAX_UNSHALLOWED_CHARACTERS) {
        let evicted = false;
        for (let i = 0; i < unshallowedCharacterAvatars.length; i++) {
            const candidateAvatar = unshallowedCharacterAvatars[i];
            const charIdx = characters.findIndex(c => c?.avatar === candidateAvatar);
            if (charIdx === -1 || characters[charIdx].shallow) {
                unshallowedCharacterAvatars.splice(i, 1);
                evicted = true;
                break;
            }
            if (isProtectedFromReShallow(characters[charIdx])) {
                continue;
            }
            characters[charIdx] = projectCharacterToShallow(characters[charIdx]);
            unshallowedCharacterAvatars.splice(i, 1);
            evicted = true;
            break;
        }
        if (!evicted) {
            break;
        }
    }
}

export async function getOneCharacter(avatarUrl) {
    let getData = null;
    try {
        getData = await getCharacterByAvatar({ avatar_url: avatarUrl });
    } catch (error) {
        if (error?.status !== 404) {
            console.error(`Failed to fetch character ${avatarUrl}:`, error);
        }
        return;
    }

    if (!getData) {
        return;
    }

    getData.name = DOMPurify.sanitize(getData.name);
    getData.chat = String(getData.chat);

    const indexOf = characters.findIndex(x => x.avatar === avatarUrl);

    if (indexOf !== -1) {
        characters[indexOf] = getData;
        recordUnshallowedCharacterAndTrim(avatarUrl);
    } else {
        toastr.error(t`Character ${avatarUrl} not found in the list`, t`Error`, { timeOut: 5000, preventDuplicates: true });
    }
}

export function getCharacterSource(chId = this_chid) {
    const character = characters[chId];

    if (!character) {
        return '';
    }

    const chubId = characters[chId]?.data?.extensions?.chub?.full_path;

    if (chubId) {
        return `https://chub.ai/characters/${chubId}`;
    }

    const pygmalionId = characters[chId]?.data?.extensions?.pygmalion_id;

    if (pygmalionId) {
        return `https://pygmalion.chat/${pygmalionId}`;
    }

    const githubRepo = characters[chId]?.data?.extensions?.github_repo;

    if (githubRepo) {
        return `https://github.com/${githubRepo}`;
    }

    const sourceUrl = characters[chId]?.data?.extensions?.source_url;

    if (sourceUrl) {
        return sourceUrl;
    }

    const risuId = characters[chId]?.data?.extensions?.risuai?.source;

    if (Array.isArray(risuId) && risuId.length && typeof risuId[0] === 'string' && risuId[0].startsWith('risurealm:')) {
        const realmId = risuId[0].split(':')[1];
        return `https://realm.risuai.net/character/${realmId}`;
    }

    const perchanceSlug = characters[chId]?.data?.extensions?.perchance_data?.slug;

    if (perchanceSlug) {
        return `https://perchance.org/ai-character-chat?data=${perchanceSlug}`;
    }

    return '';
}

async function applyCharactersSnapshot(getData) {
    const previousAvatar = this_chid !== undefined ? characters[this_chid]?.avatar : null;
    characters.splice(0, characters.length);
    unshallowedCharacterAvatars.length = 0;

    for (let i = 0; i < getData.length; i++) {
        characters[i] = getData[i];
        characters[i].name = DOMPurify.sanitize(characters[i].name);
    }

    if (previousAvatar) {
        const newCharacterId = characters.findIndex(x => x.avatar === previousAvatar);
        if (newCharacterId >= 0) {
            setCharacterId(newCharacterId);
            await selectCharacterById(newCharacterId, { switchMenu: false });
        } else {
            await Popup.show.text(t`ERROR: The active character is no longer available.`, t`The page will be refreshed to prevent data loss. Press "OK" to continue.`);
            location.reload();
            return false;
        }
    }

    return true;
}

export async function getCharacters() {
    let getData;
    try {
        getData = await getAllCharactersList();
    } catch (error) {
        console.error('Failed to fetch characters:', error);
        if (error?.overflow) {
            await Popup.show.text(t`Character data length limit reached`, t`The character list payload is too large. Restart the app and report this issue if it persists.`);
        }
        return;
    }

    const applied = await applyCharactersSnapshot(getData);
    if (!applied) {
        return;
    }

    await getGroups();
    await printCharacters(true);
}

/**
 * Admit a change to the open chat's file: no write may land after it.
 * @param {{ saveEdits: boolean }} options Save pending edits first, or discard them once queued writes settle
 */
export async function prepareCurrentChatFileChange({ saveEdits }) {
    if (is_send_press || is_group_generating) throw new Error(t`Stop generation before deleting or renaming the current chat.`);
    if (saveEdits) {
        await saveChatConditional();
        return;
    }
    cancelDebouncedChatSave();
    cancelDebouncedMetadataSave();
    await enqueueChatSave(async () => {});
}

/**
 * Delete a character chat. A successful delete remains successful if selecting its replacement fails.
 * @param {string} avatar Avatar file name, independent of the currently selected character
 * @param {string} fileName Chat file stem (without .jsonl)
 */
export async function deleteCharacterChat(avatar, fileName) {
    const characterId = characters.findIndex(character => character.avatar === avatar);
    if (characterId === -1) throw new Error(`Character not found: ${avatar}`);
    await unshallowCharacter(String(characterId));
    if (isChatOpen({ avatar }, fileName)) {
        await prepareCurrentChatFileChange({ saveEdits: false });
    }

    try {
        await deleteCharacterChatFile({ chatfile: `${fileName}.jsonl`, avatar_url: avatar });
    } catch (error) {
        const reason = extractErrorText(error) || (error?.status ? String(error.status) : 'Unknown error');
        throw new Error(`Could not delete chat "${fileName}": ${reason}`, { cause: error });
    }

    try {
        await replaceCurrentChat(avatar, fileName);
    } catch (error) {
        console.error('Chat deleted, but its replacement could not be selected:', error);
        toastr.warning(error.message, t`Chat deleted, but another chat could not be selected.`);
    }
    await eventSource.emit(event_types.CHAT_DELETED, fileName);
}

/**
 * Deletes a character chat; the upstream entry point keyed by character index.
 * @param {string|number} characterId Character index
 * @param {string} fileName Chat file stem (without .jsonl)
 */
export async function deleteCharacterChatByName(characterId, fileName) {
    await deleteCharacterChat(characters[characterId]?.avatar, fileName);
}

/**
 * Selects another chat after a character's current chat file was deleted, loading it when the deleted chat is open.
 * @param {string} [avatar] Character avatar, defaults to the selected character
 * @param {string} [fileName] Deleted chat file stem, defaults to that character's current chat
 */
export async function replaceCurrentChat(avatar = characters[this_chid]?.avatar, fileName) {
    const owner = characters.find(character => character.avatar === avatar);
    if (!owner) throw new Error(`Character not found: ${avatar}`);
    fileName ??= owner.chat;
    if (owner.chat !== fileName) return;

    const chats = await getPersistedCharacterChats(avatar);
    if (isChatOpen({ avatar }, fileName)) {
        await clearChat({ clearData: true });
    }
    const character = characters.find(character => character.avatar === avatar);
    // Navigation during preparation owns the newer current-chat choice.
    if (character?.chat !== fileName) return;

    const existingChat = chats[0];
    const nextName = existingChat ? normalizeChatFileName(existingChat.file_name) : `${character.name} - ${humanizedDateTime()}`;
    const wasOpen = isChatOpen({ avatar }, fileName);
    if (wasOpen) {
        bumpActiveChatSessionEpoch();
        chat_metadata = {};
        character.chat = nextName;
        $('#selected_chat_pole').val(nextName);
        await getChat({ allowNewChat: !existingChat });
    }
    // Persist only after the replacement owns the in-memory chat.
    const characterId = characters.findIndex(character => character.avatar === avatar);
    if (!wasOpen || characters[characterId]?.chat === nextName) {
        await updateRemoteChatName(characterId, nextName).catch(error => {
            console.error('Chat deleted, but its current-chat record could not be saved:', error);
            toastr.warning(error.message, t`Chat deleted, but the character's current chat could not be saved.`);
        });
    }
}

export async function showMoreMessages(messagesToLoad = null) {
    if (shouldUseBoundedChatSurface()) {
        throw new Error('Show More is unavailable while bounded ChatSurface is active');
    }
    const [firstMounted] = chatSurface.getMountedMessageIds();
    const messageId = firstMounted ?? getLastMessageId() + 1;
    const showMoreButton = $('#show_more_messages');
    // A reply may be mounted before the initial page. Count clicks from the earlier page boundary.
    const pendingStart = messagesToLoad === null ? showMoreButton.data('ttPendingPageStart') : undefined;
    const boundary = Math.min(messageId, pendingStart ?? messageId);
    const count = messagesToLoad || power_user.chat_truncation || Number.MAX_SAFE_INTEGER;
    const firstId = Math.max(0, boundary - count);
    const isButtonInView = isElementInViewport(showMoreButton[0]);
    const prevHeight = isButtonInView ? getChatScrollHeight() : 0;

    console.debug('Inserting messages before', messageId, 'count', messageId - firstId, 'chat length', chat.length);
    // reconcileMounted retains the existing rows by mount key and orders the complete projection.
    const includeMessageIds = [];
    for (let id = firstId; id < messageId; id += 1) {
        includeMessageIds.push(id);
    }
    chatSurface.reconcileMounted({ includeMessageIds });

    refreshActiveSwipeButtons();

    if (firstId === 0) {
        showMoreButton.remove();
    }

    if (isButtonInView) {
        const newHeight = getChatScrollHeight();
        setChatScrollTop(newHeight - prevHeight);
    }

    applyStylePins();
    await eventSource.emit(event_types.MORE_MESSAGES_LOADED);
}

/**
 * Renders the current chat window.
 */
export async function printMessages() {
    const isCurrent = chatSurface.captureEpoch();
    if (!chatSurface.getMountedMessageIds().length && !isChatScrollUserInteracting) scrollLock = false;

    const count = power_user.chat_truncation || Number.MAX_SAFE_INTEGER;
    const startIndex = !shouldUseBoundedChatSurface() && chat.length > count ? chat.length - count : 0;
    let more = $('#show_more_messages');
    if (startIndex > 0) {
        if (!more.length) more = $('<div id="show_more_messages">Show more messages</div>').prependTo(chatElement);
        more.data('ttPendingPageStart', startIndex);
    } else {
        more.remove();
    }

    try {
        await redisplayChat({ startIndex, fade: false });
    } finally {
        more.removeData('ttPendingPageStart');
    }
    if (!isCurrent()) return;

    alignOpeningChat();
    followOpeningLayout(isCurrent);
}

/**
 * Visually updates all chat messages including and after index by removing them, then adding them.
 * @param {object} [options] Options
 * @param {ChatMessage[]} [options.targetChat=chat] Must be the canonical exported `chat` array.
 * @param {Number} [options.startIndex=0] Everything including and after startIndex will be replaced.
 * @param {Boolean} [options.fade=true] When false, the swipe chevrons will not fade in.
 */
export async function redisplayChat({ targetChat = chat, startIndex = 0, fade = true } = {}) {
    if (targetChat !== chat) {
        throw new Error('redisplayChat only accepts the canonical chat array');
    }
    const t1 = performance.now();
    const result = await chatSurface.render({
        messages: targetChat,
        startIndex,
    });
    if (!result) return;
    if (result.bounded) {
        if (!fade) {
            refreshSwipeButtons(false, false);
        }
        console.info(`Rendered bounded projection (${result.mountedCount}/${targetChat.length}) in ${((performance.now() - t1) / 1000).toFixed(3)} seconds.`);
        return;
    }

    if (result.replaceMessageIds.length > 0) {
        applyCharacterTagsToMessageDivs({ mesIds: result.replaceMessageIds });
    }

    refreshSwipeButtons(false, fade);
    applyStylePins();
    updateEditArrowClasses();

    console.info(`Rendered ${result.replaceMessageIds.length} messages in ${((performance.now() - t1) / 1000).toFixed(3)} seconds.`);
}

let mediaScrollTimer;
let mediaScrollFallbackTimer;
let mediaScrollController;
let openingLayoutObserver;

function alignOpeningChat() {
    // Waifu mode locks continuous scrolling but still aligns the last message on open.
    if (isChatScrollUserInteracting) return;
    scrollChatToBottom({ waitForFrame: true, respectScrollLock: !power_user.waifuMode });
}

function stopOpeningLayoutFollow() {
    openingLayoutObserver?.disconnect();
    openingLayoutObserver = null;
    cancelMediaScroll();
}

/** @param {() => boolean} isCurrent */
function followOpeningLayout(isCurrent) {
    stopOpeningLayoutFollow();
    if (!power_user.auto_scroll_chat_to_bottom || (scrollLock && !power_user.waifuMode)) return;
    // The virtualizer owns its geometry. Classic rows can still reflow after
    // media load (extension CSS, regex refreshes and embedded pages).
    if (shouldUseBoundedChatSurface() || power_user.waifuMode || typeof ResizeObserver !== 'function') {
        scrollOnMediaLoad();
        return;
    }
    const root = chatElement[0];
    openingLayoutObserver = new ResizeObserver((_, observer) => {
        if (observer !== openingLayoutObserver || !isCurrent() || scrollLock || isChatScrollUserInteracting
            || power_user.waifuMode || streamingProcessor || this_edit_mes_id !== undefined) return;
        if (root.scrollHeight - root.clientHeight - root.scrollTop > 1) {
            scrollChatToBottom({ respectScrollLock: true });
        }
    });
    openingLayoutObserver.observe(root);
    for (const row of root.querySelectorAll(':scope > .mes')) {
        openingLayoutObserver.observe(row, { box: 'border-box' });
    }
}

function cancelMediaScroll() {
    clearTimeout(mediaScrollTimer);
    clearTimeout(mediaScrollFallbackTimer);
    mediaScrollController?.abort();
    mediaScrollController = null;
}

export function scrollOnMediaLoad() {
    cancelMediaScroll();
    const media = '.mes_block img, .mes_block video, .mes_block audio';
    const controller = new AbortController();
    mediaScrollController = controller;
    const { signal } = controller;
    const options = { capture: true, passive: true, signal };
    const stop = () => {
        if (mediaScrollController === controller) {
            cancelMediaScroll();
        } else {
            controller.abort();
        }
    };
    const followEnd = () => requestAnimationFrame(() => {
        if (!signal.aborted && !isChatScrollUserInteracting) scrollChatToBottom();
    });

    // Messages skipped by content-visibility can shrink, so a lower scroll position does not mean the reader moved.
    for (const type of ['wheel', 'pointerdown', 'keydown']) {
        chatElement[0].addEventListener(type, stop, options);
    }
    for (const type of ['load', 'loadeddata', 'error']) {
        chatElement[0].addEventListener(type, event => {
            if (event.target instanceof Element && event.target.matches(media)) followEnd();
        }, options);
    }
    // An attachment that loads before it is put into its message gives the chat no load event.
    mediaScrollFallbackTimer = setTimeout(() => {
        if (!signal.aborted && chatElement[0].querySelector(media)) followEnd();
    }, debounce_timeout.short);
    mediaScrollTimer = setTimeout(stop, 1000);
}

/**
 * Cancels the debounced chat save if it is currently pending.
 */
export function cancelDebouncedChatSave() {
    if (chatSaveTimeout) {
        console.debug('Debounced chat save cancelled');
        clearTimeout(chatSaveTimeout);
        chatSaveTimeout = null;
    }
    pendingChatSaveTask = null;
    pendingChatSaveKind = null;
}

// Once clearing starts, only another session change can supersede it. Merely
// opening the current character's menu must not leave a reload half-finished.
export async function clearChatForNavigation() {
    const clearing = clearChat({ clearData: true });
    const epoch = activeChatSessionEpoch;
    await clearing;
    return epoch === activeChatSessionEpoch;
}

/**
 * Visually removes all chat message elements.
 * @param {object} [options] Options
 * @param {boolean} [options.clearData=false] Optionally clear the chat array's contents.
 */
export async function clearChat({ clearData = false } = {}) {
    chatNavigationSeq += 1;
    bumpActiveChatSessionEpoch();
    const clearingEpoch = activeChatSessionEpoch;
    cancelDebouncedChatSave();
    cancelDebouncedMetadataSave();
    closeMessageEditor();
    getCodeHighlightCoordinator().reset();
    extension_prompts = {};
    if (is_delete_mode) {
        $('#dialogue_del_mes_cancel').trigger('click');
    }
    //This will also remove non '.mes' elements, e.g. '<div id="show_more_messages">Show more messages</div>'.
    resetChatSurfaceView({ includeAuxiliary: true });
    if ($('.zoomed_avatar[forChar]').length) {
        console.debug('saw avatars to remove');
        $('.zoomed_avatar[forChar]').remove();
    } else { console.debug('saw no avatars'); }

    await saveItemizedPrompts(getCurrentChatId());
    if (clearingEpoch !== activeChatSessionEpoch) return;
    unloadItemizedPrompts();

    if (clearData) {
        chat.length = 0;
        releaseCurrentSwipeSource();
        clearActiveChatRevision();
    }
}

export async function deleteLastMessage() {
    await deleteMessage(chat.length - 1);
}

/** @param {HTMLElement | null | undefined} element */
function deletionLeavesReaderAtEnd(element) {
    const root = chatElement[0];
    const below = root.scrollHeight - root.scrollTop - root.clientHeight;
    if (!element) return below < 5;
    const { top, bottom } = element.getBoundingClientRect();
    const removed = Math.max(0, bottom - Math.max(top, root.getBoundingClientRect().top));
    return below - removed < 5;
}

/**
 * Deletes a message from the chat by its ID, optionally asking for confirmation.
 * @param {number|string} id The ID of the message to delete.
 * @param {number} [swipeDeletionIndex] Deletes the swipe with that index.
 * @param {boolean} [askConfirmation=false] Whether to ask for confirmation before deleting.
 */
export async function deleteMessage(id, swipeDeletionIndex = undefined, askConfirmation = false) {
    const index = typeof id === 'string' && /^\d+$/.test(id) ? Number(id) : id;
    if (!Number.isInteger(index) || index < 0 || index >= chat.length) {
        throw new RangeError(`Invalid message id: ${String(id)}`);
    }
    const element = chatSurface.getMessageElement(index);
    const ownedFocus = element?.contains(document.activeElement);
    const canDeleteSwipe = swipeDeletionIndex !== undefined && swipeDeletionIndex !== null;
    if (canDeleteSwipe) {
        if (swipeDeletionIndex < 0) {
            throw new Error('Swipe index cannot be negative');
        }
        if (!Array.isArray(chat[index].swipes)) {
            throw new Error('Message has no swipes to delete');
        }
        if (chat[index].swipes.length <= swipeDeletionIndex) {
            throw new Error('Swipe index out of bounds');
        }
    }

    const sessionGuard = captureChatSessionGuard(chat[index]);
    let deleteOnlySwipe = canDeleteSwipe;
    if (askConfirmation) {
        const result = await callGenericPopup(t`Are you sure you want to delete this message?`, POPUP_TYPE.CONFIRM, null, {
            label: t`Delete Message`,
            okButton: canDeleteSwipe ? t`Delete Swipe` : t`Delete Message`,
            cancelButton: 'Cancel',
            customButtons: canDeleteSwipe ? [t`Delete Message`] : null,
        });
        if (!result) {
            return false;
        }
        if (!isSameActiveChatSession(sessionGuard) || chat[index] !== sessionGuard.targetMessage) {
            return false;
        }
        deleteOnlySwipe = canDeleteSwipe && result === POPUP_RESULT.AFFIRMATIVE; // Default button, not the custom one
    }

    if (deleteOnlySwipe) {
        const prevSwipeCount = Array.isArray(sessionGuard.targetMessage?.swipes) ? sessionGuard.targetMessage.swipes.length : 0;
        await deleteSwipe(swipeDeletionIndex, index);
        return Array.isArray(sessionGuard.targetMessage?.swipes) && sessionGuard.targetMessage.swipes.length < prevSwipeCount;
    }

    const deletedMessage = sessionGuard.targetMessage;
    const prevMetaVariables = chat_metadata.variables !== undefined ? structuredClone(chat_metadata.variables) : undefined;
    const prevProjectedStateId = getProjectedChatStateId(chat_metadata);
    const prevTimedSnake = chat_metadata.timed_world_info !== undefined ? structuredClone(chat_metadata.timed_world_info) : undefined;
    const prevTimedCamel = chat_metadata.timedWorldInfo !== undefined ? structuredClone(chat_metadata.timedWorldInfo) : undefined;
    const prevTainted = chat_metadata.tainted;

    chat.splice(index, 1);
    bumpChatStateMutationEpoch();
    try {
        await syncBranchStateProjectionForActiveSwipe(null, { throwOnError: true });
    } catch (error) {
        if (isSameActiveChatSession(sessionGuard)) {
            chat.splice(index, 0, deletedMessage);
            restoreChatMetadataProjectionSnapshot({ prevMetaVariables, prevProjectedStateId, prevTimedSnake, prevTimedCamel });
            chat_metadata.tainted = prevTainted;
            bumpChatStateMutationEpoch();
            toastr.error(t`Failed to update branch state while deleting message: ${error?.message ?? error}`);
        } else {
            console.warn('Skipped rollback for failed message delete after chat switch', error);
        }
        return false;
    }
    if (!isSameActiveChatSession(sessionGuard)) {
        return false;
    }

    const staysAtEnd = deletionLeavesReaderAtEnd(chatSurface.getMessageElement(index) ?? element);
    deleteItemizedPromptForMessage(index);
    chat_metadata.tainted = true;

    updateViewMessageIds();
    // Messages joining the rendered end replace their estimated height.
    if (staysAtEnd) {
        setChatScrollTop(getChatScrollHeight());
        scrollOnMediaLoad();
    }
    scheduleDebouncedGranularChatSave(
        { kind: 'delete', msgIndices: [index] },
        () => saveChatMessageDelete([index]),
    );
    void cleanupDeletedMessageStates([deletedMessage], undefined, sessionGuard);

    if (this_edit_mes_id === index) {
        this_edit_mes_id = undefined;
        syncChatSurfaceProjectionHold();
    }

    refreshActiveSwipeButtons();

    if (ownedFocus && document.activeElement === document.body) focusMessageOrInput(index);
    await eventSource.emit(event_types.MESSAGE_DELETED, chat.length);
    return true;
}

function focusMessageOrInput(messageId) {
    const element = chatSurface.getMessageElement(messageId) ?? chatSurface.getMessageElement(messageId - 1);
    if (element) element.focus({ preventScroll: true });
    else focusChatInput(ChatInputFocusIntent.RESTORATION);
}

export const reloadChatMutex = new SimpleMutex(reloadCurrentChatUnsafe);
export const reloadCurrentChat = reloadChatMutex.update.bind(reloadChatMutex);

/**
 * Reloads the current chat unsafely, without mutex protection.
 * Use `reloadCurrentChat` instead to ensure thread safety.
 * @returns {Promise<void>} A promise that resolves when the chat is reloaded.
 */
export async function reloadCurrentChatUnsafe() {
    preserveNeutralChat();
    if (!await clearChatForNavigation()) return;

    if (selected_group) {
        await getGroupChat(selected_group, true);
    } else if (this_chid !== undefined) {
        await getChat();
    } else {
        resetChatState();
        restoreNeutralChat();
        await getCharacters();
        await withChatSurfaceRuntimeAdmissionSuspended(async () => {
            await printMessages();
            await eventSource.emit(event_types.CHAT_CHANGED, getCurrentChatId());
        });
    }

    refreshSwipeButtons();
}

const userInputGenerateMutex = new SimpleMutex(generateFromChatInput);

/** Send from every composer entry, allowing guidance during an active Agent run. */
export async function sendTextareaMessage() {
    // don't proceed during swipeGenerate()
    if (swipeState == SWIPE_STATE.EDITING) {
        toastr.warning(t`Confirm the edit to start a generation.`, t`You cannot send a message during a swipe-edit.`);
        return;
    }
    if (swipeState !== SWIPE_STATE.NONE) return; // don't proceed if mid-swipe.
    if (await maybeSubmitAgentGuidanceFromComposer()) return;
    return await userInputGenerateMutex.update();
}

async function generateFromChatInput() {
    if (is_send_press) return;
    if (isExecutingCommandsFromChatInput) return;

    hideSwipeButtons(); //Swipe buttons must be hidden now, otherwise concurrent generations are possible.

    let routeToAgentMode = false;
    try {
        let generateType = 'normal';
        // "Continue on send" is activated when the user hits "send" (or presses enter) on an empty chat box, and the last
        // message was sent from a character (not the user or the system).
        const textareaText = String($('#send_textarea').val());
        const isSlashCommand = textareaText.trim().startsWith('/');
        const lastMessage = chat.at(-1);
        if (power_user.continue_on_send &&
            !hasPendingFileAttachment() &&
            !textareaText &&
            !selected_group &&
            chat.length &&
            !lastMessage.is_user &&
            !lastMessage.is_system
        ) {
            generateType = 'continue';
        }

        const agentOptions = await getAgentGenerationOptions({
            generationType: generateType,
            isSlashCommand,
            mainApi: main_api,
            selectedGroup: selected_group,
        });
        routeToAgentMode = Boolean(agentOptions.agentMode);

        if (textareaText && !selected_group && this_chid === undefined && name2 !== neutralCharacterName) {
            await newAssistantChat({ temporary: !hasAssignedPermanentAssistant() });
        }

        if (!isChatScrollUserInteracting && !power_user.waifuMode) {
            scrollLock = false;
            chatSurface?.resumeTailFollow?.();
        }

        return await Generate(generateType, agentOptions);
    } catch (error) {
        const message = agentErrorMessage(error);
        if (routeToAgentMode || message.startsWith('agent.')) {
            toastr.error(message, t`Agent Mode`);
        } else if (!isAbortError(error) && !isCommandCancelled(error) && !(error instanceof GenerationError)) {
            const userMessage = getCommandErrorMessage(error) || extractErrorText(error);
            toastr.error(
                userMessage || t`Generation failed. Check logs for details.`,
                t`Generation Failed`,
                { preventDuplicates: true },
            );
        }
        throw error;
    } finally {
        showSwipeButtons();
    }
}

function getAgentGuidanceComposerText() {
    return String($('#send_textarea').val() ?? '').trim();
}

/** Whether this draft can be submitted to the currently running Agent. */
export function canSubmitAgentGuidance(text) {
    return hasActiveAgentRun()
        && Boolean(text.trim());
}

const CONTEXT_COMPILE_STATUS_KEY = 'Preparing context & world info…';
const CONTEXT_COMPILE_INDICATOR_DELAY_MS = 380;
let activeContextCompileIndicators = 0;

/**
 * Returns whether a `compile_chat_context` call belongs to a live user-visible
 * generation that should surface the delayed preparation indicator.
 * @param {{ dryRun?: boolean, type?: string, quietToolRequest?: unknown }} options
 * @returns {boolean}
 */
function shouldShowContextCompileIndicator({ dryRun = false, type = 'normal', quietToolRequest = null } = {}) {
    return !dryRun && type !== 'quiet' && !quietToolRequest;
}

/**
 * Resolves the i18n key for `#chat_generation_status`.
 * @param {{ isGenerating: boolean, isPreparingContext?: boolean }} state
 * @returns {string}
 */
function getChatGenerationStatusKey({ isGenerating, isPreparingContext = false }) {
    if (!isGenerating) {
        return 'Ready';
    }
    return isPreparingContext ? CONTEXT_COMPILE_STATUS_KEY : 'Generating…';
}

/**
 * Arms a debounced, non-blocking preparation indicator during live `compile_chat_context`.
 * Fast compiles clear the timer before any UI update occurs; slow compiles surface a
 * static non-blocking action-loader toast plus `#chat_generation_status` and always clean
 * up on settle, error, abort, or chat switch.
 * @param {object} [options]
 * @param {boolean} [options.dryRun=false]
 * @param {string} [options.type='normal']
 * @param {unknown} [options.quietToolRequest=null]
 * @param {Array<AbortSignal|null|undefined>} [options.abortSignals=[]]
 * @param {() => boolean} [options.canShow]
 * @param {number} [options.delayMs=CONTEXT_COMPILE_INDICATOR_DELAY_MS]
 * @returns {{ dispose: () => void }}
 */
function startContextCompileIndicator({
    dryRun = false,
    type = 'normal',
    quietToolRequest = null,
    abortSignals = [],
    canShow = () => document.body.dataset.generating === 'true',
    delayMs = CONTEXT_COMPILE_INDICATOR_DELAY_MS,
} = {}) {
    if (!shouldShowContextCompileIndicator({ dryRun, type, quietToolRequest })) {
        return { dispose() {} };
    }

    const uniqueSignals = Array.from(new Set(abortSignals.filter(Boolean)));
    if (uniqueSignals.some(sig => sig.aborted)) {
        return { dispose() {} };
    }

    let disposed = false;
    let shown = false;
    let timerId = null;
    /** @type {import('./scripts/action-loader.js').ActionLoaderHandle|null} */
    let loaderHandle = null;

    const dispose = () => {
        if (disposed) {
            return;
        }
        disposed = true;

        if (timerId !== null) {
            clearTimeout(timerId);
            timerId = null;
        }

        for (const sig of uniqueSignals) {
            sig.removeEventListener('abort', dispose);
        }
        eventSource?.removeListener?.(event_types.GENERATION_STOPPED, dispose);
        eventSource?.removeListener?.(event_types.CHAT_CHANGED, dispose);

        if (shown) {
            shown = false;
            activeContextCompileIndicators = Math.max(0, activeContextCompileIndicators - 1);
            if (loaderHandle) {
                const handleToHide = loaderHandle;
                loaderHandle = null;
                void Promise.resolve(handleToHide.hide?.()).catch((error) => {
                    console.warn('[ContextCompileIndicator] Failed to hide compile indicator:', error);
                });
            }
            syncChatInputState();
        }
    };

    for (const sig of uniqueSignals) {
        sig.addEventListener('abort', dispose, { once: true });
    }
    eventSource?.on?.(event_types.GENERATION_STOPPED, dispose);
    eventSource?.on?.(event_types.CHAT_CHANGED, dispose);

    timerId = setTimeout(() => {
        timerId = null;
        if (disposed || uniqueSignals.some(sig => sig.aborted) || !canShow()) {
            dispose();
            return;
        }

        shown = true;
        activeContextCompileIndicators += 1;
        syncChatInputState();

        try {
            const handle = loader.show({
                slug: 'context-compile',
                blocking: false,
                toastMode: loader.ToastMode.STATIC,
                message: translate(CONTEXT_COMPILE_STATUS_KEY),
            });
            if (disposed) {
                void Promise.resolve(handle?.hide?.()).catch((error) => {
                    console.warn('[ContextCompileIndicator] Failed to hide compile indicator:', error);
                });
            } else {
                loaderHandle = handle;
            }
        } catch (error) {
            console.warn('[ContextCompileIndicator] Failed to show compile indicator:', error);
        }
    }, delayMs);

    return { dispose };
}

function syncChatInputState() {
    const guidanceReady = canSubmitAgentGuidance(getAgentGuidanceComposerText());
    if (guidanceReady) {
        document.body.dataset.agentGuidanceReady = 'true';
    } else {
        delete document.body.dataset.agentGuidanceReady;
    }
    const label = guidanceReady ? 'Submit guidance' : 'Send a message';
    $('#send_but').attr({
        'aria-label': translate(label),
        title: translate(label),
        'data-i18n': `[aria-label]${label};[title]${label}`,
    });
    const status = document.getElementById('chat_generation_status');
    const statusKey = getChatGenerationStatusKey({
        isGenerating: document.body.dataset.generating === 'true',
        isPreparingContext: activeContextCompileIndicators > 0,
    });
    if (status && status.dataset.i18n !== statusKey) {
        status.dataset.i18n = statusKey;
        status.textContent = translate(statusKey);
    }
}

async function maybeSubmitAgentGuidanceFromComposer() {
    if (!canSubmitAgentGuidance(getAgentGuidanceComposerText())) {
        syncChatInputState();
        return false;
    }

    const text = getAgentGuidanceComposerText();
    const result = await Popup.show.confirm(
        t`Guide the Agent?`,
        `<p>${t`This text will be inserted as user guidance into the next Agent model request. It will not be saved as a regular chat message.`}</p>`,
        {
            okButton: t`Yes`,
            cancelButton: t`No`,
        },
    );
    if (result !== POPUP_RESULT.AFFIRMATIVE) {
        syncChatInputState();
        return true;
    }

    try {
        await submitGuidanceToActiveAgentRun(text);
    } catch (error) {
        toastr.error(agentErrorMessage(error), t`Agent Mode`);
        throw error;
    }

    $('#send_textarea').val('')[0]?.dispatchEvent(new Event('input', { bubbles: true }));
    syncChatInputState();
    return true;
}

/**
 * Constructs a Chat Completion prompt. Input is format-agnostic.
 * @param {string | object[]} prompt Input prompt. Can be a string or an array of chat-style messages, i.e. [{role: '', content: ''}, ...]
 * @param {string} [_api] API to use (always Chat Completion).
 * @param {boolean} [_instructOverride] Unused legacy parameter kept for signature compatibility.
 * @param {boolean} [_quietToLoud] Unused legacy parameter kept for signature compatibility.
 * @param {string} [systemPrompt] System prompt to use.
 * @param {string} [prefill] Prefill for the prompt.
 * @returns {object[]} Array of chat-style messages ready for Chat Completion.
 */
export function createRawPrompt(prompt, _api, _instructOverride, _quietToLoud, systemPrompt, prefill) {
    // If the prompt was given as a string, convert to a message-style object assuming user role
    if (typeof prompt === 'string') {
        const message = { role: 'user', content: prompt.trim() };
        prompt = [message];
    } else {  // checks for message-style object
        if (prompt.length === 0 && !systemPrompt) throw Error('No messages provided');
    }

    // Substitute the prefill if provided
    prefill = substituteParams(prefill ?? '');

    // Format each message in the prompt, accounting for the provided roles
    for (const message of prompt) {
        message.content = substituteParams(message.content ?? '');
    }

    // prepend system prompt, if provided
    if (systemPrompt) {
        systemPrompt = substituteParams(systemPrompt).trim();
        prompt.unshift({ role: 'system', content: systemPrompt });
    }

    // with Chat Completion, the prefill is an additional assistant message at the end.
    if (prefill) {
        prompt.push({ role: 'assistant', content: prefill });
    }

    return prompt;
}

/**
 * @typedef {object} GenerateRawParams
 * @prop {string | object[]} [prompt] Prompt to generate a message from. Can be a string or an array of chat-style messages, i.e. [{role: '', content: ''}, ...]
 * @prop {string} [api] API to use. Main API ('openai') is used if not specified.
 * @prop {boolean} [instructOverride] Unused legacy parameter kept for compatibility.
 * @prop {boolean} [quietToLoud] Unused legacy parameter kept for compatibility.
 * @prop {string} [systemPrompt] System prompt to use.
 * @prop {number} [responseLength] Maximum response length. If unset, the global default value is used.
 * @prop {boolean} [trimNames] Whether to allow trimming "{{user}}:" and "{{char}}:" from the response.
 * @prop {string} [prefill] An optional prefill for the prompt.
 * @prop {JsonSchema} [jsonSchema] JSON schema to use for the structured generation. Usually requires a special instruction.
 */

/**
 * Generates a raw data object using the provided prompt.
 * This used to be part of `generateRaw`, but separating it out allows extensions to access other data such as reasoning message.
 * @param {GenerateRawParams} params Parameters for generating a message
 * @returns {Promise<object | string>} Raw API response data, or a JSON string extracted from the response when `jsonSchema` is provided.
 */
export async function generateRawData({ prompt = '', api = null, instructOverride = false, quietToLoud = false, systemPrompt = '', responseLength = null, prefill = '', jsonSchema = null } = {}) {
    if (!api) {
        api = main_api;
    }
    if (api !== 'openai') {
        throw new Error(`Unsupported API: ${api}`);
    }

    const abortController = new AbortController();
    const responseLengthCustomized = typeof responseLength === 'number' && responseLength > 0;
    let eventHook = () => { };

    // construct final prompt from the input.
    prompt = createRawPrompt(prompt, api, instructOverride, quietToLoud, systemPrompt, prefill);

    // Allow extensions to stop generation before it happens
    const eventAbortController = new AbortController();
    const abortHook = () => {
        abortController.abort(new Error('Cancelled by stop event'));
        eventAbortController.abort(new Error('Cancelled by extension'));
    };
    eventSource.on(event_types.GENERATION_STOPPED, abortHook);

    try {
        if (responseLengthCustomized) {
            TempResponseLength.save(api, responseLength);
        }

        // Allow extensions to modify the prompt before generation
        const eventData = { chat: prompt, dryRun: false };
        await eventSource.emit(event_types.CHAT_COMPLETION_PROMPT_READY, eventData);
        prompt = eventData.chat;

        // Check if the generation was aborted during the event
        eventAbortController.signal.throwIfAborted();

        const generateData = prompt;
        eventHook = TempResponseLength.setupEventHook(api);

        const data = await sendOpenAIRequest('quiet', generateData, abortController.signal, { jsonSchema });

        if (jsonSchema) {
            return extractJsonFromData(data, {
                mainApi: api,
                chatCompletionSource: generateData?.chat_completion_source,
                model: generateData?.model,
                returnInvalidJson: jsonSchema.returnInvalid,
            });
        }

        return data;
    } finally {
        eventSource.removeListener(event_types.GENERATION_STOPPED, abortHook);
        if (responseLengthCustomized && TempResponseLength.isCustomized()) {
            TempResponseLength.restore(api);
            TempResponseLength.removeEventHook(api, eventHook);
        }
    }
}

/**
 * Generates a message using the provided prompt.
 * @param {GenerateRawParams} params Parameters for generating a message
 * @returns {Promise<string>} Generated output: a cleaned-up message string when `jsonSchema` is not provided, or an extracted JSON string conforming to `jsonSchema` when it is.
 */
export async function generateRaw({ prompt = '', api = null, instructOverride = false, quietToLoud = false, systemPrompt = '', responseLength = null, trimNames = true, prefill = '', jsonSchema = null } = {}) {
    if (arguments.length > 0 && typeof arguments[0] !== 'object') {
        console.trace('generateRaw called with positional arguments. Please use an object instead.');
        [prompt, api, instructOverride, quietToLoud, systemPrompt, responseLength, trimNames, prefill, jsonSchema] = arguments;
    }

    const data = await generateRawData({ prompt, api, instructOverride, quietToLoud, systemPrompt, responseLength, prefill, jsonSchema });

    // JSON string (matching the provided schema) will already be extracted.
    if (jsonSchema) {
        return data;
    }

    // format result, exclude user prompt bias
    const message = cleanUpMessage({
        getMessage: extractMessageFromData(data, api ?? 'openai'),
        isImpersonate: false,
        isContinue: false,
        displayIncompleteSentences: true,
        includeUserPromptBias: false,
        trimNames: trimNames,
        trimWrongNames: trimNames,
    });

    if (!message) {
        throw new Error('No message generated');
    }

    return message;
}

class TempResponseLength {
    static #originalResponseLength = -1;
    /** @type {Promise<void>} */
    static #restorePromise = Promise.resolve();
    /** @type {(() => void) | null} */
    static #resolveRestore = null;

    static isCustomized() {
        return this.#originalResponseLength > -1;
    }

    static waitForRestore() {
        return this.#restorePromise;
    }

    /**
     * Save the current response length.
     * @param {string} _api API identifier
     * @param {number} responseLength New response length
     */
    static save(_api, responseLength) {
        this.#restorePromise = new Promise(resolve => {
            this.#resolveRestore = resolve;
        });
        this.#originalResponseLength = oai_settings.openai_max_tokens;
        oai_settings.openai_max_tokens = responseLength;

        console.log('[TempResponseLength] Saved original response length:', TempResponseLength.#originalResponseLength);
    }

    /**
     * Restore the original response length.
     * @param {string|null} [_api] API identifier
     * @returns {void}
     */
    static restore(_api = null) {
        if (this.#originalResponseLength === -1) {
            return;
        }
        oai_settings.openai_max_tokens = this.#originalResponseLength;

        console.log('[TempResponseLength] Restored original response length:', this.#originalResponseLength);
        this.#originalResponseLength = -1;
        this.#resolveRestore?.();
        this.#resolveRestore = null;
    }

    /**
     * Sets up an event hook to restore the original response length when the event is emitted.
     * @param {string} _api API identifier
     * @returns {function(): void} Event hook function
     */
    static setupEventHook(_api) {
        const eventHook = () => {
            if (this.isCustomized()) {
                this.restore();
            }
        };

        eventSource.once(event_types.CHAT_COMPLETION_SETTINGS_READY, eventHook);

        return eventHook;
    }

    /**
     * Removes the event hook.
     * @param {string} _api API identifier
     * @param {function(): void} eventHook Previously set up event hook
     */
    static removeEventHook(_api, eventHook) {
        eventSource.removeListener(event_types.CHAT_COMPLETION_SETTINGS_READY, eventHook);
    }
}

/**
 * Finishes the last-message exit animation while chat data and surface
 * structure still describe the same message set.
 * @param {number} messageId
 * @returns {Promise<void>} Resolves when the animation is complete.
 */
function hideMessageBeforeRemoval(messageId) {
    return new Promise((resolve) => {
        const lastMes = $(chatSurface.getMessageElement(messageId));
        if (lastMes.length === 0) {
            return resolve();
        }
        lastMes.hide(animation_duration, resolve);
    });
}

/**
 * @typedef {object} JsonSchema
 * @property {string} name Name of the schema.
 * @property {object} value JSON schema value.
 * @property {string} [description] Description of the schema.
 * @property {boolean} [strict] If true, the schema will be used in strict mode, meaning that only the fields defined in the schema will be allowed.
 * @property {boolean} [returnInvalid] If true, a string that can't be parsed as a JSON will be returned as is, instead of an empty object.
 *
 * @typedef {object} QuietToolRequest
 * @property {string} prompt Literal control message, included in the context budget.
 * @property {object} toolData Explicit tools for this request.
 * @property {(data: unknown, signal: AbortSignal) => Promise<void>} onResponse Consumes the response before generation finishes.
 *
 * @typedef {object} GenerateOptions
 * @property {boolean} [automatic_trigger] If the generation was triggered automatically (e.g. group auto mode).
 * @property {boolean} [force_name2] If a char name should be forced to add to the prompt's last line (Text Completion, non-Instruct only).
 * @property {string} [quiet_prompt] A system instruction to use for the quiet prompt.
 * @property {boolean} [quietToLoud] Whether the system instruction should be sent in background (quiet) or a foreground (loud) mode.
 * @property {boolean} [skipWIAN] Skip adding World Info and Author's Note to the prompt.
 * @property {number} [force_chid] Force character ID to use for the generation. Only works in groups.
 * @property {AbortSignal} [signal] Abort signal to cancel the generation. If not provided, will create a new AbortController.
 * @property {string} [quietImage] Image URL to use for the quiet prompt (defaults to empty string)
 * @property {string} [quietName] Name to use for the quiet prompt (defaults to "System:")
 * @property {number} [depth] Recursion depth for the generation. Used to prevent infinite loops in tool calls.
 * @property {JsonSchema} [jsonSchema] JSON schema to use for the structured generation. Usually requires a special instruction.
 * @property {boolean} [agentMode] Internal TauriTavern Agent prompt snapshot mode.
 * @property {string|null} [agentProfileId] Agent profile to use when agentMode is active.
 * @property {{ initialChatHistoryMessages: number, includeActivatedWorldInfo: boolean }|null} [agentContextPolicy] Agent prompt context policy.
 * @property {string|null} [agentSystemPrompt] Resolved Agent system prompt to materialize through PromptManager.
 * @property {QuietToolRequest|null} [quietToolRequest] Internal one-shot tool request without a chat tool turn.
 */

const generationIdleGate = createGenerationIdleGate();
const LEGACY_MCP_GENERATION_CONTEXT = Symbol('legacyMcpGenerationContext');
let generationInFlightCount = 0;
let generationHistoryLocator = null;

export function waitForGenerationIdle() {
    return generationIdleGate.wait();
}

async function enterGeneration(dryRun) {
    if (generationInFlightCount === 0) {
        generationIdleGate.markBusy();
        generationInFlightCount = 1;
        generationHistoryLocator = null;

        // Prompt-assembly dry runs do not define a chat-history transaction.
        if (dryRun) return;

        try {
            generationHistoryLocator = getActiveChatSnapshot().ref;
        } catch (error) {
            generationHistoryLocator = null;
            console.warn('Failed to capture chat-history generation locator', error);
        }

        if (generationHistoryLocator) {
            try {
                await invoke('chat_history_generation_started', { locator: generationHistoryLocator });
            } catch (error) {
                console.error('Failed to report chat-history generation start', error);
            }
        }
        return;
    }
    generationInFlightCount += 1;
}

async function exitGeneration() {
    if (generationInFlightCount <= 0) {
        throw new Error('Generation in-flight counter underflow');
    }

    generationInFlightCount -= 1;
    if (generationInFlightCount === 0) {
        const locator = generationHistoryLocator;
        generationHistoryLocator = null;
        try {
            if (locator) {
                await invoke('chat_history_generation_finished', { locator });
            }
        } catch (error) {
            console.error('Failed to report chat-history generation finish', error);
        } finally {
            generationIdleGate.markIdle();
        }
    }
}

/**
 * MARK:Generate()
 * Runs a generation using the current chat context.
 * @param {string} type Generation type
 * @param {GenerateOptions} options Generation options
 * @param {boolean} dryRun Whether to actually generate a message or just assemble the prompt
 * @returns {Promise<any>} An assembled dry run returns `{ generateData, promptAssembly }`.
 */
export async function Generate(type, options = {}, dryRun = false) {
    // Capture session identity and any in-place mutation target (continue/swipe/append) BEFORE
    // `enterGeneration()` awaits IPC so switching chats or appending an unrelated message during
    // generation never lets this turn mutate or overwrite the wrong message.
    const isInPlaceGeneration = ['continue', 'swipe', 'append', 'appendFinal'].includes(type);
    const inheritedSessionGuard = options?.sessionGuard ?? null;
    if (!dryRun && inheritedSessionGuard && !isSameActiveChatSession(inheritedSessionGuard)) {
        unblockGeneration(type);
        return Promise.resolve();
    }
    const pinnedTargetMessage = options.targetMessage
        ?? (isInPlaceGeneration ? (chat[chat.length - 1] ?? null) : null);
    if (!dryRun && isInPlaceGeneration && (!pinnedTargetMessage || chat.indexOf(pinnedTargetMessage) !== chat.length - 1)) {
        unblockGeneration(type);
        return Promise.resolve();
    }
    const generationSessionGuard = inheritedSessionGuard
        ? { ...inheritedSessionGuard, targetMessage: pinnedTargetMessage }
        : captureChatSessionGuard(pinnedTargetMessage);
    const foregroundTurnToken = (!dryRun && type !== 'quiet')
        ? ++activeForegroundGenerationToken
        : null;
    if (foregroundTurnToken !== null) {
        liveForegroundGenerationTokens.add(foregroundTurnToken);
    }
    try {
        await enterGeneration(dryRun);
        try {
            if (!dryRun && (!isSameActiveChatSession(generationSessionGuard)
                || (pinnedTargetMessage && chat.indexOf(pinnedTargetMessage) !== chat.length - 1))) {
                if (!isForegroundTurnSuperseded(foregroundTurnToken)) {
                    unblockGeneration(type);
                }
                return Promise.resolve();
            }
            return await GenerateInternal(type, options, dryRun, generationSessionGuard, foregroundTurnToken);
        } catch (error) {
            cleanupGenerationAfterUnhandledError(type, dryRun, foregroundTurnToken);
            throw error;
        } finally {
            await exitGeneration();
        }
    } finally {
        if (foregroundTurnToken !== null) {
            liveForegroundGenerationTokens.delete(foregroundTurnToken);
        }
    }
}

function cleanupGenerationAfterUnhandledError(type, dryRun, foregroundTurnToken = null) {
    if (isForegroundTurnSuperseded(foregroundTurnToken)) {
        return;
    }
    if (!shouldUnblockGenerationAfterUnhandledError({
        dryRun,
        isSendPress: is_send_press,
        isBodyGenerating: document.body.dataset.generating === 'true',
        isGroupGenerating: is_group_generating,
    })) {
        return;
    }

    unblockGeneration(type);
}

/** @param {boolean} dryRun */
async function prepareLegacyMcpGenerationContext(dryRun) {
    try {
        const context = await createLegacyMcpGenerationContext({ locale: getCurrentLocale() });
        if (!dryRun && context.diagnostics.length > 0) {
            toastr.warning(
                'Some MCP tools are unavailable for this generation. Check MCP Manager and the console for details.',
                'MCP tools unavailable',
            );
        }
        return context;
    } catch (error) {
        console.error('Failed to prepare Legacy MCP tools:', error);
        if (!dryRun) {
            toastr.warning(
                'MCP tools are unavailable for this generation. Local tools and normal generation are unaffected.',
                'MCP tools unavailable',
            );
        }
        return createUnavailableLegacyMcpGenerationContext(error);
    }
}

async function GenerateInternal(type, { automatic_trigger, force_name2, quiet_prompt, quietToLoud, skipWIAN, force_chid, signal, quietImage, quietName, jsonSchema = null, depth = 0, agentMode = false, agentProfileId = null, quietToolRequest = null, [LEGACY_MCP_GENERATION_CONTEXT]: inheritedLegacyMcpContext = null } = {}, dryRun = false, outerSessionGuard = null, foregroundTurnToken = null) {
    console.log('Generate entered');
    // Reuse session identity captured before `enterGeneration()`, or capture before any await here.
    const generationSessionGuard = outerSessionGuard ?? captureChatSessionGuard();
    if (!dryRun && !isSameActiveChatSession(generationSessionGuard)) {
        unblockGeneration(type);
        return Promise.resolve();
    }
    setGenerationProgress(0);
    generation_started = new Date();

    // Prevent generation from shallow characters
    await unshallowCharacter(this_chid);
    if (!dryRun && !isSameActiveChatSession(generationSessionGuard)) {
        unblockGeneration(type);
        return Promise.resolve();
    }

    // Occurs every time, even if the generation is aborted due to slash commands execution
    await eventSource.emit(event_types.GENERATION_STARTED, type, { automatic_trigger, force_name2, quiet_prompt, quietToLoud, skipWIAN, force_chid, signal, quietImage }, dryRun);
    if (!dryRun && !isSameActiveChatSession(generationSessionGuard)) {
        unblockGeneration(type);
        return Promise.resolve();
    }

    // Don't recreate abort controller if signal is passed
    if (!(abortController && signal)) {
        abortController = new AbortController();
    }
    const turnAbortController = abortController;
    const generationAbortSignal = {
        get aborted() {
            return Boolean(turnAbortController?.signal?.aborted || signal?.aborted);
        },
    };

    const isImpersonate = type == 'impersonate';

    if (!(dryRun || depth || type == 'regenerate' || type == 'swipe' || type == 'quiet')) {
        const interruptedByCommand = await processCommands(String($('#send_textarea').val()));

        if (interruptedByCommand) {
            //$("#send_textarea").val('')[0].dispatchEvent(new Event('input', { bubbles:true }));
            unblockGeneration(type);
            return Promise.resolve();
        }
        if (!isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            return Promise.resolve();
        }
    }

    // Occurs only if the generation is not aborted due to slash commands execution
    await eventSource.emit(event_types.GENERATION_AFTER_COMMANDS, type, { automatic_trigger, force_name2, quiet_prompt, quietToLoud, skipWIAN, force_chid, signal, quietImage }, dryRun);
    if (!dryRun && !isSameActiveChatSession(generationSessionGuard)) {
        unblockGeneration(type);
        return Promise.resolve();
    }

    if (!dryRun) {
        // Ping server to make sure it is still alive
        const pingResult = await pingServer();

        if (!pingResult) {
            unblockGeneration(type);
            toastr.error(t`Verify that the server is running and accessible.`, t`ST Server cannot be reached`);
            throw new Error('Server unreachable');
        }
        if (!isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            return Promise.resolve();
        }

        // Hide swipes if not in a dry run.
        hideSwipeButtons();
        // If generated any message, set the flag to indicate it can't be recreated again.
        chat_metadata.tainted = true;

        if (agentMode) {
            if (main_api !== 'openai') {
                unblockGeneration(type);
                throw new Error('agent.chat_completion_required: Agent Mode currently requires the OpenAI/chat-completion path');
            }
            // Route Agent Mode directly to Rust `ContextCompilerService` without frontend PromptManager roundtrips.
            try {
                return await startAndWaitForAgentRun({
                    generationType: type,
                    profileId: agentProfileId,
                    generationIntent: {
                        source: 'chat-native-compile',
                        generationType: type,
                    },
                    options: { presentation: 'foreground' },
                });
            } finally {
                unblockGeneration(type);
            }
        }
    }

    if (selected_group && !is_group_generating) {
        if (!dryRun) {
            // Returns the promise that generateGroupWrapper returns; resolves when generation is done
            return generateGroupWrapper(false, type, {
                quiet_prompt, force_chid, signal: abortController.signal, quietImage, jsonSchema, quietToolRequest,
                targetMessage: generationSessionGuard.targetMessage ?? undefined,
                sessionGuard: generationSessionGuard,
            });
        }

        const characterIndexMap = new Map(characters.map((char, index) => [char.avatar, index]));
        const group = groups.find((x) => x.id === selected_group);

        const enabledMembers = group.members.reduce((acc, member) => {
            if (!group.disabled_members.includes(member) && !acc.includes(member)) {
                acc.push(member);
            }
            return acc;
        }, []);

        const memberIds = enabledMembers
            .map((member) => characterIndexMap.get(member))
            .filter((index) => index !== undefined && index !== null);

        if (memberIds.length > 0) {
            if (menu_type != 'character_edit') setCharacterId(memberIds[0]);
            setCharacterName('');
        } else {
            console.log('No enabled members found');
            unblockGeneration(type);
            return Promise.resolve();
        }
    }

    const frozenTurnSpeaker = resolveFrozenTurnSpeakerAndPreset(generationSessionGuard.chatRef ?? tryGetActiveChatRef(), null, this_chid);
    const turnSessionGuard = { ...generationSessionGuard, frozenTurnSpeaker };

    if (quiet_prompt) {
        quiet_prompt = substituteParams(quiet_prompt);
    }

    const hasBackendConnection = online_status !== 'no_connection';

    // We can't do anything because we're not in a chat right now. (Unless it's a dry run, in which case we need to
    // assemble the prompt so we can count its tokens regardless of whether a chat is active.)
    if (!dryRun && !hasBackendConnection) {
        is_send_press = false;
        syncAppliedReconciler?.notifyGenerationStateChanged();
        return Promise.resolve();
    }

    const lastMessageId = chat.length > 0 ? chat.length - 1 : null;
    const lastMessage = chat.at(-1);

    let textareaText;
    if (type !== 'regenerate' && type !== 'swipe' && type !== 'quiet' && !isImpersonate && !dryRun && !depth) {
        is_send_press = true;
        textareaText = String($('#send_textarea').val());
        $('#send_textarea').val('')[0].dispatchEvent(new Event('input', { bubbles: true }));
    } else {
        textareaText = '';
        if (lastMessage?.is_user) {
            //do nothing? why does this check exist?
        } else if (type !== 'quiet' && type !== 'swipe' && !isImpersonate && !dryRun && !depth && lastMessageId !== null) {
            await hideMessageBeforeRemoval(lastMessageId);
            if (!isSameActiveChatSession(generationSessionGuard) || chat[lastMessageId] !== lastMessage) {
                unblockGeneration(type);
                return Promise.resolve();
            }
            const deleted = await deleteMessage(lastMessageId);
            if (!deleted) {
                if (isSameActiveChatSession(generationSessionGuard) && chat[lastMessageId] === lastMessage) {
                    $(chatSurface.getMessageElement(lastMessageId)).show();
                }
                unblockGeneration(type);
                return Promise.resolve();
            }
            if (!isSameActiveChatSession(generationSessionGuard)) {
                unblockGeneration(type);
                return Promise.resolve();
            }
        }
    }

    const isContinue = type == 'continue';

    // Rewrite the generation timer to account for the time passed for all the continuations.
    if (isContinue && chat.length) {
        const prevFinished = lastMessage.gen_finished;
        const prevStarted = lastMessage.gen_started;

        if (prevFinished && prevStarted) {
            const timePassed = Number(prevFinished) - Number(prevStarted);
            generation_started = new Date(Date.now() - timePassed);
            lastMessage.gen_started = generation_started;
        }
    }

    if (!dryRun) {
        deactivateSendButtons();
        await yieldIfNeeded();
        if (!isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            return Promise.resolve();
        }
    }

    let { messageBias, promptBias, isUserPromptBias } = getBiasStrings(textareaText, type);

    //*********************************
    //PRE FORMATING STRING
    //*********************************

    // These generation types should not attach pending files to the chat
    const noAttachTypes = [
        'regenerate',
        'swipe',
        'impersonate',
        'quiet',
        'continue',
    ];
    //for normal messages sent from user..
    if ((textareaText != '' || (hasPendingFileAttachment() && !noAttachTypes.includes(type))) && !automatic_trigger && type !== 'quiet' && !dryRun && !depth) {
        // If user message contains no text other than bias - send as a system message
        if (messageBias && !removeMacros(textareaText)) {
            sendSystemMessage(system_message_types.GENERIC, ' ', { bias: messageBias });
        } else {
            const sentMessage = await sendMessageAsUserAtProviderBarrier(textareaText, messageBias, generationSessionGuard);
            if (!sentMessage || !isSameActiveChatSession(generationSessionGuard)) {
                unblockGeneration(type);
                return Promise.resolve();
            }
        }
    } else if (textareaText == '' && !automatic_trigger && !dryRun && [undefined, 'normal'].includes(type) && main_api == 'openai' && oai_settings.send_if_empty.trim().length > 0 && !depth) {
        // Use send_if_empty if set and the user message is empty. Only when sending messages normally
        const sentMessage = await sendMessageAsUserAtProviderBarrier(oai_settings.send_if_empty.trim(), messageBias, generationSessionGuard);
        if (!sentMessage || !isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            return Promise.resolve();
        }
    }

    const characterFields = getCharacterCardFields();
    const {
        description,
        personality,
        persona,
        scenario,
        charDepthPrompt,
    } = characterFields;

    // Depth prompt (character-specific A/N)
    removeDepthPrompts();
    const groupDepthPrompts = getGroupDepthPrompts(selected_group, Number(this_chid));

    if (selected_group && Array.isArray(groupDepthPrompts) && groupDepthPrompts.length > 0) {
        groupDepthPrompts.forEach((value, index) => {
            const role = getExtensionPromptRoleByName(value.role);
            setExtensionPrompt(inject_ids.DEPTH_PROMPT_INDEX(index), value.text, extension_prompt_types.IN_CHAT, value.depth, extension_settings.note.allowWIScan, role);
        });
    } else {
        const depthPromptText = charDepthPrompt || '';
        const depthPromptDepth = characters[this_chid]?.data?.extensions?.depth_prompt?.depth ?? depth_prompt_depth_default;
        const depthPromptRole = getExtensionPromptRoleByName(characters[this_chid]?.data?.extensions?.depth_prompt?.role ?? depth_prompt_role_default);
        setExtensionPrompt(inject_ids.DEPTH_PROMPT, depthPromptText, extension_prompt_types.IN_CHAT, depthPromptDepth, extension_settings.note.allowWIScan, depthPromptRole);
    }

    // Determine token limit.
    let this_max_context = getMaxPromptTokens();

    // First message in fresh 1-on-1 chat reacts to user/character settings changes
    const firstMessageText = chat.length && !quietToolRequest ? substituteParams(chat[0].mes) : null;
    if (firstMessageText !== null && !dryRun) {
        chat[0].mes = firstMessageText;
    }

    // Collect messages with usable content
    const canPerformToolCalls = !dryRun && ToolManager.canPerformToolCalls(type) && depth < ToolManager.RECURSE_LIMIT;
    const canAdvertiseToolCalls = ToolManager.canAdvertiseToolCalls(type) && depth < ToolManager.RECURSE_LIMIT;
    const stripOldToolCalls = main_api === 'openai'
        && !agentMode
        && oai_settings.function_calling
        && oai_settings.strip_old_tool_calls;
    const useLegacyMcpTools = main_api === 'openai' && !agentMode && canAdvertiseToolCalls;
    const legacyMcpContext = useLegacyMcpTools
        ? inheritedLegacyMcpContext ?? await prepareLegacyMcpGenerationContext(dryRun)
        : inheritedLegacyMcpContext;
    const legacyMcpToolRound = useLegacyMcpTools ? legacyMcpContext.createRound() : null;
    // Re-verify any pinned in-place mutation target (e.g. `continue` / `swipe`) immediately before
    // snapshotting `coreChat` so `continue_mag` and the eventual write target are guaranteed identical.
    const pinnedGenerationTarget = generationSessionGuard?.targetMessage ?? null;
    if (!dryRun && ['continue', 'swipe', 'append', 'appendFinal'].includes(type) && pinnedGenerationTarget) {
        if (!isSameActiveChatSession(generationSessionGuard) || chat.indexOf(pinnedGenerationTarget) !== chat.length - 1) {
            unblockGeneration(type);
            return Promise.resolve();
        }
    }
    const hiddenToolOwners = new Map();
    let coreChat = chat.filter(message => {
        if (main_api === 'openai') {
            if (message.role === 'tool') {
                return hiddenToolOwners.get(message.tool_call_id) !== true;
            }
            if (!message.is_user && Array.isArray(message.tool_calls)) {
                for (const call of message.tool_calls) {
                    hiddenToolOwners.set(call.id, Boolean(message.is_system));
                }
            }
        }
        return !message.is_system
            || (main_api === 'openai' && Object.hasOwn(message.extra ?? {}, 'tool_invocations'));
    });
    if (type === 'swipe') {
        coreChat.pop();
    }
    if (!dryRun && isContinue && (!pinnedGenerationTarget || coreChat.at(-1) !== pinnedGenerationTarget)) {
        unblockGeneration(type);
        return Promise.resolve();
    }

    if (!dryRun) {
        if (!isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            return Promise.resolve();
        }
        const expectedContinueTail = isContinue ? (coreChat.at(-1) ?? null) : null;
        console.debug('Running extension interceptors');
        const aborted = await runGenerationInterceptors(coreChat, this_max_context, type);

        if (aborted
            || !isSameActiveChatSession(generationSessionGuard)
            || (pinnedGenerationTarget && chat.indexOf(pinnedGenerationTarget) < 0)
            || (isContinue && (!expectedContinueTail || coreChat.at(-1) !== expectedContinueTail))) {
            if (aborted) {
                console.debug('Generation aborted by extension interceptors');
            }
            unblockGeneration(type);
            return Promise.resolve();
        }
    } else {
        console.debug('Skipping extension interceptors for dry run');
    }

    const promptReasoning = new PromptReasoning();
    let continue_mag = '';
    if (isContinue && coreChat.length > 0) {
        const tail = coreChat.at(-1);
        const rawMes = String(tail?.mes ?? '');
        const isOtherGroupMember = selected_group && tail?.name !== name2;
        const tailReasoning = isOtherGroupMember
            ? ''
            : getRegexedString(String(tail?.extra?.reasoning ?? ''), regex_placement.REASONING, { isPrompt: true, depth: 0 });
        continue_mag = tail?.role === 'tool'
            ? rawMes
            : promptReasoning.addToMessage(rawMes, tailReasoning, true, tail?.extra?.reasoning_duration);
        if (main_api === 'openai' && oai_settings?.continue_postfix && !continue_mag.endsWith(' ')) {
            continue_mag += oai_settings.continue_postfix;
        }
    }

    if (promptBias && !isUserPromptBias) {
        force_name2 = true;
    }

    if (isImpersonate) {
        force_name2 = false;
    }

    if (main_api !== 'openai') {
        throw new Error(`Unsupported generation API: ${main_api}`);
    }

    let worldInfoString = '';
    let oaiMessages = [];
    let compiledHistoryCount = 0;
    let generate_data;
    let promptAssembly = null;
    let compiledTurnState = null;
    const originalType = type;

    flushWIInjections();
    setFloatingPrompt();
    preparePersonaDescriptionExtensionPrompt();
    if (!dryRun) {
        is_send_press = true;
    }

    await eventSource.emit(event_types.GENERATE_AFTER_COMBINE_PROMPTS, { prompt: '', dryRun });
    if (!dryRun && !isSameActiveChatSession(generationSessionGuard)) {
        unblockGeneration(type);
        return Promise.resolve();
    }

    const extensionPrompts = [];
    for (const [identifier, entry] of Object.entries(extension_prompts)) {
        if (!entry?.value || identifier === inject_ids.QUIET_PROMPT || identifier === inject_ids.STORY_STRING
            || identifier.startsWith('1_wi_') || identifier.startsWith('outlet_')
            || identifier.startsWith('custom_wi_')
            || (typeof entry.filter === 'function' && !await entry.filter())) continue;
        const posNum = Number(entry.position);
        const depthNum = Number(entry.depth);
        const roleNum = Number(entry.role);
        extensionPrompts.push({
            identifier,
            value: String(substituteParams(entry.value) ?? ''),
            position: Number.isFinite(posNum) ? Math.trunc(posNum) : 0,
            depth: Number.isFinite(depthNum) && depthNum >= 0 ? Math.trunc(depthNum) : 0,
            role: Number.isFinite(roleNum) && roleNum >= 0 ? Math.min(255, Math.trunc(roleNum)) : 0,
            scan: Boolean(entry.scan),
        });
    }

    // Flush pending settings, metadata, and chat writes AFTER prompt events/macro substitutions
    // so Rust compilers always read the latest persisted state and fail fast on write errors.
    if (!dryRun) {
        const [settingsSaved] = await Promise.all([
            flushPendingSettingsSave(flushPendingWorldInfoSettings()),
            flushPendingMetadataSave(),
            flushAllPendingChatSaves(),
        ]);
        if (settingsSaved === false) {
            throw new Error('Failed to persist pending settings before native context compilation');
        }
        if (!isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            return;
        }
    }

    const chatApi = window.__TAURITAVERN__?.api?.chat;
    const activeChatRef = generationSessionGuard.chatRef ?? tryGetActiveChatRef();
    const hasPersistedChat = Boolean(activeChatRef && chatApi?.current?.handle);
    const chatRef = hasPersistedChat ? activeChatRef : null;
    const stableChatId = hasPersistedChat
        ? String(await (generationSessionGuard.stableChatIdPromise ?? chatApi.current.handle().stableId()) ?? '')
        : '';
    const useInlineMessages = !chatRef;
    const inlineMessages = useInlineMessages
        ? coreChat.map(item => (item === chat[0] && firstMessageText !== null ? { ...item, mes: firstMessageText } : item))
        : null;
    const inlineHeaderMeta = useInlineMessages ? persistedChatMetadata() : null;

    if (!dryRun) {
        const finalSettingsSaved = await flushPendingSettingsSave(flushPendingWorldInfoSettings());
        if (finalSettingsSaved === false) {
            throw new Error('Failed to persist pending settings before native context compilation');
        }
        if (!isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            return;
        }
    }

    const preCompileMutationEpoch = chatStateMutationEpoch;
    const preCompileVariablesJson = safeSnapshotVariablesJson();
    const preCompileGlobalEpoch = globalVariablesMutationEpoch;
    const preCompileGlobalVarsSnapshot = snapshotGlobalVariablesObject();
    const activeGroupObj = selected_group ? groups.find(g => g.id === selected_group) : null;
    const resolvedTurnSpeaker = resolveFrozenTurnSpeakerAndPreset(chatRef, null, this_chid);
    const frozenActiveCharacterId = frozenTurnSpeaker.activeCharacterId ?? resolvedTurnSpeaker.activeCharacterId;
    const frozenActiveCharacterName = frozenTurnSpeaker.activeCharacterName ?? resolvedTurnSpeaker.activeCharacterName;
    const frozenPresetName = frozenTurnSpeaker.presetName ?? resolvedTurnSpeaker.presetName;
    const activeCharacterName = selected_group ? frozenActiveCharacterName : null;
    const activeCharacterId = frozenActiveCharacterId;
    const activeGroupGenerationMode = activeGroupObj ? Number(activeGroupObj.generation_mode ?? group_generation_mode.SWAP) : null;
    const activeGroupMembers = activeGroupObj && Array.isArray(activeGroupObj.members)
        ? activeGroupObj.members.filter(m =>
            activeGroupGenerationMode === group_generation_mode.APPEND_DISABLED
            || !(activeGroupObj.disabled_members || []).includes(m))
        : [];
    const groupMemberNames = activeGroupMembers
        .map(avatar => characters.find(c => c.avatar === avatar)?.name)
        .filter(Boolean);
    const groupMemberCharacterIds = activeGroupMembers
        .map(avatar => resolveCharacterDirectoryId(avatar) || avatar)
        .filter(Boolean);

    const authoritativeGlobalWorldBooks = await syncAuthoritativeGlobalWorldbooks();
    if (!dryRun && !isSameActiveChatSession(generationSessionGuard)) {
        unblockGeneration(type);
        return;
    }

    const forcedWorldInfoSnapshot = !skipWIAN ? snapshotForcedWorldInfoRefs() : null;
    const forcedWorldInfoRefs = forcedWorldInfoSnapshot ? forcedWorldInfoSnapshot.refs : [];
    const normalizedPromptBias = promptBias && promptBias.trim().length ? promptBias : null;

    let committedCompileStateSynced = false;
    const isSupersededForegroundTurn = () => isForegroundTurnSuperseded(foregroundTurnToken);
    const isAbortedForegroundTurn = () => type !== 'quiet' && generationAbortSignal.aborted;
    const shouldStopForegroundTurn = () => isAbortedForegroundTurn() || isSupersededForegroundTurn();
    const unblockIfCurrentTurn = () => {
        if (!isSupersededForegroundTurn()) {
            unblockGeneration(type);
        }
    };

    /**
     * Reconciles committed Rust compile state, WorldInfo events, and turn state after native compilation.
     * @param {Record<string, any>} compiled
     * @returns {Promise<boolean>} False when the active chat session changed or foreground generation was aborted/superseded mid-flight.
     */
    async function reconcileCompiledContext(compiled) {
        const sameSession = syncCommittedCompiledContextState(compiled);
        if (!dryRun && (!sameSession || shouldStopForegroundTurn())) {
            unblockIfCurrentTurn();
            return false;
        }
        const entries = compiled.worldInfoActivation || [];
        worldInfoString = entries.map(entry => entry.content).join('\n');
        await eventSource.emit(event_types.WORLDINFO_SCAN_DONE, {
            trigger: type || 'normal', isDryRun: dryRun, isFinal: true,
            activated: { entries, text: worldInfoString },
        });
        if (!dryRun && (!isSameActiveChatSession(generationSessionGuard) || shouldStopForegroundTurn())) {
            unblockIfCurrentTurn();
            return false;
        }
        if (!dryRun && entries.length) {
            await eventSource.emit(event_types.WORLD_INFO_ACTIVATED, entries);
        }
        if (!dryRun && (!isSameActiveChatSession(generationSessionGuard) || shouldStopForegroundTurn())) {
            unblockIfCurrentTurn();
            return false;
        }
        if (!dryRun && chatRef) {
            compiledTurnState = {
                turnId: ++nativeGenerationTurnSeq,
                chatRef,
                stableChatId: String(stableChatId),
                generationType: type || 'normal',
                sessionEpoch: generationSessionGuard.sessionEpoch,
                effectiveStateId: compiled.effectiveStateId ? String(compiled.effectiveStateId) : '',
                activeCharacterId: frozenActiveCharacterId,
                activeCharacterName: frozenActiveCharacterName,
                presetName: frozenPresetName,
                consumed: false,
            };
        }
        return true;
    }

    /**
     * Projects state already committed by non-preview `compile_chat_context` in Rust
     * (forced WorldInfo ack, global variables/settings revision, and session-guarded
     * chat revision/variables/state-id/timed-WI projections). Safe to run even when
     * foreground generation was aborted mid-compile without clobbering a switched chat
     * or newer local state.
     * @param {Record<string, any>} compiled
     * @returns {boolean} True when the captured chat session is still active.
     */
    function syncCommittedCompiledContextState(compiled) {
        const sameSession = isSameActiveChatSession(generationSessionGuard);
        if (dryRun || committedCompileStateSynced) {
            return sameSession;
        }
        committedCompileStateSynced = true;
        if (!dryRun && !skipWIAN && forcedWorldInfoSnapshot) {
            acknowledgeForcedWorldInfoRefs(forcedWorldInfoSnapshot);
        }
        if (!dryRun && (compiled?.settingsRevisionTransition || compiled?.nextGlobalVariables != null)) {
            reconcileNativeGlobalVariablesWrite({
                preIpcGlobalEpoch: preCompileGlobalEpoch,
                preIpcGlobalVars: preCompileGlobalVarsSnapshot,
                nextGlobalVariables: compiled.nextGlobalVariables,
                settingsRevisionTransition: compiled.settingsRevisionTransition,
            });
        }
        if (!sameSession) {
            return false;
        }
        if (chatRef && compiled?.chatRevision != null) {
            advanceActiveChatRevision(chatRef, compiled.chatRevision);
        }
        const compileVarsStillFresh = chatStateMutationEpoch === preCompileMutationEpoch
            && (preCompileVariablesJson === null || safeSnapshotVariablesJson() === preCompileVariablesJson);
        if (compiled?.stateChanged && compileVarsStillFresh && !isSupersededForegroundTurn()) {
            if (compiled.nextVariables !== undefined) {
                chat_metadata.variables = structuredClone(compiled.nextVariables);
            }
            setProjectedChatStateId(chat_metadata, compiled.effectiveStateId);
            projectTimedWorldInfoToMetadata(chat_metadata, compiled.nextSceneWorkingSet?.timedWorldInfo);
            bumpChatStateMutationEpoch();
        }
        return true;
    }

    const presetToolDefinitions = getEnabledPresetToolDefinitions(oai_settings, type || 'normal');
    let toolData = await createToolData({
        type: type || 'normal',
        settings: oai_settings,
        agentMode: false,
        allowToolCalls: canAdvertiseToolCalls,
        quietToolRequest,
        legacyMcpToolRound,
        toolDefinitions: presetToolDefinitions,
    });
    const toolTokenOverhead = Array.isArray(toolData?.tools) && toolData.tools.length > 0
        ? await getTokenCountAsync(JSON.stringify(toolData.tools))
        : 0;
    const normalizedQuietImage = typeof quietImage === 'string' && quietImage.trim()
        ? quietImage.trim()
        : null;
    const chatMetadataOverrides = (chat_metadata?.system_prompt != null || chat_metadata?.scenario != null || chat_metadata?.mes_example != null)
        ? {
            systemPrompt: typeof chat_metadata.system_prompt === 'string' ? chat_metadata.system_prompt : null,
            scenario: typeof chat_metadata.scenario === 'string' ? chat_metadata.scenario : null,
            mesExample: typeof chat_metadata.mes_example === 'string' ? chat_metadata.mes_example : null,
        }
        : null;

    const toOptionalInteger = (raw, minValue) => {
        if (raw === null || raw === undefined || typeof raw === 'boolean') return null;
        if (typeof raw === 'string' && raw.trim() === '') return null;
        const num = Number(raw);
        if (!Number.isFinite(num) || num < minValue) return null;
        return Math.trunc(num);
    };

    const compileIndicator = startContextCompileIndicator({
        dryRun,
        type,
        quietToolRequest,
        abortSignals: [turnAbortController?.signal, signal],
        canShow: () => !generationAbortSignal.aborted
            && !isSupersededForegroundTurn()
            && isSameActiveChatSession(generationSessionGuard)
            && document.body.dataset.generating === 'true',
    });
    let compiled;
    try {
        compiled = await invoke('compile_chat_context', {
            dto: {
                chatRef,
                stableChatId,
                generationType: type || 'normal',
                userName: name1,
                presetName: frozenPresetName,
                maxContext: toOptionalInteger(getMaxContextTokens(), 1),
                maxResponseTokens: toOptionalInteger(getMaxResponseTokens(), 1),
                personaDescription: power_user.persona_description_position === persona_description_positions.IN_PROMPT ? power_user.persona_description || '' : '',
                extraWorldBooks: authoritativeGlobalWorldBooks,
                extensionPrompts,
                includeWorldInfo: !skipWIAN,
                upToMessageCount: type === 'swipe' ? Math.max(0, chat.length - 1) : null,
                readOnlyPreview: dryRun,
                evaluateEjs: !isPromptTemplateDelegatedToThirdParty(),
                characterId: activeCharacterId,
                activeCharacterName,
                groupMemberNames,
                groupGenerationMode: activeGroupGenerationMode,
                groupJoinPrefix: activeGroupObj?.generation_mode_join_prefix ?? null,
                groupJoinSuffix: activeGroupObj?.generation_mode_join_suffix ?? null,
                groupMemberCharacterIds,
                groupNudgePrompt: selected_group && oai_settings?.group_nudge_prompt ? substituteParams(oai_settings.group_nudge_prompt) : null,
                continueMode: type === 'continue',
                continuePrefill: Boolean(oai_settings?.continue_prefill),
                quietPrompt: type === 'quiet' ? (quiet_prompt || null) : null,
                quietImage: normalizedQuietImage,
                impersonatePrompt: type === 'impersonate' && oai_settings?.impersonation_prompt ? substituteParams(oai_settings.impersonation_prompt) : null,
                inlineMessages,
                inlineHeaderMeta,
                toolTokenOverhead,
                stripOldToolCalls: Boolean(stripOldToolCalls),
                literalTailPrompt: quietToolRequest?.prompt ?? null,
                promptBias: normalizedPromptBias,
                promptBiasIsUser: Boolean(isUserPromptBias),
                forcedWorldInfoRefs,
                chatMetadataOverrides,
                namesBehavior: typeof oai_settings?.names_behavior === 'number' ? oai_settings.names_behavior : null,
                acceptsImages: isImageInliningSupported(oai_settings),
                reasoningPrefix: power_user.reasoning?.prefix ?? null,
                reasoningSuffix: power_user.reasoning?.suffix ?? null,
                reasoningSeparator: power_user.reasoning?.separator ?? null,
                reasoningAddToPrompts: typeof power_user.reasoning?.add_to_prompts === 'boolean' ? power_user.reasoning.add_to_prompts : null,
                reasoningMaxAdditions: toOptionalInteger(power_user.reasoning?.max_additions, 0),
            },
        });
    } finally {
        compileIndicator.dispose();
    }

    const sameSessionAfterCompile = !dryRun
        ? syncCommittedCompiledContextState(compiled)
        : true;
    if (!dryRun && (!sameSessionAfterCompile || shouldStopForegroundTurn())) {
        unblockIfCurrentTurn();
        return;
    }

    if (Array.isArray(compiled?.presetToolDefinitions) && compiled.presetToolDefinitions.length > 0) {
        const compiledJson = JSON.stringify(compiled.presetToolDefinitions);
        if (compiledJson !== JSON.stringify(presetToolDefinitions)) {
            toolData = await createToolData({
                type: type || 'normal',
                settings: oai_settings,
                agentMode: false,
                allowToolCalls: canAdvertiseToolCalls,
                quietToolRequest,
                legacyMcpToolRound,
                toolDefinitions: compiled.presetToolDefinitions,
            });
        }
    }

    if (!await reconcileCompiledContext(compiled)) {
        return;
    }

    syncPromptManagerFromProvenance(compiled, { render: !dryRun });

    const promptReady = { chat: compiled.messages, dryRun };
    await eventSource.emit(event_types.CHAT_COMPLETION_PROMPT_READY, promptReady);
    if (!dryRun && !isSameActiveChatSession(generationSessionGuard)) {
        unblockGeneration(type);
        return;
    }
    oaiMessages = Array.isArray(promptReady.chat) ? promptReady.chat : [];
    generate_data = {
        prompt: promptReady.chat,
        toolData,
        _tauritavern_context: {
            _tauritavern_stable_chat_id: stableChatId,
            _tauritavern_cache_scope: compiled.cacheScope,
            _tauritavern_cache_static_prefix_end: compiled.staticPrefixEndIndex,
            _tauritavern_cache_history_end: compiled.historyEndIndex,
            _tauritavern_provenance: compiled.provenance,
        },
    };
    promptAssembly = {
        provenance: compiled.provenance ?? null,
        tools: (toolData?.tools ?? []).map(tool => {
            const name = tool?.function?.name;
            const server = legacyMcpToolRound?.serverDisplayName?.(name);
            return server ? { name, type: 'mcp', server } : { name, type: 'function' };
        }),
        mcpDiagnostics: legacyMcpToolRound ? (legacyMcpContext?.diagnostics ?? []) : [],
        error: null,
    };
    const hasProvenancePieces = Array.isArray(compiled.provenance?.pieces) && compiled.provenance.pieces.length > 0;
    compiledHistoryCount = hasProvenancePieces
        ? new Set(
            compiled.provenance.pieces
                .filter(piece => piece?.sourceKind === 'chat' && typeof piece.messageIndex === 'number')
                .map(piece => piece.messageIndex),
        ).size
        : Math.max(0, (compiled.historyEndIndex ?? 0) - (compiled.staticPrefixEndIndex ?? 0));
    if (!dryRun) {
        setInContextMessages(compiledHistoryCount, type);
    }

    await eventSource.emit(event_types.GENERATE_AFTER_DATA, generate_data, dryRun);

    if (dryRun) {
        return { generateData: generate_data, promptAssembly };
    }

    if (!isSameActiveChatSession(generationSessionGuard)) {
        unblockGeneration(type);
        return;
    }

    /**
     * Saves itemized prompt bits and calls streaming or non-streaming generation API.
     * @returns {Promise<void|*|Awaited<*>|String|{fromStream}|string|undefined|Object>}
     * @throws {Error|object} Error with message text or response JSON
     */
    async function finishGenerating() {
        if (!isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            return;
        }
        if (power_user.console_log_prompts) {
            console.log(generate_data.prompt);
        }

        console.debug('rungenerate calling API');

        showStopButton();

        //set array object for prompt token itemization of this message
        let additionalPromptStuff = {
            rawPrompt: generate_data.prompt || generate_data.input,
            mesId: getNextMessageId(type),
            allAnchors: '',
            chatInjects: '',
            summarizeString: (extension_prompts['1_memory']?.value || ''),
            authorsNoteString: (extension_prompts['2_floating_prompt']?.value || ''),
            smartContextString: (extension_prompts.chromadb?.value || ''),
            chatVectorsString: (extension_prompts['3_vectors']?.value || ''),
            dataBankVectorsString: (extension_prompts['4_vectors_data_bank']?.value || ''),
            worldInfoString: worldInfoString,
            storyString: '',
            beforeScenarioAnchor: '',
            afterScenarioAnchor: '',
            examplesString: '',
            mesSendString: '',
            generatedPromptCache: '',
            promptBias: promptBias,
            finalPrompt: '',
            charDescription: description,
            charPersonality: personality,
            scenarioText: scenario,
            this_max_context: this_max_context,
            padding: power_user.token_padding,
            main_api: main_api,
            instruction: '',
            userPersona: (power_user.persona_description_position == persona_description_positions.IN_PROMPT ? (persona || '') : ''),
            tokenizer: getFriendlyTokenizerName(main_api).tokenizerName || '',
            presetName: getPresetManager()?.getSelectedPresetName() || '',
            messagesCount: oaiMessages.length,
            examplesCount: 0,
        };

        upsertItemizedPromptRecord(additionalPromptStuff);

        if (isStreamingEnabled() && type !== 'quiet') {
            continue_mag = promptReasoning.removePrefix(continue_mag);
            const currentProcessor = new StreamingProcessor(type, force_name2, generation_started, continue_mag, promptReasoning, compiledTurnState, turnSessionGuard);
            streamingProcessor = currentProcessor;
            if (isContinue) {
                // Save reply does add cycle text to the prompt, so it's not needed here
                currentProcessor.firstMessageText = '';
            }

            currentProcessor.generator = await sendStreamingRequest(type, generate_data, { jsonSchema, allowToolCalls: canAdvertiseToolCalls, legacyMcpToolRound, showErrors: false })
                .catch(showApiError);
            if (!isSameActiveChatSession(generationSessionGuard)) {
                currentProcessor.abortedBySessionChange = true;
                currentProcessor.isStopped = true;
                currentProcessor.abortController.abort();
                if (streamingProcessor === currentProcessor) streamingProcessor = null;
                unblockGeneration(type);
                return;
            }

            hideSwipeButtons();
            let getMessage = await currentProcessor.generate()
                .catch(error => showApiError(error, currentProcessor));
            if (currentProcessor.abortedBySessionChange || !isSameActiveChatSession(generationSessionGuard)) {
                if (streamingProcessor === currentProcessor) streamingProcessor = null;
                unblockGeneration(type);
                return;
            }
            let messageChunk = cleanUpMessage({
                getMessage: getMessage,
                isImpersonate: isImpersonate,
                isContinue: isContinue,
                displayIncompleteSentences: false,
            });

            if (isContinue) {
                getMessage = continue_mag + getMessage;
            }

            const isStreamFinished = !currentProcessor.isStopped && currentProcessor.isFinished;
            const isStreamWithToolCalls = Array.isArray(currentProcessor.toolCalls) && currentProcessor.toolCalls.length;
            if (canPerformToolCalls && isStreamFinished && isStreamWithToolCalls) {
                const hasToolCalls = ToolManager.hasToolCalls(currentProcessor.toolCalls);
                const toolTurnOwner = chat[currentProcessor.messageId];
                const reasoningContent = currentProcessor?.reasoningHandler?.reasoning || null;
                if (hasToolCalls) {
                    const finalizedTools = await currentProcessor.finalizeIntermediaryMessage(currentProcessor.messageId, getMessage, { unlockUI: false, hasToolCalls });
                    if (!finalizedTools || currentProcessor.abortedBySessionChange || !isSameActiveChatSession(generationSessionGuard)) {
                        if (streamingProcessor === currentProcessor) streamingProcessor = null;
                        unblockGeneration(type);
                        return;
                    }
                }
                let invocationResult;
                try {
                    invocationResult = await ToolManager.invokeFunctionTools(currentProcessor.toolCalls, {
                        reasoningText: reasoningContent,
                        onCallsReady: calls => showPendingToolCalls(toolTurnOwner, calls),
                        onInvocationComplete: invocation => completePendingToolCall(toolTurnOwner, invocation),
                        toolResolver: legacyMcpToolRound ? name => legacyMcpToolRound.resolveTool(name) : null,
                        signal: abortController.signal,
                    });
                } catch (error) {
                    handleToolInvocationError(toolTurnOwner, error);
                    throw error;
                }
                const shouldStopGeneration = !invocationResult.invocations.length || invocationResult.stealthCalls.length;
                if (hasToolCalls) {
                    if (shouldStopGeneration) {
                        clearPendingToolCalls(toolTurnOwner);
                        if (Array.isArray(invocationResult.errors) && invocationResult.errors.length) {
                            ToolManager.showToolCallError(invocationResult.errors);
                        }
                        unblockGeneration(type);
                        if (streamingProcessor === currentProcessor) streamingProcessor = null;
                        return;
                    }

                    if (streamingProcessor === currentProcessor) streamingProcessor = null;
                    depth = depth + 1;
                    try {
                        await ToolManager.saveFunctionToolTurn(invocationResult.invocations, toolTurnOwner, reasoningContent);
                    } finally {
                        clearPendingToolCalls(toolTurnOwner);
                    }
                    if (abortController.signal.aborted || !isSameActiveChatSession(generationSessionGuard)) {
                        unblockGeneration(type);
                        return;
                    }
                    return Generate('normal', { automatic_trigger, force_name2, quiet_prompt, quietToLoud, skipWIAN, force_chid, signal, quietImage, quietName, depth, [LEGACY_MCP_GENERATION_CONTEXT]: legacyMcpContext }, dryRun);
                }
            }

            if (isStreamFinished) {
                await currentProcessor.onFinishStreaming(currentProcessor.messageId, getMessage);
                const streamTarget = currentProcessor.targetMessage;
                const canAutoContinue = !currentProcessor.abortedBySessionChange
                    && !currentProcessor.isStopped
                    && !currentProcessor.abortController.signal.aborted
                    && isSameActiveChatSession(generationSessionGuard)
                    && (isImpersonate || (streamTarget != null && chat.indexOf(streamTarget) === chat.length - 1));
                if (streamingProcessor === currentProcessor) streamingProcessor = null;
                if (canAutoContinue) {
                    triggerAutoContinue(messageChunk, isImpersonate);
                }
                return Object.defineProperties(new String(getMessage), {
                    'messageChunk': { value: messageChunk },
                    'fromStream': { value: true },
                    'targetMessage': { value: streamTarget ?? null },
                });
            }
        } else {
            return await sendGenerationRequest(type, generate_data, { jsonSchema, allowToolCalls: canAdvertiseToolCalls, legacyMcpToolRound, showErrors: false })
                .catch(showApiError);
        }
    }

    return finishGenerating().then(onSuccess, onError);

    /** Shows an API error as the reply; the generation still rejects, as in SillyTavern. */
    async function showApiError(error, startedReply = null) {
        if (error instanceof GenerationError) {
            const { message, code, category } = error;
            const apiError = {
                message,
                ...(code ? { code } : {}),
                ...(category ? { category } : {}),
            };
            if (isImpersonate || type === 'quiet') {
                if (type === 'quiet' || isSameActiveChatSession(generationSessionGuard)) {
                    toastr.error(message, t`API Error`, { preventDuplicates: true });
                }
            } else if (startedReply) {
                if (!startedReply.abortedBySessionChange && isSameActiveChatSession(generationSessionGuard)) {
                    await startedReply.onApiError(apiError);
                }
            } else if (isSameActiveChatSession(generationSessionGuard)) {
                const continueBase = isContinue ? ((turnSessionGuard?.targetMessage ?? chat.at(-1))?.mes ?? '') : '';
                const replyRes = await saveReply({
                    type: isContinue ? 'appendFinal' : type,
                    getMessage: appendApiError(continueBase, apiError),
                    apiError,
                    compiledTurnState,
                    generationSessionGuard: turnSessionGuard,
                    abortSignal: generationAbortSignal,
                });
                if (!replyRes?.abortedBySessionChange && isSameActiveChatSession(generationSessionGuard)) {
                    await saveChatConditional(CHAT_COMMIT_REASON.GENERATION_CHECKPOINT);
                }
            }
        }
        throw error;
    }

    /**
     * Handles the successful response from the generation API.
     * @param data
     * @returns {Promise<String|{fromStream}|*|string|string|void|Awaited<*>|undefined>}
     * @throws {Error} Throws an error if the response data contains an error message
     */
    async function onSuccess(data) {
        if (!data) return;

        if (data?.fromStream) {
            return data;
        }

        if (!dryRun && type !== 'quiet' && !isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            streamingProcessor = null;
            return;
        }

        let messageChunk = '';
        /** @type {ChatMessage|null} */
        let toolTurnOwner = null;

        if (quietToolRequest) {
            return await quietToolRequest.onResponse(data, abortController.signal);
        }

        if (jsonSchema) {
            unblockGeneration(type);
            return extractJsonFromData(data, {
                ...data.requestContext,
                returnInvalidJson: jsonSchema.returnInvalid ?? false,
            });
        }

        //const getData = await response.json();
        const requestContext = data.requestContext;
        let getMessage = extractMessageFromData(data, requestContext?.mainApi);
        let title = extractTitleFromData(data);
        let reasoning = extractReasoningFromData(data, requestContext);
        const toolReasoning = extractReasoningFromData(data, {
            ...requestContext,
            ignoreShowThoughts: true,
        });
        let imageUrls = extractImagesFromData(data, requestContext);
        const reasoningSignature = extractReasoningSignatureFromData(data, requestContext);
        const native = data?.choices?.[0]?.message?.native ?? null;
        const promptCache = getPromptCacheUsage({ ...data?.timings, ...data?.usage });
        const hasToolCalls = canPerformToolCalls && ToolManager.hasToolCalls(data);
        const providerReplay = requestContext ? { ...requestContext, text: getMessage } : null;

        const swipes = extractMultiSwipes(data, type);

        messageChunk = cleanUpMessage({
            getMessage: getMessage,
            isImpersonate: isImpersonate,
            isContinue: isContinue,
            displayIncompleteSentences: false,
        });


        reasoning = getRegexedString(reasoning, regex_placement.REASONING);

        if (power_user.trim_spaces) {
            reasoning = reasoning.trim();
        }

        if (isContinue) {
            continue_mag = promptReasoning.removePrefix(continue_mag);
            getMessage = continue_mag + getMessage;
        }

        //Formating
        const displayIncomplete = type === 'quiet' && !quietToLoud;
        getMessage = cleanUpMessage({
            getMessage: getMessage,
            isImpersonate: isImpersonate,
            isContinue: isContinue,
            displayIncompleteSentences: displayIncomplete,
        });

        let persistedCheckpoint = false;
        let abortedBySessionChange = false;
        let savedTargetMessage = null;
        let appendedNewMessage = false;
        let saveSeqBeforeReply = -1;
        let chatLengthAfterReply = -1;
        if (isImpersonate) {
            $('#send_textarea').val(getMessage)[0].dispatchEvent(new Event('input', { bubbles: true }));
            await eventSource.emit(event_types.IMPERSONATE_READY, getMessage);
        } else if (type == 'quiet') {
            unblockGeneration(type);
            return getMessage;
        } else {
            // Without streaming we'll be having a full message on continuation. Treat it as a last chunk.
            if (originalType !== 'continue') {
                ({ type, getMessage, persistedCheckpoint = false, abortedBySessionChange = false, targetMessage: savedTargetMessage = null, appendedNewMessage = false, saveSeqBeforeReply = -1, chatLengthAfterReply = -1 } = await saveReply({ type, getMessage, title, swipes, reasoning, imageUrls, reasoningSignature, native, providerReplay, promptCache, hasToolCalls, compiledTurnState, generationSessionGuard: turnSessionGuard, abortSignal: generationAbortSignal }));
            } else {
                ({ type, getMessage, persistedCheckpoint = false, abortedBySessionChange = false, targetMessage: savedTargetMessage = null, appendedNewMessage = false, saveSeqBeforeReply = -1, chatLengthAfterReply = -1 } = await saveReply({ type: 'appendFinal', getMessage, title, swipes, reasoning: promptReasoning.formatContinuation(reasoning), imageUrls, reasoningSignature, native, providerReplay, promptCache, hasToolCalls, compiledTurnState, generationSessionGuard: turnSessionGuard, abortSignal: generationAbortSignal }));
            }
            if (abortedBySessionChange || !isSameActiveChatSession(generationSessionGuard)) {
                unblockGeneration(type);
                streamingProcessor = null;
                return;
            }
            toolTurnOwner = (savedTargetMessage && chat.includes(savedTargetMessage))
                ? savedTargetMessage
                : (chat.at(-1) ?? null);

            // This relies on `saveReply` having been called to add the message to the chat, so it must be last.
            parseAndSaveLogprobs(data, continue_mag);
        }

        if (canPerformToolCalls) {
            let invocationResult;
            try {
                invocationResult = await ToolManager.invokeFunctionTools(data, {
                    reasoningText: reasoning,
                    onCallsReady: calls => showPendingToolCalls(toolTurnOwner, calls),
                    onInvocationComplete: invocation => completePendingToolCall(toolTurnOwner, invocation),
                    toolResolver: legacyMcpToolRound ? name => legacyMcpToolRound.resolveTool(name) : null,
                    signal: abortController.signal,
                });
            } catch (error) {
                handleToolInvocationError(toolTurnOwner, error);
                throw error;
            }
            const shouldStopGeneration = !invocationResult.invocations.length || invocationResult.stealthCalls.length;
            if (hasToolCalls) {
                if (shouldStopGeneration) {
                    clearPendingToolCalls(toolTurnOwner);
                    if (Array.isArray(invocationResult.errors) && invocationResult.errors.length) {
                        ToolManager.showToolCallError(invocationResult.errors);
                    }
                    unblockGeneration(type);
                    return;
                }

                depth = depth + 1;
                try {
                    await ToolManager.saveFunctionToolTurn(invocationResult.invocations, toolTurnOwner, toolReasoning);
                } finally {
                    clearPendingToolCalls(toolTurnOwner);
                }
                if (abortController.signal.aborted || !isSameActiveChatSession(generationSessionGuard)) {
                    unblockGeneration(type);
                    return;
                }
                return Generate('normal', { automatic_trigger, force_name2, quiet_prompt, quietToLoud, skipWIAN, force_chid, signal, quietImage, quietName, depth, [LEGACY_MCP_GENERATION_CONTEXT]: legacyMcpContext }, dryRun);
            }
        }

        if (type !== 'quiet') {
            playMessageSound();
        }

        const isAborted = abortController && abortController.signal.aborted;
        if (!isAborted && power_user.auto_swipe && generatedTextFiltered(getMessage)) {
            if (!isSameActiveChatSession(generationSessionGuard)) {
                unblockGeneration(type);
                return;
            }
            const autoSwipeIdx = savedTargetMessage ? chat.indexOf(savedTargetMessage) : -1;
            if (autoSwipeIdx >= 0 && autoSwipeIdx === chat.length - 1) {
                is_send_press = false;
                return await swipe(null, SWIPE_DIRECTION.RIGHT, {
                    source: SWIPE_SOURCE.AUTO_SWIPE,
                    repeated: true,
                    forceMesId: autoSwipeIdx,
                    sessionGuard: generationSessionGuard,
                });
            }
        }

        if (!isSameActiveChatSession(generationSessionGuard)) {
            unblockGeneration(type);
            streamingProcessor = null;
            return;
        }
        console.debug('Chat save called by /Generate');
        if (!persistedCheckpoint || isImpersonate) {
            const genCommitReason = isImpersonate
                ? CHAT_COMMIT_REASON.MUTATION
                : CHAT_COMMIT_REASON.GENERATION_CHECKPOINT;
            const canUseGranularReplySave = !isImpersonate
                && !persistedCheckpoint
                && Boolean(savedTargetMessage)
                && chat.length === chatLengthAfterReply
                && completedChatSaveSeq === saveSeqBeforeReply;
            const savedTargetIdx = canUseGranularReplySave ? chat.indexOf(savedTargetMessage) : -1;
            if (canUseGranularReplySave && appendedNewMessage && savedTargetIdx === chat.length - 1) {
                await saveChatMessageAppend(savedTargetMessage, genCommitReason);
            } else if (canUseGranularReplySave && !appendedNewMessage && savedTargetIdx >= 0) {
                await saveChatMessageUpdate(savedTargetIdx, genCommitReason);
            } else {
                await saveChatConditional(genCommitReason);
            }
        }
        unblockGeneration(type);
        streamingProcessor = null;

        const abortedAfterSave = Boolean(abortController && abortController.signal.aborted);
        if (type !== 'quiet'
            && !abortedAfterSave
            && isSameActiveChatSession(generationSessionGuard)
            && (isImpersonate || (savedTargetMessage != null && chat.indexOf(savedTargetMessage) === chat.length - 1))) {
            triggerAutoContinue(messageChunk, isImpersonate);
        }

        // Don't break the API chain that expects a single string in return
        return Object.defineProperties(new String(getMessage), {
            messageChunk: { value: messageChunk },
            targetMessage: { value: savedTargetMessage ?? null },
        });
    }

    /**
     * Exception handler for finishGenerating
     * @param {Error|object} exception Error or response JSON
     * @throws {Error|object} Re-throws the exception
     */
    function onError(exception) {
        if (typeof exception?.error?.message === 'string') {
            toastr.error(exception.error.message, t`Text generation error`, { timeOut: 10000, extendedTimeOut: 20000 });
        }

        unblockGeneration(type);
        console.log(exception);
        streamingProcessor = null;
        throw exception;
    }
}
//MARK: Generate() ends

export async function resumeAgentRunInChat({ runId, generationType, checkpoint, revisionGuidance, abortController: commandAbortController }) {
    if (is_send_press || is_group_generating || hasActiveAgentRun()) {
        throw new Error('agent.resume_generation_active: wait for the current generation to finish');
    }
    if (this_edit_mes_id === chat.length - 1) {
        throw new Error('agent.resume_message_editing: finish editing the message before continuing');
    }
    setSendButtonState(true);
    await enterGeneration(false);
    try {
        generation_started = new Date();
        deactivateSendButtons();
        await eventSource.emit(event_types.GENERATION_STARTED, generationType, { agentResume: true, runId }, false);
        return await resumeAndWaitForAgentRun({ runId, checkpoint, revisionGuidance }, commandAbortController);
    } finally {
        unblockGeneration(generationType);
        await exitGeneration();
    }
}

export async function reviseLegacyOutputInChat(guidance, commandAbortController) {
    if (commandAbortController?.signal.aborted) return;
    if (is_send_press || is_group_generating || hasActiveAgentRun()) {
        throw new Error('output_revision.generation_active: wait for the current generation to finish');
    }
    if (main_api !== 'openai' || !ToolManager.supportsToolCalling()) {
        throw new Error('output_revision.tools_required: select a Chat Completion model with tool calling');
    }
    if (online_status === 'no_connection') {
        throw new Error('output_revision.connection_required: connect to a Chat Completion API before revising the reply');
    }
    if (this_edit_mes_id === chat.length - 1) {
        throw new Error('output_revision.message_editing: finish editing the message before revising it');
    }
    const message = chat.at(-1);
    const { mes: originalText, swipe_id: swipeId } = message;
    const controller = new AbortController();
    abortController = controller;
    const cancel = () => stopGeneration();
    commandAbortController?.addEventListener('abort', cancel);
    setSendButtonState(true);
    try {
        await Generate('quiet', {
            signal: controller.signal,
            quietToolRequest: {
                ...buildOutputRevisionRequest(originalText, guidance),
                async onResponse(data, signal) {
                    signal.throwIfAborted();
                    const text = applyOutputPatches(originalText, ToolManager.getToolCallsFromData(data));
                    const messageId = chat.length - 1;
                    if (chat.at(-1) !== message || message.swipe_id !== swipeId
                        || message.mes !== originalText || this_edit_mes_id === messageId) {
                        throw new Error('output_revision.message_changed: the reply changed while the revision was being generated');
                    }
                    if (text === originalText) return;
                    setMessageText(messageId, text);
                    await eventSource.emit(event_types.MESSAGE_EDITED, messageId);
                    updateMessageBlock(messageId, message);
                    await finalizeMessageContent(messageId, event_types.MESSAGE_UPDATED);
                    await saveChatConditional();
                },
            },
        });
    } finally {
        commandAbortController?.removeEventListener('abort', cancel);
        unblockGeneration('quiet');
    }
}

/** Internal first-party boundary: navigation during the read cancels only the old action. */
export async function hydrateChatMessageSwipes(messageId) {
    const message = chat[messageId];
    if (!message) return false;
    if (message.tt_swipe_cold) {
        try {
            await hydrateMessageSwipes(message);
        } catch (error) {
            if (chat[messageId] !== message) return false;
            toastr.error(t`Could not load this message's swipes.`, t`Swipe Load Failed`);
            throw error;
        }
    }
    return chat[messageId] === message;
}

/**
 * Best-effort resolution of the active persisted chat identity.
 * Returns `null` for temporary / characterless chats (e.g. temporary Assistant chat) without throwing.
 */
function tryGetActiveChatRef() {
    if (!selected_group && (this_chid === undefined || !characters[this_chid]?.chat)) {
        return null;
    }
    try {
        return getActiveChatSnapshot().ref;
    } catch {
        return null;
    }
}

function captureActiveChatStableTarget() {
    const chatApi = window.__TAURITAVERN__?.api?.chat;
    const chatRef = tryGetActiveChatRef();
    if (!chatRef || !chatApi?.current?.handle) {
        return { chatRef, stableChatIdPromise: Promise.resolve(null) };
    }
    const handle = chatApi.current.handle();
    const stableChatIdPromise = typeof handle?.stableId === 'function'
        ? Promise.resolve(handle.stableId()).catch(() => null)
        : Promise.resolve(null);
    return { chatRef, stableChatIdPromise };
}

function captureChatSessionGuard(targetMessage = null) {
    const target = captureActiveChatStableTarget();
    return {
        sessionEpoch: activeChatSessionEpoch,
        stateMutationEpoch: chatStateMutationEpoch,
        chatRef: target.chatRef,
        stableChatIdPromise: target.stableChatIdPromise,
        chatArray: chat,
        targetMessage,
    };
}

function isSameActiveChatSession(guard) {
    if (!guard) return false;
    if (activeChatSessionEpoch !== guard.sessionEpoch || chat !== guard.chatArray) {
        return false;
    }
    const liveRef = tryGetActiveChatRef();
    if (guard.chatRef === null) {
        return liveRef === null;
    }
    return isSameChatRef(liveRef, guard.chatRef);
}

/** Ancillary cleanup never delays deletion and always targets the chat captured before its first await. */
async function cleanupDeletedMessageStates(messages, saved, preCapturedTarget = null) {
    try {
        if (!selected_group && this_chid === undefined) return;
        const hasTrackedStates = messages.some(message =>
            message.tt_swipe_cold
            || collectAgentPersistStateIdsFromMessage(message).length > 0
            || collectBranchStateIdsFromMessage(message).length > 0,
        );
        if (!hasTrackedStates) return;
        const { chatRef, stableChatIdPromise } = preCapturedTarget ?? captureActiveChatStableTarget();
        const [collected, stableChatId] = await Promise.all([
            collectDeletedStateIds(messages),
            stableChatIdPromise,
            saved ?? flushAllPendingChatSaves(),
        ]);
        const stateApi = window.__TAURITAVERN__?.api?.chat?.state;
        const deletedIds = Array.from(new Set([...collected.agentPersistStateIds, ...collected.branchStateIds]));
        if (stateApi?.prunePersistedChatStates) {
            // Single authoritative Rust GC handles both character and group branch state rows
            // plus on-disk persistent-states/ with full ancestor closure, shared-integrity
            // workspace scanning, and active-run gating.
            await pruneBranchStatesAfterDeletion(deletedIds, chatRef, stableChatId);
        } else if (chatRef?.kind === 'character') {
            await pruneAgentPersistentStatesAfterDeletion(collected.agentPersistStateIds, chatRef);
        }
    } catch (error) {
        console.warn('Skipped persistent-state cleanup for deleted messages', error);
    }
}

async function collectDeletedStateIds(messages) {
    const agentPersistStateIds = [];
    const branchStateIds = [];
    for (const message of messages) {
        agentPersistStateIds.push(...collectAgentPersistStateIdsFromMessage(message));
        branchStateIds.push(...collectBranchStateIdsFromMessage(message));
        if (message.tt_swipe_cold) {
            try {
                const original = await readColdSwipeRecord(message.tt_swipe_cold);
                agentPersistStateIds.push(...collectAgentPersistStateIdsFromMessage(original));
                branchStateIds.push(...collectBranchStateIdsFromMessage(original));
            } catch (error) {
                // State-file cleanup is ancillary to deleting the message; the chat save still validates its remaining cold records.
                console.warn('Skipped persistent-state cleanup for a deleted cold message', error);
            }
        }
    }
    return { agentPersistStateIds, branchStateIds };
}

function collectAgentPersistStateIdsFromMessage(message) {
    const ids = [];
    collectAgentPersistStateIdFromExtra(message?.extra, ids);
    if (Array.isArray(message?.swipe_info)) {
        for (const swipe of message.swipe_info) {
            collectAgentPersistStateIdFromExtra(swipe?.extra, ids);
        }
    }
    return ids;
}

function collectBranchStateIdsFromMessage(message) {
    const ids = [];
    collectBranchStateIdFromExtra(message?.extra, ids);
    if (Array.isArray(message?.swipe_info)) {
        for (const swipe of message.swipe_info) {
            collectBranchStateIdFromExtra(swipe?.extra, ids);
        }
    }
    return ids;
}

function collectAgentPersistStateIdsFromExtra(extra) {
    const ids = [];
    collectAgentPersistStateIdFromExtra(extra, ids);
    return ids;
}

function collectAgentPersistStateIdFromExtra(extra, ids) {
    const status = String(extra?.tauritavern?.agent?.persistStateStatus ?? '').trim();
    if (status === 'not_committed') {
        return;
    }
    const stateId = extra?.tauritavern?.agent?.persistStateId;
    if (typeof stateId === 'string' && stateId.trim()) {
        ids.push(stateId.trim());
    }
}

function collectBranchStateIdFromExtra(extra, ids) {
    const stateId = extractBranchStateIdFromExtra(extra);
    if (stateId) {
        ids.push(stateId);
    }
}

async function pruneAgentPersistentStatesAfterDeletion(deletedStateIds, chatRef) {
    if (!Array.isArray(deletedStateIds) || deletedStateIds.length === 0) {
        return;
    }
    const candidateStateIds = Array.from(new Set(deletedStateIds));
    if (!chatRef && (selected_group || this_chid === undefined)) {
        return;
    }

    const agentApi = window.__TAURITAVERN__?.api?.agent;
    if (!agentApi || typeof agentApi.pruneChatPersistentStates !== 'function') {
        return;
    }
    await agentApi.pruneChatPersistentStates({ candidateStateIds, chatRef });
}

async function pruneBranchStatesAfterDeletion(deletedBranchStateIds, chatRef, stableChatId) {
    if (!Array.isArray(deletedBranchStateIds) || deletedBranchStateIds.length === 0) {
        return;
    }
    const stateApi = window.__TAURITAVERN__?.api?.chat?.state;
    if (!chatRef || !stableChatId || !stateApi?.prunePersistedChatStates) {
        return;
    }
    // Delegate reachability computation and deletion to a single SQLite transaction in Rust,
    // which verifies `stableChatId` against the persisted chat and inspects every hot/cold swipe.
    await stateApi.prunePersistedChatStates({
        chatRef,
        stableChatId: String(stableChatId),
    });
}

/**
 * Stops the generation and any streaming if it is currently running.
 */
export function stopGeneration() {
    let stopped = false;
    if (hasActiveAgentRun()) {
        void cancelActiveAgentRun().catch((error) => {
            toastr.error(agentErrorMessage(error), t`Agent Mode`);
            queueMicrotask(() => {
                throw error;
            });
        });
        hideStopButton();
        stopped = true;
    }
    if (streamingProcessor) {
        streamingProcessor.onStopStreaming();
        stopped = true;
    }
    if (abortController) {
        abortController.abort('Clicked stop button');
        hideStopButton();
        stopped = true;
    }
    eventSource.emit(event_types.GENERATION_STOPPED);
    return stopped;
}

function flushWIInjections() {
    for (const key of Object.keys(extension_prompts)) {
        if (isWorldInfoInjection(key)) {
            delete extension_prompts[key];
        }
    }
}

/**
 * Unblocks the UI after a generation is complete.
 * @param {string} [type] Generation type (optional)
 */
function unblockGeneration(type) {
    // Don't unblock if a parallel foreground generation or stream is still running
    if (type === 'quiet' && (liveForegroundGenerationTokens.size > 0 || (streamingProcessor && !streamingProcessor.isFinished))) {
        return;
    }

    is_send_press = false;
    syncAppliedReconciler?.notifyGenerationStateChanged();
    activateSendButtons();
    setGenerationProgress(0);
    flushEphemeralStoppingStrings();
    flushWIInjections();
}

export function getNextMessageId(type) {
    return type == 'swipe' ? chat.length - 1 : chat.length;
}

/**
 * Determines if the message should be auto-continued.
 * @param {string} messageChunk Current message chunk
 * @param {boolean} isImpersonate Is the user impersonation
 * @returns {boolean} Whether the message should be auto-continued
 */
export function shouldAutoContinue(messageChunk, isImpersonate) {
    if (!power_user.auto_continue.enabled) {
        console.debug('Auto-continue is disabled by user.');
        return false;
    }

    if (typeof messageChunk !== 'string') {
        console.debug('Not triggering auto-continue because message chunk is not a string');
        return false;
    }

    if (isImpersonate) {
        console.log('Continue for impersonation is not implemented yet');
        return false;
    }

    if (is_send_press) {
        console.debug('Auto-continue is disabled because a message is currently being sent.');
        return false;
    }

    if (abortController && abortController.signal.aborted) {
        console.debug('Auto-continue is not triggered because the generation was stopped.');
        return false;
    }

    if (power_user.auto_continue.target_length <= 0) {
        console.log('Auto-continue target length is 0, not triggering auto-continue');
        return false;
    }

    if (main_api === 'openai' && !power_user.auto_continue.allow_chat_completions) {
        console.log('Auto-continue for OpenAI is disabled by user.');
        return false;
    }

    const textareaText = String($('#send_textarea').val());
    const USABLE_LENGTH = 5;

    if (textareaText.length > 0) {
        console.log('Not triggering auto-continue because user input is not empty');
        return false;
    }

    if (messageChunk.trim().length > USABLE_LENGTH && chat.length) {
        const lastMessage = chat[chat.length - 1];
        const messageLength = getTokenCount(lastMessage.mes);
        const shouldAutoContinue = messageLength < power_user.auto_continue.target_length;

        if (shouldAutoContinue) {
            console.log(`Triggering auto-continue. Message tokens: ${messageLength}. Target tokens: ${power_user.auto_continue.target_length}. Message chunk: ${messageChunk}`);
            return true;
        } else {
            console.log(`Not triggering auto-continue. Message tokens: ${messageLength}. Target tokens: ${power_user.auto_continue.target_length}`);
            return false;
        }
    } else {
        console.log('Last generated chunk was empty, not triggering auto-continue');
        return false;
    }
}

/**
 * Triggers auto-continue if the message meets the criteria.
 * @param {string} messageChunk Current message chunk
 * @param {boolean} isImpersonate Is the user impersonation
 */
export function triggerAutoContinue(messageChunk, isImpersonate) {
    if (selected_group) {
        console.debug('Auto-continue is disabled for group chat');
        return;
    }

    if (shouldAutoContinue(messageChunk, isImpersonate)) {
        $('#option_continue').trigger('click');
    }
}

export function getBiasStrings(textareaText, type) {
    if (type == 'impersonate' || type == 'continue') {
        return { messageBias: '', promptBias: '', isUserPromptBias: false };
    }

    let promptBias = '';
    let messageBias = extractMessageBias(textareaText);

    // If user input is not provided, retrieve the bias of the most recent relevant message
    if (!textareaText) {
        for (let i = chat.length - 1; i >= 0; i--) {
            const mes = chat[i];
            if (type === 'swipe' && chat.length - 1 === i) {
                continue;
            }
            if (mes && (mes.is_user || mes.is_system || mes.extra?.type === system_message_types.NARRATOR)) {
                if (mes.extra?.bias?.trim()?.length > 0) {
                    promptBias = mes.extra.bias;
                }
                break;
            }
        }
    }

    promptBias = messageBias || promptBias || power_user.user_prompt_bias || '';
    const isUserPromptBias = promptBias === power_user.user_prompt_bias;

    // Substitute params for everything
    messageBias = substituteParams(messageBias);
    promptBias = substituteParams(promptBias);

    return { messageBias, promptBias, isUserPromptBias };
}

/**
 * Removes all {{macros}} from a string.
 * @param {string} str String to remove macros from.
 * @returns {string} String with macros removed.
 */
export function removeMacros(str) {
    return (str ?? '').replace(/\{\{[\s\S]*?\}\}/gm, '').trim();
}

/**
 * Inserts a user message into the chat history.
 * @param {string} messageText Message text.
 * @param {string} messageBias Message bias.
 * @param {number} [insertAt] Optional index to insert the message at.
 * @param {boolean} [compact] Send as a compact display message.
 * @param {string} [name] Name of the user sending the message. Defaults to name1.
 * @param {string} [avatar] Avatar of the user sending the message. Defaults to user_avatar.
 * @param {string} [commitReason] Current/history scheduling reason.
 * @returns {Promise<any>} A promise that resolves to the message when it is inserted.
 */
export async function sendMessageAsUser(messageText, messageBias, insertAt = null, compact = false, name = name1, avatar = user_avatar, commitReason = CHAT_COMMIT_REASON.MUTATION, sessionGuard = null) {
    const guard = sessionGuard ?? captureChatSessionGuard();
    if (!isSameActiveChatSession(guard)) {
        return null;
    }
    messageText = getRegexedString(messageText, regex_placement.USER_INPUT);

    const message = {
        name: name,
        is_user: true,
        is_system: false,
        send_date: getMessageTimeStamp(),
        mes: substituteParams(messageText),
        extra: {
            isSmallSys: compact,
        },
    };

    if (power_user.message_token_count_enabled) {
        message.extra.token_count = await getTokenCountAsync(message.mes, 0);
        if (!isSameActiveChatSession(guard)) {
            return null;
        }
    }

    // Lock user avatar to a persona.
    if (avatar in power_user.personas) {
        message.force_avatar = getThumbnailUrl('persona', avatar);
    }

    if (messageBias) {
        message.extra.bias = messageBias;
        message.mes = removeMacros(message.mes);
    }

    await populateFileAttachment(message);
    if (!isSameActiveChatSession(guard)) {
        return null;
    }
    statMesProcess(message, 'user', characters, this_chid, '');

    chat_metadata.tainted = true;

    if (typeof insertAt === 'number' && insertAt >= 0 && insertAt <= chat.length) {
        let reloadedSameChat = false;
        await withChatSurfaceStructureMutation(async () => {
            chat.splice(insertAt, 0, message);
            await saveChatConditional(commitReason);
            if (!isSameActiveChatSession(guard)) return;
            await eventSource.emit(event_types.MESSAGE_SENT, insertAt);
            if (!isSameActiveChatSession(guard)) return;
            // `reloadCurrentChat()` intentionally bumps `activeChatSessionEpoch` via `clearChat()`;
            // verify the active chat ref still matches `guard.chatRef` after reload completes.
            await reloadCurrentChat();
            const liveRefAfterReload = tryGetActiveChatRef();
            reloadedSameChat = guard.chatRef === null
                ? liveRefAfterReload === null
                : isSameChatRef(liveRefAfterReload, guard.chatRef);
        });
        if (!reloadedSameChat) {
            return null;
        }
        await finalizeMessageContent(insertAt, event_types.USER_MESSAGE_RENDERED);
    } else {
        let chat_id;
        await withChatSurfaceStructureMutation(async () => {
            chat.push(message);
            await saveChatMessageAppend(message, commitReason);
            if (!isSameActiveChatSession(guard)) return;
            chat_id = (chat.length - 1);
            await eventSource.emit(event_types.MESSAGE_SENT, chat_id);
            if (!isSameActiveChatSession(guard)) return;
            addOneMessage(message);
        });
        if (!isSameActiveChatSession(guard) || chat_id === undefined) {
            return null;
        }
        await finalizeMessageContent(chat_id, event_types.USER_MESSAGE_RENDERED);
    }

    return message;
}

export function sendMessageAsUserAtProviderBarrier(messageText, messageBias, sessionGuard = null) {
    return sendMessageAsUser(
        messageText,
        messageBias,
        null,
        false,
        name1,
        user_avatar,
        CHAT_COMMIT_REASON.PROVIDER_BARRIER,
        sessionGuard,
    );
}

/**
 * Gets the maximum context token limit (the full context window size before subtracting response length).
 * @returns {number} The maximum context token limit for Chat Completion.
 */
export function getMaxContextTokens() {
    return oai_settings.openai_max_context;
}

/**
 * Gets the maximum response token limit (the max generation/reply length).
 * @returns {number} The maximum response token limit for Chat Completion.
 */
export function getMaxResponseTokens() {
    return oai_settings.openai_max_tokens;
}

/**
 * Gets the maximum usable prompt size for the current API.
 * @param {number|null} overrideResponseLength Optional override for the response length.
 * @returns {number} Maximum usable prompt size.
 */
export function getMaxPromptTokens(overrideResponseLength = null) {
    if (typeof overrideResponseLength !== 'number' || overrideResponseLength <= 0 || isNaN(overrideResponseLength)) {
        overrideResponseLength = null;
    }

    return getMaxContextTokens() - (overrideResponseLength || getMaxResponseTokens());
}

/**
 * Duplicates a character.
 * @param {object} [options={}] - Options
 * @param {string} [options.avatar] - Avatar key of the character to duplicate. Uses current character if not provided.
 * @param {boolean} [options.silent=false] - Whether to skip the confirmation popup
 * @returns {Promise<string>} The avatar key of the duplicated character, or empty string if cancelled/failed
 */
export async function duplicateCharacter({ avatar = null, silent = false } = {}) {
    // Determine the character to duplicate
    let targetAvatar;
    if (avatar) {
        const character = characters.find(c => c.avatar === avatar);
        if (!character) {
            toastr.warning(t`Character not found: ${avatar}`);
            return '';
        }
        targetAvatar = avatar;
    } else {
        if (this_chid === undefined || !characters[this_chid]) {
            toastr.warning(t`You must first select a character to duplicate!`);
            return '';
        }
        targetAvatar = characters[this_chid].avatar;
    }

    // Show confirmation unless silent
    if (!silent) {
        const confirmMessage = $(await renderTemplateAsync('duplicateConfirm'));
        const confirm = await callGenericPopup(confirmMessage, POPUP_TYPE.CONFIRM, '', { label: confirmMessage.find('h3')[0] });

        if (!confirm) {
            console.log('User cancelled duplication');
            return '';
        }
    }

    let data;
    try {
        data = await duplicateCharacterByAvatar({ avatar_url: targetAvatar });
    } catch (error) {
        console.error('Failed to duplicate character:', error);
        toastr.error(t`Failed to duplicate character`);
        return '';
    }

    toastr.success(t`Character Duplicated`);
    await eventSource.emit(event_types.CHARACTER_DUPLICATED, { oldAvatar: targetAvatar, newAvatar: data.path });
    await getCharacters();

    return data.path;
}

function setInContextMessages(msgInContextCount, type) {
    if (type === 'swipe' || type === 'regenerate' || type === 'continue') {
        msgInContextCount++;
    }

    // Update last id to chat. No metadata save on purpose, gets hopefully saved via another call
    const lastMessageId = Math.max(0, chat.length - msgInContextCount);
    chat_metadata.lastInContextMessageId = lastMessageId;
    if (!syncLastInContextMessageMarker() && !shouldUseBoundedChatSurface()) {
        const firstMessageId = getFirstDisplayedMessageId();
        chatElement.find(`.mes[mesid="${firstMessageId}"]`).addClass('lastInContext');
    }
}

function syncLastInContextMessageMarker() {
    chatElement.find('.mes').removeClass('lastInContext');
    const messageId = chat_metadata.lastInContextMessageId;
    if (!Number.isInteger(messageId)) {
        return false;
    }
    const marker = chatElement.find(`.mes[mesid="${messageId}"]`);
    marker.addClass('lastInContext');
    return marker.length > 0;
}

/**
 * @typedef {object} AdditionalRequestOptions
 * @property {JsonSchema} [jsonSchema]
 * @property {boolean} [allowToolCalls]
 * @property {object|null} [legacyMcpToolRound] Private MCP tools for this Legacy generation round.
 * @property {boolean} [showErrors=true] Whether an API error shows a toast.
 */

/**
 * Sends a non-streaming request to the API.
 * @param {string} type Generation type
 * @param {object} data Generation data
 * @param {AdditionalRequestOptions} [options] Additional options for the generation request
 * @returns {Promise<object>} Response data from the API
 * @throws {Error|object}
 */
export async function sendGenerationRequest(type, data, options = {}) {
    return await sendOpenAIRequest(type, data.prompt, abortController.signal, { ...options, toolData: data.toolData, tauriContext: data._tauritavern_context });
}

/**
 * Sends a streaming request to the API.
 * @param {string} type Generation type
 * @param {object} data Generation data
 * @param {AdditionalRequestOptions} [options] Additional options for the generation request
 * @returns {Promise<any>} Streaming generator
 */
export async function sendStreamingRequest(type, data, options = {}) {
    if (abortController?.signal?.aborted) {
        throw new Error('Generation was aborted.');
    }

    return await sendOpenAIRequest(type, data.prompt, streamingProcessor.abortController.signal, { ...options, toolData: data.toolData, tauriContext: data._tauritavern_context });
}

/**
 * Gets the generation endpoint URL for the specified API.
 * @param {string} api API name
 * @returns {string} Generation URL
 * @throws {Error} If the API is unknown
 */
export function getGenerateUrl(api) {
    if (api === 'openai') {
        return '/api/backends/chat-completions/generate';
    }
    throw new Error(`Unknown API: ${api}`);
}

/**
 * Saves a resulting message to the chat.
 * @param {SaveReplyParams} params
 * @returns {Promise<SaveReplyResult>} Promise when the message is saved
 *
 * @typedef {object} SaveReplyParams
 * @property {string} type Type of generation
 * @property {string} getMessage Generated message
 * @property {boolean} [fromStreaming] If the message is from streaming
 * @property {string} [title] Message tooltip
 * @property {string[]} [swipes] Extra swipes
 * @property {string} [reasoning] Message reasoning
 * @property {string[]} [imageUrls] Links to images
 * @property {string?} [reasoningSignature] Encrypted signature of the reasoning text
 * @property {any?} [native] Provider-native metadata that must be preserved across turns
 * @property {object?} [providerReplay] Original response text and request connection for provider replay
 * @property {{ input_tokens: number, cached_tokens: number }?} [promptCache] Prompt cache usage for this request
 * @property {boolean} [hasToolCalls] Whether the message owns tool calls
 * @property {ApiErrorInfo?} [apiError] The API error this reply shows
 *
 * @typedef {object} SaveReplyResult
 * @property {string} type Type of generation
 * @property {string} getMessage Generated message
 */
export async function saveReply({ type, getMessage, fromStreaming = false, title = '', swipes = [], reasoning = '', imageUrls = [], reasoningSignature = null, native = null, providerReplay = null, promptCache = null, hasToolCalls = false, apiError = null, compiledTurnState = null, generationSessionGuard = null, abortSignal = null }) {
    // Backward compatibility
    if (arguments.length > 1 && typeof arguments[0] !== 'object') {
        console.trace('saveReply called with positional arguments. Please use an object instead.');
        [type, getMessage, fromStreaming, title, swipes, reasoning, imageUrls, reasoningSignature, native] = arguments;
    }

    const sessionGuard = generationSessionGuard ?? captureChatSessionGuard();
    if (!isSameActiveChatSession(sessionGuard)) {
        return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true, targetMessage: null };
    }
    const isInPlaceMutation = ['append', 'continue', 'appendFinal', 'swipe'].includes(type);
    const hasExplicitGuard = generationSessionGuard !== null && generationSessionGuard !== undefined;
    const pinnedTarget = isInPlaceMutation ? (sessionGuard?.targetMessage ?? null) : null;
    if (isInPlaceMutation && hasExplicitGuard && !pinnedTarget) {
        return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true, targetMessage: null };
    }
    if (isInPlaceMutation && pinnedTarget && chat.indexOf(pinnedTarget) < 0) {
        return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true, targetMessage: null };
    }
    const lastMessage = (isInPlaceMutation && pinnedTarget) ? pinnedTarget : chat[chat.length - 1];
    if (isInPlaceMutation && !lastMessage) {
        return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true, targetMessage: null };
    }
    if (lastMessage?.role === 'tool' && ['append', 'continue', 'appendFinal', 'swipe'].includes(type)) {
        type = 'normal';
    }

    if (type != 'append' && type != 'continue' && type != 'appendFinal' && chat.length && (lastMessage.swipe_id === undefined ||
        lastMessage.is_user)) {
        type = 'normal';
    }

    if (chat.length && (!lastMessage.extra || typeof lastMessage.extra !== 'object')) {
        lastMessage.extra = {};
    }

    // Coerce null/undefined to empty string
    if (chat.length && !lastMessage.extra.reasoning) {
        lastMessage.extra.reasoning = '';
    }

    if (!reasoning) {
        reasoning = '';
    }

    const replayMetadata = native || reasoningSignature || hasToolCalls ? providerReplay : undefined;

    let oldMessage = '';
    let targetMessage = lastMessage;
    let appendedNewMessage = false;
    const saveSeqBeforeReply = completedChatSaveSeq;
    let capturedSwipeId = lastMessage ? Number(lastMessage.swipe_id ?? 0) : 0;
    let capturedContent = null;
    let capturedSwipeMeta = null;
    const generationFinished = new Date();
    if (type === 'swipe') {
        oldMessage = lastMessage.mes;
        lastMessage.swipes.length++;
        capturedSwipeId = Number(lastMessage.swipe_id ?? 0);
        if (lastMessage.swipe_id === lastMessage.swipes.length - 1) {
            lastMessage.title = title;
            lastMessage.mes = getMessage;
            lastMessage.gen_started = generation_started;
            lastMessage.gen_finished = generationFinished;
            lastMessage.send_date = getMessageTimeStamp();
            lastMessage.extra.api = providerReplay?.chatCompletionSource ?? getGeneratingApi();
            lastMessage.extra.model = providerReplay?.model ?? getGeneratingModel();
            lastMessage.extra.reasoning = reasoning;
            lastMessage.extra.reasoning_duration = null;
            lastMessage.extra.reasoning_signature = reasoningSignature;
            lastMessage.extra.prompt_cache = promptCache ?? undefined;
            if (apiError) {
                lastMessage.extra.api_error = apiError;
            } else {
                delete lastMessage.extra.api_error;
            }
            delete lastMessage.extra.time_to_first_token;
            lastMessage.extra.native = native ?? undefined;
            lastMessage.extra.provider_replay = replayMetadata;
            await processImageAttachment(lastMessage, { imageUrls });
            if (shouldCountMessageTokens()) {
                const tokenCountText = (reasoning || '') + lastMessage.mes;
                lastMessage.extra.token_count = await getTokenCountAsync(tokenCountText, 0);
            }
            if (!isSameActiveChatSession(sessionGuard) || chat.indexOf(lastMessage) < 0) {
                return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
            }
            capturedContent = lastMessage.mes;
            capturedSwipeMeta = {
                send_date: lastMessage.send_date,
                gen_started: lastMessage.gen_started,
                gen_finished: lastMessage.gen_finished,
                extra: structuredClone(lastMessage.extra),
            };
            const chat_id = chat.indexOf(lastMessage);
            const emitMessageEvents = !fromStreaming && shouldEmitCharacterMessageEvents(chat[chat_id], hasToolCalls);
            emitMessageEvents && await eventSource.emit(event_types.MESSAGE_RECEIVED, chat_id, type);
            if (!isSameActiveChatSession(sessionGuard) || chat.indexOf(lastMessage) < 0) {
                return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
            }
            const currentChatId = chat.indexOf(lastMessage);
            addOneMessage(chat[currentChatId], { type: 'swipe', transient: fromStreaming });
            if (!fromStreaming) await finalizeMessageContent(currentChatId, emitMessageEvents ? event_types.CHARACTER_MESSAGE_RENDERED : null, type);
        } else {
            lastMessage.mes = getMessage;
            capturedContent = lastMessage.mes;
        }
    } else if (type === 'append' || type === 'continue') {
        console.debug('Trying to append.');
        oldMessage = lastMessage.mes;
        capturedSwipeId = Number(lastMessage.swipe_id ?? 0);
        lastMessage.title = title;
        lastMessage.mes += getMessage;
        lastMessage.gen_started = generation_started;
        lastMessage.gen_finished = generationFinished;
        lastMessage.send_date = getMessageTimeStamp();
        lastMessage.extra.api = providerReplay?.chatCompletionSource ?? getGeneratingApi();
        lastMessage.extra.model = providerReplay?.model ?? getGeneratingModel();
        lastMessage.extra.reasoning = reasoning;
        lastMessage.extra.reasoning_duration = null;
        lastMessage.extra.reasoning_signature = reasoningSignature;
        lastMessage.extra.prompt_cache = promptCache ?? undefined;
        if (apiError) {
            lastMessage.extra.api_error = apiError;
        } else {
            delete lastMessage.extra.api_error;
        }
        delete lastMessage.extra.time_to_first_token;
        lastMessage.extra.native = native ?? undefined;
        lastMessage.extra.provider_replay = replayMetadata;
        await processImageAttachment(lastMessage, { imageUrls });
        if (shouldCountMessageTokens()) {
            const tokenCountText = (reasoning || '') + lastMessage.mes;
            lastMessage.extra.token_count = await getTokenCountAsync(tokenCountText, 0);
        }
        if (!isSameActiveChatSession(sessionGuard) || chat.indexOf(lastMessage) < 0) {
            return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
        }
        capturedContent = lastMessage.mes;
        capturedSwipeMeta = {
            send_date: lastMessage.send_date,
            gen_started: lastMessage.gen_started,
            gen_finished: lastMessage.gen_finished,
            extra: structuredClone(lastMessage.extra),
        };
        const chat_id = chat.indexOf(lastMessage);
        const emitMessageEvents = !fromStreaming && shouldEmitCharacterMessageEvents(chat[chat_id], hasToolCalls);
        emitMessageEvents && await eventSource.emit(event_types.MESSAGE_RECEIVED, chat_id, type);
        if (!isSameActiveChatSession(sessionGuard) || chat.indexOf(lastMessage) < 0) {
            return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
        }
        const currentChatId = chat.indexOf(lastMessage);
        addOneMessage(chat[currentChatId], { type: 'swipe', transient: fromStreaming });
        if (!fromStreaming) await finalizeMessageContent(currentChatId, emitMessageEvents ? event_types.CHARACTER_MESSAGE_RENDERED : null, type);
    } else if (type === 'appendFinal') {
        oldMessage = lastMessage.mes;
        capturedSwipeId = Number(lastMessage.swipe_id ?? 0);
        console.debug('Trying to appendFinal.');
        lastMessage.title = title;
        lastMessage.mes = getMessage;
        lastMessage.gen_started = generation_started;
        lastMessage.gen_finished = generationFinished;
        lastMessage.send_date = getMessageTimeStamp();
        lastMessage.extra.api = providerReplay?.chatCompletionSource ?? getGeneratingApi();
        lastMessage.extra.model = providerReplay?.model ?? getGeneratingModel();
        lastMessage.extra.reasoning += reasoning;
        lastMessage.extra.reasoning_signature = reasoningSignature;
        lastMessage.extra.prompt_cache = promptCache ?? undefined;
        if (apiError) {
            lastMessage.extra.api_error = apiError;
        } else {
            delete lastMessage.extra.api_error;
        }
        delete lastMessage.extra.time_to_first_token;
        lastMessage.extra.native = native ?? undefined;
        lastMessage.extra.provider_replay = replayMetadata;
        await processImageAttachment(lastMessage, { imageUrls });
        // We don't know if the reasoning duration extended, so we don't update it here on purpose.
        if (shouldCountMessageTokens()) {
            const tokenCountText = (reasoning || '') + lastMessage.mes;
            lastMessage.extra.token_count = await getTokenCountAsync(tokenCountText, 0);
        }
        if (!isSameActiveChatSession(sessionGuard) || chat.indexOf(lastMessage) < 0) {
            return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
        }
        capturedContent = lastMessage.mes;
        capturedSwipeMeta = {
            send_date: lastMessage.send_date,
            gen_started: lastMessage.gen_started,
            gen_finished: lastMessage.gen_finished,
            extra: structuredClone(lastMessage.extra),
        };
        const chat_id = chat.indexOf(lastMessage);
        const emitMessageEvents = !fromStreaming && shouldEmitCharacterMessageEvents(chat[chat_id], hasToolCalls);
        emitMessageEvents && await eventSource.emit(event_types.MESSAGE_RECEIVED, chat_id, type);
        if (!isSameActiveChatSession(sessionGuard) || chat.indexOf(lastMessage) < 0) {
            return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
        }
        const currentChatId = chat.indexOf(lastMessage);
        addOneMessage(chat[currentChatId], { type: 'swipe', transient: fromStreaming });
        if (!fromStreaming) await finalizeMessageContent(currentChatId, emitMessageEvents ? event_types.CHARACTER_MESSAGE_RENDERED : null, type);
    } else {
        console.debug('entering chat update routine for non-swipe post');
        if (power_user.trim_spaces) {
            getMessage = getMessage.trim();
        }
        const newMessage = {
            name: name2,
            is_user: false,
            send_date: getMessageTimeStamp(),
            mes: getMessage,
            title,
            gen_started: generation_started,
            gen_finished: generationFinished,
            extra: {
                api: providerReplay?.chatCompletionSource ?? getGeneratingApi(),
                model: providerReplay?.model ?? getGeneratingModel(),
                reasoning,
                reasoning_duration: null,
                reasoning_signature: reasoningSignature,
                ...(promptCache ? { prompt_cache: promptCache } : {}),
                ...(apiError ? { api_error: apiError } : {}),
                ...(native !== null && native !== undefined ? { native } : {}),
                ...(replayMetadata ? { provider_replay: replayMetadata } : {}),
            },
        };

        if (shouldCountMessageTokens()) {
            const tokenCountText = (reasoning || '') + newMessage.mes;
            newMessage.extra.token_count = await getTokenCountAsync(tokenCountText, 0);
        }

        if (selected_group && isSameActiveChatSession(sessionGuard)) {
            console.debug('entering chat update for groups');
            let avatarImg = 'img/ai4.png';
            if (characters[this_chid].avatar != 'none') {
                avatarImg = getThumbnailUrl('avatar', characters[this_chid].avatar);
            }
            newMessage.force_avatar = avatarImg;
            newMessage.original_avatar = characters[this_chid].avatar;
            newMessage.extra.gen_id = group_generation_id;
        }

        await processImageAttachment(newMessage, { imageUrls });
        // Guard before mutating global `chat` so a chat switch during async token/image work never leaks into the new chat.
        if (!isSameActiveChatSession(sessionGuard)) {
            return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
        }
        targetMessage = newMessage;
        capturedSwipeId = 0;
        capturedContent = newMessage.mes;
        capturedSwipeMeta = {
            send_date: newMessage.send_date,
            gen_started: newMessage.gen_started,
            gen_finished: newMessage.gen_finished,
            extra: structuredClone(newMessage.extra),
        };
        const chat_id = chat.length;
        const emitMessageEvents = !fromStreaming && shouldEmitCharacterMessageEvents(newMessage, hasToolCalls);
        await withChatSurfaceStructureMutation(async () => {
            chat.push(newMessage);
            appendedNewMessage = true;
            emitMessageEvents && await eventSource.emit(event_types.MESSAGE_RECEIVED, chat_id, type);
            if (isSameActiveChatSession(sessionGuard)) {
                addOneMessage(chat[chat_id], { transient: fromStreaming });
            }
        });
        if (!isSameActiveChatSession(sessionGuard)) {
            return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
        }
        if (!fromStreaming) await finalizeMessageContent(chat_id, emitMessageEvents ? event_types.CHARACTER_MESSAGE_RENDERED : null, type);
    }

    if (!isSameActiveChatSession(sessionGuard)) {
        return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
    }

    const item = targetMessage ?? chat[chat.length - 1];
    if (item.swipe_info === undefined) {
        item.swipe_info = [];
    }
    const swipeChangedDuringEvents = item.swipe_id !== undefined && Number(item.swipe_id) !== capturedSwipeId;
    if (item.swipe_id !== undefined) {
        const swipeId = capturedSwipeId;
        if (swipeChangedDuringEvents) {
            item.swipes ??= [];
            item.swipes[swipeId] = capturedContent ?? item.swipes[swipeId] ?? getMessage;
            item.swipe_info[swipeId] = capturedSwipeMeta ?? {
                send_date: item.send_date,
                gen_started: item.gen_started,
                gen_finished: item.gen_finished,
                extra: structuredClone(item.extra),
            };
        } else {
            item.swipes[swipeId] = item.mes;
            item.swipe_info[swipeId] = {
                send_date: item.send_date,
                gen_started: item.gen_started,
                gen_finished: item.gen_finished,
                extra: structuredClone(item.extra),
            };
        }
    } else {
        item.swipe_id = 0;
        capturedSwipeId = 0;
        item.swipes = [];
        item.swipes[0] = item.mes;
        item.swipe_info[0] = {
            send_date: item.send_date,
            gen_started: item.gen_started,
            gen_finished: item.gen_finished,
            extra: structuredClone(item.extra),
        };
    }

    if (Array.isArray(swipes) && swipes.length > 0) {
        const swipeInfoExtra = structuredClone(item.extra ?? {});
        delete swipeInfoExtra.token_count;
        delete swipeInfoExtra.reasoning;
        delete swipeInfoExtra.reasoning_duration;
        const swipeInfo = {
            send_date: item.send_date,
            gen_started: item.gen_started,
            gen_finished: item.gen_finished,
            extra: swipeInfoExtra,
        };
        const swipeInfoArray = Array(swipes.length).fill().map(() => structuredClone(swipeInfo));
        parseReasoningInSwipes(swipes, swipeInfoArray, item.extra?.reasoning_duration);
        item.swipes.push(...swipes);
        item.swipe_info.push(...swipeInfoArray);
    }

    statMesProcess(item, type, characters, this_chid, oldMessage);
    let persistedCheckpoint = false;
    if (!fromStreaming && !apiError && item && !abortSignal?.aborted && isSameActiveChatSession(sessionGuard)) {
        const targetIndex = chat.indexOf(item);
        if (targetIndex >= 0) {
            const sideEffectContent = swipeChangedDuringEvents
                ? (capturedContent ?? item.swipes?.[capturedSwipeId] ?? getMessage)
                : item.mes;
            const resolvedStableChatId = await sessionGuard.stableChatIdPromise;
            if (!isSameActiveChatSession(sessionGuard) || chat.indexOf(item) < 0) {
                return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true, targetMessage: null };
            }
            if (!abortSignal?.aborted) {
                persistedCheckpoint = await applyNativeOutputSideEffects(chat.indexOf(item), type, {
                    capturedMessage: item,
                    capturedSwipeId,
                    capturedContent: sideEffectContent,
                    capturedChatRef: sessionGuard.chatRef,
                    capturedStableChatId: resolvedStableChatId,
                    capturedSessionEpoch: sessionGuard.sessionEpoch,
                    capturedActiveCharacterId: compiledTurnState?.activeCharacterId ?? sessionGuard?.frozenTurnSpeaker?.activeCharacterId ?? null,
                    capturedActiveCharacterName: compiledTurnState?.activeCharacterName ?? sessionGuard?.frozenTurnSpeaker?.activeCharacterName ?? null,
                    capturedPresetName: compiledTurnState?.presetName ?? sessionGuard?.frozenTurnSpeaker?.presetName ?? null,
                    compiledTurnState,
                    abortSignal,
                });
            }
        }
    }

    if (!isSameActiveChatSession(sessionGuard)) {
        return { type, getMessage, persistedCheckpoint: false, abortedBySessionChange: true };
    }

    return {
        type,
        getMessage,
        persistedCheckpoint,
        abortedBySessionChange: false,
        targetMessage: item,
        appendedNewMessage,
        saveSeqBeforeReply,
        chatLengthAfterReply: chat.length,
    };
}

/**
 * Saves the image to the message object.
 * @param {ParsedImage} img Image object
 * @param {ChatMessage} mes Chat message object
 * @typedef {{ image?: string, title?: string, inline?: boolean }} ParsedImage
 */
function saveImageToMessage(img, mes) {
    if (mes && img.image) {
        if (!mes.extra || typeof mes.extra !== 'object') {
            mes.extra = {};
        }
        if (!Array.isArray(mes.extra.media)) {
            mes.extra.media = [];
        }
        mes.extra.media.push({ url: img.image, type: MEDIA_TYPE.IMAGE, title: img.title, source: MEDIA_SOURCE.API });
        mes.extra.inline_image = img.inline;
    }
}

export function getGeneratingApi() {
    return oai_settings.chat_completion_source || 'openai';
}

export function getGeneratingModel(_mes) {
    return getChatCompletionModel();
}

/**
 * A function mainly used to switch 'generating' state - setting it to false and activating the buttons again
 */
export function activateSendButtons() {
    is_send_press = false;
    syncAppliedReconciler?.notifyGenerationStateChanged();
    hideStopButton();
    showSwipeButtons();
    delete document.body.dataset.generating;
    delete document.body.dataset.agentGuidanceReady;
    syncChatInputState();
}

/**
 * A function mainly used to switch 'generating' state - setting it to true and deactivating the buttons
 */
export function deactivateSendButtons() {
    showStopButton();
    hideSwipeButtons();
    document.body.dataset.generating = 'true';
    syncChatInputState();
}

export function resetChatState() {
    // replaces deleted charcter name with system user since it will be displayed next.
    name2 = (this_chid === undefined && neutralCharacterName) ? neutralCharacterName : systemUserName;
    //unsets expected chid before reloading (related to getCharacters/printCharacters from using old arrays)
    setCharacterId(undefined);
    // sets up system user to tell user about having deleted a character
    replaceChatContents(SAFETY_CHAT);
    // resets chat metadata
    chat_metadata = {};
    // resets the characters array, forcing getcharacters to reset
    characters.length = 0;
}

/**
 *
 * @param {'characters' | 'character_edit' | 'create' | 'group_edit' | 'group_create'} value
 */
export function setMenuType(value) {
    menu_type = value;
    // Allow custom CSS to see which menu type is active
    document.getElementById('right-nav-panel').dataset.menuType = menu_type;
}

export function setExternalAbortController(controller) {
    abortController = controller;
}

/**
 * Sets a character array index.
 * @param {number|string|undefined} value
 */
export function setCharacterId(value) {
    const previousChid = this_chid;
    switch (typeof value) {
        case 'bigint':
        case 'number':
            this_chid = String(value);
            break;
        case 'string':
            this_chid = !isNaN(parseInt(value)) ? value : undefined;
            break;
        case 'object':
            this_chid = characters.indexOf(value) !== -1 ? String(characters.indexOf(value)) : undefined;
            break;
        case 'undefined':
            this_chid = undefined;
            break;
        default:
            console.error('Invalid character ID type:', value);
            break;
    }
    if (this_chid !== previousChid) {
        abortActiveCharacterChatLoad();
    }
}

export function setCharacterName(value) {
    name2 = value;
}

/**
 * Sets the API connection status of the application
 * @param {string|'no_connection'} value Connection status value
 */
export function setOnlineStatus(value) {
    const previousStatus = online_status;
    online_status = value;
    displayOnlineStatus();
    if (previousStatus !== online_status) {
        eventSource.emitAndWait(event_types.ONLINE_STATUS_CHANGED, online_status);
    }
}

export function setEditedMessageId(value) {
    this_edit_mes_id = value;
    syncChatSurfaceProjectionHold();
}

export function setSendButtonState(value) {
    is_send_press = value;
    if (!value) {
        syncAppliedReconciler?.notifyGenerationStateChanged();
    }
}

/**
 * Renames the currently selected character, updating relevant references and optionally renaming past chats.
 *
 * If no name is provided, a popup prompts for a new name. If the new name matches the current name,
 * the renaming process is aborted. The function sends a request to the server to rename the character
 * and handles updates to other related fields such as tags, lore, and author notes.
 *
 * If the renaming is successful, the character list is reloaded and the renamed character is selected.
 * Optionally, past chats can be renamed to reflect the new character name.
 *
 * @param {string?} [name=null] - The new name for the character. If not provided, a popup will prompt for it.
 * @param {object} [options] - Additional options.
 * @param {boolean} [options.silent=false] - If true, suppresses popups and warnings.
 * @param {boolean?} [options.renameChats=null] - If true, renames past chats to reflect the new character name.
 * @returns {Promise<boolean>} - Returns true if the character was successfully renamed, false otherwise.
 */

export async function renameCharacter(name = null, { silent = false, renameChats = null } = {}) {
    if (!name && silent) {
        toastr.warning(t`No character name provided.`, t`Rename Character`);
        return false;
    }
    if (this_chid === undefined) {
        toastr.warning(t`No character selected.`, t`Rename Character`);
        return false;
    }

    const oldAvatar = characters[this_chid].avatar;
    const newValue = name || await Popup.show.input(t`Rename Character`, '', characters[this_chid].name, { inputLabel: t`New name:` });

    if (!newValue) {
        toastr.warning(t`No character name provided.`, t`Rename Character`);
        return false;
    }
    if (newValue === characters[this_chid].name) {
        toastr.info(t`Same character name provided, so name did not change.`, t`Rename Character`);
        return false;
    }

    try {
        const data = await renameCharacterByAvatar({ avatar_url: oldAvatar, new_name: newValue });
        if (!data?.avatar) {
            throw new Error('Could not rename the character');
        }
        const newAvatar = data.avatar;

        const oldName = getCharaFilename(null, { manualAvatarKey: oldAvatar });
        const newName = getCharaFilename(null, { manualAvatarKey: newAvatar });

        // Replace other auxiliary fields where was referenced by avatar key
        // Tag List
        renameTagKey(oldAvatar, newAvatar);

        // Additional lore books
        const charLore = world_info.charLore?.find(x => x.name == oldName);
        if (charLore) {
            charLore.name = newName;
            saveSettingsDebounced();
        }

        // Char-bound Author's Notes
        const charNote = extension_settings.note.chara?.find(x => x.name == oldName);
        if (charNote) {
            charNote.name = newName;
            saveSettingsDebounced();
        }

        // Update active character, if the current one was the currently active one
        if (active_character === oldAvatar) {
            active_character = newAvatar;
            saveSettingsDebounced();
        }

        await eventSource.emit(event_types.CHARACTER_RENAMED, oldAvatar, newAvatar);

        // Unload current character
        setCharacterId(undefined);
        // Reload characters list
        await getCharacters();

        // Find newly renamed character
        const newChId = characters.findIndex(c => c.avatar == data.avatar);

        if (newChId !== -1) {
            // Select the character after the renaming
            await selectCharacterById(newChId);

            // Async delay to update UI
            await delay(1);

            if (this_chid === undefined) {
                throw new Error('New character not selected');
            }

            // Also rename as a group member
            await renameGroupMember(oldAvatar, newAvatar, newValue.toString());
            const renamePastChatsConfirm = renameChats !== null
                ? renameChats
                : silent
                    ? false
                    : await Popup.show.confirm(
                        t`Character renamed!`,
                        `<p>${t`Past chats will still contain the old character name. Would you like to update the character name in previous chats as well?`}</p>
                        <i><b>${t`Sprites folder (if any) should be renamed manually.`}</b></i>`,
                    ) == POPUP_RESULT.AFFIRMATIVE;

            if (renamePastChatsConfirm) {
                await renamePastChats(oldAvatar, newAvatar, newValue);
                await reloadCurrentChat();
                toastr.success(t`Character renamed and past chats updated!`, t`Rename Character`);
            } else {
                toastr.success(t`Character renamed!`, t`Rename Character`);
            }
        } else {
            throw new Error('Newly renamed character was lost?');
        }
    } catch (error) {
        // Reloading to prevent data corruption
        if (!silent) await Popup.show.text(t`Rename Character`, t`Something went wrong. The page will be reloaded.`);
        else toastr.error(t`Something went wrong. The page will be reloaded.`, t`Rename Character`);

        console.log('Renaming character error:', error);
        location.reload();
        return false;
    }

    return true;
}

async function renamePastChats(oldAvatar, newAvatar, newName) {
    const pastChats = await getPastCharacterChats();

    for (const { file_name } of pastChats) {
        try {
            const fileNameWithoutExtension = file_name.replace('.jsonl', '');
            const currentChat = await loadCharacterChatPayload({
                characterName: newName,
                avatarUrl: newAvatar,
                fileName: fileNameWithoutExtension,
            });

            if (currentChat.length) {
                for (const message of currentChat) {
                    if (message.is_user || message.is_system || message.extra?.type == system_message_types.NARRATOR) {
                        continue;
                    }

                    if (message.name !== undefined) {
                        message.name = newName;
                    }
                }

                await eventSource.emit(event_types.CHARACTER_RENAMED_IN_PAST_CHAT, currentChat, oldAvatar, newAvatar);

                await saveCharacterChatPayload({
                    characterName: newName,
                    avatarUrl: newAvatar,
                    fileName: fileNameWithoutExtension,
                    payload: currentChat,
                });
            }
        } catch (error) {
            toastr.error(t`Past chat could not be updated: ${file_name}`);
            console.error(error);
        }
    }
}

export function saveChatDebounced() {
    const chid = this_chid;
    const selectedGroup = selected_group;

    cancelDebouncedChatSave();
    pendingChatSaveKind = { kind: 'full' };

    pendingChatSaveTask = async () => {
        if (selectedGroup !== selected_group) {
            console.warn('Chat save timeout triggered, but group changed. Aborting.');
            return;
        }

        if (chid !== this_chid) {
            console.warn('Chat save timeout triggered, but chid changed. Aborting.');
            return;
        }

        console.debug('Chat save timeout triggered');
        await saveChatConditional();
        console.debug('Chat saved');
    };

    chatSaveTimeout = setTimeout(async () => {
        const task = pendingChatSaveTask;
        chatSaveTimeout = null;
        pendingChatSaveTask = null;
        pendingChatSaveKind = null;
        await task?.();
    }, DEFAULT_SAVE_EDIT_TIMEOUT);
}

export function flushDebouncedChatSave() {
    if (!chatSaveTimeout || !pendingChatSaveTask) {
        return null;
    }

    const task = pendingChatSaveTask;
    clearTimeout(chatSaveTimeout);
    chatSaveTimeout = null;
    pendingChatSaveTask = null;
    pendingChatSaveKind = null;
    return task();
}

export async function flushAllPendingChatSaves() {
    /** @type {Set<Promise<unknown>>} */
    const watched = new Set(activeTrackedChatSaves);
    const flushed = flushDebouncedChatSave();
    if (flushed) {
        watched.add(flushed);
    }

    let firstFailure = null;
    while (watched.size > 0) {
        const batch = Array.from(watched);
        watched.clear();
        const settled = await Promise.allSettled(batch);
        for (const outcome of settled) {
            if (outcome.status === 'rejected' && !firstFailure) {
                firstFailure = outcome.reason;
            }
        }
        for (const pending of activeTrackedChatSaves) {
            if (!batch.includes(pending)) {
                watched.add(pending);
            }
        }
    }
    await chatSaveQueue;

    if (firstFailure) {
        for (const [key, err] of failedChatSavesByScope.entries()) {
            if (err === firstFailure) {
                failedChatSavesByScope.delete(key);
            }
        }
        throw firstFailure;
    }
    if (failedChatSavesByScope.size > 0) {
        const activeRef = tryGetActiveChatRef();
        const preferredKeys = [
            chatSaveFailureKey(activeRef, 'full'),
            chatSaveFailureKey(activeRef, 'message'),
            chatSaveFailureKey(activeRef, 'metadata'),
        ];
        for (const key of preferredKeys) {
            if (failedChatSavesByScope.has(key)) {
                const error = failedChatSavesByScope.get(key);
                failedChatSavesByScope.delete(key);
                throw error;
            }
        }
        const [firstKey, error] = failedChatSavesByScope.entries().next().value;
        failedChatSavesByScope.delete(firstKey);
        throw error;
    }
}

/** Deep-clones chat message records at save enqueue time so later live mutations never tear queued snapshots. */
export function freezeChatMessagesSnapshot(messages) {
    return messages.map((message) => {
        try {
            return structuredClone(message);
        } catch {
            return JSON.parse(JSON.stringify(message));
        }
    });
}

function tryCaptureCharacterRevisionSession({ characterName, avatarUrl, fileName }) {
    if (!fileName) return null;
    try {
        return captureActiveChatRevisionSession(buildCharacterChatTarget({ characterName, avatarUrl, fileName }));
    } catch {
        return null;
    }
}

function isUnsupportedChatCommandError(error) {
    if (!error) return false;
    if (error?.code === 'conflict' || error?.status === 409 || error?.code === 'integrity') {
        return false;
    }
    let current = error;
    for (let depth = 0; depth < 5 && current !== null && current !== undefined; depth += 1) {
        if (typeof current === 'object' && Object.hasOwn(current, 'Unsupported')) {
            return true;
        }
        if (typeof current === 'object' && 'cause' in current) {
            current = current.cause;
        } else {
            break;
        }
    }
    const text = extractErrorText(error);
    return /(unexpected ipc command|command .* not found|unknown command|not supported|not implemented)/i.test(text);
}

function freezeSingleChatMessage(message) {
    try {
        return structuredClone(message);
    } catch {
        return JSON.parse(JSON.stringify(message));
    }
}

function isMatchingPendingChatSaveKind(existing, next) {
    if (!existing || !next || existing.kind !== next.kind) {
        return false;
    }
    if (existing.kind === 'update' || existing.kind === 'swipe') {
        return existing.msgIdx === next.msgIdx;
    }
    return false;
}

function tryResolveActiveChatTarget() {
    if (selected_group) {
        const group = groups.find(x => x.id == selected_group) ?? null;
        const chatId = group?.chat_id ?? null;
        if (!chatId) {
            return null;
        }
        try {
            return {
                kind: 'group',
                group,
                character: null,
                characterName: null,
                avatarUrl: null,
                fileName: null,
                chatId,
                target: buildGroupChatTarget(chatId),
                chatRef: { kind: 'group', chatId },
            };
        } catch {
            return null;
        }
    }
    if (this_chid === undefined) {
        return null;
    }
    const character = characters[this_chid] ?? null;
    const fileName = character?.chat ?? null;
    if (!fileName) {
        return null;
    }
    try {
        return {
            kind: 'character',
            group: null,
            character,
            characterName: character.name,
            avatarUrl: character.avatar,
            fileName,
            chatId: null,
            target: buildCharacterChatTarget({
                characterName: character.name,
                avatarUrl: character.avatar,
                fileName,
            }),
            chatRef: {
                kind: 'character',
                characterId: resolveCharacterDirectoryId(character.name, character.avatar),
                fileName: normalizeChatFileName(fileName),
            },
        };
    } catch {
        return null;
    }
}

function canUseGranularChatCommit(activeTarget, { allowedPendingKind = null } = {}) {
    if (!activeTarget) {
        return false;
    }
    const activeRevision = getActiveChatRevision(activeTarget.target);
    if (!Number.isSafeInteger(activeRevision) || activeRevision <= 0) {
        return false;
    }
    const activeSession = captureActiveChatRevisionSession(activeTarget.target);
    if (!activeSession || failedChatSaveSessionTokens.has(activeSession.sessionToken)) {
        return false;
    }
    if (chatSaveTimeout && pendingChatSaveTask) {
        if (!allowedPendingKind || !isMatchingPendingChatSaveKind(pendingChatSaveKind, allowedPendingKind)) {
            return false;
        }
    }
    return true;
}

async function runGranularChatSave({ activeTarget, commitReason = CHAT_COMMIT_REASON.MUTATION, runCommit, allowedPendingKind = null }) {
    if (!canUseGranularChatCommit(activeTarget, { allowedPendingKind })) {
        return await saveChatConditional(commitReason);
    }

    const pinnedMetadata = structuredClone(persistedChatMetadata());
    const currentMetadataJson = serializePersistedChatMetadataSnapshot(pinnedMetadata);
    if (currentMetadataJson === null) {
        return await saveChatConditional(commitReason);
    }

    cancelDebouncedChatSave();

    const revisionSession = captureActiveChatRevisionSession(activeTarget.target);
    if (!revisionSession) {
        return await saveChatConditional(commitReason);
    }

    const metadataChanged = currentMetadataJson !== trackedChatMetadataSnapshotJson;
    const metadataJsonToCommit = metadataChanged ? currentMetadataJson : undefined;
    if (metadataChanged) {
        cancelDebouncedMetadataSave();
    }

    const pinnedChatSnapshot = chat.slice();
    const commitContext = captureVariableProjectionCommitContext(pinnedChatSnapshot);
    const buildFallbackPayload = () => [
        {
            chat_metadata: pinnedMetadata,
            user_name: 'unused',
            character_name: 'unused',
        },
        ...freezeChatMessagesSnapshot(pinnedChatSnapshot),
    ];

    const commitFullFallback = async ({ force, session }) => {
        const payload = buildFallbackPayload();
        if (activeTarget.kind === 'group') {
            return await saveGroupChatPayload({
                id: activeTarget.chatId,
                payload,
                force,
                commitReason,
                revisionSession: session,
            });
        }
        return await saveCharacterChatPayload({
            characterName: activeTarget.characterName,
            avatarUrl: activeTarget.avatarUrl,
            fileName: activeTarget.fileName,
            payload,
            force,
            commitReason,
            revisionSession: session,
        });
    };

    const saveOutcome = {
        fullFallbackCommitted: false,
        committedMetadata: metadataChanged ? pinnedMetadata : null,
    };

    const savePromise = enqueueChatSave(async () => {
        if (activeTarget.character) {
            activeTarget.character.date_last_chat = Date.now();
        } else if (activeTarget.group) {
            activeTarget.group.date_last_chat = Date.now();
        }
        const projection = await runChatSave({
            title: activeTarget.kind === 'group' ? t`Group Chat could not be saved` : t`Chat could not be saved`,
            revisionSession,
            save: async () => {
                try {
                    return await runCommit(revisionSession, metadataJsonToCommit);
                } catch (error) {
                    if (!isUnsupportedChatCommandError(error)) {
                        throw error;
                    }
                    saveOutcome.fullFallbackCommitted = true;
                    saveOutcome.committedMetadata = pinnedMetadata;
                    return await commitFullFallback({ force: false, session: revisionSession });
                }
            },
            recover: () => {
                saveOutcome.fullFallbackCommitted = true;
                saveOutcome.committedMetadata = pinnedMetadata;
                return commitFullFallback({ force: true, session: revisionSession });
            },
        });
        applyCommittedVariableProjection(projection, commitContext);
        return projection;
    }, {
        scope: 'message',
        includesMetadata: metadataChanged,
        committedMetadata: metadataChanged ? pinnedMetadata : undefined,
        saveOutcome,
        chatRef: activeTarget.chatRef,
        revisionSession,
    });

    const chatId = getCurrentChatId();
    const itemizedPromptsSnapshot = captureItemizedPromptsSaveSnapshot(chatId);
    const postSavePromise = enqueueChatSave(() => saveItemizedPrompts(chatId, {
        entriesSnapshot: itemizedPromptsSnapshot,
        cloneFromActive: false,
    }), { trackFailure: false });

    await Promise.all([savePromise, postSavePromise, saveTokenCache()]);
}

function scheduleDebouncedGranularChatSave(kind, runGranular) {
    const chid = this_chid;
    const selectedGroup = selected_group;
    const activeTarget = tryResolveActiveChatTarget();

    if (!canUseGranularChatCommit(activeTarget, { allowedPendingKind: kind })) {
        saveChatDebounced();
        return;
    }

    cancelDebouncedChatSave();
    pendingChatSaveKind = kind;
    pendingChatSaveTask = async () => {
        if (selectedGroup !== selected_group) {
            console.warn('Chat save timeout triggered, but group changed. Aborting.');
            return;
        }

        if (chid !== this_chid) {
            console.warn('Chat save timeout triggered, but chid changed. Aborting.');
            return;
        }

        console.debug('Granular chat save timeout triggered');
        await runGranular();
        console.debug('Chat saved');
    };

    chatSaveTimeout = setTimeout(async () => {
        const task = pendingChatSaveTask;
        chatSaveTimeout = null;
        pendingChatSaveTask = null;
        pendingChatSaveKind = null;
        await task?.();
    }, DEFAULT_SAVE_EDIT_TIMEOUT);
}

/**
 * Incrementally persists a single edited message via `update_chat_message`,
 * falling back cleanly to `saveChatConditional()` when incremental guards do not hold.
 * @param {number} msgIdx
 * @param {string} [commitReason]
 */
export async function saveChatMessageUpdate(msgIdx, commitReason = CHAT_COMMIT_REASON.MUTATION) {
    if (!Number.isSafeInteger(msgIdx) || msgIdx < 0 || msgIdx >= chat.length || !chat[msgIdx] || typeof chat[msgIdx] !== 'object') {
        return await saveChatConditional(commitReason);
    }
    const activeTarget = tryResolveActiveChatTarget();
    const frozenMessage = freezeSingleChatMessage(chat[msgIdx]);
    return await runGranularChatSave({
        activeTarget,
        commitReason,
        allowedPendingKind: { kind: 'update', msgIdx },
        runCommit: (session, metadataJson) => updateChatMessageCommit({
            target: activeTarget.target,
            msgIdx,
            message: frozenMessage,
            metadataJson,
            commitReason,
            revisionSession: session,
        }),
    });
}

/**
 * Incrementally persists one or more deleted message indices via `delete_chat_messages`,
 * falling back cleanly to `saveChatConditional()` when incremental guards do not hold.
 * @param {number[]} msgIndices
 * @param {string} [commitReason]
 */
export async function saveChatMessageDelete(msgIndices, commitReason = CHAT_COMMIT_REASON.MUTATION) {
    if (!Array.isArray(msgIndices) || msgIndices.length === 0 || !msgIndices.every(i => Number.isSafeInteger(i) && i >= 0)) {
        return await saveChatConditional(commitReason);
    }
    const normalizedIndices = Array.from(new Set(msgIndices)).sort((a, b) => a - b);
    const activeTarget = tryResolveActiveChatTarget();
    return await runGranularChatSave({
        activeTarget,
        commitReason,
        allowedPendingKind: null,
        runCommit: (session, metadataJson) => deleteChatMessagesCommit({
            target: activeTarget.target,
            msgIndices: normalizedIndices,
            metadataJson,
            commitReason,
            revisionSession: session,
        }),
    });
}

/**
 * Incrementally persists switching to an existing swipe via `switch_chat_swipe`,
 * falling back cleanly to `saveChatConditional()` when incremental guards do not hold.
 * @param {number} msgIdx
 * @param {number} swipeId
 * @param {string} [commitReason]
 */
export async function saveChatSwipeSwitch(msgIdx, swipeId, commitReason = CHAT_COMMIT_REASON.MUTATION) {
    if (
        !Number.isSafeInteger(msgIdx)
        || msgIdx < 0
        || msgIdx >= chat.length
        || !Number.isSafeInteger(swipeId)
        || swipeId < 0
        || !Array.isArray(chat[msgIdx]?.swipes)
        || swipeId >= chat[msgIdx].swipes.length
    ) {
        return await saveChatConditional(commitReason);
    }
    const activeTarget = tryResolveActiveChatTarget();
    return await runGranularChatSave({
        activeTarget,
        commitReason,
        allowedPendingKind: { kind: 'swipe', msgIdx, swipeId },
        runCommit: (session, metadataJson) => switchChatSwipeCommit({
            target: activeTarget.target,
            msgIdx,
            swipeId,
            metadataJson,
            commitReason,
            revisionSession: session,
        }),
    });
}

/**
 * Incrementally persists a single newly appended message via `append_chat_message`,
 * falling back cleanly to `saveChatConditional()` when incremental guards do not hold.
 * @param {object} message
 * @param {string} [commitReason]
 */
export async function saveChatMessageAppend(message, commitReason = CHAT_COMMIT_REASON.MUTATION) {
    if (!message || typeof message !== 'object' || message.tt_swipe_cold || chat[chat.length - 1] !== message) {
        return await saveChatConditional(commitReason);
    }
    const activeTarget = tryResolveActiveChatTarget();
    const frozenMessage = freezeSingleChatMessage(message);
    return await runGranularChatSave({
        activeTarget,
        commitReason,
        allowedPendingKind: null,
        runCommit: (session, metadataJson) => appendChatMessageCommit({
            target: activeTarget.target,
            message: frozenMessage,
            metadataJson,
            commitReason,
            revisionSession: session,
        }),
    });
}

/**
 * Saves the chat to the server.
 * @param {object} [options] - Additional options.
 * @param {string} [options.chatName] The name of the chat file to save to
 * @param {object} [options.withMetadata] Additional metadata to save with the chat
 * @param {number} [options.mesId] The message ID to save the chat up to
 * @param {boolean} [options.force] Force the saving despite the integrity check result
 * @param {ChatMessage[]} [options.chatData] Chat snapshot to save instead of the current in-memory chat
 * @param {string} [options.commitReason] Current/history scheduling reason.
 *
 * @returns {Promise<void>}
 */
export async function saveChat(...args) {
    if (selected_group) {
        toastr.error(t`Operation was aborted to prevent data corruption.`, t`saveChat called for a group chat`);
        throw new Error('saveChat called for a group chat');
    }

    let options = {};
    if (args.length > 0 && typeof args[0] !== 'object') {
        console.trace('saveChat called with positional arguments. Please use an object instead.');
        const [chatName, withMetadata, mesId, force] = args;
        options = { chatName, withMetadata, mesId, force };
    } else if (args[0] && typeof args[0] === 'object') {
        options = { ...args[0] };
    }

    // Pin target character, fileName, frozen chat snapshot, and commit context at enqueue time so
    // queued saves always write and account for the exact same chat even if the user switches chats.
    const activeCharacter = characters[this_chid] ?? null;
    const pinnedFileName = options.chatName ?? activeCharacter?.chat ?? null;
    const isAlternateChatTarget = Boolean(pinnedFileName)
        && normalizeChatFileName(String(pinnedFileName).trim()) !== normalizeChatFileName(String(activeCharacter?.chat ?? '').trim());
    if (!pinnedFileName) {
        if (name2 !== neutralCharacterName) {
            console.warn('saveChat called without chat_name and no chat file found');
        }
        return;
    }
    const baseRef = tryGetActiveChatRef();
    const pinnedChatRef = pinnedFileName && baseRef?.kind === 'character'
        ? { ...baseRef, fileName: pinnedFileName }
        : baseRef;
    const pinnedTrimmedChat = Array.isArray(options.chatData)
        ? options.chatData.slice()
        : (options.mesId !== undefined && options.mesId >= 0 && options.mesId < chat.length)
            ? chat.slice(0, Number(options.mesId) + 1)
            : chat.slice();
    const pinnedCommitContext = captureVariableProjectionCommitContext(pinnedTrimmedChat);
    const pinnedRevisionSession = tryCaptureCharacterRevisionSession({
        characterName: activeCharacter?.name ?? null,
        avatarUrl: activeCharacter?.avatar ?? null,
        fileName: pinnedFileName,
    });
    if (!isAlternateChatTarget && !pinnedRevisionSession) {
        console.warn('saveChat skipped because the active chat has not finished loading');
        return;
    }
    const pinnedPayload = [
        {
            chat_metadata: structuredClone(persistedChatMetadata(options.withMetadata)),
            user_name: 'unused',
            character_name: 'unused',
        },
        ...freezeChatMessagesSnapshot(pinnedTrimmedChat),
    ];
    const pinned = {
        character: activeCharacter,
        characterName: activeCharacter?.name ?? null,
        avatarUrl: activeCharacter?.avatar ?? null,
        fileName: pinnedFileName,
        isTemporaryNeutral: !pinnedFileName && name2 === neutralCharacterName,
        payload: pinnedPayload,
        commitContext: pinnedCommitContext,
        revisionSession: pinnedRevisionSession,
    };

    return enqueueChatSave(
        () => saveChatUnsafe({ ...options, pinned }),
        {
            scope: 'full',
            chatRef: pinnedChatRef,
            revisionSession: pinnedRevisionSession,
            committedMetadata: pinnedPayload[0].chat_metadata,
        },
    );
}

/** Prompts for an integrity overwrite; reloads if the user declines. */
async function confirmChatIntegrityOverwrite() {
    const popupResult = await Popup.show.input(
        t`ERROR: Chat integrity check failed while saving the file.`,
        t`<p>After you click OK, the page will be reloaded to prevent data corruption.</p>
              <p>To confirm an overwrite (and potentially <b>LOSE YOUR DATA</b>), enter <code>OVERWRITE</code> (in all caps) in the box below before clicking OK.</p>`,
        '',
        { okButton: 'OK', cancelButton: false },
    );

    if (popupResult === 'OVERWRITE') {
        return true;
    }

    console.warn('Chat integrity check failed, and user did not confirm the overwrite. Reloading the page.');
    window.location.reload();
    return false;
}

/** Prompts the user to recover from a 409 chat revision conflict without silent overwrites. */
async function confirmChatRevisionConflict({ canOverwrite }) {
    const popupResult = await Popup.show.confirm(
        t`Chat Modified Elsewhere`,
        canOverwrite
            ? t`<p>This chat was updated outside the current editor session, so saving was stopped to prevent silently overwriting external changes.</p>
                  <p>Choose <b>Reload Latest Chat</b> to discard this conflicting write and reload the latest version, or <b>Overwrite Server Version</b> to force-save your local changes.</p>`
            : t`<p>This chat was updated outside the current editor session, so saving was stopped to prevent silently overwriting external changes.</p>
                  <p>Choose <b>Reload Latest Chat</b> to reload the latest saved version.</p>`,
        {
            okButton: t`Reload Latest Chat`,
            cancelButton: t`Cancel`,
            defaultResult: POPUP_RESULT.AFFIRMATIVE,
            customButtons: canOverwrite
                ? [{
                    text: t`Overwrite Server Version`,
                    result: POPUP_RESULT.CUSTOM1,
                    classes: ['redWarningBG'],
                }]
                : null,
        },
    );

    if (popupResult === POPUP_RESULT.AFFIRMATIVE) {
        return 'reload';
    }
    if (canOverwrite && popupResult === POPUP_RESULT.CUSTOM1) {
        return 'overwrite';
    }
    return 'cancel';
}

/**
 * Runs one chat write under the shared failure policy: revision conflicts (409) offer reload
 * or explicit force overwrite; integrity conflicts ask before `recover` overwrites the file;
 * every other failure is reported and rethrown.
 * @param {{ save: () => Promise<void>, recover?: () => Promise<void>, title: string, revisionSession?: object | null }} options
 */
export async function runChatSave({ save, recover, title, revisionSession = undefined }) {
    try {
        return await save();
    } catch (error) {
        if (
            (error?.code === 'conflict' || error?.code === 'integrity')
            && isActiveChatRevisionSupersededBySync(revisionSession)
        ) {
            console.warn('Skipping chat save rejected after sync replaced the active revision.', error);
            return null;
        }
        if (error?.code === 'conflict') {
            console.warn('Chat save rejected due to revision conflict:', error);
            if (revisionSession && !isActiveChatRevisionSession(revisionSession)) {
                console.warn('Skipping conflict prompt for superseded chat session save.');
                throw error;
            }
            const resolution = await confirmChatRevisionConflict({ canOverwrite: Boolean(recover) });
            if (revisionSession && !isActiveChatRevisionSession(revisionSession)) {
                console.warn('Aborting conflict recovery because active chat session changed while prompt was open.');
                throw error;
            }
            if (resolution === 'overwrite' && recover) {
                return await recover();
            }
            if (resolution === 'reload') {
                cancelDebouncedChatSave();
                cancelDebouncedMetadataSave();
                queueMicrotask(() => {
                    void reloadCurrentChat().catch((reloadError) => {
                        console.error('Failed to reload chat after revision conflict:', reloadError);
                        toastr.error(t`Chat could not be reloaded.`, title);
                    });
                });
                return null;
            }
            toastr.warning(
                t`The chat was modified elsewhere and your changes were not saved. Reload the chat or save again to resolve the conflict.`,
                title,
            );
            throw error;
        }
        if (error?.code !== 'integrity' || !recover) {
            console.error(error);
            toastr.error(t`Check the server connection and reload the page to prevent data loss.`, title);
            throw error;
        }
        if (revisionSession && !isActiveChatRevisionSession(revisionSession)) {
            console.warn('Skipping integrity overwrite prompt for superseded chat session save.');
            throw error;
        }
        if (await confirmChatIntegrityOverwrite()) {
            if (revisionSession && !isActiveChatRevisionSession(revisionSession)) {
                console.warn('Aborting integrity overwrite because active chat session changed while prompt was open.');
                throw error;
            }
            return await recover();
        }
        return null;
    }
}

/** The `chat_metadata` that goes to disk: the canonical object without its transient in-context marker. */
export function persistedChatMetadata(overrides) {
    const metadata = { ...chat_metadata, ...overrides };
    delete metadata.lastInContextMessageId;
    return metadata;
}

async function saveChatUnsafe({ chatName, withMetadata, mesId, force = false, chatData = undefined, commitReason = CHAT_COMMIT_REASON.MUTATION, pinned = null } = {}) {
    if (arguments.length > 0 && typeof arguments[0] !== 'object') {
        console.trace('saveChat called with positional arguments. Please use an object instead.');
        [chatName, withMetadata, mesId, force] = arguments;
    }

    const hasPinned = pinned !== null && pinned !== undefined;
    const activeCharacter = hasPinned ? pinned.character : characters[this_chid];
    const fileName = hasPinned ? pinned.fileName : (chatName ?? activeCharacter?.chat);

    if (!fileName && (hasPinned ? pinned.isTemporaryNeutral : name2 === neutralCharacterName)) {
        // TODO: Do something for a temporary chat with no character.
        return;
    }

    if (!fileName) {
        console.warn('saveChat called without chat_name and no chat file found');
        return;
    }

    if (activeCharacter) {
        activeCharacter.date_last_chat = Date.now();
    }

    const trimmedChat = hasPinned
        ? null
        : Array.isArray(chatData)
            ? chatData
            : (mesId !== undefined && mesId >= 0 && mesId < chat.length)
                ? chat.slice(0, Number(mesId) + 1)
                : chat.slice();

    const payload = hasPinned ? pinned.payload : [
        {
            chat_metadata: structuredClone(persistedChatMetadata(withMetadata)),
            user_name: 'unused',
            character_name: 'unused',
        },
        ...freezeChatMessagesSnapshot(trimmedChat),
    ];

    const characterName = hasPinned ? pinned.characterName : activeCharacter?.name;
    const avatarUrl = hasPinned ? pinned.avatarUrl : activeCharacter?.avatar;
    const commitContext = hasPinned ? pinned.commitContext : captureVariableProjectionCommitContext(trimmedChat);
    const revisionSession = hasPinned
        ? pinned.revisionSession
        : tryCaptureCharacterRevisionSession({ characterName, avatarUrl, fileName });
    const projection = await runChatSave({
        title: t`Chat could not be saved`,
        revisionSession,
        save: () => saveCharacterChatPayload({
            characterName,
            avatarUrl,
            fileName,
            payload,
            force,
            commitReason,
            revisionSession,
        }),
        // A forced save skips the integrity check, so nothing is left to recover.
        recover: force ? undefined : () => saveChatUnsafe({
            chatName,
            withMetadata,
            mesId,
            force: true,
            chatData,
            commitReason,
            pinned: hasPinned ? pinned : {
                character: activeCharacter ?? null,
                characterName,
                avatarUrl,
                fileName,
                isTemporaryNeutral: false,
                payload,
                commitContext,
                revisionSession,
            },
        }),
    });
    if (!chatData && mesId === undefined) {
        applyCommittedVariableProjection(projection, commitContext);
    }
    return projection;
}

/**
 * Processes the avatar image from the input element, allowing the user to crop it if necessary.
 * @param {HTMLInputElement} input - The input element containing the avatar file.
 * @returns {Promise<void>}
 */
async function read_avatar_load(input) {
    if (input.files && input.files[0]) {
        if (selected_button == 'create') {
            create_save.avatar = input.files;
        }

        crop_data = undefined;
        const file = input.files[0];
        const fileData = await getBase64Async(file);

        if (!power_user.never_resize_avatars) {
            const dlg = new Popup('Set the crop position of the avatar image', POPUP_TYPE.CROP, '', { label: t`Set the crop position of the avatar image`, cropImage: fileData });
            const croppedImage = await dlg.show();

            if (!croppedImage) {
                return;
            }

            crop_data = dlg.cropData;
            $('#avatar_load_preview').attr('src', String(croppedImage));
        } else {
            $('#avatar_load_preview').attr('src', fileData);
        }

        if (menu_type == 'create') {
            return;
        }

        await createOrEditCharacter();

        const formData = new FormData(/** @type {HTMLFormElement} */($('#form_create').get(0)));
        const avatarKey = formData.get('avatar_url').toString();

        await refreshCharacterAvatarImages(avatarKey);
        console.log('Avatar refreshed');
    }
}

/**
 * Gets the URL for a thumbnail of a specific type and file.
 * @param {import('../src/endpoints/thumbnails.js').ThumbnailType} type The type of the thumbnail to get
 * @param {string} file The file name or path for which to get the thumbnail URL
 * @param {boolean} [t=false] Whether to add a cache-busting timestamp to the URL
 * @returns {string} The URL for the thumbnail
 */
export function getThumbnailUrl(type, file, t = false) {
    return buildThumbnailUrl(type, file, { useTimestamp: t });
}

/**
 * Reloads and re-demands visible character avatar representations through their real consumers.
 * @param {string} avatarKey Character avatar filename
 */
export async function refreshCharacterAvatarImages(avatarKey) {
    const urls = new Set([
        getThumbnailUrl('avatar', avatarKey),
        getListThumbnailUrl('avatar', avatarKey),
        `/characters/${encodeURIComponent(avatarKey)}`,
    ].map(url => new URL(url, window.location.href).href));
    const images = Array.from(document.images)
        .filter(image => urls.has(image.src))
        .map(image => ({ image, src: image.src }));

    if (images.length === 0) {
        return;
    }

    await Promise.all([...new Set(images.map(({ src }) => src))].map(async (src) => {
        const response = await fetch(src, { cache: 'reload' });
        if (!response.ok) {
            throw new Error(`Failed to reload character avatar: HTTP ${response.status}`);
        }
    }));

    images.forEach(({ image }) => image.removeAttribute('src'));
    await new Promise(resolve => requestAnimationFrame(resolve));
    images.forEach(({ image, src }) => { image.src = src; });
}

export function buildAvatarList(block, entities, { templateId = 'inline_avatar_template', empty = true, interactable = false, highlightFavs = true } = {}) {
    if (empty) {
        block.empty();
    }

    for (const entity of entities) {
        const id = entity.id;

        // Populate the template
        const avatarTemplate = cloneTemplateElement(`#${templateId}`, '.avatar');

        let this_avatar = default_avatar;
        if (entity.item.avatar !== undefined && entity.item.avatar != 'none') {
            this_avatar = getListThumbnailUrl('avatar', entity.item.avatar);
        }

        avatarTemplate.attr('data-type', entity.type);
        avatarTemplate.attr('data-chid', id);
        avatarTemplate.find('img').attr('src', this_avatar).attr('alt', entity.item.name);
        avatarTemplate.attr('title', `[Character] ${entity.item.name}\nFile: ${entity.item.avatar}`);
        if (highlightFavs) {
            avatarTemplate.toggleClass('is_fav', entity.item.fav || entity.item.fav == 'true');
            avatarTemplate.find('.ch_fav').val(entity.item.fav);
        }

        // If this is a group, we need to hack slightly. We still want to keep most of the css classes and layout, but use a group avatar instead.
        if (entity.type === 'group') {
            const grpTemplate = getGroupAvatar(entity.item);

            avatarTemplate.addClass(grpTemplate.attr('class'));
            avatarTemplate.empty();
            avatarTemplate.append(grpTemplate.children());
            avatarTemplate.attr({ 'data-grid': id, 'data-chid': null });
            avatarTemplate.attr('title', `[Group] ${entity.item.name}`);
        } else if (entity.type === 'persona') {
            avatarTemplate.attr({ 'data-pid': id, 'data-chid': null });
            avatarTemplate.find('img').attr('src', getListThumbnailUrl('persona', entity.item.avatar));
            avatarTemplate.attr('title', `[Persona] ${entity.item.name}\nFile: ${entity.item.avatar}`);
        }

        if (interactable) {
            avatarTemplate.addClass(`${INTERACTABLE_CONTROL_CLASS} ${CONTROL_SHELL_CLASS}`);
            const primary = document.createElement('button');
            primary.type = 'button';
            primary.className = 'sr-only';
            primary.setAttribute('aria-label', entity.item.name);
            avatarTemplate.prepend(primary);
            avatarTemplate.find('img').attr('alt', '');
            avatarTemplate.toggleClass('character_select', entity.type === 'character');
            avatarTemplate.toggleClass('group_select', entity.type === 'group');
        }

        block.append(avatarTemplate);
    }
}

/**
 * Loads all the data of a shallow character.
 * @param {string|undefined} characterId Array index
 * @returns {Promise<void>} Promise that resolves when the character is unshallowed
 */
export async function unshallowCharacter(characterId) {
    if (characterId === undefined) {
        console.debug('Undefined character cannot be unshallowed');
        return;
    }

    /** @type {Character} */
    const character = characters[characterId];
    if (!character) {
        console.debug('Character not found:', characterId);
        return;
    }

    // Character is not shallow
    if (!character.shallow) {
        if (character.avatar) {
            recordUnshallowedCharacterAndTrim(character.avatar);
        }
        return;
    }

    const avatar = character.avatar;
    if (!avatar) {
        console.debug('Character has no avatar field:', characterId);
        return;
    }

    await getOneCharacter(avatar);
}

export async function getChat({ allowNewChat = false } = {}) {
    abortActiveCharacterChatLoad();
    const loadSeq = ++activeCharacterChatLoadSeq;
    const loadController = new AbortController();
    activeCharacterChatLoadController = loadController;

    const inCurrentEpoch = chatSurface.captureEpoch();
    const startedChid = this_chid;
    const startedSelectedGroup = selected_group;
    let startedCharacter;
    let startedChatFile;
    let snapshot;
    let data;
    const isStillSelected = () => loadSeq === activeCharacterChatLoadSeq
        && !loadController.signal.aborted
        && inCurrentEpoch()
        && startedSelectedGroup === selected_group
        && startedChid === this_chid
        && (startedCharacter === undefined || characters[startedChid]?.chat === startedChatFile);

    try {
        await unshallowCharacter(startedChid);
        if (!isStillSelected()) {
            return;
        }

        startedCharacter = startedChid !== undefined ? characters[startedChid] : null;
        startedChatFile = startedCharacter?.chat;
        const chatIdentity = {
            characterName: startedCharacter?.name,
            avatarUrl: startedCharacter?.avatar,
            fileName: startedChatFile,
        };
        const chatTarget = buildCharacterChatTarget(chatIdentity);
        snapshot = watchChatSnapshot(chatTarget);
        do {
            if (data) discardColdChatPayload(data);
            data = await loadCharacterChatPayload({
                ...chatIdentity,
                coldSwipes: coldSwipesEnabled(),
                allowNotFound: allowNewChat,
                signal: loadController.signal,
            });
            if (!isStillSelected()) return;
            await snapshot.waitForWrites();
            if (!isStillSelected()) return;
        } while (snapshot.needsRefresh(data));

        // Payload streaming finished; detach before replaceChatContents bumps the session epoch.
        if (activeCharacterChatLoadController === loadController) {
            activeCharacterChatLoadController = null;
        }

        /** @type {ChatHeader} */
        const chatHeader = data.shift();
        chat_metadata = chatHeader?.chat_metadata ?? {};
        if (!chat_metadata.integrity) {
            chat_metadata.integrity = uuidv4();
        }
        cancelDebouncedChatSave();
        cancelDebouncedMetadataSave();
        replaceChatContents(data, { chatTarget });
        chat.forEach(ensureMessageMediaIsArray);
        await withChatSurfaceRuntimeAdmissionSuspended(async () => {
            await getChatResult(allowNewChat, isStillSelected);
            if (!isStillSelected()) return;
            await eventSource.emit(event_types.CHAT_LOADED, { detail: { id: this_chid, character: characters[this_chid] } });
        });

    } catch (error) {
        if (!isStillSelected()) return;

        console.error(error);
        toastr.error(t`Chat could not be loaded.`, t`Chat Load Failed`);
        throw error;
    } finally {
        snapshot?.close();
        if (activeCharacterChatLoadController === loadController) {
            activeCharacterChatLoadController = null;
        }
        discardColdChatPayload(data);
    }
}

async function getChatResult(allowNewChat, isStillSelected) {
    name2 = characters[this_chid].name;
    let freshChat = false;
    if (allowNewChat && chat.length === 0) {
        const message = getFirstMessage();
        if (message.mes) {
            chat.push(message);
            freshChat = true;
        }
        // Make sure the chat appears on the server
        await saveChatConditional(CHAT_COMMIT_REASON.MAINTENANCE);
        if (!isStillSelected()) return;
    }
    await loadItemizedPrompts(getCurrentChatId());
    if (!isStillSelected()) return;
    await printMessages();
    if (!isStillSelected()) return;
    select_selected_character(this_chid);

    await eventSource.emit(event_types.CHAT_CHANGED, (getCurrentChatId()));
    if (!isStillSelected()) return;
    if (freshChat) await eventSource.emit(event_types.CHAT_CREATED);

    if (isStillSelected() && chat.length === 1) {
        const chat_id = (chat.length - 1);
        await eventSource.emit(event_types.MESSAGE_RECEIVED, chat_id, 'first_message');
        if (!isStillSelected()) return;
        await finalizeMessageContent(chat_id, event_types.CHARACTER_MESSAGE_RENDERED, 'first_message');
    }
}

function getFirstMessage() {
    const firstMes = characters[this_chid]?.first_mes || '';
    const alternateGreetings = characters[this_chid]?.data?.alternate_greetings;

    const message = {
        name: name2,
        is_user: false,
        is_system: false,
        send_date: getMessageTimeStamp(),
        mes: getRegexedString(firstMes, regex_placement.AI_OUTPUT),
        extra: {},
    };

    if (Array.isArray(alternateGreetings) && alternateGreetings.length > 0) {
        const swipes = [message.mes, ...(alternateGreetings.map(greeting => getRegexedString(greeting, regex_placement.AI_OUTPUT)))];

        if (!message.mes) {
            swipes.shift();
            message.mes = swipes[0];
        }

        message.swipe_id = 0;
        message.swipes = swipes;
        message.swipe_info = swipes.map(_ => ({
            send_date: message.send_date,
            gen_started: void 0,
            gen_finished: void 0,
            extra: {},
        }));
    }

    return message;
}

/**
 * Opens an existing chat, keeping its owner fixed while pending saves finish.
 * @param {string} fileName Chat file name without extension
 * @param {string} [avatar] Avatar file name, defaults to the character selected at invocation
 */
export async function openCharacterChat(fileName, avatar = characters[this_chid]?.avatar) {
    const isCurrent = beginChatNavigation();
    await waitUntilCondition(() => !isChatSaving, debounce_timeout.extended, 10);
    if (!isCurrent()) return;
    const characterId = characters.findIndex(character => character.avatar === avatar);
    if (characterId === -1) throw new Error(`Character not found: ${avatar}`);
    await selectCharacterById(characterId, { chatFile: fileName });
}

////////// OPTIMZED MAIN API CHANGE FUNCTION ////////////

function syncMainApiPanelsDom() {
    $('#openai_settings').css('display', 'block');
    $('#openai_api').css('display', 'block');
    $('#range_block_openai').css('display', 'block');
    $('#openai_api-presets').css('display', 'flex');
}

export function changeMainAPI(_api = null) {
    const selectedVal = 'openai';
    syncMainApiPanelsDom();

    main_api = selectedVal;
    document.body.dataset.mainApi = selectedVal;
    setOnlineStatus('no_connection');

    setupChatCompletionPromptManager(oai_settings);
    forceCharacterEditorTokenize();
}

export function setUserName(value, { toastPersonaNameChange = true } = {}) {
    name1 = value;
    if (name1 === undefined || name1 == '')
        name1 = default_user_name;
    console.log(`User name changed to ${name1}`);
    $('#your_name').text(name1);
    if (toastPersonaNameChange && power_user.persona_show_notifications && !isPersonaPanelOpen()) {
        toastr.success(t`Your messages will now be sent as ${name1}`, t`Persona Changed`);
    }
    saveSettingsDebounced();
}

async function doOnboarding(avatarId) {
    const template = cloneTemplateElement('#onboarding_template', '.onboarding');
    populateLanguageSelect(template.find('#onboarding_ui_language_select')[0]);
    let userName = await callGenericPopup(template, POPUP_TYPE.INPUT, currentUser?.name || name1, { wider: true, cancelButton: false });

    if (userName) {
        userName = String(userName).replace('\n', ' ');
        setUserName(userName);
        console.log(`Binding persona ${avatarId} to name ${userName}`);
        power_user.personas[avatarId] = userName;
        power_user.persona_descriptions[avatarId] = {
            description: '',
            position: persona_description_positions.IN_PROMPT,
        };
    }
}

function reloadLoop() {
    const MAX_RELOADS = 5;
    let reloads = Number(sessionStorage.getItem('reloads') || 0);
    if (reloads < MAX_RELOADS) {
        reloads++;
        sessionStorage.setItem('reloads', String(reloads));
        window.location.reload();
    }
}

async function applySettingsSnapshot(data, initLoaderHandle = null) {
    let needsMainApiMigration = false;
    if (data.result != 'file not find' && data.settings) {
        settings = JSON.parse(data.settings);
        captureSettingsSaveState(settings, data.tauritavern_settings_revision);
        if (settings.username !== undefined && settings.username !== '') {
            name1 = settings.username;
            $('#your_name').text(name1);
        }

        // Silently normalize legacy non-Chat-Completion main_api before subscribers inspect settings.
        if (settings.main_api !== 'openai') {
            settings.main_api = 'openai';
            needsMainApiMigration = true;
        }

        accountStorage.init(settings?.accountStorage);
        await setUserControls(data.enable_accounts);

        // Allow subscribers to mutate settings
        await eventSource.emit(event_types.SETTINGS_LOADED_BEFORE, settings);

        swipes = settings.swipes !== undefined ? !!settings.swipes : true;  // enable swipes by default
        $('#swipes-checkbox').prop('checked', swipes); /// swipecode
        refreshSwipeButtons();

        prepareGenerationControls(settings.power_user);

        // OpenAI / Chat Completion
        loadOpenAISettings(data, settings.oai_settings ?? settings);

        // Load power user settings
        await loadPowerUserSettings(settings, data);

        // Apply theme toggles from power user settings
        applyPowerUserSettings();

        // Load character tags
        loadTagsSettings(settings);

        // Load background
        loadBackgroundSettings(settings);

        // Load proxy presets
        loadProxyPresets(settings);

        // Allow subscribers to mutate settings
        await eventSource.emit(event_types.SETTINGS_LOADED_AFTER, settings);

        if (settings.main_api !== 'openai') {
            settings.main_api = 'openai';
            needsMainApiMigration = true;
        }

        main_api = 'openai';
        changeMainAPI('openai');

        //Load User's Name and Avatar
        initUserAvatar(settings.user_avatar);
        setPersonaDescription();

        //Load the active character and group
        active_character = settings.active_character;
        active_group = settings.active_group;

        setWorldInfoSettings(settings.world_info_settings ?? settings, data);

        selected_button = settings.selected_button;

        initRegisterMacros();

        if (data.enable_extensions) {
            applyExtensionSettings(settings);
        } else {
            Object.assign(extension_settings, (settings.extension_settings ?? {}));
            $('#third_party_extension_button').addClass('disabled');
            $('#extensions_details').addClass('disabled');
            $('#extensions_connect').addClass('disabled');
            $('#extensions_notify_updates').attr('disabled', 'disabled');
            $('#extensions_autoconnect').attr('disabled', 'disabled');
            $('#extensions_url').attr('disabled', 'disabled');
            $('#extensions_api_key').attr('disabled', 'disabled');
        }

        firstRun = !!settings.firstRun;

        if (firstRun) {
            if (initLoaderHandle) {
                await initLoaderHandle.hide();
            } else {
                hideLoader();
            }
            await doOnboarding(user_avatar);
            firstRun = false;
        }
    }
    settingsReady = true;
    await eventSource.emit(event_types.SETTINGS_LOADED);
    if (needsMainApiMigration) {
        saveSettingsDebounced();
    }
}

//MARK: getSettings()
///////////////////////////////////////////
export async function getSettings(initLoaderHandle = null) {
    const data = await fetchSettingsSnapshot().catch(error => {
        reloadLoop();
        toastr.error(t`Settings could not be loaded after multiple attempts. Please try again later.`);
        throw error;
    });
    await applySettingsSnapshot(data, initLoaderHandle);
}

//MARK: saveSettings()
// Intentionally non-`async` so every caller receives the exact same internal Promise identity
// tracked in `deferredSettingsSavePromises` (avoiding `async` wrapper identity mismatch).
export function saveSettings(loopCounter = 0) {
    if (settingsSavePromise) {
        settingsSaveQueued = true;
        return settingsSavePromise;
    }

    const attemptSeq = ++settingsSaveAttemptSeq;
    activeSettingsSaveSeq = attemptSeq;
    const MAX_NATIVE_SUPERSEDE_RETRIES = 3;
    let currentPromise;
    currentPromise = (async () => {
        let result = false;
        let deferredByTempLength = false;
        let supersedeRetries = 0;
        try {
            while (true) {
                settingsSaveQueued = false;
                const outcome = await saveSettingsNowInternal(loopCounter);
                result = outcome.saved;
                deferredByTempLength = outcome.deferredByTempLength;
                if (!result && outcome.supersededByNativeWrite) {
                    if (supersedeRetries < MAX_NATIVE_SUPERSEDE_RETRIES) {
                        supersedeRetries += 1;
                        continue;
                    }
                    console.error('Error saving settings: superseded by repeated native global writes');
                    toastr.error(t`Settings changed outside this page. Reload before saving again to prevent data loss.`, t`Settings could not be saved`);
                    break;
                }
                if (settingsSaveQueued && result) {
                    continue;
                }
                break;
            }
            if (result === false) {
                if (deferredByTempLength) {
                    deferredSettingsSavePromises.add(currentPromise);
                } else {
                    lastFailedSettingsSaveSeq = Math.max(lastFailedSettingsSaveSeq, attemptSeq);
                }
            }
            return result;
        } catch (error) {
            lastFailedSettingsSaveSeq = Math.max(lastFailedSettingsSaveSeq, attemptSeq);
            throw error;
        } finally {
            if (activeSettingsSaveSeq === attemptSeq) {
                activeSettingsSaveSeq = 0;
            }
            settingsSavePromise = null;
            settingsSaveQueued = false;
        }
    })();
    settingsSavePromise = currentPromise;

    return currentPromise;
}

async function saveSettingsNowInternal(loopCounter = 0) {
    if (isSyncReloadPending()) {
        console.warn('Skipping settings save while sync owns the page reload.');
        return { saved: false, deferredByTempLength: false, supersededByNativeWrite: false };
    }
    if (!settingsReady) {
        console.warn('Settings not ready, scheduling another save');
        saveSettingsDebounced();
        return { saved: false, deferredByTempLength: false, supersededByNativeWrite: false };
    }

    const MAX_RETRIES = 3;
    if (TempResponseLength.isCustomized()) {
        if (loopCounter < MAX_RETRIES) {
            console.warn('Response length is currently being overridden, scheduling another save');
            saveSettingsDebounced(++loopCounter);
            return { saved: false, deferredByTempLength: true, supersededByNativeWrite: false };
        }
        console.error('Response length is currently being overridden, but the save loop has reached the maximum number of retries');
        TempResponseLength.restore(null);
    }

    const payload = {
        firstRun: firstRun,
        accountStorage: accountStorage.getState(),
        currentVersion: currentVersion,
        username: name1,
        active_character: active_character,
        active_group: active_group,
        user_avatar: user_avatar,
        main_api: main_api,
        world_info_settings: getWorldInfoSettings(),
        swipes: swipes,
        power_user: power_user,
        extension_settings: extension_settings,
        tags: tags,
        tag_map: tag_map,
        oai_settings: oai_settings,
        background: background_settings,
        proxies: proxies,
        selected_proxy: selected_proxy,
    };

    try {
        const result = await saveSettingsSnapshot(payload, getRequestHeaders(), {
            onDrainedGlobalVariables: (previousCommittedGlobals, authoritativeGlobals) => {
                applyReconciledGlobalVariablesUpdate(previousCommittedGlobals, authoritativeGlobals);
            },
        });
        settings = payload;
        await eventSource.emit(event_types.SETTINGS_UPDATED);
        if (result.personaErrors) {
            for (const [id, message] of Object.entries(result.personaErrors)) {
                toastr.error(`${id}: ${message}`, t`Persona could not be saved`);
            }
        }
        return { saved: true, deferredByTempLength: false, supersededByNativeWrite: false };
    } catch (error) {
        if (isSettingsConflictError(error) && error.supersededByNativeWrite) {
            return { saved: false, deferredByTempLength: false, supersededByNativeWrite: true };
        }
        console.error('Error saving settings:', error);
        if (isSettingsConflictError(error)) {
            toastr.error(t`Settings changed outside this page. Reload before saving again to prevent data loss.`, t`Settings could not be saved`);
        } else {
            toastr.error(t`Check the server connection and reload the page to prevent data loss.`, t`Settings could not be saved`);
        }
        return { saved: false, deferredByTempLength: false, supersededByNativeWrite: false };
    }
}

export function selectRightMenuWithAnimation(selectedMenuId) {
    const displayModes = {
        'rm_group_chats_block': 'flex',
        'rm_api_block': 'grid',
        'rm_characters_block': 'flex',
    };
    setElementDisplayVisible(document.getElementById('result_info'), selectedMenuId === 'rm_ch_create_block');
    document.querySelectorAll('#right-nav-panel .right_menu').forEach((menu) => {
        $(menu).css('display', 'none');

        if (selectedMenuId && selectedMenuId.replace('#', '') === menu.id) {
            const mode = displayModes[menu.id] ?? 'block';
            $(menu).css('display', mode);
            $(menu).css('opacity', 0.0);
            $(menu).transition({
                opacity: 1.0,
                duration: animation_duration,
                easing: animation_easing,
                complete: function () { },
            });
        }
    });
}

export function select_rm_info(type, charId, previousCharId = null) {
    if (!type) {
        toastr.error(t`Invalid process (no 'type')`);
        return;
    }
    if (type !== 'group_create') {
        var displayName = String(charId).replace('.png', '');
    }

    if (type === 'char_delete') {
        toastr.warning(t`Character Deleted: ${displayName}`);
    }
    if (type === 'char_create') {
        toastr.success(t`Character Created: ${displayName}`);
    }
    if (type === 'group_create') {
        toastr.success(t`Group Created`);
    }
    if (type === 'group_delete') {
        toastr.warning(t`Group Deleted`);
    }

    if (type === 'char_import') {
        toastr.success(t`Character Imported: ${displayName}`);
    }

    selectRightMenuWithAnimation('rm_characters_block');

    // Set a timeout so multiple flashes don't overlap
    clearTimeout(importFlashTimeout);
    importFlashTimeout = setTimeout(function () {
        if (type === 'char_import' || type === 'char_create' || type === 'char_import_no_toast') {
            // Find the page at which the character is located
            const avatarFileName = charId;
            const charData = getEntitiesList({ doFilter: true });
            const charIndex = charData.findIndex((x) => x?.item?.avatar?.startsWith(avatarFileName));

            if (charIndex === -1) {
                console.log(`Could not find character ${charId} in the list`);
                return;
            }

            try {
                const page = getPageForItem(charIndex, characterPagination);
                const selector = `#rm_print_characters_block [title*="${avatarFileName}"]`;
                $('#rm_print_characters_pagination').pagination('go', page);

                waitUntilCondition(() => document.querySelector(selector) !== null).then(() => {
                    const element = $(selector).parent();

                    if (element.length === 0) {
                        console.log(`Could not find element for character ${charId}`);
                        return;
                    }

                    const scrollOffset = element.offset().top - element.parent().offset().top;
                    element.parent().scrollTop(scrollOffset);
                    flashHighlight(element, 5000);
                });
            } catch (e) {
                console.error(e);
            }
        }

        if (type === 'group_create') {
            // Find the page at which the character is located
            const charData = getEntitiesList({ doFilter: true });
            const charIndex = charData.findIndex((x) => String(x?.item?.id) === String(charId));

            if (charIndex === -1) {
                console.log(`Could not find group ${charId} in the list`);
                return;
            }

            const page = getPageForItem(charIndex, characterPagination);
            $('#rm_print_characters_pagination').pagination('go', page);
            const selector = `#rm_print_characters_block [grid="${charId}"]`;
            try {
                waitUntilCondition(() => document.querySelector(selector) !== null).then(() => {
                    const element = $(selector);
                    const scrollOffset = element.offset().top - element.parent().offset().top;
                    element.parent().scrollTop(scrollOffset);
                    flashHighlight(element, 5000);
                });
            } catch (e) {
                console.error(e);
            }
        }
    }, 250);

    if (previousCharId) {
        const newId = characters.findIndex((x) => x.avatar == previousCharId);
        if (newId >= 0) {
            setCharacterId(newId);
        }
    }
}

/**
 * Selects the right menu for displaying the character editor.
 * @param {string} chid Character array index
 * @param {object} [param1] Options for the switch
 * @param {boolean} [param1.switchMenu=true] Whether to switch the menu
 */
export function select_selected_character(chid, { switchMenu = true } = {}) {
    //character select
    //console.log('select_selected_character() -- starting with input of -- ' + chid + ' (name:' + characters[chid].name + ')');
    select_rm_create({ switchMenu, populateFields: false });
    switchMenu && setMenuType('character_edit');
    $('#delete_button').css('display', 'flex');
    $('#export_button').css('display', 'flex');

    //create text poles
    $('#rm_button_back').css('display', 'none');
    //$("#character_import_button").css("display", "none");
    $('#create_button').attr('value', 'Save');              // what is the use case for this?
    setElementDisplayVisible(document.getElementById('dupe_button'), true);
    $('#create_button_label').css('display', 'none');
    setElementDisplayVisible(document.getElementById('char_connections_button'), true);

    // Hide the chat scenario button if we're peeking the group member defs
    setElementDisplayVisible(document.getElementById('set_chat_character_settings'), !selected_group);

    // Don't update the navbar name if we're peeking the group member defs
    if (!selected_group) {
        setSelectedCharacterName(characters[chid].name);
    }

    $('#add_avatar_button').val('');

    $('#character_popup-button-h3').text(characters[chid].name);
    $('#character_name_pole').val(characters[chid].name).removeAttr('aria-invalid');
    $('#description_textarea').val(characters[chid].description);
    $('#character_world').val(characters[chid].data?.extensions?.world || '');
    $('#creator_notes_textarea').val(characters[chid].data?.creator_notes || characters[chid].creatorcomment);
    $('#creator_notes_spoiler').html(formatCreatorNotes(characters[chid].data?.creator_notes || characters[chid].creatorcomment, characters[chid].avatar));
    $('#character_version_textarea').val(characters[chid].data?.character_version || '');
    $('#system_prompt_textarea').val(characters[chid].data?.system_prompt || '');
    $('#post_history_instructions_textarea').val(characters[chid].data?.post_history_instructions || '');
    $('#tags_textarea').val(Array.isArray(characters[chid].data?.tags) ? characters[chid].data.tags.join(', ') : '');
    $('#creator_textarea').val(characters[chid].data?.creator);
    $('#personality_textarea').val(characters[chid].personality);
    $('#firstmessage_textarea').val(characters[chid].first_mes);
    $('#scenario_pole').val(characters[chid].scenario);
    $('#depth_prompt_prompt').val(characters[chid].data?.extensions?.depth_prompt?.prompt ?? '');
    $('#depth_prompt_depth').val(characters[chid].data?.extensions?.depth_prompt?.depth ?? depth_prompt_depth_default);
    $('#depth_prompt_role').val(characters[chid].data?.extensions?.depth_prompt?.role ?? depth_prompt_role_default);
    $('#talkativeness_slider').val(characters[chid].talkativeness || talkativeness_default);
    $('#mes_example_textarea').val(characters[chid].mes_example);
    $('#selected_chat_pole').val(characters[chid].chat);
    $('#create_date_pole').val(timestampToMoment(characters[chid].create_date).toISOString());
    $('#avatar_url_pole').val(characters[chid].avatar);
    $('#chat_import_avatar_url').val(characters[chid].avatar);
    $('#chat_import_character_name').val(characters[chid].name);
    $('#character_json_data').val(characters[chid].json_data);

    updateFavButtonState(characters[chid].fav || characters[chid].fav == 'true');

    const avatarUrl = characters[chid].avatar != 'none' ? getThumbnailUrl('avatar', characters[chid].avatar) : default_avatar;
    $('#avatar_load_preview').attr('src', avatarUrl);
    $('.open_alternate_greetings').data('chid', chid);
    $('#set_character_world').data('chid', chid);
    setWorldInfoButtonClass(chid);
    checkEmbeddedWorld(chid);

    $('#name_div').removeClass('displayBlock');
    $('#name_div').addClass('displayNone');
    $('#renameCharButton').css('display', '');

    $('#form_create').attr('actiontype', 'editcharacter');
    document.querySelectorAll('.form_create_bottom_buttons_block .chat_lorebook_button').forEach((el) => {
        setElementDisplayVisible(el, true);
    });

    const externalMediaState = isExternalMediaAllowed();
    setElementDisplayVisible(document.getElementById('character_open_media_overrides'), !selected_group);
    setElementDisplayVisible(document.getElementById('character_media_allowed_icon'), externalMediaState);
    setElementDisplayVisible(document.getElementById('character_media_forbidden_icon'), !externalMediaState);

    // Update some stuff about the char management dropdown
    $('#character_source').attr('disabled', !getCharacterSource(chid) ? '' : null);

    eventSource.emit(event_types.CHARACTER_EDITOR_OPENED, chid);

    saveSettingsDebounced();
}

/**
 * Selects the right menu for creating a new character.
 * @param {object} [options] Options for the switch
 * @param {boolean} [options.switchMenu=true] Whether to switch the menu
 */
function select_rm_create({ switchMenu = true, populateFields = true } = {}) {
    switchMenu && setMenuType('create');

    //console.log('select_rm_Create() -- selected button: '+selected_button);
    if (selected_button == 'create' && create_save.avatar) {
        const addAvatarInput = /** @type {HTMLInputElement} */ ($('#add_avatar_button').get(0));
        addAvatarInput.files = create_save.avatar;
        read_avatar_load(addAvatarInput);
    }

    switchMenu && selectRightMenuWithAnimation('rm_ch_create_block');

    $('#delete_button_div').css('display', 'none');
    $('#character_import_button').css('display', '');
    $('#avatar_div').css('display', 'flex');

    if (!populateFields) {
        return;
    }

    $('#set_chat_character_settings').hide();
    $('#delete_button').css('display', 'none');
    $('#export_button').css('display', 'none');
    $('#create_button_label').css('display', '');
    $('#create_button').attr('value', 'Create');
    $('#dupe_button').hide();
    $('#char_connections_button').hide();

    //create text poles
    $('#rm_button_back').css('display', '');
    $('#character_popup-button-h3').text('Create character');
    $('#character_name_pole').val(create_save.name).removeAttr('aria-invalid');
    $('#description_textarea').val(create_save.description);
    $('#character_world').val(create_save.world);
    $('#creator_notes_textarea').val(create_save.creator_notes);
    $('#creator_notes_spoiler').html(formatCreatorNotes(create_save.creator_notes, ''));
    $('#post_history_instructions_textarea').val(create_save.post_history_instructions);
    $('#system_prompt_textarea').val(create_save.system_prompt);
    $('#tags_textarea').val(create_save.tags);
    $('#creator_textarea').val(create_save.creator);
    $('#character_version_textarea').val(create_save.character_version);
    $('#personality_textarea').val(create_save.personality);
    $('#firstmessage_textarea').val(create_save.first_message);
    $('#talkativeness_slider').val(create_save.talkativeness);
    $('#scenario_pole').val(create_save.scenario);
    $('#depth_prompt_prompt').val(create_save.depth_prompt_prompt);
    $('#depth_prompt_depth').val(create_save.depth_prompt_depth);
    $('#depth_prompt_role').val(create_save.depth_prompt_role);
    $('#mes_example_textarea').val(create_save.mes_example);
    $('#character_json_data').val('');
    $('#avatar_div').css('display', 'flex');
    $('#avatar_load_preview').attr('src', default_avatar);
    $('#renameCharButton').css('display', 'none');
    $('#name_div').removeClass('displayNone');
    $('#name_div').addClass('displayBlock');
    $('.open_alternate_greetings').data('chid', -1);
    $('#set_character_world').data('chid', -1);
    setWorldInfoButtonClass(undefined, !!create_save.world);
    updateFavButtonState(false);
    checkEmbeddedWorld();

    $('#form_create').attr('actiontype', 'createcharacter');
    $('.form_create_bottom_buttons_block .chat_lorebook_button').hide();
    $('#character_open_media_overrides').hide();
}

function select_rm_characters() {
    const doFullRefresh = menu_type === 'characters';
    setMenuType('characters');
    selectRightMenuWithAnimation('rm_characters_block');
    printCharacters(doFullRefresh);
}

/**
 * Sets a prompt injection to insert custom text into any outgoing prompt. For use in UI extensions.
 * @param {string} key Prompt injection id.
 * @param {string} value Prompt injection value.
 * @param {number} position Insertion position. 0 is after story string, 1 is in-chat with custom depth.
 * @param {number} depth Insertion depth. 0 represets the last message in context. Expected values up to MAX_INJECTION_DEPTH.
 * @param {number} role Extension prompt role. Defaults to SYSTEM.
 * @param {boolean} scan Should the prompt be included in the world info scan.
 * @param {(function(): Promise<boolean>|boolean)} filter Filter function to determine if the prompt should be injected.
 */
export function setExtensionPrompt(key, value, position, depth, scan = false, role = extension_prompt_roles.SYSTEM, filter = null) {
    extension_prompts[key] = {
        value: String(value),
        position: Number(position),
        depth: Number(depth),
        scan: !!scan,
        role: Number(role ?? extension_prompt_roles.SYSTEM),
        filter: filter,
    };
}

/**
 * Gets a enum value of the extension prompt role by its name.
 * @param {string} roleName The name of the extension prompt role.
 * @returns {number} The role id of the extension prompt.
 */
export function getExtensionPromptRoleByName(roleName) {
    // If the role is already a valid number, return it
    if (typeof roleName === 'number' && Object.values(extension_prompt_roles).includes(roleName)) {
        return roleName;
    }

    switch (roleName) {
        case 'system':
            return extension_prompt_roles.SYSTEM;
        case 'user':
            return extension_prompt_roles.USER;
        case 'assistant':
            return extension_prompt_roles.ASSISTANT;
    }

    // Skill issue?
    return extension_prompt_roles.SYSTEM;
}

/**
 * Removes all char A/N prompt injections from the chat.
 * To clean up when switching from groups to solo and vice versa.
 */
export function removeDepthPrompts() {
    for (const key of Object.keys(extension_prompts)) {
        if (key.startsWith(inject_ids.DEPTH_PROMPT)) {
            delete extension_prompts[key];
        }
    }
}

/**
 * Adds or updates the metadata for the currently active chat.
 * @param {Object} newValues An object with collection of new values to be added into the metadata.
 * @param {boolean} reset Should a metadata be reset by this call.
 */
export function updateChatMetadata(newValues, reset) {
    if (reset) {
        bumpActiveChatSessionEpoch();
    } else if (newValues && typeof newValues === 'object'
        && ('variables' in newValues || 'timed_world_info' in newValues || 'timedWorldInfo' in newValues || 'extensions' in newValues)) {
        bumpChatStateMutationEpoch();
    }
    chat_metadata = reset ? { ...newValues } : { ...chat_metadata, ...newValues };
}


/**
 * Updates the state of the favorite button based on the provided state.
 * @param {boolean} state Whether the favorite button should be on or off.
 */
function updateFavButtonState(state) {
    // Update global state of the flag
    // TODO: This is bad and needs to be refactored.
    fav_ch_checked = state;
    $('#fav_checkbox').prop('checked', state);
    $('#favorite_button').toggleClass('fav_on', state).attr('aria-pressed', String(state));
    $('#favorite_button').toggleClass('fav_off', !state);
}

export async function setCharacterSettingsOverrides() {
    if (!selected_group && (this_chid === undefined || !characters[this_chid])) {
        console.warn('setCharacterSettingsOverrides() -- no selected group or character');
        return;
    }

    const scenarioOverrideValue = chat_metadata.scenario || '';
    const exampleMessagesValue = chat_metadata.mes_example || '';
    const systemPromptValue = chat_metadata.system_prompt || '';
    const isGroup = !!selected_group;

    const $template = $(await renderTemplateAsync('scenarioOverride'));
    $template.find('[data-group="true"]').toggle(isGroup);
    $template.find('[data-character="true"]').toggle(!isGroup);
    const pendingChanges = {
        scenario: scenarioOverrideValue,
        examples: exampleMessagesValue,
        system_prompt: systemPromptValue,
    };

    // Keep edits local until the popup is closed/confirmed
    const $scenario = $template.find('.chat_scenario');
    $scenario.val(scenarioOverrideValue).on('input', function () {
        pendingChanges.scenario = String($(this).val());
    });
    const $examples = $template.find('.chat_examples');
    $examples.val(exampleMessagesValue).on('input', function () {
        pendingChanges.examples = String($(this).val());
    });
    const $systemPrompt = $template.find('.chat_system_prompt');
    $systemPrompt.val(systemPromptValue).on('input', function () {
        pendingChanges.system_prompt = String($(this).val());
    });

    $template.find('.remove_scenario_override').on('click', async function () {
        const confirm = await Popup.show.confirm(t`Are you sure you want to remove all overrides?`, t`This action cannot be undone.`);
        if (!confirm) {
            return;
        }

        $scenario.val('');
        pendingChanges.scenario = '';
        $examples.val('');
        pendingChanges.examples = '';
        $systemPrompt.val('');
        pendingChanges.system_prompt = '';
    });

    // Wait for popup close/confirm.
    await callGenericPopup($template, POPUP_TYPE.TEXT, '', {
        label: $template.find('h3')[0],
        wide: true,
        large: true,
        allowVerticalScrolling: true,
    });

    chat_metadata.scenario = pendingChanges.scenario;
    chat_metadata.mes_example = pendingChanges.examples;
    chat_metadata.system_prompt = pendingChanges.system_prompt;
    await saveMetadata();
}

/**
 * Displays a blocking popup with a given text and type.
 * @param {JQuery<HTMLElement>|string|Element} text - Text to display in the popup.
 * @param {string} type
 * @param {string} inputValue - Value to set the input to.
 * @param {PopupOptions} options - Options for the popup.
 * @typedef {{okButton?: string, rows?: number, wide?: boolean, wider?: boolean, large?: boolean, allowHorizontalScrolling?: boolean, allowVerticalScrolling?: boolean, cropAspect?: number }} PopupOptions - Options for the popup.
 * @returns {Promise<any>} A promise that resolves when the popup is closed.
 * @deprecated Use `callGenericPopup` instead.
 */
export function callPopup(text, type, inputValue = '', { okButton, rows, wide, wider, large, allowHorizontalScrolling, allowVerticalScrolling, cropAspect } = {}) {
    function getOkButtonText() {
        if (['text', 'char_not_selected'].includes(popup_type)) {
            $dialoguePopupCancel.css('display', 'none');
            return okButton ?? t`Ok`;
        } else if (['delete_extension'].includes(popup_type)) {
            return okButton ?? t`Ok`;
        } else if (['new_chat', 'confirm'].includes(popup_type)) {
            return okButton ?? t`Yes`;
        } else if (['input'].includes(popup_type)) {
            return okButton ?? t`Save`;
        }
        return okButton ?? t`Delete`;
    }

    dialogueCloseStop = true;
    if (type) {
        popup_type = type;
    }

    const $dialoguePopup = $('#dialogue_popup');
    const $dialoguePopupCancel = $('#dialogue_popup_cancel');
    const $dialoguePopupOk = $('#dialogue_popup_ok');
    const $dialoguePopupInput = $('#dialogue_popup_input');
    const $dialoguePopupText = $('#dialogue_popup_text');
    const $shadowPopup = $('#shadow_popup');

    $dialoguePopup.toggleClass('wide_dialogue_popup', !!wide)
        .toggleClass('wider_dialogue_popup', !!wider)
        .toggleClass('large_dialogue_popup', !!large)
        .toggleClass('horizontal_scrolling_dialogue_popup', !!allowHorizontalScrolling)
        .toggleClass('vertical_scrolling_dialogue_popup', !!allowVerticalScrolling);

    $dialoguePopupCancel.css('display', 'inline-block');
    $dialoguePopupOk.text(getOkButtonText());
    $dialoguePopupInput.toggle(popup_type === 'input').val(inputValue).attr('rows', rows ?? 1);
    $dialoguePopupText.empty().append(text);
    $shadowPopup.css('display', 'block');

    if (popup_type == 'input') {
        $dialoguePopupInput.trigger('focus');
    }

    $shadowPopup.transition({
        opacity: 1,
        duration: animation_duration,
        easing: animation_easing,
    });

    return new Promise((resolve) => {
        dialogueResolve = resolve;
    });
}

export async function saveMetadata() {
    if (selected_group) {
        return saveGroupMetadata(selected_group);
    }
    if (this_chid === undefined) {
        return;
    }

    const character = characters[this_chid];
    if (!character?.chat) {
        return;
    }
    const pinnedCharacterName = character.name;
    const pinnedAvatarUrl = character.avatar;
    const pinnedFileName = character.chat;
    const pinnedMetadata = structuredClone(persistedChatMetadata());
    const pinnedChatSnapshot = chat.slice();
    const commitContext = captureVariableProjectionCommitContext(pinnedChatSnapshot);
    const revisionSession = tryCaptureCharacterRevisionSession({
        characterName: pinnedCharacterName,
        avatarUrl: pinnedAvatarUrl,
        fileName: pinnedFileName,
    });
    if (!revisionSession) {
        console.warn('saveMetadata skipped because the active chat has not finished loading');
        return;
    }
    return enqueueChatSave(async () => {
        const projection = await runChatSave({
            title: t`Chat could not be saved`,
            revisionSession,
            save: async () => {
                const target = buildCharacterChatTarget({
                    characterName: pinnedCharacterName,
                    avatarUrl: pinnedAvatarUrl,
                    fileName: pinnedFileName,
                });
                const activeRevision = getActiveChatRevision(target);
                if (Number.isSafeInteger(activeRevision) && activeRevision >= 1) {
                    try {
                        return await updateChatMetadataDirect({
                            target,
                            chatMetadata: pinnedMetadata,
                            revisionSession,
                        });
                    } catch (error) {
                        if (!isUnsupportedChatCommandError(error)) {
                            throw error;
                        }
                    }
                }
                return await saveCharacterChatMetadata({
                    characterName: pinnedCharacterName,
                    avatarUrl: pinnedAvatarUrl,
                    fileName: pinnedFileName,
                    chatMetadata: pinnedMetadata,
                    revisionSession,
                });
            },
            recover: () => {
                const fallbackPayload = [
                    { chat_metadata: pinnedMetadata, user_name: 'unused', character_name: 'unused' },
                    ...freezeChatMessagesSnapshot(pinnedChatSnapshot),
                ];
                return saveChatUnsafe({
                    force: true,
                    pinned: {
                        character,
                        characterName: pinnedCharacterName,
                        avatarUrl: pinnedAvatarUrl,
                        fileName: pinnedFileName,
                        payload: fallbackPayload,
                        commitContext,
                        revisionSession,
                    },
                });
            },
        });
        applyCommittedVariableProjection(projection, commitContext);
        return projection;
    }, {
        scope: 'metadata',
        chatRef: commitContext.chatRef,
        revisionSession,
        committedMetadata: pinnedMetadata,
    });
}

export async function saveChatConditional(commitReason = CHAT_COMMIT_REASON.MUTATION) {
    // A full save includes all pending chat and metadata edits; later edits schedule new saves.
    cancelDebouncedChatSave();
    cancelDebouncedMetadataSave();

    const savePromise = selected_group
        ? saveGroupChat(selected_group, true, false, commitReason)
        : saveChat({ commitReason });

    // Keep itemized prompt persistence serialized with chat writes to avoid
    // chat switches corrupting per-chat IndexedDB state, without letting its
    // auxiliary success mask a failed primary chat save.
    const chatId = getCurrentChatId();
    const itemizedPromptsSnapshot = captureItemizedPromptsSaveSnapshot(chatId);
    const postSavePromise = enqueueChatSave(() => saveItemizedPrompts(chatId, {
        entriesSnapshot: itemizedPromptsSnapshot,
        cloneFromActive: false,
    }), { trackFailure: false });

    await Promise.all([savePromise, postSavePromise, saveTokenCache()]);
}

/**
 * Saves the chat to the server.
 * @param {FormData} formData Form data to send to the server.
 * @param {object} [options={}] Options for the import
 * @param {boolean} [options.refresh] Whether to refresh the group chat list after import
 * @returns {Promise<string[]>} List of imported file names.
 */
export async function importCharacterChat(formData, { refresh = true } = {}) {
    try {
        const data = await importCharacterChatFromForm(formData);
        if (data?.res && refresh) {
            await displayPastChats();
        }
        return data?.fileNames || [];
    } catch (error) {
        console.error('Failed to import character chat:', error);
        return [];
    }
}

export function setGenerationProgress(progress) {
    if (!progress) {
        $('#send_textarea').css({ 'background': '', 'transition': '' });
    } else {
        $('#send_textarea').css({
            'background': `linear-gradient(90deg, #008000d6 ${progress}%, transparent ${progress}%)`,
            'transition': '0.25s ease-in-out',
        });
    }
}

export function cancelTtsPlay() {
    if ('speechSynthesis' in window) {
        speechSynthesis.cancel();
    }
}

async function openCharacterWorldPopup() {
    const chid = $('#set_character_world').data('chid');
    if (menu_type != 'create' && chid === undefined) {
        toastr.error('Does not have an Id for this character in world select menu.');
        return;
    }

    // TODO: Maybe make this utility function not use the window context?
    const fileName = getCharaFilename(chid);
    const charName = (menu_type == 'create' ? create_save.name : characters[chid]?.data?.name) || 'Nameless';
    const worldId = (menu_type == 'create' ? create_save.world : characters[chid]?.data?.extensions?.world) || '';
    const template = cloneTemplateElement('#character_world_template', '.character_world');
    template.find('.character_name').text(charName);

    // --- Event Handlers ---
    async function handlePrimaryWorldSelect() {
        const selectedValue = $(this).val();
        const worldIndex = selectedValue !== '' ? Number(selectedValue) : NaN;
        const name = !isNaN(worldIndex) ? world_names[worldIndex] : '';
        await charUpdatePrimaryWorld(name);
    }

    function handleExtrasWorldSelect(evt) {
        const el = evt?.currentTarget ?? this;
        const selectedValues = $(el).val();
        const selected = Array.isArray(selectedValues) ? selectedValues : [];
        const fileName = getCharaFilename(null, {});
        const nextList = selected.map(i => world_names[i]).filter(Boolean);
        charSetAuxWorlds(fileName, nextList);
    }

    // --- Populate Dropdowns ---
    // Append to primary dropdown.
    const primarySelect = template.find('.character_world_info_selector');
    setAriaRelation(primarySelect[0], 'labelledby', template.find('h4')[0]);
    world_names.forEach((item, i) => {
        primarySelect.append(new Option(item, String(i), item === worldId, item === worldId));
    });

    // Append to extras dropdown.
    const extrasSelect = template.find('.character_extra_world_info_selector');
    setAriaRelation(extrasSelect[0], 'labelledby', template.find('h4')[1]);
    const existingCharLore = world_info.charLore?.find((e) => e.name === fileName);
    world_names.forEach((item, i) => {
        const array = (menu_type == 'create' ? create_save.extra_books : existingCharLore?.extraBooks);
        const isSelected = !!array?.includes(item);
        extrasSelect.append(new Option(item, String(i), isSelected, isSelected));
    });

    // Not needed on mobile.
    if (!isMobile()) {
        await ensureSelect2Loaded();
    }

    const popup = new Popup(template, POPUP_TYPE.TEXT, '', {
        label: template.find('h3')[0],
        onOpen: function (popup) {
            const popupDialog = $(popup.dlg);

            primarySelect.on('change', handlePrimaryWorldSelect);
            extrasSelect.on('change', handleExtrasWorldSelect);

            // Not needed on mobile.
            if (!isMobile()) {
                extrasSelect.select2({
                    width: '100%',
                    placeholder: t`No auxiliary Lorebooks set. Click here to select.`,
                    allowClear: true,
                    closeOnSelect: false,
                    dropdownParent: popupDialog,
                });
            }
        },
    });

    await popup.show();
}

function openAlternateGreetings() {
    const chid = $('.open_alternate_greetings').data('chid');
    if (menu_type !== 'create' && chid === undefined) {
        toastr.error('Does not have an Id for this character in editor menu.');
        return;
    }
    if (characters[chid] && !Array.isArray(characters[chid].data.alternate_greetings)) {
        characters[chid].data.alternate_greetings = [];
    }

    const template = cloneTemplateElement('#alternate_greetings_template', '.alternate_grettings');
    const list = template.find('.alternate_greetings_list')[0];
    const hint = template.find('.alternate_grettings_hint');
    const addButton = template.find('.add_alternate_greeting')[0];
    const getArray = () => menu_type === 'create' ? create_save.alternate_greetings : characters[chid].data.alternate_greetings;
    const sorter = initSortableList(list, syncGreetings, item => item.querySelector('summary strong'));

    function syncGreetings() {
        const blocks = Array.from(list.children);
        const array = getArray();
        array.splice(0, array.length, ...blocks.map(block => block.querySelector('textarea').value));
        blocks.forEach((block, index) => { block.querySelector('.greeting_index').textContent = String(index + 1); });
        hint.toggle(blocks.length === 0);
    }

    function addGreeting(greeting) {
        const block = cloneTemplateElement('#alternate_greeting_form_template', '.alternate_greeting')[0];
        const textarea = block.querySelector('textarea');
        ensureElementId(textarea);
        textarea.value = greeting;
        textarea.addEventListener('input', () => {
            getArray()[Array.from(list.children).indexOf(block)] = textarea.value;
        });
        block.querySelector('.editor_maximize').setAttribute('data-for', textarea.id);
        const title = block.querySelector('summary strong');
        setAriaRelation(textarea, 'labelledby', title);
        setAriaRelation(textarea, 'describedby', template.find('.alternate_greetings_description')[0]);
        for (const button of block.querySelectorAll('button')) setAriaRelation(button, 'labelledby', button, title);
        const deleteButton = block.querySelector('.delete_alternate_greeting');
        deleteButton.before(...sorter.addItem(block));
        deleteButton.addEventListener('click', async () => {
            if (!await Popup.show.confirm(t`Are you sure you want to delete this alternate greeting?`)) return;
            const index = Array.from(list.children).indexOf(block);
            block.remove();
            syncGreetings();
            const neighbor = list.children[Math.min(index, list.children.length - 1)];
            (neighbor?.querySelector('summary') ?? addButton).focus();
        });
        list.append(block);
        return textarea;
    }

    for (const greeting of getArray()) addGreeting(greeting);
    syncGreetings();
    addButton.addEventListener('click', () => {
        const textarea = addGreeting('');
        syncGreetings();
        textarea.focus();
        list.scrollTop = list.scrollHeight;
    });

    const popup = new Popup(template, POPUP_TYPE.TEXT, '', {
        label: template.find('h3')[0],
        wide: true,
        large: true,
        allowVerticalScrolling: true,
        onClose: async () => {
            if (menu_type !== 'create') await createOrEditCharacter();
        },
    });
    popup.show();
}

/**
 * Creates or edits a character based on the form data.
 * @param {Event} [e] Event that triggered the function call.
 */
export async function createOrEditCharacter(e) {
    if (!settingsReady) {
        console.warn('Settings not ready, aborting character creation/editing.');
        return;
    }

    $('#rm_info_avatar').html('');
    const formData = new FormData(/** @type {HTMLFormElement} */($('#form_create').get(0)));
    formData.set('fav', String(fav_ch_checked));
    const isNewChat = e instanceof CustomEvent && e.type === 'newChat';

    const rawFile = formData.get('avatar');
    if (rawFile instanceof File) {
        const convertedFile = await ensureImageFormatSupported(rawFile);
        formData.set('avatar', convertedFile);
    }

    if ($('#form_create').attr('actiontype') == 'createcharacter') {
        if (String($('#character_name_pole').val()).length === 0) {
            $('#character_name_pole').attr('aria-invalid', 'true').trigger('focus');
            toastr.error(t`Name is required`);
            return;
        }
        if (is_group_generating || is_send_press) {
            toastr.error(t`Cannot create characters while generating. Stop the request and try again.`, t`Creation aborted`);
            return;
        }
        try {
            //if the character name text area isn't empty (only posible when creating a new character)
            formData.delete('alternate_greetings');
            for (const value of create_save.alternate_greetings) {
                formData.append('alternate_greetings', value);
            }

            formData.append('extensions', JSON.stringify(create_save.extensions));

            const createResult = await createCharacter(formData, crop_data != undefined ? { crop: crop_data } : {});
            const createWarnings = Array.isArray(createResult?.warnings)
                ? createResult.warnings
                    .map(warning => (typeof warning === 'string' ? warning : warning?.code))
                    .filter(Boolean)
                : [];
            const avatarId = String(createResult?.avatar || '');

            setCharacterPopupOpen(false);
            const fields = [
                { id: '#character_name_pole', callback: value => create_save.name = value },
                { id: '#description_textarea', callback: value => create_save.description = value },
                { id: '#creator_notes_textarea', callback: value => create_save.creator_notes = value },
                { id: '#character_version_textarea', callback: value => create_save.character_version = value },
                { id: '#post_history_instructions_textarea', callback: value => create_save.post_history_instructions = value },
                { id: '#system_prompt_textarea', callback: value => create_save.system_prompt = value },
                { id: '#tags_textarea', callback: value => create_save.tags = value },
                { id: '#creator_textarea', callback: value => create_save.creator = value },
                { id: '#personality_textarea', callback: value => create_save.personality = value },
                { id: '#firstmessage_textarea', callback: value => create_save.first_message = value },
                { id: '#talkativeness_slider', callback: value => create_save.talkativeness = value, defaultValue: talkativeness_default },
                { id: '#scenario_pole', callback: value => create_save.scenario = value },
                { id: '#depth_prompt_prompt', callback: value => create_save.depth_prompt_prompt = value },
                { id: '#depth_prompt_depth', callback: value => create_save.depth_prompt_depth = value, defaultValue: depth_prompt_depth_default },
                { id: '#depth_prompt_role', callback: value => create_save.depth_prompt_role = value, defaultValue: depth_prompt_role_default },
                { id: '#mes_example_textarea', callback: value => create_save.mes_example = value },
                { id: '#character_json_data', callback: () => { } },
                { id: '#alternate_greetings_template', callback: value => create_save.alternate_greetings = value, defaultValue: [] },
                { id: '#character_world', callback: value => create_save.world = value },
                { id: '#_character_extensions_fake', callback: value => create_save.extensions = {} },
            ];

            fields.forEach(field => {
                const fieldValue = field.defaultValue !== undefined ? field.defaultValue : '';
                $(field.id).val(fieldValue);
                field.callback && field.callback(fieldValue);
            });

            if (Array.isArray(create_save.extra_books) && create_save.extra_books.length > 0) {
                const fileName = getCharaFilename(null, { manualAvatarKey: avatarId });
                const charLore = world_info.charLore ?? [];
                charLore.push({ name: fileName, extraBooks: create_save.extra_books });
                Object.assign(world_info, { charLore: charLore });
                saveSettingsDebounced();
            }
            create_save.extra_books = [];

            $('#character_popup-button-h3').text('Create character');

            create_save.avatar = null;

            $('#add_avatar_button').replaceWith(
                $('#add_avatar_button').val('').clone(true),
            );

            let oldSelectedChar = null;
            if (this_chid !== undefined) {
                oldSelectedChar = characters[this_chid].avatar;
            }

            console.log(`new avatar id: ${avatarId}`);
            if (createWarnings.includes(CHARACTER_CREATE_WARNINGS.AVATAR_IMPORT_FAILED)) {
                toastr.warning(t`Character created, but avatar import had a recoverable issue. Check the avatar and re-upload if needed.`);
            }
            createTagMapFromList('#tagList', avatarId);
            await getCharacters();

            select_rm_info('char_create', avatarId, oldSelectedChar);

            crop_data = undefined;
        } catch (error) {
            console.error('Error creating character', error);
            toastr.error(t`Failed to create character`);
        }
    } else {
        try {
            formData.delete('alternate_greetings');
            const chid = $('.open_alternate_greetings').data('chid');
            if (characters[chid] && Array.isArray(characters[chid]?.data?.alternate_greetings)) {
                for (const value of characters[chid].data.alternate_greetings) {
                    formData.append('alternate_greetings', value);
                }
            }

            await editCharacter(formData, crop_data != undefined ? { crop: crop_data } : {});

            await getOneCharacter(formData.get('avatar_url'));
            favsToHotswap(); // Update fav state

            $('#add_avatar_button').replaceWith(
                $('#add_avatar_button').val('').clone(true),
            );
            $('#create_button').attr('value', 'Save');
            crop_data = undefined;
            await eventSource.emit(event_types.CHARACTER_EDITED, { detail: { id: this_chid, character: characters[this_chid] } });

            // Recreate the chat if it hasn't been used at least once (i.e. with continue).
            const message = getFirstMessage();
            const shouldRegenerateMessage =
                !isNewChat &&
                message.mes &&
                !selected_group &&
                !chat_metadata.tainted &&
                (chat.length === 0 || (chat.length === 1 && !chat[0].is_user && !chat[0].is_system));

            if (shouldRegenerateMessage) {
                let messageId;
                await withChatSurfaceStructureMutation(async () => {
                    replaceChatContents([message], { preserveRevision: true });
                    messageId = (chat.length - 1);
                    await eventSource.emit(event_types.MESSAGE_RECEIVED, messageId, 'first_message');
                    await clearChat();
                    await printMessages();
                });
                await finalizeMessageContent(messageId, event_types.CHARACTER_MESSAGE_RENDERED, 'first_message');
                await saveChatConditional();
            }
        } catch (error) {
            console.log(error);
            toastr.error(t`Something went wrong while saving the character, or the image file provided was in an invalid format. Double check that the image is not a webp.`);
        }
    }
}

/**
 * Imports character files and completes their lorebook adoption and post-import steps.
 * @param {(File|StagedFile)[]} files Array of files to process
 * @param {Map<File|StagedFile, string>} [data] Extra data to pass to the import function
 * @param {{ replacement?: boolean }} [options] Internal import intent
 * @returns {Promise<void>}
 */
export async function processDroppedFiles(files, data = new Map(), { replacement = false } = {}) {
    if (is_group_generating || is_send_press) {
        toastr.error(t`Cannot import characters while generating. Stop the request and try again.`, t`Import aborted`);
        throw new Error('Cannot import character while generating');
    }
    try {
        await flushWorldInfoSaves('import_character_lorebook');
    } catch (error) {
        toastr.error(error?.message, t`Import aborted`);
        throw error;
    }

    const avatarFileNames = [];
    pauseImportedCharacterAgentAssetQueue();
    try {
        for (const file of files) {
            const preservedName = data instanceof Map && data.get(file);
            const imported = await importCharacter(file, { preserveFileName: preservedName, replacement });
            if (imported) {
                avatarFileNames.push(imported.avatarFileName);
                try {
                    await completeCharacterLorebookAdoption(imported.avatarFileName, imported.lorebook, { notify: imported.replaced });
                } catch (error) {
                    console.warn('Character imported, but its lorebook adoption could not be completed:', error);
                    toastr.warning(error?.message, t`Character imported; lorebook import failed`);
                }
            }
        }

        if (avatarFileNames.length > 0) {
            try {
                await importCharactersTags(avatarFileNames);
            } catch (error) {
                console.warn('Characters imported, but their tags could not be imported:', error);
                toastr.warning(error?.message, t`Characters imported; tag import failed`);
            }
        }

        if (avatarFileNames.length > 0) {
            try {
                selectImportedChar(avatarFileNames[avatarFileNames.length - 1]);
            } catch (error) {
                console.warn('Characters imported, but the imported character could not be selected:', error);
                toastr.warning(error?.message, t`Characters imported; selection failed`);
            }
        }
    } finally {
        resumeImportedCharacterAgentAssetQueue();
    }
}

/**
 * Imports tags for the given characters
 * @param {string[]} avatarFileNames character avatar filenames whose tags are to import
 */
async function importCharactersTags(avatarFileNames) {
    await getCharacters();
    for (let i = 0; i < avatarFileNames.length; i++) {
        if (power_user.tag_import_setting !== tag_import_setting.NONE) {
            const importedCharacter = characters.find(character => character.avatar === avatarFileNames[i]);
            await importTags(importedCharacter);
        }
    }
}

/**
 * Selects the given imported char
 * @param {string} charId char to select
 */
function selectImportedChar(charId) {
    let oldSelectedChar = null;
    if (this_chid !== undefined) {
        oldSelectedChar = characters[this_chid].avatar;
    }
    select_rm_info('char_import_no_toast', charId, oldSelectedChar);
}

/**
 * Imports a character from a file.
 * @param {File|StagedFile} file File to import
 * @param {object} [options] - Options
 * @param {string} [options.preserveFileName] Whether to preserve original file name
 * @param {Boolean} [options.replacement=false] Whether this import was explicitly requested as a replacement
 * @returns {Promise<TauriTavernCharacterImportResult|undefined>}
 */
async function importCharacter(file, { preserveFileName = '', replacement = false } = {}) {
    const ext = (file instanceof StagedFile ? file.path : file.name).match(/\.(\w+)$/);
    if (!ext || !(['json', 'png', 'yaml', 'yml', 'charx', 'byaf'].includes(ext[1].toLowerCase()))) {
        if (replacement) {
            throw new Error(t`Unsupported file type: ` + file.name);
        }
        toastr.warning(t`Unsupported file type: ` + file.name);
        return;
    }

    const format = ext[1].toLowerCase();
    $('#character_import_file_type').val(format);
    const formData = new FormData();
    if (file instanceof StagedFile) {
        formData.append('staged_path', file.path);
    } else {
        formData.append('avatar', file);
    }
    formData.append('file_type', format);
    formData.append('user_name', name1);
    if (preserveFileName) formData.append('preserved_name', preserveFileName);

    try {
        let data;
        try {
            data = await importCharacterFromForm(formData);
        } catch (error) {
            const details = extractErrorText(error);
            const fallback = error?.status ? `HTTP ${error.status}` : '';
            const reason = details || fallback || t`The file is likely invalid or corrupted.`;
            throw new Error(`Failed to import character: ${reason}`, { cause: error });
        }

        if (data?.error) {
            throw new Error(`Server returned an error: ${data.error}`);
        }

        if (data.file_name !== undefined) {
            const avatarFileName = `${data.file_name}.png`;
            const replaced = Boolean(data.replaced);

            $('#character_search_bar').val('').trigger('input');

            if (replaced) {
                toastr.success(t`Character Replaced: ${String(data.file_name).replace('.png', '')}`);
            } else {
                toastr.success(t`Character Created: ${String(data.file_name).replace('.png', '')}`);
            }
            try {
                enqueueImportedCharacterAgentAssetScan({
                    avatarFileName,
                    label: String(data.file_name).replace('.png', ''),
                    agentAssets: data.agent_assets,
                });
            } catch (error) {
                console.warn('Character imported, but its Agent assets could not be inspected:', error);
                toastr.warning(error?.message, t`Character imported; Agent asset scan failed`);
            }
            return { avatarFileName, replaced, lorebook: data.lorebook };
        }

        if (replacement) {
            throw new Error(t`Failed to replace the character card.`);
        }
    } catch (error) {
        console.error('Error importing character', error);
        if (replacement) {
            throw error;
        }

        const message = error?.message || t`The file is likely invalid or corrupted.`;
        toastr.error(message, t`Could not import character`);
    }
}

async function importFromURL(items, files) {
    for (const item of items) {
        if (item.type === 'text/uri-list') {
            const uriList = await new Promise((resolve) => {
                item.getAsString((uriList) => { resolve(uriList); });
            });
            const uris = uriList.split('\n').filter(uri => uri.trim() !== '');
            try {
                for (const uri of uris) {
                    if (isRemoteSource(window, uri)) {
                        files.push(await window.__TAURITAVERN__.api.characterCards.stageFromUrl(uri));
                        continue;
                    }
                    const request = await fetch(uri);
                    const data = await request.blob();
                    const fileName = request.headers.get('Content-Disposition')?.split('filename=')[1]?.replace(/"/g, '') || uri.split('/').pop() || 'file.png';
                    const file = new File([data], fileName, { type: data.type });
                    files.push(file);
                }
            } catch (error) {
                console.error('Failed to import from URL', error);
            }
        }
    }
}

export async function doNewChat({ deleteCurrentChat = false } = {}) {
    //Make a new chat for selected character
    if ((!selected_group && this_chid == undefined) || menu_type == 'create') {
        return;
    }

    if (!deleteCurrentChat) {
        await waitUntilCondition(() => !isChatSaving, debounce_timeout.extended, 10);
    }
    const oldChat = getCurrentChatDetails()?.sessionName;
    const groupId = selected_group;
    const avatar = characters[this_chid]?.avatar;

    if (deleteCurrentChat) {
        await prepareCurrentChatFileChange({ saveEdits: true });
    }
    await clearChat({ clearData: true });

    if (selected_group) {
        await createNewGroupChat(selected_group);
    } else {
        //RossAscends: added character name to new chat filenames and replaced Date.now() with humanizedDateTime;
        chat_metadata = {};
        characters[this_chid].chat = `${name2} - ${humanizedDateTime()}`;
        $('#selected_chat_pole').val(characters[this_chid].chat);
        await getChat({ allowNewChat: true });
        await createOrEditCharacter(new CustomEvent('newChat'));
    }
    focusChatInput(ChatInputFocusIntent.NAVIGATION);
    if (deleteCurrentChat) {
        await (groupId ? deleteGroupChat(groupId, oldChat) : deleteCharacterChat(avatar, oldChat)).catch(error => {
            console.error('Chat created, but the previous chat could not be deleted:', error);
            toastr.warning(error.message, t`Chat created, but the previous chat could not be deleted.`);
        });
    }
}

/** Named prompts shared by recent chats and chat history. */
export function confirmChatDelete(fileName) {
    return Popup.show.confirm(t`Delete the Chat File?`, `<p>${escapeHtml(fileName)}</p>`, {
        label: `${t`Delete the Chat File?`}: ${fileName}`,
    });
}

export async function promptChatRename(fileName) {
    const content = document.createElement('div');
    content.innerHTML = await renderTemplateAsync('chatRename');
    const name = await callGenericPopup(content, POPUP_TYPE.INPUT, fileName, {
        label: `${t`Rename Chat`}: ${fileName}`,
        inputLabel: content.querySelector('h3'),
    });
    return typeof name === 'string' && name.trim() && name !== fileName ? name : undefined;
}

/**
 * Renames a group or character chat.
 * @param {object} param Parameters for renaming chat
 * @param {string|number} [param.characterId] Character index, resolved to its avatar before any await
 * @param {string} [param.groupId] Group ID to rename chat for
 * @param {string} param.oldFileName Old name of the chat (no JSONL extension)
 * @param {string} param.newFileName New name for the chat (no JSONL extension)
 * @param {boolean} [param.loader=true] Whether to show loader during the operation
 * @returns {Promise<string|undefined>} Backend-committed chat file stem, or undefined if the rename was cancelled/failed
 */
export async function renameGroupOrCharacterChat({ characterId, groupId, oldFileName, newFileName, loader: showLoader }) {
    const avatar = characters[characterId]?.avatar;
    const body = {
        is_group: !!groupId,
        avatar_url: avatar,
        original_file: `${oldFileName}.jsonl`,
        renamed_file: `${newFileName.trim()}.jsonl`,
    };

    if (body.original_file === body.renamed_file) {
        console.debug('Chat rename cancelled, old and new names are the same');
        return undefined;
    }
    if (equalsIgnoreCaseAndAccents(body.original_file, body.renamed_file)) {
        toastr.warning(t`Name not accepted, as it is the same as before (ignoring case and accents).`, t`Rename Chat`);
        return undefined;
    }

    const loaderHandle = showLoader ? loader.show({
        slug: 'chat-rename',
        title: t`Rename Chat`,
        message: t`Renaming chat…`,
        toastMode: loader.ToastMode.STATIC,
    }) : null;

    try {
        if (!groupId && !avatar) throw new Error(`Character not found: ${characterId}`);
        if (isChatOpen({ avatar, groupId }, oldFileName)) {
            await prepareCurrentChatFileChange({ saveEdits: true });
        }
        let data;
        try {
            data = await renameCharacterChatFile(body);
        } catch (error) {
            throw new Error(error?.details || extractErrorText(error) || 'Server returned an error.', { cause: error });
        }

        if (data?.error) {
            throw new Error(data.details || (typeof data.error === 'string' ? data.error : 'Server returned an error.'));
        }

        if (typeof data?.sanitizedFileName !== 'string' || !data.sanitizedFileName) {
            throw new Error('Server did not return renamed chat file name.');
        }

        const committedFileName = data.sanitizedFileName;
        const wasOpen = isChatOpen({ avatar, groupId }, oldFileName);

        const renamedCharacterId = characters.findIndex(character => character.avatar === avatar);
        if (groupId) {
            await renameGroupChat(groupId, oldFileName, committedFileName);
        } else if (characters[renamedCharacterId]?.chat === oldFileName) {
            if (wasOpen) $('#selected_chat_pole').val(committedFileName);
            await updateRemoteChatName(renamedCharacterId, committedFileName).catch(error => {
                console.error('Chat renamed, but its current-chat record could not be saved:', error);
                toastr.warning(error.message, t`Chat renamed, but the character's current chat could not be saved.`);
            });
        }

        if (wasOpen && isChatOpen({ avatar, groupId }, committedFileName)) {
            await reloadCurrentChat().catch(error => {
                console.error('Chat renamed, but it could not be reloaded:', error);
                toastr.warning(error.message, t`Chat renamed, but the current chat could not be reloaded.`);
            });
        }

        const eventData = { avatarId: body.avatar_url, groupId, oldFileName: body.original_file, newFileName: `${committedFileName}.jsonl` };
        await eventSource.emit(event_types.CHAT_RENAMED, eventData);
        return committedFileName;
    } catch (error) {
        console.error('Failed to rename chat:', error);
        toastr.error(error.message, t`Chat could not be renamed.`);
        return undefined;
    } finally {
        await loaderHandle?.hide();
    }
}

/**
 * Renames the currently selected chat.
 * @param {string} oldFileName Old name of the chat (no JSONL extension)
 * @param {string} newName New name for the chat (no JSONL extension)
 */
export async function renameChat(oldFileName, newName) {
    return await renameGroupOrCharacterChat({
        characterId: this_chid,
        groupId: selected_group,
        oldFileName: oldFileName,
        newFileName: newName,
        loader: true,
    });
}

/**
 * Closes the current chat, clearing all associated data and resetting the UI.
 * If a message generation is in progress, it prompts the user to stop it first.
 * @returns {Promise<boolean>} True if the chat was successfully closed, false otherwise.
 */
export async function closeCurrentChat() {
    if (is_send_press == false) {
        await waitUntilCondition(() => !isChatSaving, debounce_timeout.extended, 10);
        await clearChat({ clearData: true });
        resetSelectedGroup();
        setCharacterId(undefined);
        setCharacterName('');
        setActiveCharacter(null);
        setActiveGroup(null);
        this_edit_mes_id = undefined;
        chat_metadata = {};
        selected_button = 'characters';
        setSelectedCharacterName('');
        select_rm_characters();
        await eventSource.emit(event_types.CHAT_CHANGED, getCurrentChatId());
        return true;
    } else {
        toastr.info(t`Please stop the message generation first.`);
        return false;
    }
}

/**
 * Forces the update of the chat name for a remote character.
 * @param {string|number} characterId Character index, resolved before any await
 * @param {string} newName New name for the chat
 * @returns {Promise<void>}
 */
export async function updateRemoteChatName(characterId, newName) {
    const character = characters[characterId];
    if (!character) throw new Error(`Character not found: ${characterId}`);
    character.chat = newName;
    const mergeRequest = {
        avatar: character.avatar,
        chat: newName,
    };
    try {
        await mergeCharacterAttributes(mergeRequest);
    } catch (error) {
        const reason = extractErrorText(error) || (error?.status ? String(error.status) : 'Unknown error');
        throw new Error(`Could not save the current chat for "${character.name}": ${reason}`, { cause: error });
    }
}


function doCharListDisplaySwitch() {
    power_user.charListGrid = !power_user.charListGrid;
    loadCharListState();
    saveSettingsDebounced();
}

/**
 * Function to handle the deletion of a character, given a specific popup type and character ID.
 * If popup type equals "del_ch", it will proceed with deletion otherwise it will exit the function.
 * It fetches the delete character route, sending necessary parameters, and in case of success,
 * it proceeds to delete character from UI and saves settings.
 * In case of error during the fetch request, it logs the error details.
 *
 * @param {string} this_chid - The character ID to be deleted.
 * @param {boolean} delete_chats - Whether to delete chats or not.
 */
export async function handleDeleteCharacter(this_chid, delete_chats) {
    if (!characters[this_chid]) {
        return;
    }

    await deleteCharacter(characters[this_chid].avatar, { deleteChats: delete_chats });
}

/**
 * Deletes characters and their unreferenced primary lorebooks, including chats if specified.
 *
 * @param {string|string[]} characterKey - The key (avatar) of the character to be deleted
 * @param {Object} [options] - Optional parameters for the deletion
 * @param {boolean} [options.deleteChats=true] - Whether to delete associated chats or not
 * @return {Promise<boolean>} - A promise that resolves when the character is successfully deleted
 */
export async function deleteCharacter(characterKey, { deleteChats = true } = {}) {
    if (!Array.isArray(characterKey)) {
        characterKey = [characterKey];
    }

    const inTempChat = this_chid === undefined && name2 === neutralCharacterName;
    if (inTempChat) {
        const confirmClose = await Popup.show.confirm(
            t`You are currently in a temporary chat.`,
            t`Deleting this character will close the chat and you will lose any unsaved messages. Do you want to proceed?`,
        );
        if (!confirmClose) {
            return false;
        }
    }

    const closeChatResult = await closeCurrentChat();
    if (!closeChatResult) {
        return false;
    }

    const deletedAvatars = new Set();
    const candidateLorebooks = new Set();

    for (const key of characterKey) {
        const character = characters.find(x => x.avatar == key);
        if (!character) {
            toastr.warning(t`Character ${key} not found. Skipping deletion.`);
            continue;
        }
        const world = character.data?.extensions?.world;

        const chid = characters.indexOf(character);
        const pastChats = deleteChats
            ? await getPastCharacterChats(chid).catch(error => {
                console.error('Failed to list chats before deleting character:', error);
                return [];
            })
            : [];

        const msg = { avatar_url: character.avatar, delete_chats: deleteChats };

        try {
            await deleteCharacterByAvatar(msg);
        } catch (error) {
            const detail = extractErrorText(error);
            const statusText = typeof error?.status === 'number'
                ? (detail ? `${error.status} ${detail}` : String(error.status))
                : (detail || t`Unknown error`);
            toastr.error(statusText, t`Failed to delete character`);
            continue;
        }
        deletedAvatars.add(character.avatar);
        // Only strings identify lorebooks; card extensions preserve other JSON types.
        if (typeof world === 'string' && world) candidateLorebooks.add(world);

        try {
            const { clearCharacterSkillImportReminders } = await import('./scripts/tauri/agent-skills/reminders.js');
            clearCharacterSkillImportReminders(character.avatar);
        } catch (error) {
            console.error('Failed to clear character Skill reminders:', error);
        }
        accountStorage.removeItem(`AlertWI_${character.avatar}`);
        accountStorage.removeItem(`AlertRegex_${character.avatar}`);
        accountStorage.removeItem(`mediaWarningShown:${character.avatar}`);
        delete tag_map[character.avatar];
        select_rm_info('char_delete', character.name);

        if (deleteChats) {
            for (const chat of pastChats) {
                const name = chat.file_name.replace('.jsonl', '');
                await eventSource.emit(event_types.CHAT_DELETED, name);
            }
        }

        await eventSource.emit(event_types.CHARACTER_DELETED, { id: chid, character: character });
    }

    // Decide from the loaded list before a refresh can replace it, including after partial failure.
    const remainingCharacterFiles = new Set();
    for (const character of characters) {
        if (deletedAvatars.has(character.avatar)) continue;
        candidateLorebooks.delete(character.data?.extensions?.world);
        remainingCharacterFiles.add(getCharaFilename(null, { manualAvatarKey: character.avatar }));
    }
    for (const lore of world_info.charLore ?? []) {
        if (!remainingCharacterFiles.has(lore.name)) continue;
        for (const world of lore.extraBooks ?? []) candidateLorebooks.delete(world);
    }
    for (const world of selected_world_info) candidateLorebooks.delete(world);
    candidateLorebooks.delete(power_user.persona_description_lorebook);
    for (const persona of Object.values(power_user.persona_descriptions)) {
        candidateLorebooks.delete(persona.lorebook);
    }

    try {
        await removeCharacterFromUI();
    } catch (error) {
        console.error('Character deleted, but the UI refresh failed:', error);
        toastr.warning(t`Character deleted, but the character list could not be refreshed.`);
    }
    for (const world of candidateLorebooks) {
        try {
            if (await deleteWorldInfo(world, { saveLinkedCharacter: false })) {
                toastr.success(t`Also deleted lorebook "${world}"`);
            }
        } catch (error) {
            console.error('Character deleted, but its lorebook cleanup could not be completed:', error);
            toastr.warning(error?.message, t`Character deleted; lorebook cleanup failed`);
        }
    }

    return deletedAvatars.size > 0;
}

/**
 * Function to delete a character from UI after character deletion API success.
 * It manages necessary UI changes such as closing advanced editing popup, unsetting
 * character ID, resetting characters array and chat metadata, deselecting character's tab
 * panel, removing character name from navigation tabs, clearing chat, fetching updated list of characters.
 * It also ensures to save the settings after all the operations.
 */
async function removeCharacterFromUI() {
    preserveNeutralChat();
    await clearChat();
    setCharacterPopupOpen(false);
    resetChatState();
    setSelectedCharacterName('');
    restoreNeutralChat();
    await getCharacters();
    await withChatSurfaceRuntimeAdmissionSuspended(async () => {
        await printMessages();
        saveSettingsDebounced();
        await eventSource.emit(event_types.CHAT_CHANGED, getCurrentChatId());
    });
}

/**
 * Creates a new assistant chat.
 * @param {object} params - Parameters for the new assistant chat
 * @param {boolean} [params.temporary=false] I need a temporary secretary
 * @returns {Promise<void>} - A promise that resolves when the new assistant chat is created
 */
export async function newAssistantChat({ temporary = false } = {}) {
    await clearChat();
    if (!temporary) {
        return openPermanentAssistantChat();
    }
    replaceChatContents([]);
    chat_metadata = {};
    setCharacterName(neutralCharacterName);
    sendSystemMessage(system_message_types.ASSISTANT_NOTE);
}

/**
 * Event handler to open a navbar drawer when a drawer open button is clicked.
 * Handles click events on .drawer-opener elements.
 * Opens the drawer associated with the clicked button according to the data-target attribute.
 * @returns {void}
 */
function doDrawerOpenClick() {
    const targetDrawerID = $(this).attr('data-target');
    const drawer = $(`#${targetDrawerID}`);
    const drawerToggle = drawer.find('.drawer-toggle');
    const panel = getTopLevelDrawerPanel(drawerToggle.get(0));
    if (!panel || isTopLevelDrawerOpen(panel) || drawer.hasClass('resizing')) { return; }
    doNavbarIconClick.call(drawerToggle);
}

/**
 * Event handler to open or close a navbar drawer when a navbar icon is clicked.
 * Handles click events on .drawer-toggle elements.
 * @returns {Promise<void>}
 */
export async function doNavbarIconClick() {
    const panel = getTopLevelDrawerPanel($(this).get(0));
    if (!panel) return;
    const drawerWasOpenAlready = isTopLevelDrawerOpen(panel);

    if (!drawerWasOpenAlready) {
        const openDrawers = document.querySelectorAll('.drawer-content.openDrawer:not(.pinnedOpen)');
        for (const openPanel of openDrawers) setTopLevelDrawerOpen(openPanel, false);
        const skipAssistantBackedHydrate = panel.id === 'AdvancedFormatting' && panel.dataset.ttAssistant === 'assistant';
        const hydratePromise = Boolean(panel.id) && !skipAssistantBackedHydrate && !isDrawerHydrated(panel.id)
            ? ensureDrawerHydrated(panel.id)
            : Promise.resolve(panel);
        try {
            if (openDrawers.length && animation_duration) {
                await Promise.all([delay(animation_duration), hydratePromise]);
            } else {
                await hydratePromise;
            }
        } catch (error) {
            console.error(`Failed to hydrate drawer #${panel.id}:`, error);
            toastr.error(t`Failed to open drawer. Check the console for details.`);
            return;
        }
        setTopLevelDrawerOpen(panel, true);

        if (panel.id === 'right-nav-panel') {
            if (characterListNeedsInitialPrint) {
                await printCharacters(true);
            }
            favsToHotswap();
            $('#rm_print_characters_block').trigger('scroll');
        }

        // Set the height of "autoSetHeight" textareas within the drawer to their scroll height
        if (!CSS.supports('field-sizing', 'content')) {
            const textareas = Array.from(panel.querySelectorAll('textarea.autoSetHeight'));
            if (textareas.length > 0) {
                await resetScrollHeight(textareas);
            }
        }
    } else {
        setTopLevelDrawerOpen(panel, false);
    }
}

function addDebugFunctions() {
    const doBackfill = async () => {
        for (const message of chat) {
            // System messages are not counted
            if (message.is_system) {
                continue;
            }

            if (!message.extra) {
                message.extra = {};
            }

            const tokenCountText = (message?.extra?.reasoning || '') + message.mes;
            message.extra.token_count = await getTokenCountAsync(tokenCountText, 0);
        }

        await saveChatConditional();
        await reloadCurrentChat();
    };

    registerDebugFunction('forceOnboarding', 'Force onboarding', 'Forces the onboarding process to restart.', async () => {
        firstRun = true;
        await saveSettings();
        location.reload();
    });

    registerDebugFunction('backfillTokenCounts', 'Backfill token counters',
        `Recalculates token counts of all messages in the current chat to refresh the counters.
        Useful when you switch between models that have different tokenizers.
        This is a visual change only. Your chat will be reloaded.`, doBackfill);

    registerDebugFunction('generationTest', 'Send a generation request', 'Generates text using the currently selected API.', async () => {
        const text = prompt('Input text:', 'Hello');
        toastr.info('Working on it...');
        const message = await generateRaw({ prompt: text });
        alert(message);
    });
    registerDebugFunction('toggleEventTracing', 'Toggle event tracing', 'Useful to see what triggered a certain event.', () => {
        localStorage.setItem('eventTracing', localStorage.getItem('eventTracing') === 'true' ? 'false' : 'true');
        toastr.info('Event tracing is now ' + (localStorage.getItem('eventTracing') === 'true' ? 'enabled' : 'disabled'));
    });

    registerDebugFunction('toggleRegenerateWarning', 'Toggle Ctrl+Enter regeneration confirmation', 'Toggle the warning when regenerating a message with a Ctrl+Enter hotkey.', () => {
        accountStorage.setItem('RegenerateWithCtrlEnter', accountStorage.getItem('RegenerateWithCtrlEnter') === 'true' ? 'false' : 'true');
        toastr.info('Regenerate warning is now ' + (accountStorage.getItem('RegenerateWithCtrlEnter') === 'true' ? 'disabled' : 'enabled'));
    });

    registerDebugFunction('copySetup', 'Copy ST setup to clipboard [WIP]', 'Useful data when reporting bugs', async () => {
        const getContextContents = getContext();
        const logMessage = `
\`\`\`
API: ${main_api}
Chat Completion Source: ${oai_settings.chat_completion_source}
Model: ${getGeneratingModel() || getContextContents.onlineStatus}
Preset: ${oai_settings.preset_settings_openai}
API Settings: ${JSON.stringify(oai_settings, null, 2)}
\`\`\`
    `;

        try {
            await copyText(logMessage);
            toastr.info('Your ST API setup data has been copied to the clipboard.');
        } catch (error) {
            toastr.error('Failed to copy ST Setup to clipboard:', error);
        }
    });
}

export function setCharacterPopupOpen(open) {
    const panel = document.getElementById('character_popup');
    const hadFocus = panel.contains(document.activeElement);
    if (open) characterPopupOpener = document.activeElement;
    $(panel).toggleClass('open', open).css('display', open ? 'flex' : 'none');
    $('#advanced_div').attr('aria-expanded', String(open));
    if (open) document.getElementById('character_popup_text').focus();
    else if (hadFocus) characterPopupOpener?.focus();
}

function initCharacterSearch() {
    const debouncedCharacterSearch = debounce((searchQuery) => {
        entitiesFilter.setFilterData(FILTER_TYPES.SEARCH, searchQuery);
    });

    const searchForm = $('#form_character_search_form');
    const searchInput = $('#character_search_bar');
    const searchButton = $('#rm_button_search');

    const storageKey = 'characterSearchFormVisible';

    searchInput.on('input', function () {
        const searchQuery = String($(this).val());
        debouncedCharacterSearch(searchQuery);
    });

    function showSearchForm(show) {
        searchForm.toggle(show);
        searchButton.toggleClass('active', show).attr('aria-expanded', String(show));
    }

    searchButton.on('click', function () {
        const newVisibility = !searchForm.is(':visible');
        showSearchForm(newVisibility);
        accountStorage.setItem(storageKey, String(newVisibility));
        if (newVisibility) {
            searchInput.trigger('focus');
        }
    });

    eventSource.on(event_types.APP_READY, () => {
        const isVisible = accountStorage.getItem(storageKey) === 'true';
        showSearchForm(isVisible);
    });
}

// MARK: DOM Handlers Start
jQuery(async function () {
    setTimeout(function () {
        $('#groupControlsToggle').trigger('click');
        $('#groupCurrentMemberListToggle .inline-drawer-icon').trigger('click');
    }, 200);

    $(document).on('click', '.api_loading', () => cancelStatusCheck('Canceled because connecting was manually canceled'));

    installChatInputFocusKeeper();
    installChatInputYield();
    $('#send_textarea').on('input', syncChatInputState);
    subscribeAgentRunState(syncChatInputState);
    syncChatInputState();

    $('#swipes-checkbox').on('change', function () {
        swipes = !!$('#swipes-checkbox').prop('checked');
        if (swipes) {
            //console.log('toggle change calling showswipebtns');
            showSwipeButtons();
        } else {
            hideSwipeButtons();
        }
        saveSettingsDebounced();
    });

    ///// SWIPE BUTTON CLICKS ///////

    //limit swiping to only last message clicks
    $(document).on('click', '.last_mes .swipe_right', async (e, data) => await swipe(e, SWIPE_DIRECTION.RIGHT, data));
    $(document).on('click', '.last_mes .swipe_left', async (e, data) => await swipe(e, SWIPE_DIRECTION.LEFT, data));

    initCharacterSearch();

    $('#mes_impersonate').on('click', function () {
        $('#option_impersonate').trigger('click');
    });

    $('#mes_continue').on('click', function () {
        $('#option_continue').trigger('click');
    });

    $('#send_but').on('click', async function () {
        await sendTextareaMessage();
    });

    //menu buttons setup

    $('#rm_button_settings').on('click', function () {
        selected_button = 'settings';
        selectRightMenuWithAnimation('rm_api_block');
    });
    $('#rm_button_characters').on('click', function () {
        selected_button = 'characters';
        if (characterListNeedsInitialPrint) {
            void printCharacters(true);
        }
        select_rm_characters();
    });
    $('#rm_button_back').on('click', function () {
        selected_button = 'characters';
        select_rm_characters();
    });
    $('#rm_button_create').on('click', function () {
        selected_button = 'create';
        select_rm_create();
    });
    $('#rm_button_selected_ch').on('click', function () {
        if (selected_group) {
            select_group_chats(selected_group, false);
        } else {
            selected_button = 'character_edit';
            select_selected_character(this_chid);
        }
        $('#character_search_bar').val('').trigger('input');
    });

    $(document).on('click', '.character_select', async function () {
        const id = Number($(this).attr('data-chid'));
        await selectCharacterById(id);
    });

    $(document).on('click', '.bogus_folder_select', function () {
        const tagId = $(this).attr('tagid');
        console.debug('Bogus folder clicked', tagId);
        chooseBogusFolder($(this), tagId);
    });

    const cssAutofit = CSS.supports('field-sizing', 'content');
    if (!cssAutofit) {
        /**
         * Sets the scroll height of the edit textarea to fit the content.
         * @param {HTMLTextAreaElement} e Textarea element to auto-fit
         */
        function autoFitEditTextArea(e) {
            const scrollTop = getChatScrollTop();
            e.style.height = '0px';
            const newHeight = e.scrollHeight + 4;
            e.style.height = `${newHeight}px`;
            setChatScrollTop(scrollTop);
        }
        const autoFitEditTextAreaDebounced = debounce(autoFitEditTextArea, debounce_timeout.short);
        document.addEventListener('input', e => {
            if (e.target instanceof HTMLTextAreaElement && e.target.classList.contains('edit_textarea')) {
                const scrollbarShown = e.target.clientWidth < e.target.offsetWidth && e.target.offsetHeight >= window.innerHeight * 0.75;
                const immediately = (e.target.scrollHeight > e.target.offsetHeight && !scrollbarShown) || e.target.value === '';
                immediately ? autoFitEditTextArea(e.target) : autoFitEditTextAreaDebounced(e.target);
            }
        });
    }

    const chatElementScroll = document.getElementById('chat');
    let lastChatScrollTop = chatElementScroll.scrollTop;
    let lastSeenProgrammaticScrollSeq = 0;
    const lockChatAutoScroll = () => {
        scrollLock = true;
        stopOpeningLayoutFollow();
        cancelChatBottomFrame();
    };
    const isChatAtBottom = () => (chatElementScroll.scrollHeight - chatElementScroll.clientHeight - chatElementScroll.scrollTop) < 5;
    const chatScrollGestures = createChatScrollGestureTracker({
        root: chatElementScroll,
        isAtEnd: isChatAtBottom,
        onDisengage: lockChatAutoScroll,
        onResumeAtEnd() {
            if (scrollLock && !power_user.waifuMode) {
                scrollLock = false;
            }
        },
        onInteractingChange(interacting) {
            isChatScrollUserInteracting = interacting;
            if (interacting) {
                cancelChatBottomFrame();
            }
        },
    });

    const chatScrollHandler = function () {
        const currentTop = chatElementScroll.scrollTop;
        const prevTop = lastChatScrollTop;
        lastChatScrollTop = currentTop;

        const prog = chatSurface?.scroll?.readProgrammaticScroll?.() ?? null;
        const isProgrammaticEcho = prog !== null
            && prog.seq !== lastSeenProgrammaticScrollSeq
            && prog.top !== null
            && Math.abs(currentTop - prog.top) < 1.5;
        if (prog !== null) {
            lastSeenProgrammaticScrollSeq = prog.seq;
        }

        if (power_user.waifuMode) {
            if (isProgrammaticEcho) scrollLock = true;
            else lockChatAutoScroll();
            return;
        }

        if (isProgrammaticEcho) {
            if (currentTop < prevTop && !isChatAtBottom()) stopOpeningLayoutFollow();
            return;
        }

        const distanceFromBottom = Math.max(0, chatElementScroll.scrollHeight - chatElementScroll.clientHeight - currentTop);
        const scrollIsAtBottom = distanceFromBottom < 5;
        const scrolledUpAwayFromBottom = currentTop < prevTop - 0.5 && distanceFromBottom > 0.5;
        const scrolledDown = currentTop > prevTop + 0.5;
        const scrollMoved = Math.abs(currentTop - prevTop) > 0.5;
        chatScrollGestures.recordScrollMovement({ scrolledUp: scrolledUpAwayFromBottom, scrolledDown });

        // Immediately lock on any upward movement away from bottom (even within the <5px bottom zone)
        // so queued streaming frames cannot pull the viewport back down mid-gesture, while ignoring
        // zero-delta scroll echoes after streaming growth.
        if (scrolledUpAwayFromBottom || (!scrollLock && !scrollIsAtBottom && scrollMoved)) {
            lockChatAutoScroll();
            return;
        }

        // Resume autoscroll only when scroll actively moves down to the bottom outside an upward gesture.
        if (scrollLock && scrollIsAtBottom && !isChatScrollUserInteracting && scrolledDown) {
            scrollLock = false;
        }
    };
    chatElementScroll.addEventListener('scroll', chatScrollHandler, { passive: true });

    $(document).on('click', '.mes', function () {
        //when a 'delete message' parent div is clicked
        // and we are in delete mode and del_checkbox is visible
        if (!is_delete_mode || !$(this).children('.del_checkbox').is(':visible')) {
            return;
        }
        this_del_mes = Number($(this).attr('mesid'));
        syncMountedDeleteState(chatSurface.getMountedMessageIds());
    });

    $(document).on('click', '.PastChat_cross', async function (event) {
        event.stopPropagation();
        const { avatar, group: groupId, file: fileName } = this.closest('.select_chat_block_wrapper').dataset;
        if (!await confirmChatDelete(fileName)) return;

        const progress = loader.show({
            slug: 'chat-delete', title: t`Delete Chat`,
            message: t`Deleting chat…`, toastMode: loader.ToastMode.STATIC,
        });
        try {
            if (groupId) await deleteGroupChat(groupId, fileName);
            else await deleteCharacterChat(avatar, fileName);
        } catch (error) {
            console.error('Could not delete chat:', error);
            toastr.error(error.message, t`Chat could not be deleted.`);
            return;
        } finally {
            await progress.hide();
        }
        await displayPastChats();
    });

    $('#advanced_div').on('click', () => setCharacterPopupOpen(!$('#character_popup').hasClass('open')));
    $('#character_cross, #character_popup_ok').on('click', () => setCharacterPopupOpen(false));

    $('#dialogue_popup_ok').on('click', async function (_e) {
        dialogueCloseStop = false;
        $('#shadow_popup').transition({
            opacity: 0,
            duration: animation_duration,
            easing: animation_easing,
        });
        setTimeout(function () {
            if (dialogueCloseStop) return;
            $('#shadow_popup').css('display', 'none');
            $('#dialogue_popup').removeClass('large_dialogue_popup');
            $('#dialogue_popup').removeClass('wide_dialogue_popup');
        }, animation_duration);

        if (dialogueResolve) {
            if (popup_type == 'input') {
                dialogueResolve($('#dialogue_popup_input').val());
                $('#dialogue_popup_input').val('');
            } else {
                dialogueResolve(true);
            }

            dialogueResolve = null;
        }
    });

    $('#dialogue_popup_cancel').on('click', function (e) {
        dialogueCloseStop = false;
        $('#shadow_popup').transition({
            opacity: 0,
            duration: animation_duration,
            easing: animation_easing,
        });
        setTimeout(function () {
            if (dialogueCloseStop) return;
            $('#shadow_popup').css('display', 'none');
            $('#dialogue_popup').removeClass('large_dialogue_popup');
        }, animation_duration);

        popup_type = '';

        if (dialogueResolve) {
            dialogueResolve(false);
            dialogueResolve = null;
        }
    });

    $('#add_avatar_button').on('change', function () {
        const inputElement = /** @type {HTMLInputElement} */ (this);
        read_avatar_load(inputElement);
    });

    $('#form_create').on('submit', (e) => createOrEditCharacter(e.originalEvent));

    $('#delete_button').on('click', async function () {
        if (this_chid === undefined || !characters[this_chid]) {
            toastr.warning('No character selected.');
            return;
        }

        let deleteChats = false;

        const confirm = await Popup.show.confirm(t`Delete the character?`, await renderTemplateAsync('deleteConfirm'), {
            onClose: () => { deleteChats = !!$('#del_char_checkbox').prop('checked'); },
        });
        if (!confirm) {
            return;
        }

        await deleteCharacter(characters[this_chid].avatar, { deleteChats: deleteChats });
    });

    //////// OPTIMIZED ALL CHAR CREATION/EDITING TEXTAREA LISTENERS ///////////////

    $('#character_name_pole').on('input', function () {
        $(this).removeAttr('aria-invalid');
        if (menu_type == 'create') {
            create_save.name = String($('#character_name_pole').val());
        }
    });

    const elementsToUpdate = {
        '#description_textarea': function () { create_save.description = String($('#description_textarea').val()); },
        '#creator_notes_textarea': function () { create_save.creator_notes = String($('#creator_notes_textarea').val()); },
        '#character_version_textarea': function () { create_save.character_version = String($('#character_version_textarea').val()); },
        '#system_prompt_textarea': function () { create_save.system_prompt = String($('#system_prompt_textarea').val()); },
        '#post_history_instructions_textarea': function () { create_save.post_history_instructions = String($('#post_history_instructions_textarea').val()); },
        '#creator_textarea': function () { create_save.creator = String($('#creator_textarea').val()); },
        '#tags_textarea': function () { create_save.tags = String($('#tags_textarea').val()); },
        '#personality_textarea': function () { create_save.personality = String($('#personality_textarea').val()); },
        '#scenario_pole': function () { create_save.scenario = String($('#scenario_pole').val()); },
        '#mes_example_textarea': function () { create_save.mes_example = String($('#mes_example_textarea').val()); },
        '#firstmessage_textarea': function () { create_save.first_message = String($('#firstmessage_textarea').val()); },
        '#talkativeness_slider': function () { create_save.talkativeness = Number($('#talkativeness_slider').val()); },
        '#depth_prompt_prompt': function () { create_save.depth_prompt_prompt = String($('#depth_prompt_prompt').val()); },
        '#depth_prompt_depth': function () { create_save.depth_prompt_depth = Number($('#depth_prompt_depth').val()); },
        '#depth_prompt_role': function () { create_save.depth_prompt_role = String($('#depth_prompt_role').val()); },
    };

    Object.keys(elementsToUpdate).forEach(function (id) {
        $(id).on('input', function () {
            if (menu_type == 'create') {
                elementsToUpdate[id]();
            } else {
                saveCharacterDebounced();
            }
        });
    });

    $('#creator_notes_textarea').on('input', function () {
        const notes = String($('#creator_notes_textarea').val());
        const avatar = menu_type === 'create' ? '' : characters[this_chid]?.avatar;
        $('#creator_notes_spoiler').html(formatCreatorNotes(notes, avatar));
    });

    $('#favorite_button').on('click', function () {
        updateFavButtonState(!fav_ch_checked);
        if (menu_type != 'create') {
            saveCharacterDebounced();
        }
    });

    /* $("#renameCharButton").on('click', renameCharacter); */

    $(document).on('click', '.renameChatButton', async function (e) {
        e.stopPropagation();
        const { avatar, group: groupId, file: oldFileName } = this.closest('.select_chat_block_wrapper').dataset;

        const newName = await promptChatRename(oldFileName);
        if (!newName) return;
        const characterId = characters.findIndex(character => character.avatar === avatar);
        if (await renameGroupOrCharacterChat({ characterId, groupId, oldFileName, newFileName: newName, loader: true })) {
            await displayPastChats();
        }
    });

    $(document).on('click', '.exportChatButton, .exportRawChatButton', async function (e) {
        e.stopPropagation();
        const { avatar, group: groupId, file: fileName } = this.closest('.select_chat_block_wrapper').dataset;
        const format = $(this).data('format') || 'txt';
        const body = {
            is_group: !!groupId,
            avatar_url: avatar,
            file: `${fileName}.jsonl`,
            exportfilename: `${fileName}.${format}`,
            format: format,
        };
        try {
            if (isChatOpen({ avatar, groupId }, fileName)) await saveChatConditional();
            const data = await exportChatPayload(body);
            const mimeType = format == 'txt' ? 'text/plain' : 'application/octet-stream';
            download(data.result, body.exportfilename, mimeType);
        } catch (error) {
            console.error('Chat could not be exported:', error);
            toastr.error(error?.message || extractErrorText(error), t`Chat could not be exported.`);
        }
    });


    async function startNewChat(deleteCurrentChat) {
        try {
            await doNewChat({ deleteCurrentChat });
        } catch (error) {
            console.error('New chat operation failed:', error);
            toastr.error(error.message, t`Chat could not be created.`);
        }
    }

    const { close: closeOptionsMenu } = initPopupMenu(document.getElementById('options_button'), document.getElementById('options'), {
        onOpen() {
            showBookmarksButtons();
            optionsPopper.update();
        },
        closesOnClick: target => Boolean(target.closest('#options a[id]')),
    });

    /* $('#set_chat_character_settings').on('click', setScenarioOverride); */

    ///////////// OPTIMIZED LISTENERS FOR LEFT SIDE OPTIONS POPUP MENU //////////////////////
    $('#options [id]').on('click', async function (event, customData) {
        closeOptionsMenu();
        const fromSlashCommand = customData?.fromSlashCommand || false;
        var id = $(this).attr('id');

        // Check whether a custom prompt was provided via custom data (for example through a slash command)
        const additionalPrompt = customData?.additionalPrompt?.trim() || undefined;
        const buildOrFillAdditionalArgs = (args = {}) => ({
            ...args,
            ...(additionalPrompt !== undefined && { quiet_prompt: additionalPrompt, quietToLoud: true }),
        });

        if (id == 'option_select_chat') {
            if (this_chid === undefined && !is_send_press && !selected_group) {
                await openPermanentAssistantCard();
            }
            if ((selected_group && !is_group_generating) || (this_chid !== undefined && !is_send_press) || fromSlashCommand) {
                await setChatHistoryOpen(true);
            }
        } else if (id == 'option_start_new_chat') {
            if ((selected_group || this_chid !== undefined) && !is_send_press) {
                let deleteCurrentChat = false;
                const result = await Popup.show.confirm(t`Start new chat?`, await renderTemplateAsync('newChatConfirm'), {
                    onClose: () => { deleteCurrentChat = !!$('#del_chat_checkbox').prop('checked'); },
                });
                if (!result) {
                    return;
                }

                await startNewChat(deleteCurrentChat);
            }
            if (!selected_group && this_chid === undefined && !is_send_press) {
                const alreadyInTempChat = this_chid === undefined && name2 === neutralCharacterName;
                await newAssistantChat({ temporary: alreadyInTempChat || !hasAssignedPermanentAssistant() });
            }
        } else if (id == 'option_regenerate') {
            //Attempting to regenerate a user message will instead generate a new message.
            if (chat.length - 1 === this_edit_mes_id && chat[this_edit_mes_id]?.is_user == false) {
                toastr.warning(t`Finish the edit before starting a generation.`, t`You cannot regenerate the message you are editing.`);
                return;
            }
            if (is_send_press == false) {
                const agentOptions = await getAgentGenerationOptions({
                    generationType: 'regenerate',
                    mainApi: main_api,
                    selectedGroup: selected_group,
                });
                if (selected_group) {
                    regenerateGroup();
                } else {
                    const generateOptions = buildOrFillAdditionalArgs(agentOptions);
                    is_send_press = true;
                    Generate('regenerate', generateOptions);
                }
            }
        } else if (id == 'option_impersonate') {
            if (is_send_press == false || fromSlashCommand) {
                is_send_press = true;
                Generate('impersonate', buildOrFillAdditionalArgs());
            }
        } else if (id == 'option_continue') {
            if (swipeState == SWIPE_STATE.EDITING) {
                toastr.warning(t`Confirm the edit to start a generation.`, t`You cannot send a message during a swipe-edit.`);
                return;
            }
            if (chat.length - 1 === this_edit_mes_id) {
                toastr.warning(t`Finish the edit before starting a generation.`, t`You cannot continue the message you are editing.`);
                return;
            }

            if (is_send_press == false || fromSlashCommand) {
                is_send_press = true;
                Generate('continue', buildOrFillAdditionalArgs());
            }
        } else if (id == 'option_delete_mes') {
            setTimeout(() => openMessageDelete(fromSlashCommand), animation_duration);
        } else if (id == 'option_close_chat') {
            await closeCurrentChat();
        } else if (id === 'option_toggle_fullscreen') {
            const nextMode = !power_user.mobile_immersive_fullscreen;
            power_user.mobile_immersive_fullscreen = nextMode;
            setMobileImmersiveFullscreenEnabled(nextMode);
            saveSettingsDebounced();
        } else if (id === 'option_settings') {
            //var checkBox = document.getElementById("waifuMode");
            var topBar = document.getElementById('top-bar');
            var topSettingsHolder = document.getElementById('top-settings-holder');
            var divchat = document.getElementById('chat');

            //if (checkBox.checked) {
            if (topBar.style.display === 'none') {
                topBar.style.display = ''; // or "inline-block" if that's the original display value
                topSettingsHolder.style.display = ''; // or "inline-block" if that's the original display value

                divchat.style.borderRadius = '';
                divchat.style.backgroundColor = '';
            } else {
                divchat.style.borderRadius = '10px'; // Adjust the value to control the roundness of the corners
                divchat.style.backgroundColor = ''; // Set the background color to your preference

                topBar.style.display = 'none';
                topSettingsHolder.style.display = 'none';
            }
            //}
        }
    });

    $('#newChatFromManageScreenButton').on('click', async function () {
        setChatHistoryOpen(false);
        await startNewChat(false);
    });

    //////////////////////////////////////////////////////////////////////////////////////////////

    //functionality for the cancel delete messages button, reverts to normal display of input form
    $('#dialogue_del_mes_cancel').on('click', function () {
        $('#dialogue_del_mes').css('display', 'none');
        $('#send_form').css('display', css_send_form_display);
        this_del_mes = -1;
        is_delete_mode = false;
        syncMountedDeleteState(chatSurface.getMountedMessageIds());
        showSwipeButtons();
        document.getElementById('options_button').focus({ preventScroll: true });
    });

    //confirms message deletion with the "ok" button
    $('#dialogue_del_mes_ok').on('click', async function () {
        const ownedFocus = document.getElementById('dialogue_del_mes').contains(document.activeElement)
            || document.activeElement.matches('.del_checkbox');
        $('#dialogue_del_mes').css('display', 'none');
        $('#send_form').css('display', css_send_form_display);
        const deleteFrom = this_del_mes;
        this_del_mes = -1;
        is_delete_mode = false;
        syncMountedDeleteState(chatSurface.getMountedMessageIds());

        try {
            if (deleteFrom >= 0) {
                const sessionGuard = captureChatSessionGuard();
                const deletedMessages = chat.slice(deleteFrom);
                const prevMetaVariables = chat_metadata.variables !== undefined ? structuredClone(chat_metadata.variables) : undefined;
                const prevProjectedStateId = getProjectedChatStateId(chat_metadata);
                const prevTimedSnake = chat_metadata.timed_world_info !== undefined ? structuredClone(chat_metadata.timed_world_info) : undefined;
                const prevTimedCamel = chat_metadata.timedWorldInfo !== undefined ? structuredClone(chat_metadata.timedWorldInfo) : undefined;
                const prevTainted = chat_metadata.tainted;

                chat.length = deleteFrom;
                bumpChatStateMutationEpoch();
                try {
                    await syncBranchStateProjectionForActiveSwipe(null, { throwOnError: true });
                } catch (error) {
                    if (isSameActiveChatSession(sessionGuard)) {
                        chat.push(...deletedMessages);
                        restoreChatMetadataProjectionSnapshot({ prevMetaVariables, prevProjectedStateId, prevTimedSnake, prevTimedCamel });
                        chat_metadata.tainted = prevTainted;
                        bumpChatStateMutationEpoch();
                        toastr.error(t`Failed to update branch state while deleting messages: ${error?.message ?? error}`);
                    } else {
                        console.warn('Skipped rollback for failed bulk delete after chat switch', error);
                    }
                    return;
                }
                if (!isSameActiveChatSession(sessionGuard)) {
                    return;
                }

                for (let i = (deleteFrom + deletedMessages.length - 1); i >= deleteFrom; i--) {
                    deleteItemizedPromptForMessage(i);
                }
                reconcileMountedChatSurface();
                chat_metadata.tainted = true;
                const deletedIndices = Array.from({ length: deletedMessages.length }, (_, offset) => deleteFrom + offset);
                const saved = saveChatMessageDelete(deletedIndices);
                void cleanupDeletedMessageStates(deletedMessages, saved, sessionGuard);
                await saved;
                setChatScrollTop(getChatScrollHeight());
                scrollOnMediaLoad();
                await eventSource.emit(event_types.MESSAGE_DELETED, chat.length);
            } else {
                console.log('No message selected for deletion');
            }
        } finally {
            showSwipeButtons();
            if (ownedFocus && document.activeElement === document.body) focusMessageOrInput(chat.length - 1);
        }
    });

    onDrawerHydrated('rm_api_block', () => {
        syncMainApiPanelsDom();
    });

    onDrawerHydrated('left-nav-panel', () => {
        prepareGenerationControls(settings?.power_user);
        syncMainApiPanelsDom();
    });

    ////////////////// OPTIMIZED RANGE SLIDER LISTENERS////////////////

    var sliderLocked = true;
    var sliderTimer;

    $('input[type=\'range\']').on('touchstart', function () {
        // Unlock the slider after 300ms
        setTimeout(function () {
            sliderLocked = false;
            $(this).css('background-color', 'var(--SmartThemeQuoteColor)');
        }.bind(this), 300);
    });

    $('input[type=\'range\']').on('touchend', function () {
        clearTimeout(sliderTimer);
        $(this).css('background-color', '');
        sliderLocked = true;
    });

    $('input[type=\'range\']').on('touchmove', function (event) {
        if (sliderLocked) {
            event.preventDefault();
        }
    });

    //////////////////////////////////////////////////////////////

    $('#select_chat_cross').on('click', () => setChatHistoryOpen(false));

    $(document).on('click', '.mes_copy', async function () {
        if (this_chid !== undefined || selected_group || name2 === neutralCharacterName) {
            try {
                const messageId = $(this).closest('.mes').attr('mesid');
                const text = chat[messageId].mes;
                await copyText(text);
                toastr.info(t`Copied!`, '', { timeOut: 2000 });
            } catch (err) {
                console.error('Failed to copy: ', err);
                toastr.error(t`Failed to copy message`);
            }
        }
    });

    //********************
    //***Message Editor***
    $(document).on('click', '.mes_edit', async function () {
        if (is_delete_mode) {
            return;
        }
        if (this_chid !== undefined || selected_group || name2 === neutralCharacterName) {
            // Previously system messages we're allowed to be edited
            /*const message = $(this).closest(".mes");

            if (message.data("isSystem")) {
                return;
            }*/

            if (this_edit_mes_id >= 0) {
                let mes_edited = chatElement.find(`[mesid="${this_edit_mes_id}"]`).find('.mes_edit_done');
                if (Number(edit_mes_id) === chat.length - 1) { //if the generating swipe (...)
                    let run_edit = true;
                    if (chat[edit_mes_id].swipe_id !== undefined) {
                        if (chat[edit_mes_id].swipes.length === chat[edit_mes_id].swipe_id) {
                            run_edit = false;
                        }
                    }
                    if (run_edit) {
                        hideSwipeButtons();
                    }
                }
                await messageEditDone(mes_edited);
            }
            var edit_mes_id = Number($(this).closest('.mes').attr('mesid'));

            await messageEdit(edit_mes_id);
        }
    });

    onDocumentInput('#curEditTextarea', function () {
        if (power_user.auto_save_msg_edits === true) {
            messageEditAuto($(this));
        }
    });

    $(document).on('click', '.extraMesButtonsHint', function () {
        const message = this.closest('.mes');
        setMessageActionsExpanded(message, !message.querySelector('.extraMesButtons').classList.contains('visible'));
    });

    $(document).on('keydown', '.mes_buttons', function (event) {
        if (event.key !== 'Escape' || event.isDefaultPrevented() || event.originalEvent?.isComposing
            || event.keyCode === 229 || power_user.expand_message_actions) return;
        const message = this.closest('.mes');
        if (!message.querySelector('.extraMesButtons').classList.contains('visible')) return;
        event.preventDefault();
        event.stopPropagation();
        setMessageActionsExpanded(message, false);
    });

    $(document).on('click', function (event) {
        if (power_user.expand_message_actions || $(event.target).closest('.extraMesButtons, .extraMesButtonsHint').length) return;
        chatElement[0].querySelectorAll('.extraMesButtons.visible').forEach(actions => {
            setMessageActionsExpanded(actions.closest('.mes'), false);
        });
    });

    $(document).on('click', '.mes_edit_cancel', async function () {
        await messageEditCancel.call(this, this_edit_mes_id);
    });

    $(document).on('click', '.mes_edit_up', async function () {
        if (this_edit_mes_id <= 0) {
            return;
        }
        const targetId = Number(this_edit_mes_id) - 1;
        await messageEditMove(this_edit_mes_id, targetId);
    });

    $(document).on('click', '.mes_edit_down', async function () {
        if (this_edit_mes_id >= chat.length - 1) {
            return;
        }

        const targetId = Number(this_edit_mes_id) + 1;
        await messageEditMove(this_edit_mes_id, targetId);
    });

    $(document).on('click', '.mes_edit_copy', async function () {
        const confirmation = await callGenericPopup(t`Create a copy of this message?`, POPUP_TYPE.CONFIRM, null, { label: t`Create a copy of this message?` });
        if (!confirmation) {
            return;
        }

        hideSwipeButtons();
        const oldScroll = getChatScrollTop();
        try {
            const clone = structuredClone(chat[this_edit_mes_id]);
            clone.send_date = Date.now();
            const this_edit_mes_element = $(this).closest('.mes');
            clone.mes = this_edit_mes_element.find('.edit_textarea').val().toString();

            if (power_user.trim_spaces) {
                clone.mes = clone.mes.trim();
            }

            chat.splice(Number(this_edit_mes_id) + 1, 0, clone);
            reconcileMountedChatSurface({ includeMessageIds: [Number(this_edit_mes_id) + 1] });
            updateEditArrowClasses();
            await saveChatConditional();
        } finally {
            setChatScrollTop(oldScroll);
            showSwipeButtons();
        }
    });

    $(document).on('click', '.mes_edit_delete', async function (event, customData) {
        const fromSlashCommand = customData?.fromSlashCommand || false;
        const message = chat[this_edit_mes_id];
        const selectedSwipe = message.swipe_id ?? undefined;
        const swipesArray = Array.isArray(message.swipes) ? message.swipes : [];
        const canDeleteSwipe = power_user.confirm_message_delete && !fromSlashCommand && !message.is_user && swipesArray.length > 1 && this_edit_mes_id === chat.length - 1 && selectedSwipe !== undefined;
        await deleteMessage(Number(this_edit_mes_id), canDeleteSwipe ? selectedSwipe : undefined, power_user.confirm_message_delete && fromSlashCommand !== true);
    });

    $(document).on('click', '.mes_edit_done', async function () {
        await messageEditDone($(this));
    });

    //Select chat

    //**************************CHARACTER IMPORT EXPORT*************************//
    $('#character_import_button').on('click', async function () {
        if (hostPlatform() !== 'android') {
            $('#character_import_file').trigger('click');
            return;
        }

        let files;
        try {
            files = await window.__TAURITAVERN__.api.characterCards.pickFiles({ multiple: true });
        } catch (error) {
            toastr.error(error?.message, t`Could not import character`);
            return;
        }
        if (files) {
            await processDroppedFiles(files);
        }
    });

    $('#character_import_file').on('change', async function (e) {
        $('#rm_info_avatar').html('');

        if (!(e.target instanceof HTMLInputElement)) {
            return;
        }

        if (!e.target.files.length) {
            return;
        }

        try {
            await processDroppedFiles(Array.from(e.target.files));
        } finally {
            // Allow selecting the same file again.
            e.target.value = '';
        }
    });

    initPopupMenu(document.getElementById('export_button'), document.getElementById('export_format_popup'), {
        onOpen: () => { exportPopper.update(); },
        closesOnClick: target => Boolean(target.closest('.export_format')),
    });

    $(document).on('click', '.export_format', async function () {
        const format = $(this).data('format');

        if (!format) {
            return;
        }


        try {
            const selectedCharacter = characters[this_chid];
            if (!selectedCharacter?.avatar) {
                toastr.error(t`Character export failed: no selected character`);
                return;
            }

            // Save before exporting
            await createOrEditCharacter();
            const body = {
                format,
                avatar_url: selectedCharacter.avatar,
                name: selectedCharacter.name,
            };

            let exported;
            try {
                exported = await exportCharacterCard(body);
            } catch (error) {
                const errorText = extractErrorText(error);
                console.error('Character export request failed', {
                    status: error?.status,
                    format,
                    avatar: selectedCharacter.avatar,
                    name: selectedCharacter.name,
                    error: errorText,
                });

                toastr.error(errorText ? t`Character export failed: ${errorText}` : t`Character export failed`);
                return;
            }

            const filename = selectedCharacter.avatar.replace(/\.png$/i, `.${format}`);
            const blob = exported.blob;

            if (format === 'png' && blob.size === 0) {
                throw new Error('Character export returned an empty PNG payload');
            }

            await download(blob, filename, blob.type || (format === 'png' ? 'image/png' : 'application/json'), {
                throwOnFailure: true,
            });
        } catch (error) {
            console.error('Character export failed', error);
            toastr.error(t`Character export failed`);
        }
    });
    //**************************CHAT IMPORT EXPORT*************************//
    $('#chat_import_button').on('click', function () {
        $('#chat_import_file').trigger('click');
    });

    $('#chat_import_file').on('change', async function (e) {
        const targetElement = e.target;
        const formElement = document.getElementById('form_import_chat');
        if (!(targetElement instanceof HTMLInputElement) || !(formElement instanceof HTMLFormElement)) {
            return;
        }

        const importedFileNames = [];

        for (const file of targetElement.files) {
            const ext = file.name.match(/\.(\w+)$/);
            const format = ext?.[1]?.toLowerCase();

            if (!['json', 'jsonl'].includes(format)) {
                toastr.warning(t`Only JSON and JSONL files are supported for chat imports.`);
                continue;
            }

            if (selected_group && format === 'json') {
                toastr.warning(t`Only SillyTavern's own format is supported for group chat imports. Sorry!`);
                continue;
            }

            const formData = new FormData(formElement);
            formData.set('file_type', format);
            formData.set('avatar', file);
            formData.set('user_name', name1);

            const importFn = selected_group ? importGroupChat : importCharacterChat;
            const result = await importFn(formData, { refresh: false });
            importedFileNames.push(...result);
        }

        if (importedFileNames.length > 0) {
            toastr.success(t`Successfully imported ${importedFileNames.length} chat(s).`);
        }

        await displayPastChats(importedFileNames);

        targetElement.value = '';
    });

    $('#rm_button_group_chats').on('click', function () {
        selected_button = 'group_chats';
        select_group_chats(null, false);
    });

    $('#rm_button_back_from_group').on('click', function () {
        selected_button = 'characters';
        select_rm_characters();
    });

    $('#dupe_button').on('click', async function () {
        await duplicateCharacter();
    });

    $(document).on('click', '.mes_stop', function () {
        stopGeneration();
    });

    $(document).on('click', '#form_sheld .stscript_continue', function () {
        pauseScriptExecution();
    });

    $(document).on('click', '#form_sheld .stscript_pause', function () {
        pauseScriptExecution();
    });

    $(document).on('click', '#form_sheld .stscript_stop', function () {
        stopScriptExecution();
    });

    $(document).on('click', '.drawer-opener', doDrawerOpenClick);

    $('.drawer-toggle').on('click', doNavbarIconClick);

    $('html').on('touchstart mousedown', async function (e) {
        const clickTarget = $(e.target);

        const forbiddenTargets = [
            '#character_cross',
            '#avatar-and-name-block',
            '#shadow_popup',
            '.popup',
            '#world_popup',
            '.ui-widget',
            '.text_pole',
            '#toast-container',
            '.select2-results',
        ];

        for (const id of forbiddenTargets) {
            if (clickTarget.closest(id).length > 0) {
                return;
            }
        }

        // This autocloses open drawers that are not pinned if a click happens inside the app which does not target them.
        const targetParentHasOpenDrawer = clickTarget.parents('.openDrawer').length;
        if (!clickTarget.hasClass('drawer-icon') && !clickTarget.hasClass('openDrawer')) {
            if (targetParentHasOpenDrawer === 0) {
                for (const panel of document.querySelectorAll('.drawer-content.openDrawer:not(.pinnedOpen)')) {
                    setTopLevelDrawerOpen(panel, false);
                }
            }
        }
    });

    $(document).on('click', '.inline-drawer-toggle', async function (e) {
        if ($(e.target).hasClass('text_pole')) {
            return;
        }
        const drawer = $(this).closest('.inline-drawer');
        const drawerEl = drawer.get(0);
        if (!drawerEl || drawerEl.nodeType !== 1) {
            console.debug('inline-drawer-toggle: .inline-drawer ancestor not found', this);
            return;
        }
        const drawerContent = drawer.find('>.inline-drawer-content');
        const drawerContentEl = drawerContent.get(0);
        if (!drawerContentEl || drawerContentEl.nodeType !== 1) {
            console.debug('inline-drawer-toggle: .inline-drawer-content not found', drawerEl);
            return;
        }

        const open = toggleInlineDrawer(drawerEl, animation_duration);

        // Set the height of "autoSetHeight" textareas within the inline-drawer to their scroll height
        if (open && !CSS.supports('field-sizing', 'content')) {
            const textareas = drawerContent.find('textarea.autoSetHeight').get();
            if (textareas.length > 0) {
                await resetScrollHeight(textareas);
            }
        }
    });

    $(document).on('click', '.inline-drawer-maximize', function () {
        const icon = $(this).find('.inline-drawer-icon, .floating_panel_maximize');
        icon.toggleClass('fa-window-maximize fa-window-restore');
        const drawerContent = $(this).closest('.drawer-content');
        drawerContent.toggleClass('maximized');
        const drawerId = drawerContent.attr('id');
        resetMovableStyles(drawerId);
    });

    $(document).on('click', '.mes .avatar', function () {
        const messageElement = $(this).closest('.mes');
        const thumbURL = $(this).children('img').attr('src');
        const charsPath = '/characters/';
        const targetAvatarImg = thumbURL.includes('/thumbnail?')
            ? new URL(thumbURL, window.location.href).searchParams.get('file') || ''
            : thumbURL.substring(thumbURL.lastIndexOf('=') + 1);
        const charname = targetAvatarImg.replace('.png', '');
        const isValidCharacter = characters.some(x => x.avatar === targetAvatarImg);

        // Remove existing zoomed avatars for characters that are not the clicked character when moving UI is not enabled
        if (!power_user.movingUI) {
            $('.zoomed_avatar').each(function () {
                const currentForChar = $(this).attr('forChar');
                if (currentForChar !== charname && typeof currentForChar !== 'undefined') {
                    console.debug(`Removing zoomed avatar for character: ${currentForChar}`);
                    $(this).remove();
                }
            });
        }

        const avatarSrc = (isDataURL(thumbURL) || /^\/?img\/(?:.+)/.test(thumbURL)) ? thumbURL : charsPath + encodeURIComponent(targetAvatarImg);
        if ($(`.zoomed_avatar[forChar="${charname}"]`).length) {
            console.debug('removing container as it already existed');
            $(`.zoomed_avatar[forChar="${charname}"]`).fadeOut(animation_duration, () => {
                $(`.zoomed_avatar[forChar="${charname}"]`).remove();
            });
        } else {
            console.debug('making new container from template');
            const template = $('#zoomed_avatar_template').html();
            const newElement = $(template);
            newElement.attr('forChar', charname);
            newElement.attr('id', `zoomFor_${charname}`);
            newElement.addClass('draggable');
            newElement.find('.drag-grabber').attr('id', `zoomFor_${charname}header`);

            $('body').append(newElement);
            newElement.fadeIn(animation_duration);
            const zoomedAvatarImgElement = $(`.zoomed_avatar[forChar="${charname}"] img`);
            if (messageElement.attr('is_user') == 'true' || (messageElement.attr('is_system') == 'true' && !isValidCharacter)) {
                //handle user and system avatars
                const isValidPersona = targetAvatarImg in power_user.personas;
                if (isValidPersona) {
                    const personaSrc = getUserAvatar(targetAvatarImg);
                    zoomedAvatarImgElement.attr('src', personaSrc);
                    zoomedAvatarImgElement.attr('data-izoomify-url', personaSrc);
                } else {
                    zoomedAvatarImgElement.attr('src', thumbURL);
                    zoomedAvatarImgElement.attr('data-izoomify-url', thumbURL);
                }
            } else if (messageElement.attr('is_user') == 'false') { //handle char avatars
                zoomedAvatarImgElement.attr('src', avatarSrc);
                zoomedAvatarImgElement.attr('data-izoomify-url', avatarSrc);
            }
            loadMovingUIState();
            $(`.zoomed_avatar[forChar="${charname}"]`).css('display', 'flex');
            dragElement(newElement);

            if (power_user.zoomed_avatar_magnification) {
                const container = $('.zoomed_avatar_container');
                if (typeof container.izoomify === 'function') {
                    container.izoomify();
                } else {
                    void ensureIzoomifyLoaded().then(() => {
                        if (typeof container.izoomify === 'function') {
                            container.izoomify();
                        }
                    });
                }
            }

            $('.zoomed_avatar, .zoomed_avatar .dragClose').on('click touchend', (e) => {
                if (e.target.closest('.dragClose')) {
                    $(`.zoomed_avatar[forChar="${charname}"]`).fadeOut(animation_duration, () => {
                        $(`.zoomed_avatar[forChar="${charname}"]`).remove();
                    });
                }
            });

            zoomedAvatarImgElement.on('dragstart', (e) => {
                console.log('saw drag on avatar!');
                e.preventDefault();
                return false;
            });
        }
    });

    document.addEventListener('click', function (e) {
        if (!(e.target instanceof HTMLElement)) return;
        if (e.target.matches('#OpenAllWIEntries')) {
            document.querySelectorAll('#world_popup_entries_list .inline-drawer').forEach((/** @type {HTMLElement} */ drawer) => {
                delay(0).then(() => toggleDrawer(drawer, true));
            });
        } else if (e.target.matches('#CloseAllWIEntries')) {
            document.querySelectorAll('#world_popup_entries_list .inline-drawer').forEach((/** @type {HTMLElement} */ drawer) => {
                toggleDrawer(drawer, false);
            });
        }
    });

    $(document).on('click', '.open_alternate_greetings', openAlternateGreetings);
    /* $('#set_character_world').on('click', openCharacterWorldPopup); */

    $(document).on('focus', 'input.auto-select, textarea.auto-select', function () {
        if (!power_user.enable_auto_select_input) return;
        const control = $(this)[0];
        if (control instanceof HTMLInputElement || control instanceof HTMLTextAreaElement) {
            control.select();
            console.debug('Auto-selecting content of input control', control);
        }
    });

    $(document).on('keydown', function (e) {
        if (e.key === 'Escape' && !e.isDefaultPrevented() && !e.originalEvent?.isComposing
            && e.keyCode !== 229 && !document.querySelector('dialog[open]')) {
            const isEditVisible = $('#curEditTextarea').is(':visible') || $('.reasoning_edit_textarea').length > 0;
            if (isEditVisible && power_user.auto_save_msg_edits === false) {
                closeMessageEditor('all');
                e.preventDefault();
                return;
            }
            if (isEditVisible && power_user.auto_save_msg_edits === true) {
                chatElement.find(`.mes[mesid="${this_edit_mes_id}"] .mes_edit_done`).trigger('click');
                closeMessageEditor('reasoning');
                e.preventDefault();
                return;
            }
            if (this_edit_mes_id === undefined && $('#mes_stop').is(':visible')) {
                $('#mes_stop').trigger('click');
                if (chat.length === 0) return;
                const lastMessage = chat[chat.length - 1];
                if (Array.isArray(lastMessage.swipes) && lastMessage.swipe_id == lastMessage.swipes.length) {
                    $('.last_mes .swipe_left').trigger('click');
                }
            }
        }
    });

    $('#char-management-dropdown').on('change', async (e) => {
        const targetElement = /** @type {HTMLSelectElement} */ (e.target);
        const target = $(targetElement.selectedOptions).attr('id');
        switch (target) {
            case 'set_character_world':
                await openCharacterWorldPopup();
                break;
            case 'set_chat_character_settings':
                await setCharacterSettingsOverrides();
                break;
            case 'renameCharButton':
                await renameCharacter();
                break;
            case 'import_character_info':
                await importEmbeddedWorldInfo();
                break;
            case 'character_source': {
                const source = getCharacterSource(this_chid);
                if (source && isValidUrl(source)) {
                    const url = new URL(source);
                    const confirm = await Popup.show.confirm('Open Source', `<span>Do you want to open the link to ${url.hostname} in a new tab?</span><var>${url}</var>`);
                    if (confirm) {
                        window.open(source, '_blank');
                    }
                } else {
                    toastr.info('This character doesn\'t seem to have a source.');
                }
            } break;
            case 'replace_update': {
                let onlineUrl = getCharacterSource(this_chid);

                const POPUP_RESULT_URL = POPUP_RESULT.CUSTOM1, POPUP_RESULT_FILE = POPUP_RESULT.CUSTOM2;
                const result = await Popup.show.confirm(t`Replace Character`,
                    `<p>${t`Choose a new character card to replace this character with.`}</p>` +
                    `<p>${t`You can also replace this character with the one from the online source.`}${onlineUrl ? `<br />This character was downloaded from: <var>${onlineUrl}</var>` : ''}</p>` +
                    `<p>${t`All chats, assets and group memberships will be preserved, but local changes to the character data will be lost.`}<br />${t`Proceed?`}</p>`,
                    {
                        okButton: false,
                        customButtons: [{
                            text: t`Replace with URL`,
                            result: POPUP_RESULT_URL,
                            classes: ['popup-button-ok'],
                        }, {
                            text: t`Replace with File`,
                            result: POPUP_RESULT_FILE,
                            classes: ['popup-button-ok'],
                        }],
                        defaultResult: onlineUrl ? POPUP_RESULT_URL : POPUP_RESULT_FILE,
                    });

                // Remember the chat currently selected, so we can reload it after the replacement
                const currentChatFile = characters[this_chid].chat;
                const replacementAvatar = characters[this_chid].avatar;
                async function replaceAndReopenChat(importAction) {
                    await importAction();
                    try {
                        await openCharacterChat(currentChatFile);
                        await refreshCharacterAvatarImages(replacementAvatar);
                    } catch (error) {
                        console.warn('Character replaced, but its chat or avatar could not be refreshed:', error);
                        toastr.warning(error?.message, t`Character replaced; refresh failed`);
                    }
                }

                async function showReplacementError(error) {
                    console.warn('Failed to replace the character card:', error);
                    toastr.error(
                        error?.message || t`Failed to replace the character card.`,
                        t`Character replacement failed`,
                    );
                    try {
                        await getCharacters();
                    } catch (refreshError) {
                        console.warn('Failed to refresh characters after replacement error:', refreshError);
                    }
                }

                switch (result) {
                    case POPUP_RESULT_FILE: {
                        try {
                            const files = await window.__TAURITAVERN__.api.characterCards.pickFiles({ multiple: false });
                            const file = files?.[0];
                            if (file) {
                                await replaceAndReopenChat(() => processDroppedFiles(
                                    [file],
                                    new Map([[file, replacementAvatar]]),
                                    { replacement: true },
                                ));
                            }
                        } catch (error) {
                            await showReplacementError(error);
                        }
                        break;
                    }
                    case POPUP_RESULT_URL: {
                        const inputUrl = await Popup.show.input(t`Replace Character from URL`,
                            `<p>${t`Enter the URL of the character card to replace this character with.`}</p>` +
                            (onlineUrl ? `<p>${t`This character was downloaded from: <var>${onlineUrl}</var>`}</p>` : ''),
                            onlineUrl);
                        if (!inputUrl) {
                            break;
                        }
                        onlineUrl = inputUrl;
                        try {
                            await replaceAndReopenChat(() => importFromExternalUrl(onlineUrl, {
                                preserveFileName: replacementAvatar,
                                replacement: true,
                            }));
                        } catch (error) {
                            await showReplacementError(error);
                        }
                        break;
                    }
                }
            } break;
            case 'import_tags': {
                await importTags(characters[this_chid], { importSetting: tag_import_setting.ASK });
            } break;
            /*case 'delete_button':
                popup_type = "del_ch";
                callPopup(`
                        <h3>Delete the character?</h3>
                        <b>THIS IS PERMANENT!<br><br>
                        THIS WILL ALSO DELETE ALL<br>
                        OF THE CHARACTER'S CHAT FILES.<br><br></b>`
                );
                break;*/
            default:
                await eventSource.emit(event_types.CHARACTER_MANAGEMENT_DROPDOWN, target);
        }
        $('#char-management-dropdown').prop('selectedIndex', 0);
    });

    $(window).on('beforeunload', () => {
        cancelTtsPlay();
        if (streamingProcessor) {
            console.log('Page reloaded. Aborting streaming...');
            streamingProcessor.onStopStreaming();
        }
    });

    $('.user_stats_button').on('click', function () {
        userStatsHandler();
    });

    $(document).on('click', '.external_import_button, #external_import_button', async () => {
        const iosCaps = getActiveIosPolicyCapabilities();
        if (iosCaps && iosCaps.content?.external_import === false) {
            globalThis.toastr?.error?.('External import is disabled by your iOS policy.');
            return;
        }

        const html = await renderTemplateAsync('importCharacters');
        const input = await callGenericPopup(html, POPUP_TYPE.INPUT, '', { allowVerticalScrolling: true, wider: true, okButton: $('#popup_template').attr('popup-button-import'), rows: 4 });

        if (!input) {
            console.debug('Custom content import cancelled');
            return;
        }

        // break input into one input per line
        const inputs = String(input).split('\n').map(x => x.trim()).filter(x => x.length > 0);

        for (const url of inputs) {
            await importFromExternalUrl(url);
        }
    });

    charDragDropHandler = new DragAndDropHandler('body', async (files, event) => {
        if (!files.length) {
            await importFromURL(event.originalEvent.dataTransfer.items, files);
        }
        await processDroppedFiles(files);
    }, { noAnimation: true });

    chatDragDropHandler = new DragAndDropHandler('#select_chat_popup', async (_, event) => {
        const importFile = document.getElementById('chat_import_file');
        if (importFile instanceof HTMLInputElement) {
            importFile.files = event.originalEvent.dataTransfer.files;
            $(importFile).trigger('change');
        }
    });

    $('#charListGridToggle').on('click', async () => {
        doCharListDisplaySwitch();
    });

    $('#hideCharPanelAvatarButton').on('click', function () {
        const panel = $('#avatar-and-name-block').stop(true, true);
        const open = panel.css('display') === 'none';
        panel.slideToggle();
        $(this).attr('aria-expanded', String(open));
    });

    $(document).on('click', '#show_more_messages', async function (event) {
        event.stopPropagation();
        event.preventDefault();
        await showMoreMessages();
    });

    $(document).on('click', '.open_characters_library', async function () {
        await getCharacters();
        await eventSource.emit(event_types.OPEN_CHARACTER_LIBRARY);
    });

    // Added here to prevent execution before script.js is loaded and get rid of quirky timeouts
    await firstLoadInit();
    registerSyncReloadPreparer(() => {
        cancelPendingSettingsSave();
        cancelPendingGlobalVariablesSaves();
        cancelPendingWorldInfoSettingsSave();
        cancelDebouncedChatSave();
        cancelDebouncedMetadataSave();
        markActiveChatRevisionSupersededBySync();
    });
    syncAppliedReconciler = installSyncAppliedReconciler({
        cancelPendingSettingsSave,
        cancelPendingGlobalVariablesSaves,
        cancelPendingWorldInfoSettingsSave,
        cancelDebouncedChatSave,
        cancelDebouncedMetadataSave,
        markActiveChatRevisionSupersededBySync,
        isPageReloadPending: isSyncReloadPending,
        getSettings,
        getCharacters,
        reloadCurrentChat,
        isGenerationActive: () => Boolean(
            isGenerating()
            || (streamingProcessor && !streamingProcessor.isFinished)
            || hasActiveAgentRun(),
        ),
        isGroupGenerating: () => is_group_generating,
        eventSource,
        eventTypes: event_types,
        agentRunStateChangedEvent: AGENT_RUN_STATE_CHANGED_EVENT,
    });
    initializeShareTargetImport({
        importFromExternalUrl,
        processDroppedFiles,
    });

    window.addEventListener('beforeunload', (e) => {
        const lifecycleOwnsChatSave = Boolean(sessionStateFlushPromise) && !sessionFlushStartedWithChatSave;
        if ((isChatSaving && !lifecycleOwnsChatSave) || this_edit_mes_id >= 0) {
            e.preventDefault();
            e.returnValue = true;
        }
    });
});
