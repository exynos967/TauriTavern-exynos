import { invoke } from '../../../tauri-bridge.js';
import { createAbortError } from '../../../tauri/main/kernel/abort-error.js';
import { createByteStreamService } from '../../../tauri/main/services/files/byte-stream-service.js';
import {
    acceptPendingPayloadRevision,
    attachPayloadRevision,
    discardPayloadRevision,
} from './commit.js';
import { jsonlStreamToPayload } from './jsonl.js';

const { createByteStream } = createByteStreamService({ invoke });
const pendingSources = new WeakMap();
let currentSource;
let enabled = false;

export function initializeColdSwipes(settings) {
    enabled = settings.cold_swipes_enabled === true;
}

export function coldSwipesEnabled() {
    return enabled;
}

function abortErrorForSignal(signal) {
    return signal?.reason !== undefined ? signal.reason : createAbortError();
}

function closeSource(sourceId) {
    if (sourceId === undefined) return Promise.resolve();
    // Cleanup cannot invalidate a successfully loaded chat. Reload also closes page resources natively.
    return invoke('plugin:resources|close', { rid: sourceId }).catch(error => {
        console.warn('Failed to close cold swipe source', error);
    });
}

function closeReaderBestEffort(readerId) {
    if (readerId === undefined || readerId === null) return Promise.resolve();
    return invoke('plugin:resources|close', { rid: readerId }).catch(() => {
        // ignore cleanup errors on abort
    });
}

export function releaseCurrentSwipeSource() {
    const previous = currentSource;
    currentSource = undefined;
    void closeSource(previous);
}

export function acceptColdChatPayload(payload, target = undefined) {
    const next = pendingSources.get(payload);
    pendingSources.delete(payload);
    const previous = currentSource;
    currentSource = next;
    if (previous !== next) void closeSource(previous);
    acceptPendingPayloadRevision(payload, target);
}

export function discardColdChatPayload(payload) {
    const source = pendingSources.get(payload);
    pendingSources.delete(payload);
    void closeSource(source);
    discardPayloadRevision(payload);
}

export async function loadColdChatPayload(target, allowNotFound, { signal = undefined } = {}) {
    if (signal?.aborted) {
        throw abortErrorForSignal(signal);
    }
    const opened = await invoke('open_cold_chat', { target, allowNotFound });
    if (!opened) {
        if (signal?.aborted) {
            throw abortErrorForSignal(signal);
        }
        const payload = [];
        attachPayloadRevision(payload, target, 0);
        return payload;
    }
    if (signal?.aborted) {
        await Promise.all([
            closeReaderBestEffort(opened.readerId),
            closeSource(opened.sourceId),
        ]);
        throw abortErrorForSignal(signal);
    }
    const revision = Number.isSafeInteger(opened.revision) && opened.revision >= 0
        ? opened.revision
        : undefined;
    try {
        const payload = await jsonlStreamToPayload(createByteStream(opened.readerId, { signal }), { signal });
        if (signal?.aborted) {
            throw abortErrorForSignal(signal);
        }
        attachPayloadRevision(payload, target, revision);
        if (payload.some((record, index) => index > 0 && record.tt_swipe_cold)) {
            pendingSources.set(payload, opened.sourceId);
        } else {
            void closeSource(opened.sourceId);
        }
        return payload;
    } catch (error) {
        await closeSource(opened.sourceId);
        throw error;
    }
}

export async function readColdSwipeRecord(reference) {
    const rid = await invoke('open_cold_swipe_record', reference);
    const records = await jsonlStreamToPayload(createByteStream(rid), { hasHeader: false });
    if (records.length !== 1) throw new Error('Cold swipe source did not return one message');
    return records[0];
}

/** Fill unloaded slots in place; live values and appended slots remain authoritative. */
export async function hydrateMessageSwipes(message) {
    if (!message?.tt_swipe_cold) return;
    const reference = { sourceId: message.tt_swipe_cold.sourceId, record: message.tt_swipe_cold.record };
    const original = await readColdSwipeRecord({ sourceId: reference.sourceId, record: reference.record });
    const current = message.tt_swipe_cold;
    if (!current) return;
    const keys = ['swipes', 'swipe_info'];
    for (const key of keys) {
        if (!Array.isArray(message[key]) || message[key].length < original[key].length) {
            throw new Error('Cold swipe array shortened; load swipes before deleting slots');
        }
    }
    for (const key of keys) {
        for (let i = 0; i < original[key].length; i++) {
            message[key][i] ??= original[key][i];
        }
    }
    delete message.tt_swipe_cold;
}

/** The capture runs synchronously alongside JSON serialization; one commit has one opened source. */
export function coldSourceForPayload(payload) {
    let sourceId;
    for (let index = 1; index < payload.length; index++) {
        const reference = payload[index].tt_swipe_cold;
        if (!reference) continue;
        if (!Number.isInteger(reference.sourceId) || reference.sourceId < 0) {
            throw new Error('Cold swipe message has no source');
        }
        if (sourceId !== undefined && sourceId !== reference.sourceId) {
            throw new Error('Cannot save a chat with mixed cold swipe sources');
        }
        sourceId = reference.sourceId;
    }
    return sourceId;
}
