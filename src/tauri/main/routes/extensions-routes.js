import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';
import { registerPostShims } from './route-helpers.js';

export function registerExtensionRoutes(router, context, responses) {
    const { jsonResponse } = responses;

    router.all('/api/extensions/discover', async () => {
        const extensions = await context.safeInvoke('get_extensions');
        return jsonResponse(extensions.map(extension => ({
            name: extension.name,
            type: String(extension.extension_type || 'local').toLowerCase(),
        })));
    });

    const extensionRef = ({ body }) => ({
        extensionName: body?.extensionName || '',
        global: Boolean(body?.global),
    });

    registerPostShims(router, context, responses, [
        {
            path: '/api/extensions/install',
            command: 'install_extension',
            args: ({ body }) => ({
                url: body?.url || '',
                global: Boolean(body?.global),
                branch: typeof body?.branch === 'string' && body.branch.trim() ? body.branch.trim() : null,
                locale: getSillyTavernLocale(),
            }),
            map: (result, { body }) => ({
                display_name: result?.display_name || body?.url || 'Extension',
                author: result?.author || 'Unknown',
                version: result?.version || '0.0.0',
                extensionPath: result?.extension_path || '',
                folderName: result?.folder_name || '',
            }),
        },
        {
            path: '/api/extensions/update',
            command: 'update_extension',
            args: extensionRef,
            map: result => ({
                isUpToDate: Boolean(result?.is_up_to_date),
                shortCommitHash: result?.short_commit_hash || 'unknown',
            }),
        },
        { path: '/api/extensions/delete', command: 'delete_extension', args: extensionRef, ok: true },
        {
            path: '/api/extensions/version',
            command: 'get_extension_version',
            args: extensionRef,
            map: result => ({
                currentBranchName: result?.current_branch_name ?? '',
                currentCommitHash: result?.current_commit_hash ?? '',
                isUpToDate: Boolean(result?.is_up_to_date),
                remoteUrl: result?.remote_url ?? '',
            }),
        },
        {
            path: '/api/extensions/move',
            command: 'move_extension',
            args: ({ body }) => ({
                extensionName: body?.extensionName || '',
                source: body?.source || 'local',
                destination: body?.destination || 'global',
            }),
            ok: true,
        },
        { path: '/api/extensions/branches', command: 'get_extension_branches', args: extensionRef },
        {
            path: '/api/extensions/switch',
            command: 'switch_extension_branch',
            args: ({ body }) => ({ ...extensionRef({ body }), branch: body?.branch || '' }),
            response: () => new Response(null, { status: 204 }),
        },
    ]);
}
