export type FloorAdmissionStats = {
    activeCount: number;
    maxActiveSlots: number;
    pinnedCount: number;
};

/**
 * Deterministic LRU floor sandbox admission controller.
 *
 * Limits how many heavy interactive floor sandboxes stay mounted simultaneously:
 * - Pinned floors (e.g., an active declarative overlay slot) are always protected
 *   from eviction even when `pinnedCount > maxActiveSlots` (the effective active
 *   cap expands to `Math.max(maxActiveSlots, pinnedCount)` until unpinned).
 * - Newly visible floors are admitted first, prioritizing the newest visible floors
 *   when the visible set exceeds the remaining unpinned capacity.
 * - Unpinning a floor immediately re-admits any previously displaced visible floors
 *   into freed slots before evicting excess entries.
 * - Offscreen unpinned floors remain warm while spare capacity exists and are
 *   evicted least-recently-used first once capacity is exceeded.
 */
export class FloorRuntimeAdmission {
    private readonly maxActiveSlots: number;
    /** Ordered from least-recently-used (front) to most-recently-used (back). */
    private readonly activeSet = new Set<string>();
    private readonly pinnedSet = new Set<string>();
    private visibleOrder: string[] = [];

    constructor(maxActiveSlots = 6) {
        this.maxActiveSlots = Number.isFinite(maxActiveSlots)
            ? Math.max(1, Math.floor(maxActiveSlots))
            : 6;
    }

    setVisibleFloors(floorKeys: string[]): void {
        const dedupedVisible: string[] = [];
        const seen = new Set<string>();
        for (const rawKey of floorKeys) {
            const key = String(rawKey).trim();
            if (!key || seen.has(key)) {
                continue;
            }
            seen.add(key);
            dedupedVisible.push(key);
        }
        this.visibleOrder = dedupedVisible;

        const prioritizedVisible = this.prioritizedVisibleFloors();
        for (const pinnedKey of this.pinnedSet) {
            this.touch(pinnedKey);
        }
        for (const visibleKey of prioritizedVisible) {
            this.touch(visibleKey);
        }

        const protectedSet = new Set<string>([...this.pinnedSet, ...prioritizedVisible]);
        this.evictToCapacity(protectedSet);
    }

    pinFloor(floorKey: string): void {
        const key = String(floorKey).trim();
        if (!key) {
            return;
        }
        this.pinnedSet.add(key);
        this.touch(key);
        this.evictToCapacity(this.buildProtectedSet());
    }

    unpinFloor(floorKey: string): void {
        const key = String(floorKey).trim();
        if (!key || !this.pinnedSet.has(key)) {
            return;
        }
        this.pinnedSet.delete(key);
        const prioritizedVisible = this.prioritizedVisibleFloors();
        for (const visibleKey of prioritizedVisible) {
            this.touch(visibleKey);
        }
        const protectedSet = new Set<string>([...this.pinnedSet, ...prioritizedVisible]);
        this.evictToCapacity(protectedSet);
    }

    reset(): void {
        this.activeSet.clear();
        this.pinnedSet.clear();
        this.visibleOrder = [];
    }

    isActive(floorKey: string): boolean {
        return this.activeSet.has(String(floorKey).trim());
    }

    getActiveFloors(): string[] {
        return Array.from(this.activeSet);
    }

    getStats(): FloorAdmissionStats {
        return {
            activeCount: this.activeSet.size,
            maxActiveSlots: this.maxActiveSlots,
            pinnedCount: this.pinnedSet.size,
        };
    }

    private touch(key: string): void {
        if (this.activeSet.has(key)) {
            this.activeSet.delete(key);
        }
        this.activeSet.add(key);
    }

    private prioritizedVisibleFloors(): string[] {
        const nonPinnedCapacity = Math.max(0, this.maxActiveSlots - this.pinnedSet.size);
        const nonPinnedVisible = this.visibleOrder.filter((key) => !this.pinnedSet.has(key));
        return nonPinnedVisible.length > nonPinnedCapacity
            ? nonPinnedVisible.slice(nonPinnedVisible.length - nonPinnedCapacity)
            : nonPinnedVisible;
    }

    private buildProtectedSet(): Set<string> {
        return new Set<string>([...this.pinnedSet, ...this.prioritizedVisibleFloors()]);
    }

    private evictToCapacity(protectedSet: Set<string>): void {
        const effectiveCap = Math.max(this.maxActiveSlots, this.pinnedSet.size);
        if (this.activeSet.size <= effectiveCap) {
            return;
        }

        // First evict least-recently-used offscreen, unpinned floors.
        for (const candidate of Array.from(this.activeSet)) {
            if (this.activeSet.size <= effectiveCap) {
                return;
            }
            if (!protectedSet.has(candidate)) {
                this.activeSet.delete(candidate);
            }
        }

        // If still above capacity (e.g. a new pin arrived while visible floors filled all slots),
        // evict the oldest non-pinned floor.
        for (const candidate of Array.from(this.activeSet)) {
            if (this.activeSet.size <= effectiveCap) {
                return;
            }
            if (!this.pinnedSet.has(candidate)) {
                this.activeSet.delete(candidate);
            }
        }
    }
}
