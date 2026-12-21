import { commandErrorResponse } from '../../../scripts/util/command-error-utils.js';

export function asObject(value) {
    return value && typeof value === 'object' && !Array.isArray(value) ? value : {};
}

/**
 * @param {unknown} value
 * @returns {Record<string, unknown> | null}
 */
export function asPlainObjectOrNull(value) {
    return value && typeof value === 'object' && !Array.isArray(value)
        ? /** @type {Record<string, unknown>} */ (value)
        : null;
}

export function hasOwn(value, key) {
    return Boolean(value && typeof value === 'object' && !Array.isArray(value)
        && Object.prototype.hasOwnProperty.call(value, key));
}

export function formText(body, name) {
    const value = body.get(name);
    return value == null ? '' : String(value);
}

export function errorTextResponse(error, textResponse) {
    const resolved = commandErrorResponse(error);
    return textResponse(resolved.body, resolved.status, resolved.body);
}

export async function withMaterializedUpload(context, file, options, run) {
    const fileInfo = await context.materializeUploadFile(file, options);
    try {
        return await run(fileInfo.filePath);
    } finally {
        await fileInfo.cleanup();
    }
}

/**
 * Register declarative POST shims that translate legacy `/api/*` JSON requests
 * directly into typed host IPC commands.
 * @param {any} router
 * @param {any} context
 * @param {{ jsonResponse: (data: unknown, status?: number) => Response; textResponse?: (text: string, status?: number) => Response }} responses
 * @param {Array<{ path: string; command: string; args?: (req: any) => unknown; map?: (result: any, req: any) => unknown; response?: (result: any, req: any) => Response; text?: string | ((result: any, req: any) => string); ok?: boolean; after?: (req: any, result: any) => void }>} specs
 */
export function registerPostShims(router, context, { jsonResponse, textResponse }, specs) {
    for (const spec of specs) {
        router.post(spec.path, async (request) => {
            const args = spec.args ? spec.args(request) : undefined;
            const result = args === undefined
                ? await context.safeInvoke(spec.command)
                : await context.safeInvoke(spec.command, args);
            spec.after?.(request, result);
            if (spec.text !== undefined) {
                return textResponse(typeof spec.text === 'function' ? spec.text(result, request) : spec.text);
            }
            if (spec.response) {
                return spec.response(result, request);
            }
            if (spec.ok) {
                return jsonResponse({ ok: true });
            }
            return jsonResponse(spec.map ? spec.map(result, request) : result);
        });
    }
}
