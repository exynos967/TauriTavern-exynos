import { createExternalStore } from '../../../tauri/ui/mount';
import { errorText } from './host-api';

const RUN_HISTORY_PAGE_LIMIT = 50;
const TERMINAL_RUN_STATUSES: readonly TauriTavernAgentRunStatus[] = Object.freeze([
    'completed',
    'partial_success',
    'cancelled',
    'failed',
]);

export type RunHistoryFilter = 'all' | 'current';

export type RunHistoryListInput = {
    statuses: TauriTavernAgentRunStatus[];
    limit: number;
    before?: TauriTavernAgentRunListCursor;
    chatRef?: TauriTavernChatRef;
    stableChatId?: string;
};

export type RunHistorySnapshot = {
    runs: TauriTavernAgentRunSummary[];
    nextCursor: TauriTavernAgentRunListCursor | null;
    loading: boolean;
    loadingMore: boolean;
    filter: RunHistoryFilter;
    error: string;
    resumingRunId: string | null;
};

export type RunHistoryControllerDeps = {
    listRuns: (input: RunHistoryListInput) => ReturnType<TauriTavernAgentApi['listRuns']>;
    currentChatRunFilter: () => Promise<{ chatRef: TauriTavernChatRef; stableChatId: string }>;
    openRun: (run: TauriTavernAgentRunSummary) => void;
    resumeRun: (runId: string) => Promise<unknown>;
};

export type RunHistoryController = {
    getSnapshot: () => RunHistorySnapshot;
    subscribe: (listener: () => void) => () => void;
    refresh: () => Promise<void>;
    loadMore: () => Promise<void>;
    setFilter: (filter: string) => Promise<void>;
    openRun: (run: TauriTavernAgentRunSummary) => void;
    resumeRun: (runId: string) => Promise<void>;
    dispose: () => void;
};

/**
 * Mount-local owner of the run history list. Every refresh/loadMore runs
 * under a request epoch so a slower older response (e.g. a previous filter)
 * never overwrites a newer one (last request wins).
 */
export function createRunHistoryController(deps: RunHistoryControllerDeps): RunHistoryController {
    const store = createExternalStore<RunHistorySnapshot>({
        runs: [],
        nextCursor: null,
        loading: false,
        loadingMore: false,
        filter: 'all',
        error: '',
        resumingRunId: null,
    });
    const { patch: commit, getSnapshot } = store;
    let requestEpoch = 0;

    async function buildListInput(extra: { before?: TauriTavernAgentRunListCursor } = {}): Promise<RunHistoryListInput> {
        const input: RunHistoryListInput = {
            statuses: [...TERMINAL_RUN_STATUSES],
            limit: RUN_HISTORY_PAGE_LIMIT,
            ...extra,
        };
        if (getSnapshot().filter === 'current') {
            const currentChat = await deps.currentChatRunFilter();
            input.chatRef = currentChat.chatRef;
            input.stableChatId = currentChat.stableChatId;
        }
        return input;
    }

    async function refresh(): Promise<void> {
        const epoch = ++requestEpoch;
        commit({ loading: true, loadingMore: false, error: '' });
        try {
            const input = await buildListInput();
            const result = await deps.listRuns(input);
            if (store.isDisposed() || epoch !== requestEpoch) {
                return;
            }
            commit({ runs: result.runs, nextCursor: result.nextCursor ?? null });
        } catch (error) {
            if (store.isDisposed() || epoch !== requestEpoch) {
                return;
            }
            commit({ error: errorText(error), runs: [], nextCursor: null });
        } finally {
            if (!store.isDisposed() && epoch === requestEpoch) {
                commit({ loading: false });
            }
        }
    }

    async function loadMore(): Promise<void> {
        const current = getSnapshot();
        if (current.loading || current.loadingMore || !current.nextCursor) {
            return;
        }
        const epoch = requestEpoch;
        const before = current.nextCursor;
        commit({ loadingMore: true, error: '' });
        try {
            const input = await buildListInput({ before });
            const result = await deps.listRuns(input);
            if (store.isDisposed() || epoch !== requestEpoch) {
                return;
            }
            commit({
                runs: [...getSnapshot().runs, ...result.runs],
                nextCursor: result.nextCursor ?? null,
            });
        } catch (error) {
            if (store.isDisposed() || epoch !== requestEpoch) {
                return;
            }
            commit({ error: errorText(error) });
        } finally {
            if (!store.isDisposed() && epoch === requestEpoch) {
                commit({ loadingMore: false });
            }
        }
    }

    return {
        getSnapshot,
        subscribe: store.subscribe,
        refresh,
        loadMore,
        async setFilter(filter: string): Promise<void> {
            const next: RunHistoryFilter = filter === 'current' ? 'current' : 'all';
            if (next === getSnapshot().filter) {
                return;
            }
            commit({ filter: next });
            await refresh();
        },
        openRun(run) {
            deps.openRun(run);
        },
        async resumeRun(runId) {
            if (getSnapshot().resumingRunId) return;
            commit({ resumingRunId: runId, error: '' });
            try {
                await deps.resumeRun(runId);
                await refresh();
            } catch (error) {
                commit({ error: errorText(error) });
            } finally {
                commit({ resumingRunId: null });
            }
        },
        dispose: store.dispose,
    };
}
