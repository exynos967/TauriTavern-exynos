// @ts-check

import { CHAT_COMMIT_REASON } from '../chat-payload-transport.js';
import { SWIPE_DIRECTION, SWIPE_SOURCE } from '../constants.js';
import { eventSource, event_types } from '../events.js';
import { saveLogprobsForActiveMessage } from '../logprobs.js';
import { formatGenerationTimer, updateMessageGenerationInfo } from '../message-generation-info.js';
import { generatedTextFiltered, playMessageSound, power_user } from '../power-user.js';
import { PromptReasoning, ReasoningHandler, parseReasoningInSwipes } from '../reasoning.js';
import { replaceTransientMesTextHtmlWithRuntimePolicy } from '../tauri/message/mes-text-write.js';
import { getStreamingRenderInterval, normalizeStreamingFps } from '../tauri/perf/streaming-render-policy.js';
import { getTokenCountAsync } from '../tokenizers.js';
import { GenerationError, appendApiError } from '../util/generation-error.js';
import { shouldEmitCharacterMessageEvents } from '../util/generation-lifecycle.js';
import { getPromptCacheUsage } from '../util/prompt-cache-usage.js';
import { Stopwatch, delay } from '../utils.js';
import { getStoppingStrings } from './prompt-helpers.js';
import { cleanUpMessage, processImageAttachment } from './response-extractors.js';
import { getScriptRuntime } from './script-runtime.js';

/**
 * Returns the host jQuery helper without relying on global ambient @types/jquery declarations.
 * @returns {any}
 */
function getJQuery() {
    return /** @type {any} */ (globalThis).$;
}

export class StreamingProcessor {
    /** @type {ResizeObserver | null} */
    #scrollObserver = null;

    /**
     * Creates a new streaming processor.
     * @param {string} type Generation type
     * @param {boolean} forceName2 If true, force the use of name2
     * @param {Date} timeStarted Date when generation was started
     * @param {string} continueMessage Previous message if the type is 'continue'
     * @param {PromptReasoning} promptReasoning Prompt reasoning instance
     * @param {any} [compiledTurnState=null]
     * @param {any} [generationSessionGuard=null]
     */
    constructor(type, forceName2, timeStarted, continueMessage, promptReasoning, compiledTurnState = null, generationSessionGuard = null) {
        const rt = getScriptRuntime();
        this.result = '';
        this.compiledTurnState = compiledTurnState;
        this.sessionGuard = generationSessionGuard ?? rt.captureChatSessionGuard();
        this.abortedBySessionChange = false;
        /** @type {any} */
        this.targetMessage = null;
        this.messageId = -1;
        /** @type {HTMLElement | null} */
        this.messageDom = null;
        /** @type {HTMLElement | null} */
        this.messageTextDom = null;
        this.writeMesText = rt.createStreamingMesTextWriter();
        /** @type {HTMLElement | null} */
        this.messageTimerDom = null;
        /** @type {HTMLElement | null} */
        this.messageTokenCounterDom = null;
        /** @type {HTMLTextAreaElement | null} */
        this.sendTextarea = document.querySelector('#send_textarea');
        this.type = type;
        this.force_name2 = forceName2;
        this.isStopped = false;
        this.isFinished = false;
        /** @type {() => AsyncGenerator<{ text: string, swipes: string[], logprobs: import('../logprobs.js').TokenLogprobs, toolCalls: any[], state: any }, void, void>} */
        this.generator = this.nullStreamingGeneration;
        this.abortController = new AbortController();
        this.abortController.signal.addEventListener('abort', () => this.#stopFollowing(), { once: true });
        this.firstMessageText = '...';
        this.timeStarted = timeStarted;
        /** @type {number | null} */
        this.timeToFirstToken = null;
        this.createdAt = new Date();
        this.continueMessage = type === 'continue' ? continueMessage : '';
        /** @type {string[]} */
        this.swipes = [];
        /** @type {import('../logprobs.js').TokenLogprobs[]} */
        this.messageLogprobs = [];
        /** @type {any[]} */
        this.toolCalls = [];
        // Initialize reasoning in its own handler
        this.reasoningHandler = new ReasoningHandler(timeStarted);
        /** @type {PromptReasoning} */
        this.promptReasoning = promptReasoning;
        /** @type {string[]} */
        this.images = [];
        /** @type {string | null} */
        this.reasoningSignature = null;
        /** @type {any} */
        this.native = null;
        /** @type {any} */
        this.promptCache = null;
        /** @type {import('../util/generation-error.js').ApiErrorInfo | null} */
        this.apiError = null;
        /** @type {boolean} */
        this.appendedNewMessage = false;
        /** @type {number | undefined} */
        this.saveSeqBeforeReply = undefined;
        /** @type {number | undefined} */
        this.chatLengthAfterReply = undefined;
        /** @type {string[] | null} */
        this.stoppingStrings = null;
        /** @type {any} */
        this.requestContext = null;
    }

    /**
     * Initializes DOM elements for the current message.
     * @param {number} messageId Current message ID
     * @param {boolean | null} [continueOnReasoning=null] If continuing on reasoning
     */
    async #checkDomElements(messageId, continueOnReasoning = null) {
        if (!this.messageDom?.isConnected || !this.messageTextDom?.isConnected) {
            this.#stopFollowing();
            this.messageDom = document.querySelector(`#chat .mes[mesid="${messageId}"]`);
            this.messageTextDom = this.messageDom?.querySelector('.mes_text') ?? null;
            this.messageTimerDom = this.messageDom?.querySelector('.mes_timer') ?? null;
            this.messageTokenCounterDom = this.messageDom?.querySelector('.tokenCounterDisplay') ?? null;
        }
        if (continueOnReasoning) {
            await this.reasoningHandler.process(messageId, false, this.promptReasoning);
        }
        this.reasoningHandler.updateDom(messageId);
    }

    #stopFollowing() {
        this.#scrollObserver?.disconnect();
        this.#scrollObserver = null;
    }

    /** @param {boolean} isFinal */
    #followStreamingMessage(isFinal) {
        const rt = getScriptRuntime();
        const message = this.messageDom;
        if (isFinal || power_user.waifuMode || !message || typeof ResizeObserver === 'undefined') {
            this.#stopFollowing();
            if (!rt.scrollLock && !rt.isChatScrollUserInteracting) {
                rt.scrollChatToBottom({ waitForFrame: true, respectScrollLock: true });
            }
            return;
        }

        // A frame callback runs before layout. Observe the whole row instead, including reasoning
        // and extension content, so same-height edits don't force a scrollHeight measurement.
        if (this.#scrollObserver || this.abortController.signal.aborted || !power_user.auto_scroll_chat_to_bottom) return;
        rt.stopOpeningLayoutFollow();
        this.#scrollObserver = new ResizeObserver(() => {
            if (!message.isConnected || this.abortController.signal.aborted
                || !rt.isSameActiveChatSession(this.sessionGuard) || rt.chat[this.messageId] !== this.targetMessage) {
                this.#stopFollowing();
                return;
            }
            rt.scrollChatToBottom({ respectScrollLock: true });
        });
        this.#scrollObserver.observe(message, { box: 'border-box' });
    }

    markUIGenStarted() {
        getScriptRuntime().deactivateSendButtons();
    }

    markUIGenStopped() {
        getScriptRuntime().unblockGeneration();
    }

    #cloneActiveSwipeExtra() {
        if (this.type === 'impersonate') {
            return;
        }
        const rt = getScriptRuntime();
        const canReadLiveChat = !this.abortedBySessionChange && rt.isSameActiveChatSession(this.sessionGuard);
        const msg = this.targetMessage ?? (canReadLiveChat && this.messageId >= 0 ? rt.chat[this.messageId] : null);
        if (!msg || !Array.isArray(msg.swipe_info)) {
            return;
        }
        const swipeId = Number(msg.swipe_id ?? 0);
        const swipeInfo = msg.swipe_info[swipeId];
        if (swipeInfo && typeof swipeInfo === 'object') {
            swipeInfo.extra = msg.extra ? structuredClone(msg.extra) : {};
        }
    }

    abortIfSessionInvalidated() {
        if (this.abortedBySessionChange) {
            return true;
        }
        const rt = getScriptRuntime();
        const validSession = rt.isSameActiveChatSession(this.sessionGuard);
        const validTarget = this.type === 'impersonate'
            || (this.messageId >= 0 && this.targetMessage !== null && rt.chat[this.messageId] === this.targetMessage);
        if (!validSession || !validTarget) {
            this.#cloneActiveSwipeExtra();
            this.abortedBySessionChange = true;
            this.isStopped = true;
            this.abortController.abort();
            return true;
        }
        return false;
    }

    /**
     * @param {string} text
     * @returns {Promise<number>}
     */
    async onStartStreaming(text) {
        const rt = getScriptRuntime();
        if (!rt.isSameActiveChatSession(this.sessionGuard)) {
            this.abortedBySessionChange = true;
            this.isStopped = true;
            this.abortController.abort();
            return -1;
        }
        const continueOnReasoning = !!(this.type === 'continue' && this.promptReasoning.prefixReasoning);
        if (continueOnReasoning) {
            this.reasoningHandler.initContinue(this.promptReasoning);
        }

        let messageId = -1;

        if (this.type == 'impersonate') {
            if (this.sendTextarea) {
                this.sendTextarea.value = '';
                this.sendTextarea.dispatchEvent(new Event('input', { bubbles: true }));
            }
        } else {
            const replyRes = await rt.saveReply({
                type: this.type,
                getMessage: text,
                fromStreaming: true,
                generationSessionGuard: this.sessionGuard,
            });
            if (replyRes?.abortedBySessionChange || !rt.isSameActiveChatSession(this.sessionGuard)) {
                this.abortedBySessionChange = true;
                this.isStopped = true;
                this.abortController.abort();
                return -1;
            }
            const chat = rt.chat;
            this.appendedNewMessage = Boolean(replyRes?.appendedNewMessage);
            this.saveSeqBeforeReply = replyRes?.saveSeqBeforeReply ?? rt.completedChatSaveSeq;
            this.chatLengthAfterReply = replyRes?.chatLengthAfterReply ?? chat.length;
            const resolvedTarget = replyRes?.targetMessage ?? null;
            messageId = resolvedTarget ? chat.indexOf(resolvedTarget) : -1;
            if (messageId < 0) {
                this.abortedBySessionChange = true;
                this.isStopped = true;
                this.abortController.abort();
                return -1;
            }
            this.targetMessage = resolvedTarget;
            await this.#checkDomElements(messageId, continueOnReasoning);
            if (!rt.isSameActiveChatSession(this.sessionGuard) || rt.chat[messageId] !== this.targetMessage) {
                this.abortedBySessionChange = true;
                this.isStopped = true;
                this.abortController.abort();
                return -1;
            }
            delete rt.chat[messageId].extra.token_count;
            getJQuery()(this.messageDom).find('.mes_generation_info, .tokenCounterDisplay').empty();
            this.markUIGenStarted();
        }
        rt.hideSwipeButtons({ hideCounters: true });
        rt.scrollChatToBottom({ waitForFrame: true, respectScrollLock: true });
        return messageId;
    }

    /**
     * @param {number} messageId
     * @param {string} text
     * @param {boolean} [isFinal=false]
     */
    async onProgressStreaming(messageId, text, isFinal = false) {
        const rt = getScriptRuntime();
        const isImpersonate = this.type == 'impersonate';
        const isContinue = this.type == 'continue';

        if (!isImpersonate && !isContinue && Array.isArray(this.swipes) && this.swipes.length > 0) {
            for (let i = 0; i < this.swipes.length; i++) {
                this.swipes[i] = cleanUpMessage({
                    getMessage: this.swipes[i],
                    isImpersonate: false,
                    isContinue: false,
                    displayIncompleteSentences: true,
                    stoppingStrings: this.stoppingStrings,
                });
            }
        }

        let processedText = cleanUpMessage({
            getMessage: text,
            isImpersonate: isImpersonate,
            isContinue: isContinue,
            displayIncompleteSentences: !isFinal,
            stoppingStrings: this.stoppingStrings,
        });

        if (!isFinal) {
            processedText = rt.balanceStreamingMarkup(processedText);
        }

        if (this.abortIfSessionInvalidated()) {
            return;
        }
        if (isImpersonate) {
            if (this.sendTextarea) {
                this.sendTextarea.value = processedText;
                this.sendTextarea.dispatchEvent(new Event('input', { bubbles: true }));
            }
        } else {
            const mesChanged = rt.chat[messageId].mes !== processedText;
            await this.#checkDomElements(messageId);
            if (this.abortIfSessionInvalidated()) {
                return;
            }
            const currentTime = new Date();
            rt.chat[messageId].mes = processedText;
            rt.chat[messageId].gen_started = this.timeStarted;
            rt.chat[messageId].gen_finished = currentTime;
            if (!rt.chat[messageId].extra) {
                rt.chat[messageId].extra = {};
            }
            rt.chat[messageId].extra.time_to_first_token = this.timeToFirstToken;
            rt.chat[messageId].extra.prompt_cache = this.promptCache ?? undefined;

            // Update reasoning
            await this.reasoningHandler.process(messageId, mesChanged, this.promptReasoning);
            if (this.abortIfSessionInvalidated()) {
                return;
            }
            if (this.apiError) {
                rt.chat[messageId].mes = appendApiError(rt.chat[messageId].mes, this.apiError);
                rt.chat[messageId].extra.api_error = this.apiError;
            }
            processedText = rt.chat[messageId].mes;

            // Token count update.
            const tokenCountText = this.reasoningHandler.reasoning + processedText;
            const currentTokenCount = isFinal && rt.shouldCountMessageTokens() ? await getTokenCountAsync(tokenCountText, 0) : 0;
            if (this.abortIfSessionInvalidated()) {
                return;
            }
            if (currentTokenCount) {
                rt.chat[messageId].extra.token_count = currentTokenCount;
                if (this.messageTokenCounterDom instanceof HTMLElement) {
                    this.messageTokenCounterDom.textContent = `${currentTokenCount}t`;
                }
            }

            if ((this.type == 'swipe' || this.type === 'continue') && Array.isArray(rt.chat[messageId].swipes)) {
                const msg = rt.chat[messageId];
                msg.swipes[msg.swipe_id] = processedText;
                msg.swipe_info[msg.swipe_id] = {
                    'send_date': msg.send_date,
                    'gen_started': msg.gen_started,
                    'gen_finished': msg.gen_finished,
                    'extra': isFinal ? structuredClone(msg.extra) : (msg.extra ? { ...msg.extra } : {}),
                };
            }

            if (this.messageDom instanceof HTMLElement && this.messageTextDom instanceof HTMLElement) {
                if (isFinal) {
                    const msg = rt.chat[messageId];
                    const { name, is_system, is_user } = msg;
                    const formattedHtml = rt.messageFormatting(processedText, name, is_system, is_user, messageId);
                    rt.lastFinalFormattedMessage = {
                        message: msg,
                        messageId,
                        depth: rt.getNonSystemDepth(messageId),
                        text: processedText,
                        name,
                        isSystem: is_system,
                        isUser: is_user,
                        html: formattedHtml,
                    };
                    replaceTransientMesTextHtmlWithRuntimePolicy(this.messageDom, formattedHtml);
                } else {
                    this.writeMesText(messageId, processedText);
                }
            }

            const timePassed = /** @type {{ timerValue?: string, timerTitle?: string, tokenRate?: number | null }} */ (
                /** @type {any} */ (formatGenerationTimer)(
                    this.timeStarted,
                    currentTime,
                    currentTokenCount,
                    this.reasoningHandler.getDuration(),
                    this.timeToFirstToken,
                )
            );
            if (isFinal) {
                updateMessageGenerationInfo(this.messageDom, rt.chat[messageId], timePassed.tokenRate ?? null);
            }
            if (this.messageTimerDom instanceof HTMLElement) {
                if (timePassed.timerValue !== undefined && this.messageTimerDom.textContent !== timePassed.timerValue) {
                    this.messageTimerDom.textContent = timePassed.timerValue;
                }
                if (timePassed.timerTitle !== undefined && this.messageTimerDom.title !== timePassed.timerTitle) {
                    this.messageTimerDom.title = timePassed.timerTitle;
                }
            }

            this.setFirstSwipe(messageId, isFinal);
        }

        this.#followStreamingMessage(isFinal);
    }

    /**
     * Finalizes an intermediary message after generation is complete, or a tool call is performed.
     * Performs essential message processing (code blocks, reasoning, swipes, attachments, events)
     * without the heavier finish operations (UI unlock - optional, auto-swipe, sound, save chat).
     * @param {number} messageId - The message ID to finalize.
     * @param {string} text - The message text.
     * @param {Object} [options={}] - Additional options for finalization.
     * @param {boolean} [options.unlockUI=true] - Whether to unlock the generation UI.
     * @param {boolean} [options.hasToolCalls=false] - Whether the message owns tool calls.
     * @returns {Promise<boolean>}
     */
    async finalizeIntermediaryMessage(messageId, text, { unlockUI = true, hasToolCalls = false } = {}) {
        const rt = getScriptRuntime();
        if (this.abortIfSessionInvalidated()) {
            if (unlockUI) this.markUIGenStopped();
            return false;
        }
        await this.onProgressStreaming(messageId, text, true);
        if (this.abortIfSessionInvalidated()) {
            if (unlockUI) this.markUIGenStopped();
            return false;
        }
        const messageElement = rt.chatElement.find(`.mes[mesid="${messageId}"]`);
        const message = this.type === 'impersonate' ? null : (this.targetMessage ?? rt.chat[messageId]);
        if (this.type !== 'impersonate' && (!message || rt.chat[messageId] !== message)) {
            this.abortedBySessionChange = true;
            this.isStopped = true;
            this.abortController.abort();
            if (unlockUI) this.markUIGenStopped();
            return false;
        }

        if (this.type !== 'impersonate') {
            await this.reasoningHandler.finish(messageId);
            if (this.abortIfSessionInvalidated()) {
                if (unlockUI) this.markUIGenStopped();
                return false;
            }
        }

        if (message && Array.isArray(this.swipes) && this.swipes.length > 0) {
            const swipeInfoExtra = structuredClone(message.extra ?? {});
            delete swipeInfoExtra.token_count;
            delete swipeInfoExtra.reasoning;
            delete swipeInfoExtra.reasoning_duration;
            const swipeInfo = {
                send_date: message.send_date,
                gen_started: message.gen_started,
                gen_finished: message.gen_finished,
                extra: swipeInfoExtra,
            };
            const swipeInfoArray = Array(this.swipes.length).fill(undefined).map(() => structuredClone(swipeInfo));
            parseReasoningInSwipes(this.swipes, swipeInfoArray, message.extra?.reasoning_duration);
            message.swipes.push(...this.swipes);
            message.swipe_info.push(...swipeInfoArray);
        }

        if (this.type !== 'impersonate' && message) {
            // Store provider metadata before syncing the active swipe.
            if (this.reasoningSignature) {
                message.extra.reasoning_signature = this.reasoningSignature;
            }
            if (this.native) {
                message.extra.native = this.native;
            }
            if (this.requestContext) {
                message.extra.api = this.requestContext.chatCompletionSource;
                message.extra.model = this.requestContext.model;
                if (this.native || this.reasoningSignature || hasToolCalls) {
                    message.extra.provider_replay = { ...this.requestContext, text: this.result };
                }
            }
        }

        rt.syncMesToSwipe(messageId);
        saveLogprobsForActiveMessage(this.messageLogprobs.filter(Boolean), this.continueMessage);

        if (message && Array.isArray(this.images) && this.images.length > 0) {
            await processImageAttachment(message, { imageUrls: this.images });
            if (this.abortIfSessionInvalidated()) {
                if (unlockUI) this.markUIGenStopped();
                return false;
            }
            rt.appendMediaToMessage(message, getJQuery()(this.messageDom));
        }

        if (unlockUI) {
            this.markUIGenStopped();
        }

        if (this.type !== 'impersonate') {
            const emitMessageEvents = shouldEmitCharacterMessageEvents(message, hasToolCalls);
            if (emitMessageEvents) {
                await eventSource.emit(event_types.MESSAGE_RECEIVED, this.messageId, this.type);
                if (this.abortIfSessionInvalidated()) {
                    return false;
                }
            }
            await rt.finalizeMessageContent(messageId, emitMessageEvents ? event_types.CHARACTER_MESSAGE_RENDERED : null, this.type);
            if (this.abortIfSessionInvalidated()) {
                return false;
            }
        } else {
            await eventSource.emit(event_types.IMPERSONATE_READY, text);
            if (this.abortIfSessionInvalidated()) {
                return false;
            }
        }

        rt.updateSwipeCounter(messageId, { message, messageElement });
        return true;
    }

    /**
     * @param {number} messageId
     * @param {string} text
     */
    async onFinishStreaming(messageId, text) {
        const rt = getScriptRuntime();
        const capturedMessage = this.targetMessage ?? rt.chat[messageId] ?? null;
        const sessionGuard = this.sessionGuard ?? rt.captureChatSessionGuard(capturedMessage);
        const capturedSwipeId = capturedMessage ? Number(capturedMessage.swipe_id ?? 0) : 0;

        try {
            if (this.abortedBySessionChange || !rt.isSameActiveChatSession(sessionGuard) || (this.type !== 'impersonate' && rt.chat[messageId] !== capturedMessage)) {
                return;
            }
            const finalized = await this.finalizeIntermediaryMessage(messageId, text, { unlockUI: false });

            if (!finalized || this.abortedBySessionChange || !rt.isSameActiveChatSession(sessionGuard) || (this.type !== 'impersonate' && rt.chat[messageId] !== capturedMessage)) {
                return;
            }

            const streamCommitReason = this.type === 'impersonate'
                ? CHAT_COMMIT_REASON.MUTATION
                : CHAT_COMMIT_REASON.GENERATION_CHECKPOINT;
            const canUseGranularReplySave = this.type !== 'impersonate'
                && Boolean(capturedMessage)
                && rt.chat.length === this.chatLengthAfterReply
                && rt.completedChatSaveSeq === this.saveSeqBeforeReply;
            if (canUseGranularReplySave && this.appendedNewMessage && messageId === rt.chat.length - 1 && rt.chat[messageId] === capturedMessage) {
                await rt.saveChatMessageAppend(capturedMessage, streamCommitReason);
            } else if (canUseGranularReplySave && !this.appendedNewMessage && rt.chat[messageId] === capturedMessage) {
                await rt.saveChatMessageUpdate(messageId, streamCommitReason);
            } else {
                await rt.saveChatConditional(streamCommitReason);
            }

            const isAborted = this.isStopped || this.abortController.signal.aborted;
            if (this.abortedBySessionChange || !rt.isSameActiveChatSession(sessionGuard)) {
                return;
            }

            const liveIdx = this.type !== 'impersonate' && capturedMessage
                ? rt.chat.indexOf(capturedMessage)
                : -1;

            if (!isAborted && this.type !== 'impersonate' && power_user.auto_swipe && generatedTextFiltered(text)
                && liveIdx >= 0 && liveIdx === rt.chat.length - 1) {
                this.markUIGenStopped();
                return await rt.swipe(null, SWIPE_DIRECTION.RIGHT, {
                    source: SWIPE_SOURCE.AUTO_SWIPE,
                    repeated: true,
                    forceMesId: liveIdx,
                    sessionGuard,
                });
            }

            if (!isAborted && this.type !== 'impersonate' && liveIdx >= 0) {
                const streamContent = Number(capturedMessage.swipe_id ?? 0) === capturedSwipeId
                    ? capturedMessage.mes
                    : (capturedMessage.swipes?.[capturedSwipeId] ?? capturedMessage.mes);
                const resolvedStableChatId = await sessionGuard.stableChatIdPromise;
                if (this.isStopped || this.abortController.signal.aborted || this.abortedBySessionChange || !rt.isSameActiveChatSession(sessionGuard)) {
                    return;
                }
                const freshIdx = rt.chat.indexOf(capturedMessage);
                if (freshIdx >= 0) {
                    await rt.applyNativeOutputSideEffects(freshIdx, this.type, {
                        capturedChatRef: sessionGuard.chatRef,
                        capturedStableChatId: resolvedStableChatId,
                        capturedSessionEpoch: sessionGuard.sessionEpoch,
                        capturedMessage,
                        capturedSwipeId,
                        capturedContent: streamContent,
                        capturedActiveCharacterId: this.compiledTurnState?.activeCharacterId ?? sessionGuard?.frozenTurnSpeaker?.activeCharacterId ?? null,
                        capturedActiveCharacterName: this.compiledTurnState?.activeCharacterName ?? sessionGuard?.frozenTurnSpeaker?.activeCharacterName ?? null,
                        capturedPresetName: this.compiledTurnState?.presetName ?? sessionGuard?.frozenTurnSpeaker?.presetName ?? null,
                        compiledTurnState: this.compiledTurnState,
                        alreadySaved: true,
                        abortSignal: this.abortController.signal,
                    });
                }
            }

            if (!this.isStopped && !this.abortController.signal.aborted) {
                playMessageSound();
            }
        } finally {
            this.markUIGenStopped();
        }
    }

    /**
     * @param {import('../util/generation-error.js').ApiErrorInfo} apiError
     */
    async onApiError(apiError) {
        const rt = getScriptRuntime();
        if (this.messageId < 0 || this.abortIfSessionInvalidated()) {
            this.markUIGenStopped();
            return;
        }
        this.apiError = apiError;
        this.isFinished = true;
        const finalized = await this.finalizeIntermediaryMessage(this.messageId, this.continueMessage + this.result, { unlockUI: true });
        if (!finalized || this.abortedBySessionChange || !rt.isSameActiveChatSession(this.sessionGuard)) {
            return;
        }
        await rt.saveChatConditional(CHAT_COMMIT_REASON.GENERATION_CHECKPOINT);
    }

    async onErrorStreaming() {
        this.abortController.abort();
        this.isStopped = true;
        this.#cloneActiveSwipeExtra();

        this.markUIGenStopped();

        if (this.abortIfSessionInvalidated()) {
            return;
        }

        const emitMessageEvents = !['swipe', 'impersonate', 'continue'].includes(this.type);
        if (emitMessageEvents) {
            await eventSource.emit(event_types.MESSAGE_RECEIVED, this.messageId, this.type);
            if (this.abortIfSessionInvalidated()) {
                return;
            }
        }
        if (this.type !== 'impersonate' && this.messageId >= 0) {
            await getScriptRuntime().finalizeMessageContent(this.messageId, emitMessageEvents ? event_types.CHARACTER_MESSAGE_RENDERED : null, this.type);
        }
    }

    /**
     * @param {number} messageId
     * @param {boolean} [isFinal=true]
     */
    setFirstSwipe(messageId, isFinal = true) {
        if (this.type !== 'swipe' && this.type !== 'impersonate') {
            const msg = getScriptRuntime().chat[messageId];
            if (Array.isArray(msg.swipes) && msg.swipes.length === 1 && msg.swipe_id === 0) {
                msg.swipes[0] = msg.mes;
                msg.swipe_info[0] = {
                    'send_date': msg.send_date,
                    'gen_started': msg.gen_started,
                    'gen_finished': msg.gen_finished,
                    'extra': isFinal ? structuredClone(msg.extra) : (msg.extra ? { ...msg.extra } : {}),
                };
            }
        }
    }

    onStopStreaming() {
        this.abortController.abort();
        this.isFinished = true;
    }

    /**
     * @returns {AsyncGenerator<{ text: string, swipes: string[], logprobs: import('../logprobs.js').TokenLogprobs, toolCalls: any[], state: any }, void, void>}
     */
    async* nullStreamingGeneration() {
        throw new Error('Generation function for streaming is not hooked up');
    }

    async generate() {
        const rt = getScriptRuntime();
        if (this.messageId == -1) {
            this.messageId = await this.onStartStreaming(this.firstMessageText);
            if (this.abortedBySessionChange || (this.type !== 'impersonate' && this.messageId < 0)) {
                this.isStopped = true;
                this.abortController.abort();
                this.markUIGenStopped();
                return this.result;
            }
            await delay(1); // delay for message to be rendered
        }

        // Stopping strings are expensive to calculate, especially with macros enabled. To remove stopping strings
        // when streaming, we cache the result of getStoppingStrings instead of calling it once per token.
        const isImpersonate = this.type == 'impersonate';
        const isContinue = this.type == 'continue';
        this.stoppingStrings = getStoppingStrings(isImpersonate, isContinue, rt.main_api);

        try {
            const streamingFps = normalizeStreamingFps(power_user.streaming_fps);
            const sw = new Stopwatch(getStreamingRenderInterval({
                configuredFps: streamingFps,
                hidden: document.hidden,
            }));
            /** @type {number[]} */
            const timestamps = [];
            for await (const { text, swipes, logprobs, toolCalls, state } of this.generator()) {
                if (this.abortIfSessionInvalidated()) {
                    this.markUIGenStopped();
                    return this.result;
                }
                const now = Date.now();
                timestamps.push(now);
                if (!this.timeToFirstToken) {
                    this.timeToFirstToken = now - this.createdAt.getTime();
                }
                if (this.isStopped || this.abortController.signal.aborted) {
                    this.#cloneActiveSwipeExtra();
                    return this.result;
                }

                this.toolCalls = toolCalls;
                this.result = text;
                this.swipes = Array.from(swipes ?? []);
                if (logprobs) {
                    this.messageLogprobs.push(...(Array.isArray(logprobs) ? logprobs : [logprobs]));
                }
                // Get the updated reasoning string into the handler. Without returned reasoning it keeps its own, which auto-parse may have filled.
                const continuation = this.promptReasoning.formatContinuation(state?.reasoning);
                this.reasoningHandler.updateReasoning(this.messageId, continuation && this.promptReasoning.prefixReasoning + continuation);
                this.images = state?.images ?? [];
                this.reasoningSignature = state?.signature ?? null;
                this.native = state?.native ?? null;
                this.requestContext = state?.requestContext ?? null;
                this.promptCache = getPromptCacheUsage(state?.usage);
                await eventSource.emit(event_types.STREAM_TOKEN_RECEIVED, text);
                if (this.abortIfSessionInvalidated()) {
                    this.markUIGenStopped();
                    return this.result;
                }
                sw.interval = getStreamingRenderInterval({
                    configuredFps: streamingFps,
                    hidden: document.hidden,
                });
                await sw.tick(async () => await this.onProgressStreaming(this.messageId, this.continueMessage + text));
                if (this.abortIfSessionInvalidated()) {
                    this.markUIGenStopped();
                    return this.result;
                }
            }
            if (this.abortIfSessionInvalidated()) {
                this.markUIGenStopped();
                return this.result;
            }
            const firstTimestamp = timestamps[0];
            const lastTimestamp = timestamps[timestamps.length - 1];
            const seconds = (firstTimestamp !== undefined && lastTimestamp !== undefined)
                ? (lastTimestamp - firstTimestamp) / 1000
                : NaN;
            console.warn(`Stream stats: ${timestamps.length} tokens, ${seconds.toFixed(2)} seconds, rate: ${Number(timestamps.length / seconds).toFixed(2)} TPS`);
        } catch (err) {
            // in the case of a self-inflicted abort, we have already cleaned up
            if (!this.isFinished && !this.abortedBySessionChange) {
                if (err instanceof GenerationError) {
                    this.abortController.abort();
                    throw err;
                }
                console.error(err);
                await this.onErrorStreaming();
            } else {
                this.#cloneActiveSwipeExtra();
            }
            return this.result;
        } finally {
            this.#stopFollowing();
        }

        if (this.abortIfSessionInvalidated()) {
            this.markUIGenStopped();
            return this.result;
        }
        this.isFinished = true;
        return this.result;
    }
}
