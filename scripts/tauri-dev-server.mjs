import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { subscribe } from '@parcel/watcher';
import { rspack } from '@rspack/core';

import { createRspackConfigs } from '../rspack.config.js';
import { IMPORTMAP_MARKER, injectStaticImportMap } from './build/inject-importmap.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const frontendRoot = path.resolve(__dirname, '..', 'src');
const tauriConfigPath = path.resolve(__dirname, '..', 'src-tauri', 'crates', 'tauritavern', 'tauri.conf.json');
const devUrl = new URL(JSON.parse(fs.readFileSync(tauriConfigPath, 'utf8')).build.devUrl);
const port = Number(devUrl.port);
const reloadPath = '/__tauritavern_dev_reload';
const reloadScriptPath = '/__tauritavern_dev_reload.js';
const reloadHost = process.env.TAURI_DEV_HOST || 'localhost';
const reloadUrl = `http://${formatUrlHost(reloadHost)}:${port}${reloadPath}`;
const importMapJsonPath = path.join(frontendRoot, 'dist', 'app-importmap.json');
let rspackConfigs = [];
let bundleOutputRoots = [];
let server = null;

const reloadClientModuleBody = Buffer.from([
    `const source = new EventSource(${JSON.stringify(reloadUrl)});`,
    `source.addEventListener('reload', () => globalThis.location.reload());`,
    '',
].join('\n'), 'utf8');

const mimeTypes = new Map([
    ['.css', 'text/css; charset=utf-8'],
    ['.gif', 'image/gif'],
    ['.html', 'text/html; charset=utf-8'],
    ['.ico', 'image/x-icon'],
    ['.jpg', 'image/jpeg'],
    ['.jpeg', 'image/jpeg'],
    ['.js', 'text/javascript; charset=utf-8'],
    ['.json', 'application/json; charset=utf-8'],
    ['.map', 'application/json; charset=utf-8'],
    ['.mjs', 'text/javascript; charset=utf-8'],
    ['.mp3', 'audio/mpeg'],
    ['.mp4', 'video/mp4'],
    ['.ogg', 'audio/ogg'],
    ['.png', 'image/png'],
    ['.svg', 'image/svg+xml'],
    ['.ttf', 'font/ttf'],
    ['.txt', 'text/plain; charset=utf-8'],
    ['.wasm', 'application/wasm'],
    ['.wav', 'audio/wav'],
    ['.webm', 'video/webm'],
    ['.webp', 'image/webp'],
    ['.woff', 'font/woff'],
    ['.woff2', 'font/woff2'],
    ['.xml', 'application/xml; charset=utf-8'],
]);

const reloadClients = new Set();
const bundledFiles = new Set();
let reloadTimer;
let closeBundleWatcher;
let closeFrontendWatcher;
let shuttingDown = false;

function formatUrlHost(host) {
    return host.includes(':') && !host.startsWith('[') ? `[${host}]` : host;
}

function isInsideFrontendRoot(filePath) {
    const relative = path.relative(frontendRoot, filePath);
    return relative === '' || (!relative.startsWith('..') && !path.isAbsolute(relative));
}

function isInside(filePath, directory) {
    const relative = path.relative(directory, filePath);
    return relative === '' || (!relative.startsWith('..') && !path.isAbsolute(relative));
}

function isRspackOwned(filePath) {
    const resolved = path.resolve(filePath);
    return bundledFiles.has(resolved)
        || bundleOutputRoots.some(directory => isInside(resolved, directory));
}

function contentType(filePath) {
    return mimeTypes.get(path.extname(filePath).toLowerCase()) ?? 'application/octet-stream';
}

function isReloadEntryDocument(filePath) {
    const relativePath = path.relative(frontendRoot, filePath).split(path.sep).join('/');
    return relativePath === 'index.html';
}

async function resolveStaticFile(requestUrl) {
    let pathname;
    try {
        pathname = decodeURIComponent(new URL(requestUrl, `http://localhost:${port}`).pathname);
    } catch {
        return { status: 400, message: 'Bad Request' };
    }

    if (pathname === '/') {
        pathname = '/index.html';
    }

    let filePath = path.resolve(frontendRoot, `.${pathname}`);
    if (!isInsideFrontendRoot(filePath)) {
        return { status: 403, message: 'Forbidden' };
    }

    let stat;
    try {
        stat = await fs.promises.stat(filePath);
    } catch {
        return { status: 404, message: 'Not Found' };
    }

    if (stat.isDirectory()) {
        filePath = path.join(filePath, 'index.html');
        if (!isInsideFrontendRoot(filePath)) {
            return { status: 403, message: 'Forbidden' };
        }

        try {
            stat = await fs.promises.stat(filePath);
        } catch {
            return { status: 404, message: 'Not Found' };
        }
    }

    if (!stat.isFile()) {
        return { status: 404, message: 'Not Found' };
    }

    return { filePath };
}

function escapeHtmlAttribute(value) {
    return String(value)
        .replace(/&/g, '&amp;')
        .replace(/"/g, '&quot;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;');
}

/**
 * Injects the static `<script type="importmap">` at `<!-- TAURITAVERN_IMPORTMAP -->`,
 * then inserts dev-only runtime scripts strictly after its closing `</script>` tag
 * so `dev-sw-bootstrap.js` resolves dynamic imports through the import map.
 *
 * @param {string} html
 * @param {{ importMapJson: string | { imports: Record<string, string> }, devOrigin?: string }} options
 * @returns {string}
 */
export function injectDevScripts(html, { importMapJson, devOrigin = devUrl.origin } = {}) {
    if (typeof html !== 'string' || !html.includes(IMPORTMAP_MARKER)) {
        throw new Error(`injectDevScripts: HTML document is missing ${IMPORTMAP_MARKER} marker`);
    }
    if (typeof devOrigin !== 'string' || !devOrigin.trim()) {
        throw new Error('injectDevScripts: devOrigin must be a non-empty string');
    }

    const markerIndex = html.indexOf(IMPORTMAP_MARKER);
    const withImportMap = injectStaticImportMap(html, importMapJson);
    const importMapEndTag = '</script>';
    const closeIndex = withImportMap.indexOf(importMapEndTag, markerIndex);
    if (closeIndex === -1) {
        throw new Error('injectDevScripts: injected static <script type="importmap"> block is malformed');
    }

    const insertAt = closeIndex + importMapEndTag.length;
    const devRuntimeScripts = [
        `<script src="/dev-sw-bootstrap.js" data-dev-server-origin="${escapeHtmlAttribute(devOrigin)}"></script>`,
        `<script type="module" src="${reloadScriptPath}"></script>`,
    ].join('\n    ');

    return `${withImportMap.slice(0, insertAt)}\n    ${devRuntimeScripts}${withImportMap.slice(insertAt)}`;
}

function injectDevRuntime(filePath, data) {
    if (!isReloadEntryDocument(filePath)) {
        return data;
    }

    const importMapJson = fs.readFileSync(importMapJsonPath, 'utf8');
    return Buffer.from(
        injectDevScripts(data.toString('utf8'), {
            importMapJson,
            devOrigin: devUrl.origin,
        }),
        'utf8',
    );
}

function writeText(response, status, body) {
    response.writeHead(status, {
        'Cache-Control': 'no-store',
        'Content-Length': Buffer.byteLength(body),
        'Content-Type': 'text/plain; charset=utf-8',
    });
    response.end(body);
}

async function serveStatic(request, response) {
    const resolved = await resolveStaticFile(request.url ?? '/');
    if (!resolved.filePath) {
        writeText(response, resolved.status, resolved.message);
        return;
    }

    const raw = await fs.promises.readFile(resolved.filePath);
    const body = injectDevRuntime(resolved.filePath, raw);
    response.writeHead(200, {
        'Cache-Control': 'no-store',
        'Content-Length': body.byteLength,
        'Content-Type': contentType(resolved.filePath),
    });

    if (request.method === 'HEAD') {
        response.end();
    } else {
        response.end(body);
    }
}

function serveReloadStream(request, response) {
    if (request.method !== 'GET') {
        writeText(response, 405, 'Method Not Allowed');
        return;
    }

    response.writeHead(200, {
        'Access-Control-Allow-Origin': '*',
        'Cache-Control': 'no-store',
        'Connection': 'keep-alive',
        'Content-Type': 'text/event-stream',
    });
    response.write('retry: 500\n\n');
    reloadClients.add(response);

    const keepAlive = setInterval(() => {
        response.write(': keep-alive\n\n');
    }, 30000);

    request.on('close', () => {
        clearInterval(keepAlive);
        reloadClients.delete(response);
    });
}

function scheduleReload() {
    clearTimeout(reloadTimer);
    reloadTimer = setTimeout(() => {
        const payload = `event: reload\ndata: ${Date.now()}\n\n`;
        for (const client of reloadClients) {
            client.write(payload);
        }
    }, 80);
}

async function watchFrontend() {
    // The native Windows backend excludes last-access notifications.
    const watcher = await subscribe(frontendRoot, (error, events) => {
        if (error) {
            console.error(error);
            void shutdown(1);
            return;
        }
        if (events.some(event => !isRspackOwned(event.path))) {
            scheduleReload();
        }
    });

    return () => watcher.unsubscribe();
}

function rememberBundleDependencies(stats) {
    bundledFiles.clear();
    for (const child of stats.stats) {
        for (const file of child.compilation.fileDependencies) {
            bundledFiles.add(path.resolve(file));
        }
    }
}

function closeRspack(compiler, watcher) {
    return new Promise((resolve) => {
        watcher.close(() => compiler.close(resolve));
    });
}

async function startBundleWatch() {
    const compiler = rspack(rspackConfigs);
    let initialBuild = true;
    let watcher;

    const ready = new Promise((resolve, reject) => {
        watcher = compiler.watch({}, (error, stats) => {
            if (error) {
                if (initialBuild) {
                    reject(error);
                } else {
                    console.error(error);
                    void shutdown(1);
                }
                return;
            }

            const report = stats.toString({
                colors: Boolean(process.stdout.isTTY),
                preset: 'errors-warnings',
            });
            if (report) {
                console.log(report);
            }

            if (stats.hasErrors()) {
                if (initialBuild) {
                    reject(new Error('Initial frontend bundle build failed.'));
                }
                return;
            }

            rememberBundleDependencies(stats);
            if (initialBuild) {
                initialBuild = false;
                resolve();
            } else {
                scheduleReload();
            }
        });
    });

    try {
        await ready;
    } catch (error) {
        await closeRspack(compiler, watcher);
        throw error;
    }

    return () => closeRspack(compiler, watcher);
}

function createDevServer() {
    const httpServer = http.createServer((request, response) => {
        const pathname = new URL(request.url ?? '/', `http://localhost:${port}`).pathname;
        if (pathname === reloadPath) {
            serveReloadStream(request, response);
            return;
        }

        if (pathname === reloadScriptPath) {
            if (request.method !== 'GET' && request.method !== 'HEAD') {
                writeText(response, 405, 'Method Not Allowed');
                return;
            }
            response.writeHead(200, {
                'Cache-Control': 'no-store',
                'Content-Length': reloadClientModuleBody.byteLength,
                'Content-Type': 'text/javascript; charset=utf-8',
            });
            if (request.method === 'HEAD') {
                response.end();
            } else {
                response.end(reloadClientModuleBody);
            }
            return;
        }

        if (request.method !== 'GET' && request.method !== 'HEAD') {
            writeText(response, 405, 'Method Not Allowed');
            return;
        }

        serveStatic(request, response).catch((error) => {
            console.error(error);
            writeText(response, 500, 'Internal Server Error');
        });
    });

    httpServer.on('error', (error) => {
        console.error(error);
        void shutdown(1);
    });

    return httpServer;
}

async function shutdown(exitCode = 0) {
    if (shuttingDown) {
        return;
    }
    shuttingDown = true;

    await closeFrontendWatcher?.();
    clearTimeout(reloadTimer);
    for (const client of reloadClients) {
        client.end();
    }
    reloadClients.clear();
    if (server) {
        await new Promise(resolve => server.close(resolve));
    }
    await closeBundleWatcher?.();
    process.exit(exitCode);
}

async function main() {
    rspackConfigs = createRspackConfigs('development');
    bundleOutputRoots = rspackConfigs.map(config => config.output.path);
    server = createDevServer();

    closeBundleWatcher = await startBundleWatch();
    try {
        closeFrontendWatcher = await watchFrontend();
    } catch (error) {
        await closeBundleWatcher();
        throw error;
    }
    server.listen(port, () => {
        console.log(`TauriTavern frontend dev server listening on ${devUrl.origin}`);
        console.log(`TauriTavern reload endpoint advertised as ${reloadUrl}`);
    });
}

const isDirectExecution = Boolean(
    process.argv[1]
    && (() => {
        try {
            return fs.realpathSync(process.argv[1]) === fs.realpathSync(__filename);
        } catch {
            return path.resolve(process.argv[1]) === __filename;
        }
    })(),
);

if (isDirectExecution) {
    process.on('SIGINT', () => void shutdown());
    process.on('SIGTERM', () => void shutdown());

    main().catch((error) => {
        console.error(error);
        process.exitCode = 1;
    });
}
