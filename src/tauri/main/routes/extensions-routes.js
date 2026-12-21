import { commandErrorResponse } from '../../../scripts/util/command-error-utils.js';
import { flushGlobalVariables } from '../../../scripts/tauri/setting/global-variables-persistence.js';
import { getInvalidatedCacheCommands } from '../kernel/invokes/invoke-policies.js';
import { flushLifecycleState } from '../services/lifecycle/lifecycle-flush-service.js';

async function flushBeforeExport(reason) {
    await flushLifecycleState(reason);
    await flushGlobalVariables(reason);
}

function parseJobId(value) {
    const jobId = String(value || '').trim();
    return jobId || '';
}

export function registerExtensionRoutes(router, context, responses) {
    const { jsonResponse } = responses;

    router.all('/api/extensions/discover', async () => {
        const extensions = await context.safeInvoke('get_extensions');
        return jsonResponse(extensions.map(extension => ({
            name: extension.name,
            type: String(extension.extension_type || 'system').toLowerCase(),
        })));
    });

    // Thin compatibility shims for `/api/extensions/data-migration/*` delegating to native archive IPC commands.
    router.post('/api/extensions/data-migration/import', async () => {
        const result = await context.safeInvoke('import_data_archive_from_picker');
        for (const target of getInvalidatedCacheCommands('import_data_archive_from_picker')) {
            context.invalidateInvokeAll?.(target);
        }
        return jsonResponse({ ok: true, ...result });
    });

    router.post('/api/extensions/data-migration/export', async () => {
        try {
            await flushBeforeExport('backup:data-migration-export');
        } catch (error) {
            const resolved = commandErrorResponse(error);
            return jsonResponse({ error: resolved.body }, resolved.status);
        }
        const jobId = parseJobId(await context.safeInvoke('start_export_data_archive'));
        if (!jobId) {
            return jsonResponse({ error: 'Export job id is missing' }, 500);
        }
        return jsonResponse({ ok: true, job_id: jobId });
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
