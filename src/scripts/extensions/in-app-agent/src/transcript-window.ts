export const VIRTUALIZE_RUN_THRESHOLD = 16;
export const MAX_VISIBLE_WINDOW_RUNS = 20;
export const OVERSCAN_RUNS = 4;
export const DEFAULT_RUN_HEIGHT = 120;

export type TranscriptViewport = {
    scrollTop: number;
    viewportHeight: number;
    pinnedToBottom: boolean;
    anchorRunId: string | null;
};

export type TranscriptWindow = {
    start: number;
    end: number;
    topSpacer: number;
    bottomSpacer: number;
};

export function computeRunWindow(
    runIds: readonly string[],
    heights: ReadonlyMap<string, number>,
    viewport: TranscriptViewport,
): TranscriptWindow {
    const total = runIds.length;
    if (total <= VIRTUALIZE_RUN_THRESHOLD) {
        return { start: 0, end: total, topSpacer: 0, bottomSpacer: 0 };
    }

    const offsets = new Float64Array(total + 1);
    for (let i = 0; i < total; i += 1) {
        const id = runIds[i];
        offsets[i + 1] = (offsets[i] ?? 0) + (id ? (heights.get(id) ?? DEFAULT_RUN_HEIGHT) : DEFAULT_RUN_HEIGHT);
    }
    const totalHeight = offsets[total] ?? 0;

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
        const top = Math.max(0, viewport.scrollTop);
        const bottom = top + Math.max(viewport.viewportHeight, DEFAULT_RUN_HEIGHT * 4);
        let lo = 0;
        let hi = total - 1;
        while (lo < hi) {
            const mid = (lo + hi) >>> 1;
            if ((offsets[mid + 1] ?? 0) <= top) lo = mid + 1;
            else hi = mid;
        }
        const firstVisible = lo;
        let lastVisible = firstVisible;
        while (lastVisible < total - 1 && (offsets[lastVisible] ?? 0) < bottom) {
            lastVisible += 1;
        }
        start = Math.max(0, firstVisible - OVERSCAN_RUNS);
        end = Math.min(total, lastVisible + OVERSCAN_RUNS + 1);
        if (end - start > MAX_VISIBLE_WINDOW_RUNS) {
            end = start + MAX_VISIBLE_WINDOW_RUNS;
        }
    }

    const topSpacer = Math.max(0, Math.round(offsets[start] ?? 0));
    const bottomSpacer = Math.max(0, Math.round(totalHeight - (offsets[end] ?? totalHeight)));
    return { start, end, topSpacer, bottomSpacer };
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
        if (existing === undefined || Math.abs(existing - h) > 2) {
            next ??= new Map(prev);
            next.set(id, h);
        }
    }
    return next ?? prev;
}
