import { createByteCommits } from './byte-commit.js';

export function createWorldInfoState({ json }) {
    const revisions = new Map();

    function knownWorldNames() {
        try {
            const names = json('/api/settings/get')?.world_names;
            return Array.isArray(names) ? names : [];
        } catch {
            return [];
        }
    }

    return {
        isManaged(name) {
            return revisions.has(name) || knownWorldNames().includes(name);
        },
        getRevision(name) {
            if (revisions.has(name)) return revisions.get(name);
            if (knownWorldNames().includes(name)) {
                revisions.set(name, 1);
                return 1;
            }
            return 0;
        },
        assertExpectedRevision(name, expectedRevision) {
            const current = this.getRevision(name);
            if (expectedRevision !== undefined && expectedRevision !== null && expectedRevision !== current) {
                throw { Conflict: `World book "${name}" revision conflict: expected ${expectedRevision}, current ${current}` };
            }
            return current;
        },
        bumpRevision(name, current) {
            const next = current + 1;
            revisions.set(name, next);
            return next;
        },
    };
}

export function createWorldInfoCommits(backend, worldInfoState = createWorldInfoState(backend)) {
    const { request } = backend;
    const commits = createByteCommits();
    return {
        begin_world_info_commit: commits.begin,
        append_world_info_commit_chunk: commits.append,
        finish_world_info_commit: args => {
            const { metadata, text } = commits.finish(args);
            const parsed = JSON.parse(text);
            const name = parsed?.name;
            const current = worldInfoState.assertExpectedRevision(name, metadata?.expectedRevision);
            request('/api/worldinfo/edit', text);
            return { revision: worldInfoState.bumpRevision(name, current) };
        },
        abort_world_info_commit: commits.abort,
    };
}

function entryOriginalIdString(item) {
    if (!item || typeof item !== 'object') return null;
    const rawId = item.uid ?? item.id;
    if (rawId === undefined || rawId === null) return null;
    const normalized = String(rawId).trim();
    return normalized === '' ? null : normalized;
}

function matchesOriginalEntry(item, key, idHint) {
    const elemId = entryOriginalIdString(item);
    if (elemId === null) return false;
    const normalizedKey = String(key).trim();
    return (normalizedKey !== '' && elemId === normalizedKey)
        || (idHint !== null && elemId === idHint);
}

function patchOriginalDataEntries(doc, originalDataEntries) {
    if (!originalDataEntries || typeof originalDataEntries !== 'object' || Array.isArray(originalDataEntries)) {
        return;
    }
    const origEntries = doc?.originalData?.entries;
    if (!origEntries || typeof origEntries !== 'object') {
        return;
    }
    if (Array.isArray(origEntries)) {
        for (const [key, value] of Object.entries(originalDataEntries)) {
            const idHint = entryOriginalIdString(value);
            if (value === null) {
                for (let i = origEntries.length - 1; i >= 0; i--) {
                    if (matchesOriginalEntry(origEntries[i], key, idHint)) {
                        origEntries.splice(i, 1);
                    }
                }
                continue;
            }
            const idx = origEntries.findIndex(item => matchesOriginalEntry(item, key, idHint));
            if (idx >= 0) origEntries[idx] = structuredClone(value);
            else origEntries.push(structuredClone(value));
        }
    } else {
        for (const [key, value] of Object.entries(originalDataEntries)) {
            const idHint = entryOriginalIdString(value);
            let targetKey = Object.hasOwn(origEntries, key) ? key : undefined;
            if (targetKey === undefined) {
                for (const [existingKey, existingValue] of Object.entries(origEntries)) {
                    if (matchesOriginalEntry(existingValue, key, idHint)) {
                        targetKey = existingKey;
                        break;
                    }
                }
            }
            targetKey ??= key;
            if (value === null) {
                delete origEntries[targetKey];
                if (targetKey !== key) delete origEntries[key];
            } else {
                origEntries[targetKey] = structuredClone(value);
            }
        }
    }
}

function pruneOriginalDataEntries(doc, uidSet, removedKeys = new Set()) {
    const origEntries = doc?.originalData?.entries;
    if (!origEntries || typeof origEntries !== 'object') {
        return;
    }
    const keySet = new Set([...removedKeys].map((k) => String(k).trim()).filter(Boolean));
    for (const k of removedKeys) keySet.add(String(k));
    for (const uid of uidSet) keySet.add(String(uid));

    if (Array.isArray(origEntries)) {
        doc.originalData.entries = origEntries.filter(item => {
            const elemId = entryOriginalIdString(item);
            return elemId === null || !keySet.has(elemId);
        });
    } else {
        for (const [key, value] of Object.entries(origEntries)) {
            const elemId = entryOriginalIdString(value);
            if (keySet.has(key) || keySet.has(key.trim()) || (elemId !== null && keySet.has(elemId))) {
                delete origEntries[key];
            }
        }
    }
}

export function createWorldInfoEngineHandler(backend, worldInfoState) {
    const { json, request } = backend;
    return ({ request: engineReq }) => {
        switch (engineReq?.action) {
            case 'get_book_meta':
                return { revision: worldInfoState.getRevision(engineReq.bookName) };
            case 'list_books':
            case 'list_entries':
            case 'list_catalog':
            case 'search':
            case 'read_entries':
                return [];
            case 'upsert_raw_entries': {
                const bookName = engineReq.bookName;
                if (!worldInfoState.isManaged(bookName)) {
                    throw { Unsupported: `Mock Tauri host does not manage world book: ${bookName}` };
                }
                const current = worldInfoState.assertExpectedRevision(bookName, engineReq.expectedRevision);
                const doc = structuredClone(json('/api/worldinfo/get', { name: bookName }) ?? { entries: {} });
                doc.entries ??= {};
                const savedEntries = [];
                for (const item of engineReq.entries ?? []) {
                    const cloned = structuredClone(item.rawEntry);
                    doc.entries[item.entryKey] = cloned;
                    savedEntries.push(cloned);
                }
                patchOriginalDataEntries(doc, engineReq.originalDataEntries);
                request('/api/worldinfo/edit', JSON.stringify({ name: bookName, data: doc }));
                const revision = worldInfoState.bumpRevision(bookName, current);
                return { entries: savedEntries, revision };
            }
            case 'delete_entries': {
                const bookName = engineReq.bookName;
                if (!worldInfoState.isManaged(bookName)) {
                    throw { Unsupported: `Mock Tauri host does not manage world book: ${bookName}` };
                }
                const current = worldInfoState.assertExpectedRevision(bookName, engineReq.expectedRevision);
                const doc = structuredClone(json('/api/worldinfo/get', { name: bookName }) ?? { entries: {} });
                doc.entries ??= {};
                const uidSet = new Set((engineReq.uids ?? []).map(Number));
                const removedKeys = new Set();
                let deleted = 0;
                for (const [key, value] of Object.entries(doc.entries)) {
                    const candidateUid = value?.uid !== undefined ? Number(value.uid) : Number(key);
                    if (uidSet.has(candidateUid)) {
                        delete doc.entries[key];
                        removedKeys.add(key);
                        deleted += 1;
                    }
                }
                if (engineReq.syncOriginalData) {
                    pruneOriginalDataEntries(doc, uidSet, removedKeys);
                }
                request('/api/worldinfo/edit', JSON.stringify({ name: bookName, data: doc }));
                const revision = worldInfoState.bumpRevision(bookName, current);
                return { deleted, revision };
            }
            default:
                throw { Unsupported: `Mock Tauri host does not support world_info_engine_handle:${engineReq?.action}` };
        }
    };
}
