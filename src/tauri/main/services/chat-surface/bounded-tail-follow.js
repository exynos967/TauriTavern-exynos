// @ts-check

import { createChatScrollGestureTracker } from '../../adapters/chat-surface/chat-scroll-gesture-tracker.js';
import { CHAT_VIRTUAL_SCROLL_END_THRESHOLD_PX } from '../../kernel/chat-surface/virtualization-config.js';

/**
 * Coordinates bounded chat tail-following policy across direct scroll gestures
 * and scroll-offset updates so user upward scrolls never fight streaming growth.
 *
 * @param {{
 *   root: HTMLElement;
 *   isActive: () => boolean;
 *   isAtEnd: () => boolean;
 *   onEnabledChange: (enabled: boolean) => void;
 * }} deps
 */
export function createBoundedTailFollow({
    root,
    isActive,
    isAtEnd,
    onEnabledChange,
}) {
    let following = false;

    function isDomAtEnd() {
        return Math.max(0, (root.scrollHeight - root.clientHeight) - root.scrollTop) <= CHAT_VIRTUAL_SCROLL_END_THRESHOLD_PX;
    }

    function sync() {
        onEnabledChange(following && !gestures.isInteracting());
    }

    /** @param {boolean} next */
    function setFollowing(next) {
        following = Boolean(next);
        sync();
    }

    const gestures = createChatScrollGestureTracker({
        root,
        isActive,
        isAtEnd: () => isDomAtEnd() && isAtEnd(),
        onDisengage: () => setFollowing(false),
        onResumeAtEnd() {
            if (!following) {
                setFollowing(true);
            }
        },
        onInteractingChange: sync,
    });

    /**
     * @param {{
     *   offset: number;
     *   previousOffset: number | null;
     *   programmatic: boolean;
     *   atEnd: boolean;
     *   domDistanceFromEnd: number;
     * }} change
     */
    function onScrollOffsetChange(change) {
        // A scrollend echo can arrive after theme CSS changes the DOM height
        // but before virtual measurements catch up. No movement means no new intent.
        if (change.offset === change.previousOffset) {
            return;
        }
        const domAtEnd = change.domDistanceFromEnd <= CHAT_VIRTUAL_SCROLL_END_THRESHOLD_PX;
        const scrolledUpAwayFromEnd = change.previousOffset !== null
            && change.offset < change.previousOffset - 0.5
            && change.domDistanceFromEnd > 0.5;
        if (change.programmatic) {
            // Host navigation can intentionally move away from the tail. The
            // virtualizer's own adjustments already updated previousOffset.
            if (scrolledUpAwayFromEnd && !domAtEnd && !change.atEnd) setFollowing(false);
            return;
        }
        const scrolledDown = change.previousOffset !== null
            && change.offset > change.previousOffset + 0.5;
        gestures.recordScrollMovement({ scrolledUp: scrolledUpAwayFromEnd, scrolledDown });
        if (scrolledUpAwayFromEnd) {
            setFollowing(false);
            return;
        }
        // Tail shrink (e.g. reasoning collapse / MVU regex strip) clamps scrollTop upward with
        // domDistanceFromEnd === 0 before ResizeObserver updates virtualizer.getTotalSize().
        // Only disengage when DOM is off-bottom too; symmetrically require both DOM and virtual
        // at-end before re-engaging so rapid growth before ResizeObserver cannot snap prematurely.
        if (!domAtEnd && (!change.atEnd || change.previousOffset === null || change.offset <= change.previousOffset + 0.5)) {
            setFollowing(false);
            return;
        }
        if (!following && !gestures.isInteracting() && scrolledDown && domAtEnd && change.atEnd) {
            setFollowing(true);
        }
    }

    /** @param {boolean} anchorAtEnd */
    function finishMeasurementRefresh(anchorAtEnd) {
        if (gestures.isInteracting()) {
            sync();
            return;
        }
        setFollowing(anchorAtEnd && !gestures.hasMovedUp());
    }

    function reset() {
        following = false;
        gestures.reset();
        sync();
    }

    function dispose() {
        gestures.dispose();
        following = false;
    }

    return Object.freeze({
        isFollowing: () => following,
        canAutoScroll: () => following && !gestures.isInteracting(),
        setFollowing,
        onScrollOffsetChange,
        finishMeasurementRefresh,
        reset,
        dispose,
    });
}
