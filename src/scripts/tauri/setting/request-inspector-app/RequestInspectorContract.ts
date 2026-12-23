/**
 * Boundary contract of the request inspector. The view and native Rust provenance
 * DTOs are the host's own (`src/types.d.ts`); this module only names them and
 * validates the JavaScript boundary.
 */

import { isPlainObject } from '../../ui/host';
import { requireMethods, requireTranslator } from '../shared/contract-utils';

export type Translate = (key: string) => string;
export type Unsubscribe = () => void | Promise<void>;

export type LogIndexEntry = TauriTavernLlmApiLogIndexEntry;
export type LogView = TauriTavernLlmApiLogView;
export type FetchRewriteTrace = TauriTavernFetchRewriteTrace;
export type LogRaw = TauriTavernLlmApiLogRaw;
export type RequestPreview = TauriTavernRequestPreview;
export type ExchangeView = TauriTavernExchangeView;
export type RequestView = TauriTavernRequestView;
export type MessageView = TauriTavernMessageView;
export type PartView = TauriTavernPartView;
export type RequestDescription = TauriTavernRequestDescription;
export type PromptProvenance = TauriTavernPromptProvenance;
export type ProvenancePiece = TauriTavernProvenancePiece;
export type ProvenanceSegmentKind = TauriTavernProvenanceSegmentKind;
export type ProvenanceSourceKind = TauriTavernProvenanceSourceKind;
export type WorldInfoRecallSource = TauriTavernWorldInfoRecallSource;
export type WorldInfoInjectedLevel = TauriTavernWorldInfoInjectedLevel;
export type WorldInfoTraceScope = TauriTavernWorldInfoTraceScope;
export type WorldInfoTraceStrategy = TauriTavernWorldInfoTraceStrategy;
export type WorldInfoPoolBudgetBreakdown = TauriTavernWorldInfoPoolBudgetBreakdown;
export type WorldInfoRetrievalEntryTrace = TauriTavernWorldInfoRetrievalEntryTrace;
export type WorldInfoRetrievalTrace = TauriTavernWorldInfoRetrievalTrace;
export type TemplateExecutionTrace = TauriTavernTemplateExecutionTrace;

/** The last preview assembled before the shown one that differed from it. */
export type EarlierPreview =
    Pick<RequestPreview, 'view' | 'provenance'>
    & { timestampMs: number };

export type PreviewResult = {
    preview: RequestPreview;
    timestampMs: number;
    earlier: EarlierPreview | null;
};

/** The readable text of a logged exchange, as `llmApiLogs.getPreview` renders it. */
export type LogText = Pick<TauriTavernLlmApiLogPreview, 'requestReadable' | 'responseReadable'>;

/** `null` id: the log is selected while nothing has been recorded yet. */
export type Selection = { kind: 'preview' } | { kind: 'log'; id: number | null };

export type RequestInspectorClient = {
    index: (options?: { limit?: number }) => Promise<LogIndexEntry[]>;
    getLogView: (id: number) => Promise<LogView>;
    getLogText: (id: number) => Promise<LogText>;
    getRaw: (id: number) => Promise<LogRaw>;
    subscribeIndex: (handler: (entry: LogIndexEntry) => void) => Promise<Unsubscribe>;
    setKeep: (value: number) => Promise<void>;
    preview: () => Promise<PreviewResult>;
};

export type TextViewerOptions = {
    title: string;
    text: string;
    wrap: 'soft' | 'off';
};

export type WorldInfoEntryRef = {
    world: string;
    uid: number;
};

export type RequestInspectorActions = {
    copyText: (text: string) => Promise<unknown>;
    openTextViewer: (options: TextViewerOptions) => Promise<unknown>;
    openWorldInfoEntry?: (ref: WorldInfoEntryRef) => Promise<unknown>;
    reportError: (error: unknown) => void;
    /** A host error as the reader should see it. */
    errorText: (error: unknown) => string;
};

export type RequestInspectorMountOptions = {
    keep: number;
    entries: LogIndexEntry[];
    /** `latest` selects the newest logged request. */
    select: 'preview' | 'latest';
    client: RequestInspectorClient;
    actions: RequestInspectorActions;
    tr: Translate;
};

export type RequestInspectorHandle = {
    unmount: () => void;
};

const CLIENT_METHODS = ['index', 'getLogView', 'getLogText', 'getRaw', 'subscribeIndex', 'setKeep', 'preview'];
const ACTIONS = ['copyText', 'openTextViewer', 'reportError', 'errorText'];

/** Validates the parts of the JS host boundary that TypeScript cannot see. */
export function validateRequestInspectorBoundary(
    options: unknown,
): asserts options is RequestInspectorMountOptions {
    requireTranslator(options, 'TauriTavern request inspector translator is required');
    if (!Number.isSafeInteger(options.keep) || !Array.isArray(options.entries)) {
        throw new Error('TauriTavern request inspector log index is required');
    }
    if (options.select !== 'preview' && options.select !== 'latest') {
        throw new Error('TauriTavern request inspector selection is required');
    }
    requireMethods(options.client, CLIENT_METHODS, 'TauriTavern request inspector client method');
    requireMethods(options.actions, ACTIONS, 'TauriTavern request inspector action');
    if (
        isPlainObject(options.actions)
        && options.actions.openWorldInfoEntry !== undefined
        && typeof options.actions.openWorldInfoEntry !== 'function'
    ) {
        throw new Error('TauriTavern request inspector action is invalid: openWorldInfoEntry');
    }
}
