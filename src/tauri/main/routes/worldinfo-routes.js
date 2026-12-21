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

export function registerWorldInfoRoutes(router, context, { jsonResponse }) {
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

    router.post('/api/worldinfo/edit', async ({ body }) => {
        // Fetch already supplies a JSON snapshot; jQuery may supply an object instead.
        const text = typeof body === 'string' ? body : JSON.stringify(body);
        if (typeof text !== 'string') {
            return jsonResponse({ error: 'World info replacement requires JSON' }, 400);
        }
        await commitWorldInfoText(context.invokeTransport, text);
        return jsonResponse({ ok: true });
    }, { body: 'text' });

    router.post('/api/worldinfo/delete', async ({ body }) => {
        const name = typeof body?.name === 'string' ? body.name : '';
        if (name === '') return jsonResponse({ error: 'World file must have a name' }, 400);
        await deleteWorldInfoByName(context.safeInvoke, name);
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
        return jsonResponse(result || {});
    });
}
