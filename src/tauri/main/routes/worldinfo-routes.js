import {
    commitWorldInfoText,
    deleteWorldInfoByName,
    ensureWorldInfoBytes,
    readWorldInfoBytes,
} from '../services/world-info/world-info-ipc.js';
import { importWorldInfoFile, normalizeWorldInfoName } from '../../../scripts/tauri/ipc/world-info-import-ipc.js';
import { notifyExternalWorldInfoWrite } from '../../../scripts/tauri/world-info/revision.js';
import { ipcDeps } from './route-helpers.js';

function extractWorldInfoBookName(body, text, parsedMeta) {
    if (typeof parsedMeta?.name === 'string' && parsedMeta.name) return parsedMeta.name;
    if (body && typeof body === 'object' && typeof body.name === 'string' && body.name) return body.name;
    if (typeof text === 'string') {
        try {
            const parsed = JSON.parse(text);
            if (typeof parsed?.name === 'string' && parsed.name) return parsed.name;
        } catch {
            return '';
        }
    }
    return '';
}

function jsonBytes(bytes) {
    return new Response(ensureWorldInfoBytes(bytes), { headers: { 'Content-Type': 'application/json' } });
}

function readRouteHeader(request, names) {
    const headers = new Headers(request.init.headers);
    return names.map(name => headers.get(name)?.trim()).find(Boolean);
}

function parseForceFlag(raw) {
    if (typeof raw === 'boolean') return raw;
    if (typeof raw === 'number') return raw === 1;
    if (typeof raw === 'string') {
        const normalized = raw.trim().toLowerCase();
        return normalized === 'true' || normalized === '1';
    }
    return false;
}

function parseExpectedRevision(raw) {
    if (raw === undefined || raw === null || raw === '') {
        return { provided: false, valid: true, value: undefined };
    }
    if (typeof raw === 'number') {
        if (Number.isSafeInteger(raw) && raw >= 0) {
            return { provided: true, valid: true, value: raw };
        }
        return { provided: true, valid: false, value: undefined };
    }
    if (typeof raw === 'string') {
        const trimmed = raw.trim();
        if (!/^\d+$/.test(trimmed)) {
            return { provided: true, valid: false, value: undefined };
        }
        const parsed = Number(trimmed);
        if (Number.isSafeInteger(parsed) && parsed >= 0) {
            return { provided: true, valid: true, value: parsed };
        }
        return { provided: true, valid: false, value: undefined };
    }
    return { provided: true, valid: false, value: undefined };
}

function extractConcurrencyMetadataFromText(text) {
    if (
        !text.includes('"expectedRevision"')
        && !text.includes('"expected_revision"')
        && !text.includes('"force"')
    ) {
        return null;
    }
    try {
        const parsed = JSON.parse(text);
        return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null;
    } catch {
        return null;
    }
}

function resolveRouteConcurrencyOptions(request, bodyObject) {
    const rawForce = bodyObject?.force !== undefined
        ? bodyObject.force
        : readRouteHeader(request, ['x-world-info-force', 'x-force']);
    const force = parseForceFlag(rawForce);

    if (force) {
        return { valid: true, options: undefined };
    }

    const rawExpected = bodyObject?.expectedRevision !== undefined
        ? bodyObject.expectedRevision
        : (bodyObject?.expected_revision !== undefined
            ? bodyObject.expected_revision
            : readRouteHeader(request, ['x-world-info-expected-revision', 'x-expected-revision']));

    const parsed = parseExpectedRevision(rawExpected);
    if (!parsed.valid) {
        return { valid: false, error: 'expectedRevision must be a non-negative integer' };
    }
    return {
        valid: true,
        options: parsed.provided ? { expectedRevision: parsed.value } : undefined,
    };
}

export function registerWorldInfoRoutes(router, context, { jsonResponse }) {
    const deps = ipcDeps(context);
    const invalidateWorldInfo = (settings = true) => {
        context.invalidateInvokeAll('list_world_info');
        if (settings) context.invalidateInvokeAll('get_sillytavern_settings');
    };

    router.post('/api/worldinfo/list', async () => jsonBytes(await context.safeInvoke('list_world_info')));

    router.post('/api/worldinfo/get', async ({ body }) => {
        const name = typeof body?.name === 'string' ? body.name : '';
        if (name === '') return jsonResponse({ error: 'World file must have a name' }, 400);
        return jsonBytes(await readWorldInfoBytes(context.safeInvoke, name));
    });

    router.post('/api/worldinfo/sanitize-name', async ({ body }) => {
        const name = typeof body?.name === 'string' ? body.name : '';
        if (name === '') return jsonResponse({ error: 'World file must have a name' }, 400);
        return jsonResponse(await normalizeWorldInfoName(name, body, deps));
    });

    router.post('/api/worldinfo/edit', async (request) => {
        const { body } = request;
        // Fetch already supplies a JSON snapshot; jQuery may supply an object instead.
        // Preserve the original JSON text byte-for-byte when `body` is a string.
        const isObjectBody = typeof body === 'object' && body !== null;
        const text = typeof body === 'string' ? body : JSON.stringify(body);
        if (typeof text !== 'string') {
            return jsonResponse({ error: 'World info replacement requires JSON' }, 400);
        }

        const metaSource = isObjectBody ? body : extractConcurrencyMetadataFromText(text);
        const concurrency = resolveRouteConcurrencyOptions(request, metaSource);
        if (!concurrency.valid) {
            return jsonResponse({ error: concurrency.error }, 400);
        }

        const result = await commitWorldInfoText(context.invokeTransport, text, concurrency.options);
        const bookName = extractWorldInfoBookName(body, text, metaSource);
        const nextRevision = Number.isSafeInteger(result?.revision) ? result.revision : undefined;
        if (bookName) notifyExternalWorldInfoWrite(bookName, nextRevision);
        invalidateWorldInfo();
        if (nextRevision !== undefined) {
            return jsonResponse({ ok: true, revision: nextRevision });
        }
        return jsonResponse({ ok: true });
    }, { body: 'text' });

    router.post('/api/worldinfo/delete', async (request) => {
        const { body } = request;
        const name = typeof body?.name === 'string' ? body.name : '';
        if (name === '') return jsonResponse({ error: 'World file must have a name' }, 400);

        const concurrency = resolveRouteConcurrencyOptions(request, body);
        if (!concurrency.valid) {
            return jsonResponse({ error: concurrency.error }, 400);
        }

        await deleteWorldInfoByName(context.safeInvoke, name, concurrency.options);
        notifyExternalWorldInfoWrite(name);
        invalidateWorldInfo();
        return jsonResponse({ ok: true });
    });

    router.post('/api/worldinfo/import', async ({ body }) => {
        if (!(body instanceof FormData)) {
            return jsonResponse({ error: 'Expected multipart form data' }, 400);
        }
        const file = body.get('avatar');
        if (!(file instanceof Blob)) {
            return jsonResponse({ error: 'No world info file provided' }, 400);
        }

        const result = await importWorldInfoFile({ file, convertedData: body.get('convertedData') }, deps);
        if (typeof result?.name === 'string' && result.name) {
            const nextRevision = Number.isSafeInteger(result?.revision) ? result.revision : undefined;
            notifyExternalWorldInfoWrite(result.name, nextRevision);
        }
        invalidateWorldInfo(false);
        return jsonResponse(result);
    });
}
