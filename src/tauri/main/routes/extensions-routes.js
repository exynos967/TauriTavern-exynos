import * as ipc from '../../../scripts/tauri/ipc/extensions-ipc.js';
import { startExportDataArchive } from '../../../scripts/tauri/ipc/archive-export-ipc.js';
import { postJson } from './route-helpers.js';

function extensionRef(body) {
    return { extensionName: body.extensionName, global: Boolean(body.global) };
}

function parseJobId(value) {
    const jobId = String(value || '').trim();
    return jobId || '';
}

export function registerExtensionRoutes(router, context, responses) {
    const { jsonResponse } = responses;

    router.get('/api/extensions/discover', async () => {
        const extensions = await context.safeInvoke('get_extensions');
        return jsonResponse(extensions.map(extension => ({
            name: extension.name,
            type: String(extension.extension_type || 'system').toLowerCase(),
        })));
    });

    postJson(router, '/api/extensions/', {
        install: body => ipc.installExtension({ ...body, global: Boolean(body.global) }),
        update: body => ipc.updateExtension(extensionRef(body)),
        version: (body, { init }) => ipc.getExtensionVersion(extensionRef(body), init.signal),
        branches: body => ipc.getExtensionBranches(extensionRef(body)),
        delete: async body => {
            await ipc.deleteExtension(extensionRef(body));
            return { ok: true };
        },
        switch: async body => {
            await ipc.switchExtensionBranch({ ...extensionRef(body), branch: body.branch });
            return { ok: true };
        },
        move: async ({ extensionName, source, destination }) => {
            await ipc.moveExtension({ extensionName, source, destination });
            return { ok: true };
        },
        'data-migration/export': async () => ({ ok: true, job_id: await startExportDataArchive(context.safeInvoke) }),
    });

    // Thin compatibility shims for `/api/extensions/data-migration/*` delegating to native archive IPC commands.
    router.post('/api/extensions/data-migration/import', async () => {
        const result = await context.safeInvoke('import_data_archive_from_picker');
        return jsonResponse({ ok: true, ...result });
    });

    router.post('/api/extensions/data-migration/export/save', async ({ body }) => {
        const jobId = parseJobId(body?.job_id);
        if (!jobId) {
            return jsonResponse({ error: 'Missing job id' }, 400);
        }
        const result = await context.safeInvoke('save_export_data_archive', { job_id: jobId });
        return jsonResponse({ ok: true, delivered: result.delivered });
    });

    router.get('/api/extensions/data-migration/job', async ({ url }) => {
        const jobId = parseJobId(url?.searchParams?.get('id'));
        if (!jobId) {
            return jsonResponse({ error: 'Missing job id' }, 400);
        }
        const status = await context.safeInvoke('get_data_archive_job_status', { job_id: jobId });
        return jsonResponse(status || {});
    });

    router.post('/api/extensions/data-migration/job/cancel', async ({ body }) => {
        const jobId = parseJobId(body?.job_id);
        if (!jobId) {
            return jsonResponse({ error: 'Missing job id' }, 400);
        }
        await context.safeInvoke('cancel_data_archive_job', { job_id: jobId });
        return jsonResponse({ ok: true });
    });
}
