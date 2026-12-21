import type { NativeGenerationStatus } from '../types.ts';
import { asNum, asStr, extractSseDelta, isRecord, rec } from './mappers.ts';

export type StreamDrainInvokeFn = (command: string, args?: Record<string, unknown>) => Promise<unknown>;

export type StreamDrainHandlers = {
    onToken?: (delta: string, fullText: string) => void;
    onReasoning?: (reasoning: string) => void;
};

export type StreamDrainOptions = {
    discardPendingOnComplete?: boolean;
};

export type StreamDrainResult = {
    status: NativeGenerationStatus;
    text: string;
    reasoning?: string;
    error?: string;
};

/**
 * Drains a Rust `generation_runtime` stream across arbitrary 64-event read batches.
 * Never stops early when `status === 'done'` arrives alongside a non-empty chunk batch;
 * continues advancing `afterSeq` until an explicit `'done'` event or an empty terminal read.
 */
export async function drainGenerationStream(
    call: StreamDrainInvokeFn,
    streamId: string,
    handlers: StreamDrainHandlers,
    opts?: StreamDrainOptions,
): Promise<StreamDrainResult> {
    let afterSeq = 0;
    let fullText = '';
    let fullReasoning = '';
    let finalStatus: NativeGenerationStatus | null = null;
    let errorMessage: string | undefined;

    try {
        while (true) {
            const read = rec(await call('read_generation_stream', { streamId, afterSeq }));
            const events = Array.isArray(read['events']) ? read['events'] : [];
            const readStatus = asStr(read['status']);
            let sawDone = false;

            for (const evt of events) {
                if (!isRecord(evt)) continue;
                afterSeq = asNum(evt['seq'], afterSeq + 1);
                const evtType = asStr(evt['type']);
                if (evtType === 'chunk') {
                    const delta = extractSseDelta(asStr(evt['data']));
                    if (delta.reasoning) {
                        fullReasoning += delta.reasoning;
                        handlers.onReasoning?.(fullReasoning);
                    }
                    if (delta.text) {
                        fullText += delta.text;
                        handlers.onToken?.(delta.text, fullText);
                    }
                } else if (evtType === 'error') {
                    finalStatus = 'error';
                    errorMessage = asStr(evt['message'], 'Generation stream failed');
                    break;
                } else if (evtType === 'done') {
                    sawDone = true;
                }
            }

            if (finalStatus === 'error') break;
            if (sawDone) {
                finalStatus = 'completed';
                break;
            }
            if (readStatus === 'cancelled') {
                finalStatus = 'cancelled';
                break;
            }
            if (readStatus === 'error') {
                finalStatus = 'error';
                errorMessage = errorMessage ?? 'Generation stream failed';
                break;
            }
            if (readStatus === 'done' && events.length === 0) {
                finalStatus = 'completed';
                break;
            }
            if (events.length === 0 && readStatus !== 'running') {
                finalStatus = 'error';
                errorMessage = `Unexpected generation stream status: ${readStatus || 'unknown'}`;
                break;
            }
        }
    } finally {
        const discardPending = finalStatus !== 'completed' || Boolean(opts?.discardPendingOnComplete);
        await call('close_generation_stream', { streamId, discardPending }).catch(() => {});
    }

    const status: NativeGenerationStatus = finalStatus ?? 'error';
    return {
        status,
        text: fullText,
        ...(fullReasoning ? { reasoning: fullReasoning } : {}),
        ...(errorMessage ? { error: errorMessage } : {}),
    };
}
