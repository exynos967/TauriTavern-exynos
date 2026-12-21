export const VIRTUALIZE_RUN_THRESHOLD = 16;
export const MAX_VISIBLE_WINDOW_RUNS = 20;
export const OVERSCAN_RUNS = 4;
export const DEFAULT_RUN_HEIGHT = 120;

export type TranscriptViewport = {
    scrollTop: number;
    viewportHeight: number;
    gapPx: number;
    leadingOffsetPx: number;
    pinnedToBottom: boolean;
    anchorRunId: string | null;
};

export type TranscriptWindow = {
    start: number;
    end: number;
    hasTopSpacer: boolean;
    hasBottomSpacer: boolean;
    topSpacer: number;
    bottomSpacer: number;
};

export type VisibleRunAnchor = {
    runId: string;
    offsetTop: number;
};

export function measureTranscriptLayout(root: HTMLElement): { gapPx: number; leadingOffsetPx: number } {
    const list = root.querySelector<HTMLElement>('.ttia-messages');
    const style = list ? getComputedStyle(list) : null;
    const parsedGap = style ? Number.parseFloat(style.rowGap || style.gap || '0') : 0;
    const gapPx = Number.isFinite(parsedGap) && parsedGap > 0 ? parsedGap : 0;

    const firstVirtualItem = list?.querySelector<HTMLElement>('.ttia-virtual-spacer, .ttia-run') ?? null;
    let leadingOffsetPx = 0;
    if (firstVirtualItem) {
        const offset = firstVirtualItem.getBoundingClientRect().top - root.getBoundingClientRect().top + root.scrollTop;
        if (Number.isFinite(offset) && offset > 0) leadingOffsetPx = offset;
    } else if (style) {
        const padTop = Number.parseFloat(style.paddingTop || '0');
        if (Number.isFinite(padTop) && padTop > 0) leadingOffsetPx = padTop;
    }
    return { gapPx, leadingOffsetPx };
}

export type PagingAnchor = {
    seq: string;
    offset: number;
    firstSeq: number;
    runId: string | null;
};

export function capturePagingAnchor(root: HTMLElement, firstSeq: number): PagingAnchor | null {
    const rootTop = root.getBoundingClientRect().top;
    // Collapsed content keeps its boxes until the collapse finishes; exclude it from paging anchors.
    for (const item of root.querySelectorAll<HTMLElement>('[data-message-seq]')) {
        if (item.closest('[aria-hidden="true"]')) continue;
        const rect = item.getBoundingClientRect();
        if (rect.bottom > rootTop && rect.height > 0) {
            const seq = item.dataset.messageSeq;
            if (!seq) return null;
            const runId = item.closest<HTMLElement>('.ttia-run[data-run-id]')?.dataset.runId ?? null;
            return { seq, offset: rect.top - rootTop, firstSeq, runId };
        }
    }
    return null;
}

export function captureVisibleRunAnchor(root: HTMLElement): VisibleRunAnchor | null {
    const rootTop = root.getBoundingClientRect().top;
    let fallback: VisibleRunAnchor | null = null;
    for (const el of root.querySelectorAll<HTMLElement>('.ttia-run[data-run-id]')) {
        const runId = el.dataset.runId;
        if (!runId) continue;
        const rect = el.getBoundingClientRect();
        if (rect.height <= 0) continue;
        const candidate = { runId, offsetTop: rect.top - rootTop };
        if (rect.bottom > rootTop + 1) return candidate;
        fallback = candidate;
    }
    return fallback;
}

export function restoreVisibleRunAnchor(root: HTMLElement, saved: VisibleRunAnchor | null): boolean {
    if (!saved) return false;
    const target = root.querySelector<HTMLElement>(`.ttia-run[data-run-id="${CSS.escape(saved.runId)}"]`);
    if (!target) return false;
    const delta = target.getBoundingClientRect().top - root.getBoundingClientRect().top - saved.offsetTop;
    if (Math.abs(delta) <= 0.5) return false;
    root.scrollTop = Math.max(0, root.scrollTop + delta);
    return true;
}

export function computeRunWindow(
    runIds: readonly string[],
    heights: ReadonlyMap<string, number>,
    viewport: TranscriptViewport,
): TranscriptWindow {
    const total = runIds.length;
    if (total <= VIRTUALIZE_RUN_THRESHOLD) {
        return { start: 0, end: total, hasTopSpacer: false, hasBottomSpacer: false, topSpacer: 0, bottomSpacer: 0 };
    }

    const gap = Math.max(0, viewport.gapPx);
    // starts[i] is the top offset of run i within the run list; starts[total] includes the trailing gap slot.
    const starts = new Float64Array(total + 1);
    const ends = new Float64Array(total);
    for (let i = 0; i < total; i += 1) {
        const id = runIds[i];
        const height = id ? (heights.get(id) ?? DEFAULT_RUN_HEIGHT) : DEFAULT_RUN_HEIGHT;
        const top = starts[i] ?? 0;
        ends[i] = top + height;
        starts[i + 1] = top + height + gap;
    }
    const totalHeight = total > 0 ? (ends[total - 1] ?? 0) : 0;

    let start = 0;
    let end = total;
    if (viewport.pinnedToBottom) {
        start = Math.max(0, total - MAX_VISIBLE_WINDOW_RUNS);
        end = total;
    } else if (viewport.anchorRunId) {
        const anchorIndex = runIds.indexOf(viewport.anchorRunId);
        if (anchorIndex >= 0 && anchorIndex < MAX_VISIBLE_WINDOW_RUNS) {
            start = 0;
            end = Math.min(total, MAX_VISIBLE_WINDOW_RUNS);
        } else if (anchorIndex >= 0) {
            start = Math.max(0, anchorIndex - OVERSCAN_RUNS);
            end = Math.min(total, start + MAX_VISIBLE_WINDOW_RUNS);
            start = Math.max(0, end - MAX_VISIBLE_WINDOW_RUNS);
        } else {
            start = 0;
            end = Math.min(total, MAX_VISIBLE_WINDOW_RUNS);
        }
    } else {
        const listTop = Math.max(0, viewport.scrollTop - Math.max(0, viewport.leadingOffsetPx));
        const listBottom = listTop + Math.max(viewport.viewportHeight, DEFAULT_RUN_HEIGHT * 4);
        let lo = 0;
        let hi = total - 1;
        while (lo < hi) {
            const mid = (lo + hi) >>> 1;
            if ((ends[mid] ?? 0) <= listTop) lo = mid + 1;
            else hi = mid;
        }
        const firstVisible = lo;
        let lastVisible = firstVisible;
        while (lastVisible < total - 1 && (starts[lastVisible + 1] ?? totalHeight) < listBottom) {
            lastVisible += 1;
        }
        start = Math.max(0, firstVisible - OVERSCAN_RUNS);
        end = Math.min(total, lastVisible + OVERSCAN_RUNS + 1);
        if (end - start > MAX_VISIBLE_WINDOW_RUNS) {
            end = start + MAX_VISIBLE_WINDOW_RUNS;
        }
    }

    // Flex row-gap already inserts 1 * gap between topSpacer and run[start], and between run[end-1] and bottomSpacer.
    const hasTopSpacer = start > 0;
    const hasBottomSpacer = end < total;
    const topSpacer = hasTopSpacer ? Math.max(0, Math.round((starts[start] ?? 0) - gap)) : 0;
    const bottomSpacer = hasBottomSpacer ? Math.max(0, Math.round(totalHeight - (starts[end] ?? totalHeight))) : 0;
    return { start, end, hasTopSpacer, hasBottomSpacer, topSpacer, bottomSpacer };
}

export function mergeMeasuredRunHeights(
    root: HTMLElement,
    prev: ReadonlyMap<string, number>,
): ReadonlyMap<string, number> {
    let next: Map<string, number> | null = null;
    for (const el of root.querySelectorAll<HTMLElement>('.ttia-run[data-run-id]')) {
        const id = el.dataset.runId;
        const h = el.offsetHeight;
        if (!id || h <= 0) continue;
        const existing = (next ?? prev).get(id);
        if (existing === undefined || Math.abs(existing - h) > 1) {
            next ??= new Map(prev);
            next.set(id, h);
        }
    }
    return next ?? prev;
}

export function syncViewportLayout(root: HTMLElement, prev: TranscriptViewport): TranscriptViewport {
    const layout = measureTranscriptLayout(root);
    const viewportHeight = root.clientHeight || prev.viewportHeight;
    if (
        Math.abs(prev.gapPx - layout.gapPx) <= 0.5
        && Math.abs(prev.leadingOffsetPx - layout.leadingOffsetPx) <= 1
        && Math.abs(prev.viewportHeight - viewportHeight) <= 1
    ) {
        return prev;
    }
    return { ...prev, ...layout, viewportHeight };
}

export function nextViewportOnScroll(
    root: HTMLElement,
    runIds: readonly string[],
    runHeights: ReadonlyMap<string, number>,
    currentViewport: TranscriptViewport,
    currentWindow: TranscriptWindow,
    nextFollowing: boolean,
): TranscriptViewport | null {
    const layout = measureTranscriptLayout(root);
    const nextViewport: TranscriptViewport = {
        scrollTop: root.scrollTop,
        viewportHeight: root.clientHeight || 600,
        gapPx: layout.gapPx,
        leadingOffsetPx: layout.leadingOffsetPx,
        pinnedToBottom: nextFollowing,
        anchorRunId: null,
    };
    const nextWindow = computeRunWindow(runIds, runHeights, nextViewport);
    const layoutMoved = Math.abs(currentViewport.gapPx - layout.gapPx) > 0.5
        || Math.abs(currentViewport.leadingOffsetPx - layout.leadingOffsetPx) > 1;
    if (
        nextWindow.start !== currentWindow.start
        || nextWindow.end !== currentWindow.end
        || currentViewport.pinnedToBottom !== nextFollowing
        || layoutMoved
    ) {
        return nextViewport;
    }
    return null;
}
