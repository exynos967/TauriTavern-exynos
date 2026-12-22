import { createByteCommits } from './byte-commit.js';

export function createWorldInfoState({ json }) {
    const revisions = new Map();
    const docs = new Map();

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
        getDoc(name) {
            return docs.has(name) ? structuredClone(docs.get(name)) : undefined;
        },
        setDoc(name, data) {
            if (name && data && typeof data === 'object') {
                docs.set(name, structuredClone(data));
            }
        },
    };
}

export function createWorldInfoChunkedCommitDomain(backend, worldInfoState = createWorldInfoState(backend)) {
    const { request } = backend;
    const commits = createByteCommits();
    return {
        begin: ({ expectedRevision }) => commits.begin({ expectedRevision }),
        append: commits.append,
        finish: args => {
            const { metadata, text } = commits.finish(args);
            const parsed = JSON.parse(text);
            const name = parsed?.name;
            const current = worldInfoState.assertExpectedRevision(name, metadata?.expectedRevision);
            request('/api/worldinfo/edit', text);
            worldInfoState.setDoc?.(name, parsed?.data);
            return { revision: worldInfoState.bumpRevision(name, current) };
        },
        abort: commits.abort,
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

function parseMockRegex(pattern) {
    const match = typeof pattern === 'string' && pattern.match(/^\/([\w\W]+?)\/([gimsuy]*)$/);
    if (!match || /(^|[^\\])\//.test(match[1])) return null;
    try {
        return new RegExp(match[1].replace(/\\\//g, '/'), match[2]);
    } catch {
        return null;
    }
}

function matchesMockKey(haystack, rawKey, caseSensitive) {
    const needle = String(rawKey ?? '').trim();
    if (!needle) return false;
    const regex = parseMockRegex(needle);
    if (regex) return regex.test(haystack);
    return caseSensitive
        ? haystack.includes(needle)
        : haystack.toLowerCase().includes(needle.toLowerCase());
}

function buildEntryScanText(entry, baseMessages, req) {
    const parts = [...baseMessages];
    if (entry.matchPersonaDescription && req.personaDescription) parts.push(String(req.personaDescription));
    if (entry.matchCharacterDescription && req.characterDescription) parts.push(String(req.characterDescription));
    if (entry.matchCharacterPersonality && req.characterPersonality) parts.push(String(req.characterPersonality));
    if (entry.matchCharacterDepthPrompt && req.characterDepthPrompt) parts.push(String(req.characterDepthPrompt));
    if (entry.matchScenario && req.scenario) parts.push(String(req.scenario));
    if (entry.matchCreatorNotes && req.creatorNotes) parts.push(String(req.creatorNotes));
    return parts.join('\n');
}

const utf8Encoder = new TextEncoder();

/**
 * Compares strings by UTF-8 byte order (mathematically identical to Rust `String::cmp` /
 * Unicode scalar value order), avoiding UTF-16 surrogate inversion on supplementary planes
 * such as U+FF21 (`Ａ`) vs U+20000 (`𠀀`).
 */
function compareUtf8Bytes(a, b) {
    if (a === b) return 0;
    const bytesA = utf8Encoder.encode(a);
    const bytesB = utf8Encoder.encode(b);
    const len = Math.min(bytesA.length, bytesB.length);
    for (let i = 0; i < len; i += 1) {
        if (bytesA[i] !== bytesB[i]) {
            return bytesA[i] - bytesB[i];
        }
    }
    return bytesA.length - bytesB.length;
}

function compareActivatedEntries(a, b) {
    const orderDiff = Number(a.order ?? 100) - Number(b.order ?? 100);
    if (orderDiff !== 0) return orderDiff;
    const worldDiff = compareUtf8Bytes(String(a.world ?? ''), String(b.world ?? ''));
    if (worldDiff !== 0) return worldDiff;
    const numUidA = Number(a.uid);
    const numUidB = Number(b.uid);
    if (Number.isFinite(numUidA) && Number.isFinite(numUidB)) {
        const uidDiff = numUidA - numUidB;
        if (uidDiff !== 0) return uidDiff;
    }
    return compareUtf8Bytes(String(a.uid ?? ''), String(b.uid ?? ''));
}

function activateWorldInfoBooks(json, engineReq, worldInfoState) {
    const messages = Array.isArray(engineReq.messages) ? engineReq.messages.map((m) => String(m ?? '')) : [];
    const forcedSet = new Set();
    const bookNames = new Set();

    for (const book of Array.isArray(engineReq.books) ? engineReq.books : []) {
        const name = String(book ?? '').trim();
        if (name) bookNames.add(name);
    }
    for (const ref of Array.isArray(engineReq.forcedRefs) ? engineReq.forcedRefs : []) {
        const world = String(ref?.world ?? '').trim();
        const uid = ref?.uid !== undefined && ref?.uid !== null ? String(ref.uid).trim() : '';
        if (world && uid) {
            forcedSet.add(`${world}\0${uid}`);
            bookNames.add(world);
        }
    }

    const activated = [];
    const seen = new Set();
    for (const bookName of bookNames) {
        let doc = worldInfoState?.getDoc?.(bookName);
        if (doc === undefined) {
            try {
                doc = json('/api/worldinfo/get', { name: bookName });
            } catch {
                continue;
            }
        }
        const entriesMap = doc?.entries;
        if (!entriesMap || typeof entriesMap !== 'object') continue;
        for (const [entryKey, rawEntry] of Object.entries(entriesMap)) {
            if (!rawEntry || typeof rawEntry !== 'object' || rawEntry.disable === true) continue;
            const uid = rawEntry.uid !== undefined ? rawEntry.uid : Number(entryKey);
            const dedupeKey = `${bookName}\0${String(uid)}`;
            if (seen.has(dedupeKey)) continue;

            const isForced = forcedSet.has(dedupeKey);
            const isConstant = Boolean(rawEntry.constant);
            let isMatched = isForced || isConstant;
            if (!isMatched && Array.isArray(rawEntry.key) && rawEntry.key.length > 0) {
                const haystack = buildEntryScanText(rawEntry, messages, engineReq);
                const caseSensitive = rawEntry.caseSensitive === true;
                isMatched = rawEntry.key.some((key) => matchesMockKey(haystack, key, caseSensitive));
            }
            if (!isMatched) continue;

            seen.add(dedupeKey);
            activated.push({ ...structuredClone(rawEntry), uid, world: bookName });
        }
    }

    activated.sort(compareActivatedEntries);

    const beforeEntries = [];
    const afterEntries = [];
    const worldInfoExamples = [];
    const anBefore = [];
    const anAfter = [];
    const worldInfoDepth = [];
    const outletEntries = {};

    for (const entry of activated) {
        const content = String(entry.content ?? '');
        if (!content) continue;
        switch (Number(entry.position ?? 0)) {
            case 0:
                beforeEntries.push(content);
                break;
            case 1:
                afterEntries.push(content);
                break;
            case 2:
                anBefore.push(content);
                break;
            case 3:
                anAfter.push(content);
                break;
            case 4: {
                const depth = Number(entry.depth ?? 4);
                const role = Number(entry.role ?? 0);
                const existing = worldInfoDepth.find((item) => item.depth === depth && item.role === role);
                if (existing) existing.entries.push(content);
                else worldInfoDepth.push({ depth, role, entries: [content] });
                break;
            }
            case 5:
                worldInfoExamples.push({ position: 0, content });
                break;
            case 6:
                worldInfoExamples.push({ position: 1, content });
                break;
            case 7:
                if (entry.outletName) {
                    (outletEntries[entry.outletName] ??= []).push(content);
                }
                break;
            default:
                afterEntries.push(content);
                break;
        }
    }

    const worldInfoBefore = beforeEntries.join('\n');
    const worldInfoAfter = afterEntries.join('\n');

    return {
        worldInfoString: `${worldInfoBefore}${worldInfoAfter}`,
        worldInfoBefore,
        worldInfoAfter,
        worldInfoExamples,
        worldInfoDepth,
        anBefore,
        anAfter,
        outletEntries,
        entries: activated,
    };
}

export function createWorldInfoEngineHandler(backend, worldInfoState) {
    const { json, request } = backend;
    return ({ request: engineReq }) => {
        switch (engineReq?.action) {
            case 'activate':
                return activateWorldInfoBooks(json, engineReq, worldInfoState);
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
                worldInfoState.setDoc?.(bookName, doc);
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
                worldInfoState.setDoc?.(bookName, doc);
                const revision = worldInfoState.bumpRevision(bookName, current);
                return { deleted, revision };
            }
            default:
                throw { Unsupported: `Mock Tauri host does not support world_info_engine_handle:${engineReq?.action}` };
        }
    };
}
