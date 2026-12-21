import {
    commitWorldInfoText,
    deleteWorldInfoByName,
    ensureWorldInfoBytes,
    readWorldInfoBytes,
} from '../services/world-info/world-info-ipc.js';
import { withMaterializedUpload } from './route-helpers.js';

function jsonBytes(bytes) {
    return new Response(ensureWorldInfoBytes(bytes), { headers: { 'Content-Type': 'application/json' } });
}

function getHeaderValue(headers, targetName) {
    if (!headers) return undefined;
    const lowerTarget = targetName.toLowerCase();
    if (typeof headers.get === 'function') {
        const value = headers.get(targetName);
        return value === null ? undefined : value;
    }
    if (Array.isArray(headers)) {
        for (const entry of headers) {
            if (Array.isArray(entry) && typeof entry[0] === 'string' && entry[0].toLowerCase() === lowerTarget) {
                return entry[1];
            }
        }
        return undefined;
    }
    if (typeof headers === 'object') {
        for (const [key, value] of Object.entries(headers)) {
            if (key.toLowerCase() === lowerTarget) {
                return value;
            }
        }
    }
    return undefined;
}

function readRouteHeader(request, names) {
    const sources = [request?.headers, request?.init?.headers, request?.input?.headers];
    for (const source of sources) {
        for (const name of names) {
            const value = getHeaderValue(source, name);
            if (value !== undefined && value !== null && String(value).trim() !== '') {
                return String(value).trim();
            }
        }
    }
    return undefined;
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
    const invalidateSettings = () => context.invalidateInvokeAll?.('get_sillytavern_settings');

    router.post('/api/worldinfo/list', async () => jsonBytes(await context.safeInvoke('list_world_info')));

    router.post('/api/worldinfo/get', async ({ body }) => {
        const name = typeof body?.name === 'string' ? body.name : '';
        if (name === '') return jsonResponse({ error: 'World file must have a name' }, 400);
        return jsonBytes(await readWorldInfoBytes(context.safeInvoke, name));
    });

    router.post('/api/worldinfo/sanitize-name', async ({ body }) => {
        const name = typeof body?.name === 'string' ? body.name : '';
        if (name === '') return jsonResponse({ error: 'World file must have a name' }, 400);
        const result = await context.safeInvoke('normalize_world_info_name', {
            dto: { name, import_filename: Boolean(body?.importFilename) },
        });
        return jsonResponse(result || {});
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
        invalidateSettings();
        if (Number.isSafeInteger(result?.revision)) {
            return jsonResponse({ ok: true, revision: result.revision });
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
        invalidateSettings();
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

        const convertedDataRaw = body.get('convertedData');
        const convertedData = convertedDataRaw == null ? null : String(convertedDataRaw);
        const originalFilename = file instanceof File ? file.name : 'world-info.json';

        if (convertedData && convertedData.trim().length > 0) {
            const result = await context.safeInvoke('import_world_info', {
                dto: { file_path: '', original_filename: originalFilename, converted_data: convertedData },
            });
            invalidateSettings();
            return jsonResponse(result || {});
        }

        const result = await withMaterializedUpload(
            context,
            file,
            { kind: 'worldinfo-import', preferredName: originalFilename },
            filePath => context.safeInvoke('import_world_info', {
                dto: { file_path: filePath, original_filename: originalFilename, converted_data: null },
            }),
        );
        invalidateSettings();
        return jsonResponse(result || {});
    });
}
