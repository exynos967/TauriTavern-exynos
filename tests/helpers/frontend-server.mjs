import { createHash } from 'node:crypto';
import { existsSync, readFileSync, statSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { IMPORTMAP_MARKER } from '../../scripts/build/inject-importmap.mjs';
import { stageFrontendDist } from '../../scripts/stage-frontend-dist.mjs';
import { defaultSettings, defaultTheme, frontendRoot, systemExtensions } from './frontend-content.mjs';

const repoRoot = path.resolve(fileURLToPath(new URL('../..', import.meta.url)));
const distFrontendRoot = path.join(repoRoot, 'dist-frontend');
const tauriConfigPath = path.join(repoRoot, 'src-tauri/crates/tauritavern/tauri.conf.json');
const mockHostRoot = path.resolve(fileURLToPath(new URL('./mock-tauri-host/', import.meta.url)));
const prodSmokeBootPath = fileURLToPath(new URL('./prod-smoke-boot.js', import.meta.url));
const MOCK_HOST = '/__test/mock-host/';
const MOCK_HOST_KERNEL = '/__test/mock-host-kernel/';
const MOCK_HOST_KERNEL_FILES = new Set(['persona-projection.js', 'byte-protocol.js']);
const PROD_SMOKE_BOOT = '/__test/prod-smoke-boot.js';
const USER_DATA_FALLBACK = /^\/(?:thumbnail$|backgrounds\/|css\/user\.css$)/;
const EMPTY_PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=', 'base64');

export const CONTENT_TYPES = {
    '.css': 'text/css', '.html': 'text/html', '.js': 'text/javascript', '.mjs': 'text/javascript', '.json': 'application/json',
    '.png': 'image/png', '.svg': 'image/svg+xml', '.webp': 'image/webp', '.woff': 'font/woff', '.woff2': 'font/woff2', '.ttf': 'font/ttf',
};

export function mockHostFile(pathname) {
    if (!pathname.startsWith(MOCK_HOST)) return null;
    const relative = decodeURIComponent(pathname.slice(MOCK_HOST.length));
    const resolved = path.resolve(mockHostRoot, relative);
    if (!resolved.startsWith(`${mockHostRoot}${path.sep}`)) return null;
    return statSync(resolved, { throwIfNoEntry: false })?.isFile() ? resolved : null;
}

export function frontendFile(pathname) {
    const mockFile = mockHostFile(pathname);
    if (mockFile) return mockFile;
    const file = path.join(frontendRoot, decodeURIComponent(pathname));
    return statSync(file, { throwIfNoEntry: false })?.isFile() ? file : null;
}

function stagedFrontendFile(pathname) {
    const relative = decodeURIComponent(pathname).replace(/^\/+/, '');
    const resolved = path.resolve(distFrontendRoot, relative);
    if (resolved !== distFrontendRoot && !resolved.startsWith(`${distFrontendRoot}${path.sep}`)) return null;
    return statSync(resolved, { throwIfNoEntry: false })?.isFile() ? resolved : null;
}

function ensureStagedDistReady() {
    const srcImportMapPath = path.join(frontendRoot, 'dist/app-importmap.json');
    const stagedIndexPath = path.join(distFrontendRoot, 'index.html');
    const stagedImportMapPath = path.join(distFrontendRoot, 'dist/app-importmap.json');
    if (!existsSync(stagedIndexPath) || !existsSync(stagedImportMapPath)) {
        stageFrontendDist();
        return;
    }
    if (existsSync(srcImportMapPath)) {
        const srcContent = readFileSync(srcImportMapPath, 'utf8');
        const stagedContent = readFileSync(stagedImportMapPath, 'utf8');
        if (srcContent !== stagedContent) {
            stageFrontendDist();
        }
    }
}

function buildStrictProdCsp(indexHtml) {
    const match = indexHtml.match(/<script\s+type="importmap">([\s\S]*?)<\/script>/i);
    if (!match) {
        throw new Error('Staged dist-frontend/index.html is missing static <script type="importmap">');
    }
    const importMapHash = createHash('sha256').update(match[1], 'utf8').digest('base64');
    const tauriConfig = JSON.parse(readFileSync(tauriConfigPath, 'utf8'));
    const baseCsp = tauriConfig?.app?.security?.csp;
    if (typeof baseCsp !== 'string' || !baseCsp.includes('script-src ')) {
        throw new Error(`Invalid CSP configuration in ${tauriConfigPath}`);
    }
    const disabledModification = tauriConfig?.app?.security?.dangerousDisableAssetCspModification;
    const scriptSrcDisabled = disabledModification === true
        || (Array.isArray(disabledModification) && disabledModification.includes('script-src'));
    const csp = scriptSrcDisabled
        ? baseCsp
        : baseCsp.replace('script-src ', `script-src 'sha256-${importMapHash}' `);
    return { csp, importMapHash };
}

let distFrontendServerPromise = null;

function getDistFrontendServerInfo() {
    if (distFrontendServerPromise) return distFrontendServerPromise;
    distFrontendServerPromise = (async () => {
        ensureStagedDistReady();
        const server = createServer(async (request, response) => {
            try {
                const url = new URL(request.url ?? '/', 'http://127.0.0.1');
                const { pathname, searchParams } = url;
                response.setHeader('access-control-allow-origin', '*');
                response.setHeader('access-control-expose-headers', 'content-security-policy');
                response.setHeader('cache-control', 'no-store');

                if (pathname === '/' || pathname === '/index.html') {
                    const rawHtml = await readFile(path.join(distFrontendRoot, 'index.html'), 'utf8');
                    const { csp } = buildStrictProdCsp(rawHtml);
                    let html = rawHtml;
                    if (searchParams.get('smoke') === '1') {
                        // Insert after the static importmap so module resolution honors it before any dynamic import().
                        const importMapMatch = html.match(/<script\s+type="importmap">[\s\S]*?<\/script>/i);
                        if (!importMapMatch || importMapMatch.index === undefined) {
                            throw new Error('Staged index.html missing static <script type="importmap">');
                        }
                        const insertAt = importMapMatch.index + importMapMatch[0].length;
                        html = `${html.slice(0, insertAt)}\n    <script src="${PROD_SMOKE_BOOT}"></script>${html.slice(insertAt)}`;
                    }
                    response.writeHead(200, {
                        'content-type': 'text/html; charset=utf-8',
                        'content-security-policy': csp,
                    });
                    response.end(html);
                    return;
                }

                if (pathname === PROD_SMOKE_BOOT) {
                    response.writeHead(200, { 'content-type': 'text/javascript; charset=utf-8' });
                    response.end(await readFile(prodSmokeBootPath));
                    return;
                }

                if (pathname.startsWith(MOCK_HOST_KERNEL)) {
                    const name = pathname.slice(MOCK_HOST_KERNEL.length);
                    if (MOCK_HOST_KERNEL_FILES.has(name)) {
                        const kernelFile = path.join(frontendRoot, 'tauri/main/kernel', name);
                        response.writeHead(200, { 'content-type': 'text/javascript; charset=utf-8' });
                        response.end(await readFile(kernelFile));
                        return;
                    }
                }

                if (pathname === '/__test/frontend-content.json') {
                    response.writeHead(200, { 'content-type': 'application/json; charset=utf-8' });
                    response.end(JSON.stringify({ settings: defaultSettings, theme: defaultTheme, extensions: systemExtensions }));
                    return;
                }

                const mockFile = mockHostFile(pathname);
                if (mockFile) {
                    const type = CONTENT_TYPES[path.extname(mockFile)] ?? 'application/octet-stream';
                    if (mockFile.endsWith('.js') || mockFile.endsWith('.mjs')) {
                        const text = (await readFile(mockFile, 'utf8')).replace(
                            /(['"])\/tauri\/main\/kernel\/(persona-projection\.js|byte-protocol\.js)\1/g,
                            `$1${MOCK_HOST_KERNEL}$2$1`,
                        );
                        response.writeHead(200, { 'content-type': type });
                        response.end(text);
                    } else {
                        response.writeHead(200, { 'content-type': type });
                        response.end(await readFile(mockFile));
                    }
                    return;
                }

                const file = stagedFrontendFile(pathname);
                if (file) {
                    response.writeHead(200, { 'content-type': CONTENT_TYPES[path.extname(file)] ?? 'application/octet-stream' });
                    response.end(await readFile(file));
                    return;
                }

                if (USER_DATA_FALLBACK.test(pathname)) {
                    if (pathname.endsWith('.css')) {
                        response.writeHead(200, { 'content-type': 'text/css; charset=utf-8' });
                        response.end('');
                    } else {
                        response.writeHead(200, { 'content-type': 'image/png' });
                        response.end(EMPTY_PNG);
                    }
                    return;
                }

                response.writeHead(404, { 'content-type': 'text/plain; charset=utf-8' });
                response.end('Not Found');
            } catch (error) {
                response.writeHead(500, { 'content-type': 'text/plain; charset=utf-8' });
                response.end(error instanceof Error ? error.message : String(error));
            }
        });

        await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
        server.unref();
        const address = server.address();
        const origin = `http://127.0.0.1:${address.port}`;
        const indexHtml = await readFile(path.join(distFrontendRoot, 'index.html'), 'utf8');
        const { csp, importMapHash } = buildStrictProdCsp(indexHtml);
        return { origin, csp, importMapHash };
    })();
    return distFrontendServerPromise;
}

// Tests start the host themselves; held DOM-ready callbacks keep module evaluation free of chat or settings IO.
async function frontendPage() {
    const index = await readFile(path.join(frontendRoot, 'index.html'), 'utf8');
    const replace = (html, from, to) => {
        if (!html.includes(from)) throw new Error(`index.html no longer contains ${from}`);
        return html.replace(from, to);
    };
    const jquery = '<script src="lib/jquery-3.5.1.min.js"></script>';
    const withoutImportMap = replace(index, IMPORTMAP_MARKER, '');
    return replace(
        replace(withoutImportMap, '<script type="module" src="init.js"></script>', ''),
        jquery,
        `${jquery}\n<script>jQuery.holdReady(true);</script>`,
    );
}

async function respond(pathname) {
    if (pathname === '/__test/frontend.html') return { type: 'text/html', body: await frontendPage() };
    if (pathname === '/__test/frontend-content.json') {
        return { type: 'application/json', body: JSON.stringify({ settings: defaultSettings, theme: defaultTheme, extensions: systemExtensions }) };
    }
    if (pathname === '/__test/dist-frontend-info.json') {
        const info = await getDistFrontendServerInfo();
        return { type: 'application/json', body: JSON.stringify(info), noStore: true };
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
            response.setHeader('cache-control', resource.noStore ? 'no-store' : 'max-age=3600');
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
