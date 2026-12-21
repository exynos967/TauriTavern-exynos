import { statSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

/** The frontend directory the test hosts serve. */
export const frontendRoot = fileURLToPath(new URL('../../src/', import.meta.url));

export const CONTENT_TYPES = {
    '.css': 'text/css', '.html': 'text/html', '.ico': 'image/x-icon', '.js': 'text/javascript', '.mjs': 'text/javascript',
    '.json': 'application/json', '.png': 'image/png', '.svg': 'image/svg+xml', '.webp': 'image/webp',
    '.woff': 'font/woff', '.woff2': 'font/woff2', '.ttf': 'font/ttf',
};

export function frontendFile(pathname) {
    const normalized = decodeURIComponent(pathname).replace(/^\/+/, '');
    const file = path.resolve(frontendRoot, normalized);
    const rel = path.relative(frontendRoot, file);
    if (rel.startsWith('..') || path.isAbsolute(rel)) return null;
    return statSync(file, { throwIfNoEntry: false })?.isFile() ? file : null;
}

async function respond(pathname) {
    if (pathname === '/__test/frontend.html') {
        return { type: 'text/html', body: await readFile(path.join(frontendRoot, 'index.html'), 'utf8') };
    }
    const file = frontendFile(pathname);
    return file && { type: CONTENT_TYPES[path.extname(file)] ?? 'application/octet-stream', body: await readFile(file) };
}

export function pluginTestFrontend() {
    const serve = async (request, response, next) => {
        try {
            const resource = await respond(new URL(request.url, 'http://localhost').pathname);
            if (!resource) return next();
            response.setHeader('content-type', resource.type);
            // A browser context serves one test file within one run, so src/ never changes under a cached response.
            response.setHeader('cache-control', 'max-age=3600');
            response.end(resource.body);
        } catch (error) {
            next(error);
        }
    };
    return {
        name: 'tauritavern:test-frontend',
        setup(api) {
            api.modifyRsbuildConfig(config => {
                config.server ??= {};
                config.server.setup = [config.server.setup ?? [], ({ server }) => { server.middlewares.use(serve); }].flat();
            });
        },
    };
}
