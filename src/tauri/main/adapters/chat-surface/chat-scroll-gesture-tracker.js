// @ts-check

/**
 * Checks whether an intermediate scrollable descendant between `target` and `root`
 * can consume vertical scrolling in `direction` (`-1` = scroll up, `1` = scroll down).
 *
 * @param {EventTarget | null} target
 * @param {HTMLElement} root
 * @param {number} direction
 */
function canDescendantConsumeVerticalScroll(target, root, direction) {
    if (!direction || !(target instanceof Element)) {
        return false;
    }
    /** @type {Element | null} */
    let node = target;
    while (node && node !== root) {
        if (node instanceof HTMLElement && node.scrollHeight > node.clientHeight + 1) {
            const overflowY = getComputedStyle(node).overflowY;
            if (overflowY === 'auto' || overflowY === 'scroll' || overflowY === 'overlay') {
                if (direction < 0 && node.scrollTop > 0.5) {
                    return true;
                }
                if (direction > 0 && (node.scrollTop + node.clientHeight) < node.scrollHeight - 0.5) {
                    return true;
                }
            }
        }
        node = node.parentElement;
    }
    return false;
}

/**
 * Checks whether a primary mouse click landed inside the vertical scrollbar gutter of `root`.
 *
 * @param {HTMLElement} root
 * @param {PointerEvent} event
 */
function isInVerticalScrollbarGutter(root, event) {
    const style = getComputedStyle(root);
    const borderLeft = Number.parseFloat(style.borderLeftWidth) || 0;
    const borderRight = Number.parseFloat(style.borderRightWidth) || 0;
    const scrollbarWidth = root.offsetWidth - root.clientWidth - borderLeft - borderRight;
    if (scrollbarWidth <= 0) {
        return false;
    }
    const rect = root.getBoundingClientRect();
    const contentLeft = rect.left + root.clientLeft;
    const contentRight = contentLeft + root.clientWidth;
    if (style.direction === 'rtl') {
        return event.clientX >= rect.left + borderLeft && event.clientX < contentLeft;
    }
    return event.clientX >= contentRight && event.clientX <= rect.right - borderRight;
}

/**
 * Tracks direct user scroll gestures (wheel, touch drag/hold, and mouse scrollbar drag)
 * on the `#chat` scroll container so streaming auto-scroll yields immediately before
 * programmatic writes can interrupt an in-flight gesture.
 *
 * @param {{
 *   root: HTMLElement;
 *   isActive?: () => boolean;
 *   isAtEnd: () => boolean;
 *   onDisengage: () => void;
 *   onResumeAtEnd: () => void;
 *   onInteractingChange?: (interacting: boolean) => void;
 * }} deps
 */
export function createChatScrollGestureTracker({
    root,
    isActive = () => true,
    isAtEnd,
    onDisengage,
    onResumeAtEnd,
    onInteractingChange,
}) {
    if (!(root instanceof HTMLElement)) {
        throw new TypeError('Chat scroll gesture tracker requires an HTMLElement root');
    }

    let touchActive = false;
    let touchMovedUp = false;
    let touchMovedDown = false;
    /** @type {number | null} */
    let activeTouchId = null;
    /** @type {EventTarget | null} */
    let touchTarget = null;
    /** @type {number | null} */
    let lastTouchY = null;
    /** @type {number | null} */
    let lastTouchX = null;
    /** @type {number | null} */
    let touchStartY = null;
    /** @type {number | null} */
    let touchStartX = null;
    let scrollbarDragActive = false;
    let scrollbarMovedDown = false;

    const abortController = new AbortController();
    const { signal } = abortController;
    const hostDoc = root.ownerDocument;
    const hostWindow = hostDoc?.defaultView ?? globalThis;

    function isInteracting() {
        return touchActive || scrollbarDragActive;
    }

    function notifyInteracting() {
        onInteractingChange?.(isInteracting());
    }

    /** @param {TouchList} touches @param {number | null} id */
    function findTouchById(touches, id) {
        if (!touches || touches.length === 0) return null;
        if (id === null) return touches[0] ?? null;
        for (let i = 0; i < touches.length; i++) {
            const candidate = touches[i];
            if (candidate && (candidate.identifier ?? 0) === id) return candidate;
        }
        return null;
    }

    function clearTouchState() {
        const wasInteracting = isInteracting();
        touchActive = false;
        activeTouchId = null;
        touchTarget = null;
        lastTouchY = null;
        lastTouchX = null;
        touchStartY = null;
        touchStartX = null;
        if (wasInteracting !== isInteracting()) {
            notifyInteracting();
        }
    }

    const releaseScrollbarDrag = () => {
        if (!scrollbarDragActive) {
            return;
        }
        const movedDown = scrollbarMovedDown;
        scrollbarDragActive = false;
        scrollbarMovedDown = false;
        notifyInteracting();
        if (movedDown && isActive() && isAtEnd()) {
            onResumeAtEnd();
        }
    };

    root.addEventListener('wheel', (event) => {
        if (event.ctrlKey || !isActive()) {
            return;
        }
        if (Math.abs(event.deltaX) > Math.abs(event.deltaY)) {
            return;
        }
        const direction = Math.sign(event.deltaY);
        if (!direction || canDescendantConsumeVerticalScroll(event.target, root, direction)) {
            return;
        }
        if (direction < 0) {
            onDisengage();
        } else if (!isInteracting() && isAtEnd()) {
            onResumeAtEnd();
        }
    }, { passive: true, signal });

    root.addEventListener('touchstart', (event) => {
        if (!isActive() || activeTouchId !== null) {
            return;
        }
        const touch = event.touches[0];
        if (!touch) {
            return;
        }
        touchActive = true;
        touchMovedUp = false;
        touchMovedDown = false;
        activeTouchId = touch.identifier ?? 0;
        touchTarget = event.target;
        lastTouchY = touch.clientY;
        lastTouchX = touch.clientX ?? 0;
        touchStartY = lastTouchY;
        touchStartX = lastTouchX;
        notifyInteracting();
    }, { passive: true, signal });

    root.addEventListener('touchmove', (event) => {
        if (!touchActive || !isActive()) {
            return;
        }
        const touch = findTouchById(event.touches, activeTouchId);
        if (!touch) {
            return;
        }
        const currentY = touch.clientY;
        const currentX = touch.clientX ?? (lastTouchX ?? 0);
        const dy = lastTouchY === null ? 0 : currentY - lastTouchY;
        const dx = lastTouchX === null ? 0 : currentX - lastTouchX;
        const totalDy = touchStartY === null ? 0 : currentY - touchStartY;
        const totalDx = touchStartX === null ? 0 : currentX - touchStartX;
        lastTouchY = currentY;
        lastTouchX = currentX;

        if (Math.abs(dx) > Math.abs(dy) && Math.abs(totalDx) > Math.abs(totalDy)) {
            return;
        }
        if (dy !== 0 && canDescendantConsumeVerticalScroll(touchTarget, root, dy > 0 ? -1 : 1)) {
            return;
        }
        // Dragging finger downward scrolls chat content upward; require >3px step or >6px total
        // so sub-pixel finger-lift jitter cannot falsely disengage after scrolling down.
        if (totalDy > 6 || (dy > 3 && !touchMovedDown)) {
            touchMovedUp = true;
            touchMovedDown = false;
            onDisengage();
        } else if (dy < -2 && totalDy < -4) {
            touchMovedDown = true;
            touchMovedUp = false;
        }
    }, { passive: true, signal });

    /** @param {TouchEvent} event */
    const onTouchEnd = (event) => {
        if (!touchActive) {
            return;
        }
        if (findTouchById(event.touches, activeTouchId)) {
            return;
        }
        const remaining = event.touches?.[0];
        if (remaining) {
            activeTouchId = remaining.identifier ?? 0;
            lastTouchY = remaining.clientY;
            lastTouchX = remaining.clientX ?? 0;
            touchStartY = lastTouchY;
            touchStartX = lastTouchX;
            return;
        }
        const shouldResume = touchMovedDown && !touchMovedUp;
        clearTouchState();
        if (shouldResume && isActive() && isAtEnd()) {
            onResumeAtEnd();
        }
    };
    root.addEventListener('touchend', onTouchEnd, { passive: true, signal });
    root.addEventListener('touchcancel', onTouchEnd, { passive: true, signal });

    root.addEventListener('pointerdown', (event) => {
        if (event.pointerType !== 'mouse' || event.button !== 0 || event.target !== root || !isActive()) {
            return;
        }
        if (!isInVerticalScrollbarGutter(root, event)) {
            return;
        }
        scrollbarDragActive = true;
        scrollbarMovedDown = false;
        notifyInteracting();
    }, { passive: true, signal });

    // Native scrollbar capture in Chromium/WebKit can swallow `pointerup`; self-heal on
    // `pointermove` without primary button, `mouseup`, `scrollend`, `blur`, or tab hide.
    hostWindow.addEventListener('pointermove', (event) => {
        if (scrollbarDragActive && (event.buttons & 1) === 0) {
            releaseScrollbarDrag();
        }
    }, { passive: true, signal });
    hostWindow.addEventListener('pointerup', releaseScrollbarDrag, { passive: true, signal });
    hostWindow.addEventListener('pointercancel', releaseScrollbarDrag, { passive: true, signal });
    hostWindow.addEventListener('mouseup', releaseScrollbarDrag, { passive: true, signal });
    root.addEventListener('scrollend', releaseScrollbarDrag, { passive: true, signal });
    const releaseAllOnBlur = () => {
        releaseScrollbarDrag();
        if (touchActive) {
            clearTouchState();
        }
    };
    hostWindow.addEventListener('blur', releaseAllOnBlur, { passive: true, signal });
    hostDoc?.addEventListener('visibilitychange', () => {
        if (hostDoc.hidden) {
            releaseAllOnBlur();
        }
    }, { passive: true, signal });

    /** @param {{ scrolledUp: boolean; scrolledDown: boolean }} movement */
    function recordScrollMovement({ scrolledUp, scrolledDown }) {
        if (!scrollbarDragActive) {
            return;
        }
        if (scrolledUp) {
            scrollbarMovedDown = false;
        } else if (scrolledDown) {
            scrollbarMovedDown = true;
        }
    }

    function reset() {
        const wasInteracting = isInteracting();
        touchActive = false;
        touchMovedUp = false;
        touchMovedDown = false;
        activeTouchId = null;
        touchTarget = null;
        scrollbarDragActive = false;
        scrollbarMovedDown = false;
        lastTouchY = null;
        lastTouchX = null;
        touchStartY = null;
        touchStartX = null;
        if (wasInteracting) {
            notifyInteracting();
        }
    }

    function dispose() {
        abortController.abort();
        reset();
    }

    return Object.freeze({
        isInteracting,
        hasMovedUp: () => touchMovedUp,
        recordScrollMovement,
        reset,
        dispose,
    });
}
