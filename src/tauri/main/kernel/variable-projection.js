// @ts-check

/**
 * @typedef {{
 *   kind?: string;
 *   characterId?: string;
 *   fileName?: string;
 *   chatId?: string;
 * }} VariableProjectionChatRef
 *
 * @typedef {{
 *   tauritavern?: Record<string, any>;
 *   [key: string]: any;
 * }} MessageExtraLike
 *
 * @typedef {{
 *   extra?: MessageExtraLike;
 *   [key: string]: any;
 * }} SwipeInfoLike
 *
 * @typedef {{
 *   mes?: string;
 *   swipe_id?: number | string;
 *   swipes?: Array<string | null | undefined>;
 *   extra?: MessageExtraLike;
 *   swipe_info?: Array<SwipeInfoLike | null | undefined>;
 *   [key: string]: any;
 * }} VariableProjectionMessageLike
 *
 * @typedef {{
 *   stateId?: unknown;
 *   variables?: Record<string, unknown>;
 *   timedWorldInfo?: unknown;
 *   messageIndex?: unknown;
 *   swipeId?: unknown;
 *   pointerWritten?: unknown;
 * }} ChatVariableProjectionLike
 *
 * @typedef {{
 *   sessionEpoch: number;
 *   stateMutationEpoch: number;
 *   chatRef: VariableProjectionChatRef | null;
 *   chatArray: VariableProjectionMessageLike[];
 *   tailIndex: number;
 *   tailMessage: VariableProjectionMessageLike | null;
 *   tailSwipeId: number | null;
 *   tailSwipeInfoRef: SwipeInfoLike | null;
 *   hasSwipeInfoSlot: boolean;
 *   hasSwipesArray: boolean;
 *   tailSwipeCount: number;
 *   tailSwipeText: string | null;
 *   tailDirectStateId: string | null;
 *   tailSwipeStateId: string | null;
 *   committedVariablesJson: string | null;
 * }} VariableProjectionCommitContext
 *
 * @typedef {{
 *   sessionEpoch: number;
 *   chatRef: VariableProjectionChatRef;
 *   committedStateId: string;
 *   messageIndex: number;
 *   swipeId: number;
 *   reason: string;
 * }} PendingBranchStateRealignment
 *
 * @typedef {{
 *   status: 'ignored' | 'full' | 'pointer-backfilled' | 'needs-realignment';
 *   reason?: string;
 *   pointerBackfilled: boolean;
 *   backfilledDirect: boolean;
 *   backfilledSwipe: boolean;
 *   needsBackendRealignment: boolean;
 *   realignmentInfo: PendingBranchStateRealignment | null;
 * }} VariableProjectionApplyOutcome
 */

/**
 * @param {VariableProjectionChatRef | null | undefined} a
 * @param {VariableProjectionChatRef | null | undefined} b
 * @returns {boolean}
 */
export function isSameVariableProjectionChatRef(a, b) {
    if (!a || !b) {
        return false;
    }
    return a.kind === b.kind
        && a.characterId === b.characterId
        && a.fileName === b.fileName
        && a.chatId === b.chatId;
}

/**
 * Extracts a direct `extra.tauritavern.stateId` pointer (trimmed), or `null` when absent.
 *
 * @param {MessageExtraLike | null | undefined} extra
 * @returns {string | null}
 */
export function extractDirectStateIdFromExtra(extra) {
    const direct = extra?.tauritavern?.stateId;
    return typeof direct === 'string' && direct.trim() ? direct.trim() : null;
}

/**
 * Captures the commit snapshot context before a chat/metadata save is queued.
 *
 * @param {{
 *   messages: VariableProjectionMessageLike[];
 *   sessionEpoch: number;
 *   stateMutationEpoch: number;
 *   chatRef: VariableProjectionChatRef | null;
 *   chatArray: VariableProjectionMessageLike[];
 *   committedVariablesJson: string | null;
 * }} params
 * @returns {VariableProjectionCommitContext}
 */
export function createVariableProjectionCommitContext({
    messages,
    sessionEpoch,
    stateMutationEpoch,
    chatRef,
    chatArray,
    committedVariablesJson,
}) {
    const tailIndex = messages.length - 1;
    const tailMessage = tailIndex >= 0 ? (messages[tailIndex] ?? null) : null;
    const tailSwipeId = tailMessage ? Number(tailMessage.swipe_id ?? 0) : null;
    const tailDirectStateId = tailMessage ? extractDirectStateIdFromExtra(tailMessage.extra) : null;
    const rawTailSwipeInfo = (tailMessage && tailSwipeId !== null && Array.isArray(tailMessage.swipe_info))
        ? tailMessage.swipe_info[tailSwipeId]
        : null;
    const tailSwipeInfoRef = (rawTailSwipeInfo && typeof rawTailSwipeInfo === 'object')
        ? rawTailSwipeInfo
        : null;
    const hasSwipeInfoSlot = tailSwipeInfoRef !== null;
    const tailSwipeStateId = tailSwipeInfoRef ? extractDirectStateIdFromExtra(tailSwipeInfoRef.extra) : null;
    const hasSwipesArray = Boolean(tailMessage && Array.isArray(tailMessage.swipes));
    const tailSwipeCount = hasSwipesArray && Array.isArray(tailMessage?.swipes)
        ? tailMessage.swipes.length
        : (Array.isArray(tailMessage?.swipe_info) ? tailMessage.swipe_info.length : 0);
    const tailSwipeText = (hasSwipesArray && tailSwipeId !== null && Array.isArray(tailMessage?.swipes) && typeof tailMessage.swipes[tailSwipeId] === 'string')
        ? tailMessage.swipes[tailSwipeId]
        : (typeof tailMessage?.mes === 'string' ? tailMessage.mes : null);

    return {
        sessionEpoch,
        stateMutationEpoch,
        chatRef,
        chatArray,
        tailIndex,
        tailMessage,
        tailSwipeId,
        tailSwipeInfoRef,
        hasSwipeInfoSlot,
        hasSwipesArray,
        tailSwipeCount,
        tailSwipeText,
        tailDirectStateId,
        tailSwipeStateId,
        committedVariablesJson,
    };
}

/**
 * Verifies that `committedMessage` at `swipeId` still represents the exact swipe slot captured at commit time.
 * Prevents writing a committed branch stateId into a neighboring swipe after splice/reorder/replacement.
 *
 * @param {VariableProjectionMessageLike} committedMessage
 * @param {VariableProjectionCommitContext} commitContext
 * @param {number} swipeId
 * @returns {{ valid: boolean; reason?: string; swipeSlot: SwipeInfoLike | null }}
 */
function verifyCommittedSwipeIdentity(committedMessage, commitContext, swipeId) {
    if (commitContext.tailSwipeId === null || swipeId !== commitContext.tailSwipeId) {
        return { valid: false, reason: 'committed_swipe_id_mismatch', swipeSlot: null };
    }

    const rawCurrentSlot = Array.isArray(committedMessage.swipe_info)
        ? committedMessage.swipe_info[swipeId]
        : null;
    const currentSwipeSlot = (rawCurrentSlot && typeof rawCurrentSlot === 'object')
        ? rawCurrentSlot
        : null;

    if (commitContext.hasSwipeInfoSlot) {
        if (!currentSwipeSlot || currentSwipeSlot !== commitContext.tailSwipeInfoRef) {
            const relocatedSwipeIndex = Array.isArray(committedMessage.swipe_info)
                ? committedMessage.swipe_info.indexOf(commitContext.tailSwipeInfoRef)
                : -1;
            const reason = relocatedSwipeIndex >= 0
                ? 'committed_swipe_shifted'
                : (currentSwipeSlot ? 'committed_swipe_replaced' : 'committed_swipe_deleted');
            return { valid: false, reason, swipeSlot: null };
        }
        return { valid: true, swipeSlot: currentSwipeSlot };
    }

    // No swipe_info object existed at commit time; never blindly write into a newly created slot.
    if (currentSwipeSlot) {
        return { valid: false, reason: 'committed_swipe_replaced', swipeSlot: null };
    }

    if (commitContext.hasSwipesArray) {
        if (!Array.isArray(committedMessage.swipes)) {
            return { valid: false, reason: 'committed_swipe_deleted', swipeSlot: null };
        }
        if (committedMessage.swipes.length !== commitContext.tailSwipeCount) {
            return { valid: false, reason: 'committed_swipe_shifted', swipeSlot: null };
        }
        const currentSwipeText = typeof committedMessage.swipes[swipeId] === 'string'
            ? committedMessage.swipes[swipeId]
            : null;
        if (currentSwipeText !== commitContext.tailSwipeText) {
            return { valid: false, reason: 'committed_swipe_text_changed', swipeSlot: null };
        }
        return { valid: true, swipeSlot: null };
    }

    if (Array.isArray(committedMessage.swipes) && committedMessage.swipes.length > 0) {
        return { valid: false, reason: 'committed_swipe_shifted', swipeSlot: null };
    }

    return { valid: true, swipeSlot: null };
}

/**
 * @param {VariableProjectionMessageLike} targetMessage
 * @param {string} stateId
 */
function writeDirectStateId(targetMessage, stateId) {
    targetMessage.extra ??= {};
    targetMessage.extra.tauritavern = {
        ...targetMessage.extra.tauritavern,
        stateId,
    };
}

/**
 * @param {SwipeInfoLike} swipeSlot
 * @param {string} stateId
 */
function writeSwipeStateId(swipeSlot, stateId) {
    swipeSlot.extra ??= {};
    swipeSlot.extra.tauritavern = {
        ...swipeSlot.extra.tauritavern,
        stateId,
    };
}

/**
 * @param {string} reason
 * @returns {VariableProjectionApplyOutcome}
 */
function ignoredOutcome(reason) {
    return {
        status: 'ignored',
        reason,
        pointerBackfilled: false,
        backfilledDirect: false,
        backfilledSwipe: false,
        needsBackendRealignment: false,
        realignmentInfo: null,
    };
}

/**
 * @param {{
 *   sessionEpoch: number;
 *   chatRef: VariableProjectionChatRef;
 *   committedStateId: string;
 *   messageIndex: number;
 *   swipeId: number;
 *   reason: string;
 * }} realignmentInfo
 * @returns {VariableProjectionApplyOutcome}
 */
function realignmentOutcome(realignmentInfo) {
    return {
        status: 'needs-realignment',
        reason: realignmentInfo.reason,
        pointerBackfilled: false,
        backfilledDirect: false,
        backfilledSwipe: false,
        needsBackendRealignment: true,
        realignmentInfo,
    };
}

/**
 * Reconciles a Rust `ChatVariableProjection` returned by `finish_chunked_commit` (domain `chat`) back onto
 * in-memory chat state without ever dropping newly bound `stateId` pointers or clobbering
 * concurrent user edits to message text or variables.
 *
 * @param {{
 *   projection: ChatVariableProjectionLike | null | undefined;
 *   commitContext: VariableProjectionCommitContext | null | undefined;
 *   activeSessionEpoch: number;
 *   currentStateMutationEpoch: number;
 *   activeChatRef: VariableProjectionChatRef | null;
 *   liveChat: VariableProjectionMessageLike[];
 *   chatMetadata: Record<string, any>;
 *   liveVariablesJson: string | null;
 *   setProjectedChatStateId: (meta: Record<string, any>, stateId: string | null) => void;
 *   projectTimedWorldInfoToMetadata: (meta: Record<string, any>, timedWorldInfo: unknown) => void;
 * }} params
 * @returns {VariableProjectionApplyOutcome}
 */
export function reconcileCommittedVariableProjection({
    projection,
    commitContext,
    activeSessionEpoch,
    currentStateMutationEpoch,
    activeChatRef,
    liveChat,
    chatMetadata,
    liveVariablesJson,
    setProjectedChatStateId,
    projectTimedWorldInfoToMetadata,
}) {
    const stateId = typeof projection?.stateId === 'string' ? projection.stateId.trim() : '';
    if (!projection || typeof projection !== 'object' || !stateId) {
        return ignoredOutcome('invalid_projection');
    }

    if (!commitContext
        || activeSessionEpoch !== commitContext.sessionEpoch
        || liveChat !== commitContext.chatArray
        || !commitContext.chatRef
        || !isSameVariableProjectionChatRef(activeChatRef, commitContext.chatRef)) {
        return ignoredOutcome('stale_session');
    }

    const liveTail = commitContext.tailIndex >= 0 ? (liveChat[commitContext.tailIndex] ?? null) : null;
    const tailSwipeIdentity = (commitContext.tailIndex >= 0 && liveTail && commitContext.tailSwipeId !== null)
        ? verifyCommittedSwipeIdentity(liveTail, commitContext, commitContext.tailSwipeId)
        : null;
    const pointerMatchesTail = projection.pointerWritten !== true
        || (typeof projection.messageIndex === 'number'
            && projection.messageIndex === commitContext.tailIndex
            && Number(projection.swipeId ?? 0) === commitContext.tailSwipeId);
    const canApplyFullProjection = currentStateMutationEpoch === commitContext.stateMutationEpoch
        && liveChat.length - 1 === commitContext.tailIndex
        && (commitContext.committedVariablesJson === null
            || liveVariablesJson === commitContext.committedVariablesJson)
        && pointerMatchesTail
        && (commitContext.tailIndex < 0
            || (liveTail === commitContext.tailMessage
                && Number(liveTail?.swipe_id ?? 0) === commitContext.tailSwipeId
                && Boolean(tailSwipeIdentity?.valid)));

    if (canApplyFullProjection) {
        chatMetadata.variables = structuredClone(projection.variables ?? {});
        setProjectedChatStateId(chatMetadata, stateId);
        projectTimedWorldInfoToMetadata(chatMetadata, projection.timedWorldInfo);

        let backfilledDirect = false;
        let backfilledSwipe = false;
        if (projection.pointerWritten === true && typeof projection.messageIndex === 'number') {
            const targetMessage = liveChat[projection.messageIndex];
            const swipeId = Number(projection.swipeId ?? 0);
            if (targetMessage
                && targetMessage === commitContext.tailMessage
                && projection.messageIndex === commitContext.tailIndex
                && Number(targetMessage.swipe_id ?? 0) === swipeId
                && tailSwipeIdentity?.valid) {
                writeDirectStateId(targetMessage, stateId);
                backfilledDirect = true;
                if (tailSwipeIdentity.swipeSlot) {
                    writeSwipeStateId(tailSwipeIdentity.swipeSlot, stateId);
                    backfilledSwipe = true;
                }
            }
        }

        return {
            status: 'full',
            pointerBackfilled: backfilledDirect || backfilledSwipe,
            backfilledDirect,
            backfilledSwipe,
            needsBackendRealignment: false,
            realignmentInfo: null,
        };
    }

    if (projection.pointerWritten !== true || typeof projection.messageIndex !== 'number') {
        return ignoredOutcome('concurrent_edit_without_pointer_write');
    }

    const messageIndex = projection.messageIndex;
    const swipeId = Number(projection.swipeId ?? 0);
    const committedMessage = commitContext.tailMessage;
    const liveAtCommittedIndex = liveChat[messageIndex] ?? null;

    if (committedMessage && messageIndex === commitContext.tailIndex && liveAtCommittedIndex === committedMessage) {
        const swipeIdentity = verifyCommittedSwipeIdentity(committedMessage, commitContext, swipeId);
        if (!swipeIdentity.valid) {
            return realignmentOutcome({
                sessionEpoch: commitContext.sessionEpoch,
                chatRef: commitContext.chatRef,
                committedStateId: stateId,
                messageIndex,
                swipeId,
                reason: swipeIdentity.reason ?? 'committed_swipe_slot_mismatch',
            });
        }

        const isTargetSwipeActive = Number(committedMessage.swipe_id ?? 0) === swipeId;
        const preDirectStateId = commitContext.tailDirectStateId ?? null;
        const preSwipeStateId = commitContext.tailSwipeStateId ?? preDirectStateId;

        let backfilledDirect = false;
        let backfilledSwipe = false;
        let alreadyAlignedOrSuperseded = false;

        if (isTargetSwipeActive) {
            const currentDirect = extractDirectStateIdFromExtra(committedMessage.extra);
            if (!currentDirect || currentDirect === preDirectStateId) {
                writeDirectStateId(committedMessage, stateId);
                backfilledDirect = true;
            } else {
                alreadyAlignedOrSuperseded = true;
            }
        }

        if (swipeIdentity.swipeSlot) {
            const currentSwipe = extractDirectStateIdFromExtra(swipeIdentity.swipeSlot.extra);
            if (!currentSwipe || currentSwipe === preSwipeStateId) {
                writeSwipeStateId(swipeIdentity.swipeSlot, stateId);
                backfilledSwipe = true;
            } else {
                alreadyAlignedOrSuperseded = true;
            }
        }

        if (backfilledDirect || backfilledSwipe) {
            return {
                status: 'pointer-backfilled',
                reason: 'concurrent_edit_pointer_backfilled',
                pointerBackfilled: true,
                backfilledDirect,
                backfilledSwipe,
                needsBackendRealignment: false,
                realignmentInfo: null,
            };
        }

        if (alreadyAlignedOrSuperseded) {
            return ignoredOutcome('pointer_already_bound_or_superseded');
        }

        return realignmentOutcome({
            sessionEpoch: commitContext.sessionEpoch,
            chatRef: commitContext.chatRef,
            committedStateId: stateId,
            messageIndex,
            swipeId,
            reason: 'committed_swipe_missing',
        });
    }

    let reason = 'committed_message_unavailable';
    if (committedMessage) {
        const relocatedIndex = liveChat.indexOf(committedMessage);
        if (relocatedIndex >= 0) {
            reason = 'committed_message_shifted';
        } else if (liveAtCommittedIndex) {
            reason = 'committed_message_replaced';
        } else {
            reason = 'committed_message_deleted';
        }
    }

    return realignmentOutcome({
        sessionEpoch: commitContext.sessionEpoch,
        chatRef: commitContext.chatRef,
        committedStateId: stateId,
        messageIndex,
        swipeId,
        reason,
    });
}
