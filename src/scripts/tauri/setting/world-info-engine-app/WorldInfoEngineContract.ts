import { requireMethods, requireTranslator } from '../shared/contract-utils';

export type Translate = (key: string) => string;

export type WorldInfoBook = TauriTavernWorldInfoBook;
export type WorldInfoEntry = TauriTavernWorldInfoEntry;
export type WorldInfoCatalogPage = TauriTavernWorldInfoCatalogPage;
export type WorldInfoSearchHit = TauriTavernWorldInfoSearchHit;
export type WorldInfoSearchResult = TauriTavernWorldInfoSearchResult;
export type WorldInfoEntryReadResult = TauriTavernWorldInfoEntryReadResult;
export type WorldInfoEntryRef = TauriTavernWorldInfoEntryRef;
export type WorldInfoRecallSource = TauriTavernWorldInfoRecallSource;
export type WorldInfoGlobalLoadout = TauriTavernWorldInfoGlobalLoadout;
export type WorldCompilerBookStatus = TauriTavernWorldCompilerBookStatus;
export type WorldCompilerLlmRouteSource = TauriTavernWorldCompilerLlmRouteSource;
export type WorldCompilerGovernanceStatus = TauriTavernWorldCompilerGovernanceStatus;
export type WorldCompilerStatus = TauriTavernWorldCompilerStatus;
export type WorldCompilerCompileResult = TauriTavernWorldCompilerCompileResult;
export type ChatStateVersion = TauriTavernChatStateVersion;
export type SceneWorkingSet = TauriTavernSceneWorkingSet;
export type TimedWorldInfoState = TauriTavernTimedWorldInfoState;
export type PersistentInject = TauriTavernPersistentInject;

export type WorldInfoEngineClient = TauriTavernWorldInfoApi['engine'];

export type ChatStateClient = Pick<
    TauriTavernChatApi['state'],
    | 'listStates'
    | 'getState'
    | 'commitState'
    | 'pruneUnreachableStates'
    | 'getGlobalVariables'
    | 'setGlobalVariables'
    | 'resolveCurrentWorkspaceKey'
>;

export type ApplyGlobalBooksResult = {
    applied: string[];
    missing: string[];
};

export type WorldInfoLoadoutsPort = {
    getActiveBooks: () => string[];
    listLoadouts: () => WorldInfoGlobalLoadout[];
    saveLoadouts: (loadouts: WorldInfoGlobalLoadout[]) => Promise<WorldInfoGlobalLoadout[]>;
    applyActiveBooks: (books: string[]) => Promise<ApplyGlobalBooksResult>;
};

export type WorldInfoEngineActions = {
    openEntry: (ref: WorldInfoEntryRef) => Promise<{ opened: boolean } | undefined>;
    copyText: (text: string) => Promise<unknown>;
    reportError: (error: unknown) => void;
    errorText: (error: unknown) => string;
};

export type WorldInfoEngineOptions = {
    engine: WorldInfoEngineClient;
    state: ChatStateClient;
    loadouts: WorldInfoLoadoutsPort;
    actions: WorldInfoEngineActions;
    tr: Translate;
    initialBook?: string | undefined;
};

export type WorldInfoEngineHandle = {
    unmount: () => void;
};

export const SHORT_ENTRY_L1_TOKEN_THRESHOLD = 250;

/** Mirrors Rust `WorldEntry::is_l1_stale()` invariant. */
export function isEntryL1Stale(entry: WorldInfoEntry): boolean {
    return entry.tokenCount > SHORT_ENTRY_L1_TOKEN_THRESHOLD
        && Boolean(entry.contentSha256)
        && entry.l1ContentSha256 !== entry.contentSha256;
}

const ENGINE_METHODS = [
    'listBooks',
    'listEntries',
    'getEntry',
    'updateEntryL1',
    'syncBookVectors',
    'syncBookGraph',
    'listCatalog',
    'search',
    'readEntries',
] as const;

const STATE_METHODS = [
    'listStates',
    'getState',
    'commitState',
    'pruneUnreachableStates',
    'getGlobalVariables',
    'setGlobalVariables',
    'resolveCurrentWorkspaceKey',
] as const;

const LOADOUTS_METHODS = [
    'getActiveBooks',
    'listLoadouts',
    'saveLoadouts',
    'applyActiveBooks',
] as const;

const ACTIONS_METHODS = [
    'openEntry',
    'copyText',
    'reportError',
    'errorText',
] as const;

/** Validates the JavaScript host boundary payload before mounting the island. */
export function validateWorldInfoEngineBoundary(
    value: unknown,
): asserts value is WorldInfoEngineOptions {
    requireTranslator(value, 'World Info Engine translator is required');
    requireMethods(value.engine, ENGINE_METHODS, 'worldInfo.engine');
    requireMethods(value.state, STATE_METHODS, 'chat.state');
    requireMethods(value.loadouts, LOADOUTS_METHODS, 'worldInfo.loadouts');
    requireMethods(value.actions, ACTIONS_METHODS, 'worldInfo.actions');
    if (value.initialBook !== undefined && typeof value.initialBook !== 'string') {
        throw new Error('World Info Engine initialBook must be a string');
    }
}
