// @ts-check

// Virtualization policy constants live above the concrete TanStack adapter so geometry
// policy remains independent from the pinned virtualizer implementation.
export const CHAT_VIRTUAL_ESTIMATE_PX = 200;
export const CHAT_VIRTUAL_OVERSCAN = 2;
export const CHAT_VIRTUAL_MAX_VIEWPORT_ITEMS = 32;
export const CHAT_VIRTUAL_SCROLL_END_THRESHOLD_PX = 5;
export const CHAT_VIRTUAL_SCROLL_RESET_DELAY_MS = 150;

/**
 * Computes the compact initial tail-window indices sized to the viewport height rather than
 * always pre-materializing the full 32+1 upper bound.
 * @param {number} messageCount
 * @param {number} viewportHeight
 * @returns {number[]}
 */
export function computeInitialMaterializationCandidates(messageCount, viewportHeight) {
    if (messageCount <= 0) {
        return [];
    }
    const estimated = viewportHeight > 0
        ? Math.ceil(viewportHeight / CHAT_VIRTUAL_ESTIMATE_PX) + (CHAT_VIRTUAL_OVERSCAN * 2) + 2
        : 8;
    const budget = Math.min(messageCount, CHAT_VIRTUAL_MAX_VIEWPORT_ITEMS + 1, Math.max(4, estimated));
    const start = Math.max(0, messageCount - budget);
    return Array.from({ length: messageCount - start }, (_value, index) => start + index);
}
