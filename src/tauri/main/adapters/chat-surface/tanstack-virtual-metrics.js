// @ts-check

/** @param {unknown} value @param {string} label */
export function requirePixelValue(value, label) {
    const number = Number.parseFloat(String(value ?? '0'));
    if (!Number.isFinite(number) || number < 0) {
        throw new Error(`Chat virtualizer ${label} must be a non-negative pixel value`);
    }
    return number;
}

/** @param {HTMLElement} root */
export function readLayoutMetrics(root) {
    const style = getComputedStyle(root);
    return Object.freeze({
        paddingStart: requirePixelValue(style.paddingBlockStart || style.paddingTop, 'padding start'),
        paddingEnd: requirePixelValue(style.paddingBlockEnd || style.paddingBottom, 'padding end'),
        gap: style.rowGap === 'normal' ? 0 : requirePixelValue(style.rowGap, 'row gap'),
    });
}

/** @param {HTMLElement} element */
export function hasInlineBlockMargin(element) {
    const s = element.style;
    return Boolean(s.margin || s.marginTop || s.marginBottom || s.marginBlock || s.marginBlockStart || s.marginBlockEnd);
}

/** @param {HTMLElement} element */
export function readMessageMargin(element) {
    const style = getComputedStyle(element);
    return requirePixelValue(style.marginBlockStart || style.marginTop, 'message margin start')
        + requirePixelValue(style.marginBlockEnd || style.marginBottom, 'message margin end');
}

/** @param {number} value @param {number} min @param {number} max */
function clamp(value, min, max) {
    return Math.min(Math.max(value, min), max);
}

/** @param {number} count @param {number} center @param {number} maxItems */
export function windowAround(count, center, maxItems) {
    if (count === 0) return [];
    const length = Math.min(count, maxItems);
    const start = clamp(center - Math.floor(length / 2), 0, count - length);
    return Array.from({ length }, (_value, offset) => start + offset);
}

/** @param {{ startIndex: number; endIndex: number; overscan: number; count: number }} range @param {number} maxItems @param {(range: any) => number[]} extract */
export function cappedViewportRange(range, maxItems, extract) {
    const extracted = extract(range);
    if (extracted.length <= maxItems) return extracted;
    return windowAround(range.count, Math.floor((range.startIndex + range.endIndex) / 2), maxItems);
}

/** @param {any} instance */
export function clearNonSmoothScrollState(instance) {
    if (instance?.scrollState && instance.scrollState.behavior !== 'smooth') {
        instance.scrollState = null;
    }
}
