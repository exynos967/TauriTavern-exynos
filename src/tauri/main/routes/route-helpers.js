import { jsonResponse } from '../http-utils.js';
import { commandErrorResponse } from '../../../scripts/util/command-error-utils.js';

export function ipcDeps(context) {
    return {
        context,
        invoke: context.safeInvoke,
        rawInvoke: context.invokeTransport,
        invalidate: context.invalidateInvoke,
        invalidateAll: context.invalidateInvokeAll,
        materializeUploadFile: context.materializeUploadFile,
    };
}

// IPC helpers already normalize DTOs and invalidate caches. Only adapt the HTTP envelope here.
export function postJson(router, prefix, handlers) {
    for (const [action, handle] of Object.entries(handlers)) {
        router.post(prefix + action, async request => {
            try {
                const result = await handle(request.body ?? {}, request);
                return result instanceof Response ? result : jsonResponse(result);
            } catch (error) {
                if (error?.name === 'AbortError') throw error;
                const { body, status } = commandErrorResponse(error);
                return jsonResponse({ error: body, ...(error?.conflict ? { conflict: true } : {}) }, error?.status || status);
            }
        });
    }
}
