import { readRequestBody } from './http-utils.js';
import { createAbortError } from './kernel/abort-error.js';

export function createRouteRegistry() {
    const routes = new Map();
    const prefixes = [];
    const groups = [];

    function register(method, path, handler, { body = 'json' } = {}) {
        const route = { method, handler, body };
        if (path.endsWith('*')) prefixes.push({ ...route, prefix: path.slice(0, -1) });
        else routes.set(method + ' ' + path, route);
    }

    function resolve(method, path) {
        return routes.get(method + ' ' + path) ?? routes.get('* ' + path)
            ?? prefixes.find(r => (r.method === '*' || r.method === method) && path.startsWith(r.prefix));
    }

    function groupFor(method, path) {
        return groups.find(group => group.matches(method, path));
    }

    const router = {
        get: (...args) => register('GET', ...args),
        post: (...args) => register('POST', ...args),
        all: (...args) => register('*', ...args),
        lazy(matches, install) {
            let pending;
            groups.push({
                matches,
                load() {
                    return pending ??= Promise.resolve().then(() => install(router)).catch(error => {
                        pending = null;
                        throw error;
                    });
                },
            });
        },
        canHandle(method, path) {
            return path.startsWith('/api/') || Boolean(resolve(method, path) || groupFor(method, path));
        },
        async handle(request) {
            const { method, path, input, init = {} } = request;
            let route = resolve(method, path);
            if (!route) {
                await groupFor(method, path)?.load();
                route = resolve(method, path);
            }
            // Resolve first: an unsupported endpoint never consumes a body or reaches the asset protocol.
            if (!route) return null;
            if (init.signal?.aborted) throw createAbortError();
            const body = await readRequestBody(input, init, route.body);
            if (init.signal?.aborted) throw createAbortError();
            return route.handler({ ...request, body, wildcard: route.prefix ? path.slice(route.prefix.length) : '' });
        },
    };
    return router;
}
