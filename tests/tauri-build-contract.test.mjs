import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { access, mkdir, mkdtemp, readdir, readFile, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';
import { IMPORTMAP_MARKER } from '../scripts/build/inject-importmap.mjs';
import { REQUIRED_RUNTIME_PATHS, stageFrontendDist } from '../scripts/stage-frontend-dist.mjs';
import { prepareTauriInvocation } from '../scripts/tauri-app.mjs';
import { injectDevScripts } from '../scripts/tauri-dev-server.mjs';
import { importWithRetry, resolveRetrySpecifier } from '../src/init.js';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

async function walkFiles(dir, prefix = '') {
    const files = [];
    for (const entry of await readdir(dir, { withFileTypes: true })) {
        const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
        if (entry.isDirectory()) {
            files.push(...await walkFiles(path.join(dir, entry.name), rel));
        } else if (entry.isFile()) {
            files.push(rel);
        }
    }
    return files;
}

test('pnpm Tauri wrapper builds clean frontend assets and stages frontendDist without tests or TS sources', async () => {
    const distDir = path.join(REPO_ROOT, 'src/dist');
    const stageDir = path.join(REPO_ROOT, 'dist-frontend');
    const staleBundle = path.join(distDir, 'lib.bundle.js');
    await mkdir(distDir, { recursive: true });
    await writeFile(staleBundle, 'stale bundle');

    const result = spawnSync(
        process.execPath,
        [path.join(REPO_ROOT, 'scripts/tauri-app.mjs'), '--prepare-frontend', '--help'],
        {
            cwd: REPO_ROOT,
            encoding: 'utf8',
            env: { ...process.env, TAURITAVERN_SKIP_WEB_BUILD: '0' },
        },
    );

    assert.equal(result.status, 0, result.stderr);
    await assert.rejects(access(staleBundle), (error) => error?.code === 'ENOENT');
    await assert.rejects(access(path.join(distDir, 'app-importmap.js')), (error) => error?.code === 'ENOENT');
    await access(path.join(distDir, 'lib.core.bundle.js'));
    await access(path.join(distDir, 'lib.optional.bundle.js'));
    await access(path.join(distDir, 'lib.react.bundle.js'));
    await access(path.join(distDir, 'app-importmap.json'));
    await access(path.join(distDir, 'app-bundled-manifest.json'));
    await access(path.join(distDir, 'workers/v8-regex-worker.bundle.js'));

    const importMap = JSON.parse(await readFile(path.join(distDir, 'app-importmap.json'), 'utf8'));
    const manifest = JSON.parse(await readFile(path.join(distDir, 'app-bundled-manifest.json'), 'utf8'));
    const publicEntries = manifest.bundledJs.filter(rel =>
        !rel.startsWith('tauri/') && !rel.startsWith('scripts/tauri/') && !rel.startsWith('scripts/tauritavern/'));
    for (const rel of new Set([...publicEntries, 'script.js', 'scripts/variables.js', 'scripts/st-context.js',
        'scripts/PromptManager.js', 'scripts/RossAscends-mods.js'])) {
        assert.equal(importMap.imports['/' + rel], '/dist/app/' + rel, rel);
        await access(path.join(stageDir, 'dist/app', rel));
    }
    // Private modules still needed by unbundled consumers are selected by the reference scan.
    for (const rel of ['tauri/main/bootstrap.js', 'tauri/main/interceptors.js', 'tauri/main/kernel/invokes/tauri-commands.js']) {
        assert.equal(importMap.imports['/' + rel], undefined, rel);
    }

    const workerBundle = await readFile(path.join(distDir, 'workers/v8-regex-worker.bundle.js'), 'utf8');
    assert.equal(/\bimport\s+/.test(workerBundle), false, 'v8-regex-worker.bundle.js must be self-contained');

    for (const runtimePath of REQUIRED_RUNTIME_PATHS) {
        await access(path.join(stageDir, runtimePath));
    }

    const stagedIndexHtml = await readFile(path.join(stageDir, 'index.html'), 'utf8');
    assert.ok(stagedIndexHtml.includes('<script type="importmap">'), 'staged index.html must embed static importmap');
    assert.equal(stagedIndexHtml.includes(IMPORTMAP_MARKER), false, 'staged index.html must not leave importmap marker');
    assert.equal(stagedIndexHtml.includes('app-importmap.js'), false, 'staged index.html must not reference app-importmap.js');

    const stagedFiles = await walkFiles(stageDir);
    const stagedSet = new Set(stagedFiles);
    for (const strippedPath of [
        'script.js',
        'tauri-main.js',
        'tt-ext-sw.js',
        'dev-sw-bootstrap.js',
        'lib-bundle-core.js',
        'lib-bundle-optional.js',
        'lib-bundle-editor.js',
        'lib-bundle-react.js',
        'editor-search-panel.js',
        'tauri/main/compat/android-speech-synthesis.js',
        'scripts/tauri/regex/v8-regex-worker.js',
        'style.css',
        'scripts/tauri/ui/tokens.css',
    ]) {
        assert.equal(stagedSet.has(strippedPath), false, `dist-frontend must not contain stripped file: ${strippedPath}`);
    }
    assert.equal(stagedSet.has('css/fontawesome.min.css'), true, 'dist-frontend must preserve css/fontawesome.min.css for fetchFa()');
    assert.equal(
        stagedFiles.some((file) => /\.(?:test|spec)\.(?:[cm]?js|tsx?)$/i.test(file)),
        false,
        'dist-frontend must not contain test files',
    );
    assert.equal(
        stagedFiles.some((file) => /\.(?:d\.ts|tsx?)$/i.test(file)),
        false,
        'dist-frontend must not contain TypeScript source or declaration files',
    );
    assert.equal(
        stagedFiles.includes('jsconfig.json'),
        false,
        'dist-frontend must not contain jsconfig.json',
    );
});

test('frontend build hook honors the explicit portable skip request and still refreshes staging', async () => {
    const stageDir = path.join(REPO_ROOT, 'dist-frontend');
    await rm(path.join(stageDir, 'index.html'), { force: true });

    const hookPath = path.join(REPO_ROOT, 'scripts/tauri-before-build.mjs');
    const env = { ...process.env, TAURITAVERN_SKIP_WEB_BUILD: '1' };
    delete env.TAURITAVERN_FRONTEND_STAGED;
    const result = spawnSync(process.execPath, [hookPath], {
        cwd: REPO_ROOT,
        env,
        encoding: 'utf8',
    });

    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /Skipping frontend bundle build by request\./);
    for (const runtimePath of REQUIRED_RUNTIME_PATHS) {
        await access(path.join(stageDir, runtimePath));
    }
});

test('frontend build hook reuses same-invocation staged dist without re-staging and fails fast on missing assets', async () => {
    const stageDir = path.join(REPO_ROOT, 'dist-frontend');
    const hookPath = path.join(REPO_ROOT, 'scripts/tauri-before-build.mjs');
    const sentinelPath = path.join(stageDir, '.test-same-invocation-sentinel');
    const indexPath = path.join(stageDir, 'index.html');
    const originalIndexHtml = await readFile(indexPath, 'utf8');

    await writeFile(sentinelPath, 'keep');
    try {
        // 1. Same-invocation handoff verifies staged assets without replacing dist-frontend.
        const reuseResult = spawnSync(process.execPath, [hookPath], {
            cwd: REPO_ROOT,
            env: {
                ...process.env,
                TAURITAVERN_SKIP_WEB_BUILD: '1',
                TAURITAVERN_FRONTEND_STAGED: '1',
            },
            encoding: 'utf8',
        });

        assert.equal(reuseResult.status, 0, reuseResult.stderr);
        await access(sentinelPath);

        // 2. If staged output is missing/corrupt, same-invocation handoff fails fast instead of re-staging.
        await rm(indexPath, { force: true });
        const brokenResult = spawnSync(process.execPath, [hookPath], {
            cwd: REPO_ROOT,
            env: {
                ...process.env,
                TAURITAVERN_SKIP_WEB_BUILD: '1',
                TAURITAVERN_FRONTEND_STAGED: '1',
            },
            encoding: 'utf8',
        });

        assert.notEqual(brokenResult.status, 0);
        assert.match(brokenResult.stderr, /missing required runtime asset: index\.html/i);
        await assert.rejects(access(indexPath), (error) => error?.code === 'ENOENT');
    } finally {
        await writeFile(indexPath, originalIndexHtml, 'utf8');
        await rm(sentinelPath, { force: true });
    }
});

test('tauri-app prepareTauriInvocation separates non-dev staged handoff from dev and direct invocations', () => {
    // 1. Non-dev --prepare-frontend runs the hook once with any inherited staged marker cleared,
    //    then sets TAURITAVERN_FRONTEND_STAGED=1 and TAURITAVERN_SKIP_WEB_BUILD=1 for Tauri CLI.
    const seenHookEnvs = [];
    const preparedBuild = prepareTauriInvocation(
        ['--prepare-frontend', 'build', '--no-bundle'],
        { PATH: process.env.PATH ?? '', TAURITAVERN_FRONTEND_STAGED: '1', TAURITAVERN_SKIP_WEB_BUILD: '0' },
        {
            runFrontendBuildHook: (hookEnv) => {
                seenHookEnvs.push({ ...hookEnv });
                return { status: 0 };
            },
        },
    );
    assert.equal(preparedBuild.exitStatus, 0);
    assert.deepEqual(preparedBuild.args, ['build', '--no-bundle']);
    assert.equal(seenHookEnvs.length, 1);
    assert.equal(seenHookEnvs[0].TAURITAVERN_FRONTEND_STAGED, undefined);
    assert.equal(preparedBuild.env.TAURITAVERN_FRONTEND_STAGED, '1');
    assert.equal(preparedBuild.env.TAURITAVERN_SKIP_WEB_BUILD, '1');

    // 2. Hook failure propagates status and does not mark frontend as staged.
    const failedBuild = prepareTauriInvocation(
        ['--prepare-frontend', 'build'],
        { PATH: process.env.PATH ?? '' },
        { runFrontendBuildHook: () => ({ status: 2 }) },
    );
    assert.equal(failedBuild.exitStatus, 2);
    assert.equal(failedBuild.env.TAURITAVERN_FRONTEND_STAGED, undefined);

    // 3. Dev commands never run the build hook and never set (and strip inherited) staged marker.
    for (const devArgs of [
        ['--prepare-frontend', 'dev'],
        ['--prepare-frontend', 'android', 'dev'],
        ['--prepare-frontend', 'ios', 'dev'],
        ['--prepare-frontend', 'ohos', 'dev'],
    ]) {
        let hookCalled = false;
        const preparedDev = prepareTauriInvocation(
            devArgs,
            { PATH: process.env.PATH ?? '', TAURITAVERN_FRONTEND_STAGED: '1' },
            {
                runFrontendBuildHook: () => {
                    hookCalled = true;
                    return { status: 0 };
                },
            },
        );
        assert.equal(hookCalled, false, `hook must not run for ${devArgs.join(' ')}`);
        assert.equal(preparedDev.exitStatus, 0);
        assert.equal(preparedDev.env.TAURITAVERN_FRONTEND_STAGED, undefined);
        assert.equal(preparedDev.env.TAURITAVERN_SKIP_WEB_BUILD, '1');
    }

    // 4. Direct/portable invocation without --prepare-frontend preserves external skip without staged marker.
    let directHookCalled = false;
    const directPortable = prepareTauriInvocation(
        ['build', '--no-bundle', '--features', 'portable'],
        { PATH: process.env.PATH ?? '', TAURITAVERN_SKIP_WEB_BUILD: '1' },
        {
            runFrontendBuildHook: () => {
                directHookCalled = true;
                return { status: 0 };
            },
        },
    );
    assert.equal(directHookCalled, false);
    assert.equal(directPortable.exitStatus, 0);
    assert.equal(directPortable.env.TAURITAVERN_SKIP_WEB_BUILD, '1');
    assert.equal(directPortable.env.TAURITAVERN_FRONTEND_STAGED, undefined);
});

test('stageFrontendDist rejects unsafe staging destinations', async () => {
    assert.throws(() => stageFrontendDist({ stageDir: REPO_ROOT }), /repository or filesystem root/i);
    assert.throws(() => stageFrontendDist({ stageDir: path.join(REPO_ROOT, 'src') }), /must not overlap/i);
    assert.throws(() => stageFrontendDist({ stageDir: path.join(REPO_ROOT, 'src/dist') }), /must not overlap/i);
    assert.throws(() => stageFrontendDist({ stageDir: path.join(REPO_ROOT, 'docs') }), /outside dist-frontend or nested OS temp dir/i);
    assert.throws(() => stageFrontendDist({ stageDir: os.tmpdir() }), /outside dist-frontend or nested OS temp dir/i);

    const unrelatedTmp = await mkdtemp(path.join(os.tmpdir(), 'tt-unrelated-stage-'));
    try {
        await writeFile(path.join(unrelatedTmp, 'keep.txt'), 'important');
        // A workspace-local TMP is rejected by the repository guard before marker validation.
        const relative = path.relative(REPO_ROOT, unrelatedTmp);
        const inRepo = !path.isAbsolute(relative) && !relative.startsWith('..' + path.sep);
        assert.throws(() => stageFrontendDist({ stageDir: unrelatedTmp }),
            inRepo ? /outside dist-frontend or nested OS temp dir/i : /without staging marker/i);
        assert.equal(await readFile(path.join(unrelatedTmp, 'keep.txt'), 'utf8'), 'important');
    } finally {
        await rm(unrelatedTmp, { recursive: true, force: true });
    }
});

test('tauri-dev-server injectDevScripts places static importmap strictly before dev-sw-bootstrap and dev reload', async () => {
    const rawIndexHtml = await readFile(path.join(REPO_ROOT, 'src/index.html'), 'utf8');
    const rawImportMapJson = await readFile(path.join(REPO_ROOT, 'src/dist/app-importmap.json'), 'utf8');
    const devOrigin = 'http://localhost:1430';

    const transformed = injectDevScripts(rawIndexHtml, {
        importMapJson: rawImportMapJson,
        devOrigin,
    });

    assert.equal(transformed.includes(IMPORTMAP_MARKER), false, 'transformed HTML must not leave importmap marker');

    const baseIndex = transformed.indexOf('<base href="/">');
    const importMapMatch = /<script\s+type="importmap">([\s\S]*?)<\/script>/i.exec(transformed);
    assert.ok(importMapMatch && importMapMatch.index !== undefined, 'transformed HTML must include static <script type="importmap">');
    assert.deepEqual(
        JSON.parse(importMapMatch[1]),
        JSON.parse(rawImportMapJson),
        'injected importmap JSON must match src/dist/app-importmap.json',
    );

    const importMapStart = importMapMatch.index;
    const importMapCloseEnd = importMapStart + importMapMatch[0].length;
    const devBootstrapTag = `<script src="/dev-sw-bootstrap.js" data-dev-server-origin="${devOrigin}"></script>`;
    const devReloadTag = '<script type="module" src="/__tauritavern_dev_reload.js"></script>';
    const oledBootTag = '<script src="scripts/tauri/startup/oled-boot.js"></script>';
    const initTag = '<script type="module" src="init.js"></script>';
    const headCloseIndex = transformed.indexOf('</head>');

    const devBootstrapIndex = transformed.indexOf(devBootstrapTag);
    const devReloadIndex = transformed.indexOf(devReloadTag);
    const oledBootIndex = transformed.indexOf(oledBootTag);
    const initIndex = transformed.indexOf(initTag);

    assert.ok(baseIndex !== -1, 'missing <base href="/">');
    assert.ok(devBootstrapIndex !== -1, 'missing dev-sw-bootstrap.js script tag');
    assert.ok(devReloadIndex !== -1, 'missing __tauritavern_dev_reload.js script tag');
    assert.ok(oledBootIndex !== -1, 'missing oled-boot.js script tag');
    assert.ok(initIndex !== -1, 'missing init.js script tag');
    assert.ok(headCloseIndex !== -1, 'missing </head>');

    assert.ok(baseIndex < importMapStart, '<base href="/"> must precede <script type="importmap">');
    assert.ok(
        importMapCloseEnd < devBootstrapIndex,
        '</script> of importmap must strictly precede dev-sw-bootstrap.js',
    );
    assert.ok(
        devBootstrapIndex < devReloadIndex,
        'dev-sw-bootstrap.js must precede __tauritavern_dev_reload.js',
    );
    assert.ok(
        devReloadIndex < oledBootIndex,
        '__tauritavern_dev_reload.js must precede oled-boot.js',
    );
    assert.ok(oledBootIndex < headCloseIndex, 'dev runtime and oled-boot scripts must remain inside <head>');
    assert.ok(devReloadIndex < initIndex, '__tauritavern_dev_reload.js must precede init.js');

    // Every inline <script> block (no src attribute) except non-executable text/html templates
    // must be strictly the single <script type="importmap"> block (zero inline executable JS).
    const inlineNonTemplateScripts = [];
    for (const match of transformed.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)) {
        const attrs = match[1] ?? '';
        const hasSrc = /\bsrc\s*=/i.test(attrs);
        if (hasSrc) continue;
        const typeMatch = /\btype\s*=\s*["']([^"']+)["']/i.exec(attrs);
        const scriptType = typeMatch ? typeMatch[1].toLowerCase() : '';
        if (scriptType === 'text/html') continue;
        inlineNonTemplateScripts.push({ attrs: attrs.trim(), scriptType });
    }

    assert.equal(
        inlineNonTemplateScripts.length,
        1,
        `expected strictly 1 non-template inline <script> (importmap), found ${inlineNonTemplateScripts.length}: ${JSON.stringify(inlineNonTemplateScripts)}`,
    );
    assert.equal(inlineNonTemplateScripts[0].scriptType, 'importmap');
});

test('init.js importWithRetry falls back to static importmap when import.meta.resolve is unavailable', async () => {
    const rawImportMapJson = await readFile(path.join(REPO_ROOT, 'src/dist/app-importmap.json'), 'utf8');
    const parsedImportMap = JSON.parse(rawImportMapJson);

    let queryCount = 0;
    const mockDocument = {
        baseURI: 'tauri://localhost/',
        querySelector(selector) {
            if (selector === 'script[type="importmap"]') {
                queryCount += 1;
                return { textContent: rawImportMapJson };
            }
            return null;
        },
    };

    const fixedTimestamp = 1700000000000;
    const expectedLibTarget = parsedImportMap.imports['/lib.js'] ?? './lib.js';
    const cases = [
        {
            specifier: './script.js',
            expectedRetryPrefix: '/dist/app/script.js?tt_retry=1&t=',
            forbiddenRetryPrefix: '/script.js?tt_retry=1',
        },
        {
            specifier: './tauri-main.js',
            expectedRetryPrefix: '/dist/app/tauri-main.js?tt_retry=1&t=',
            forbiddenRetryPrefix: '/tauri-main.js?tt_retry=1',
        },
        {
            specifier: './lib.js',
            expectedRetryPrefix: `${expectedLibTarget}?tt_retry=1&t=`,
            forbiddenRetryPrefix: parsedImportMap.imports['/lib.js'] ? null : '/dist/app/lib.js',
        },
        {
            specifier: './lib/structured-clone/monkey-patch.js',
            expectedRetryPrefix: './lib/structured-clone/monkey-patch.js?tt_retry=1&t=',
            forbiddenRetryPrefix: '/dist/app/',
        },
        {
            specifier: './scripts/tauri/startup/startup-status-overlay.js',
            expectedRetryPrefix: '/dist/app/scripts/tauri/startup/startup-status-overlay.js?tt_retry=1&t=',
            forbiddenRetryPrefix: '/scripts/tauri/startup/startup-status-overlay.js?tt_retry=1',
        },
    ];

    for (const { specifier, expectedRetryPrefix, forbiddenRetryPrefix } of cases) {
        const requested = [];
        const result = await importWithRetry(specifier, 2, 0, {
            metaResolve: undefined,
            document: mockDocument,
            location: { href: 'tauri://localhost/' },
            now: () => fixedTimestamp,
            warn: () => {},
            importer: async (target) => {
                requested.push(target);
                if (requested.length === 1) {
                    throw new TypeError(`Transient WebView load failure for ${target}`);
                }
                return { loaded: target };
            },
        });

        assert.deepEqual(requested, [
            specifier,
            `${expectedRetryPrefix}${fixedTimestamp}`,
        ]);
        assert.equal(result.loaded, `${expectedRetryPrefix}${fixedTimestamp}`);
        if (forbiddenRetryPrefix) {
            assert.equal(
                requested[1].startsWith(forbiddenRetryPrefix),
                false,
                `retry specifier for ${specifier} must not start with ${forbiddenRetryPrefix} (got ${requested[1]})`,
            );
        }
    }

    assert.equal(queryCount, 1, 'static importmap should be queried and parsed once per document');

    // Also verify fallback when import.meta.resolve throws, trailing-slash prefix precedence,
    // and `&` separator when a resolved target already contains query parameters.
    const prefixDoc = {
        baseURI: 'http://tauri.localhost/',
        querySelector(selector) {
            if (selector !== 'script[type="importmap"]') return null;
            return {
                textContent: JSON.stringify({
                    imports: {
                        '/scripts/': '/dist/app/scripts/',
                        '/scripts/tauri/': '/dist/app/tauri-specific/',
                        '/scripts/tauri/exact.js': '/dist/app/exact.js?v=2',
                    },
                }),
            };
        },
    };

    const throwingMetaResolve = () => {
        throw new TypeError('import.meta.resolve failed');
    };

    assert.equal(
        resolveRetrySpecifier('./scripts/utils.js', 1, {
            metaResolve: throwingMetaResolve,
            document: prefixDoc,
            now: () => fixedTimestamp,
        }),
        `/dist/app/scripts/utils.js?tt_retry=1&t=${fixedTimestamp}`,
    );
    assert.equal(
        resolveRetrySpecifier('./scripts/tauri/helper.js', 2, {
            metaResolve: undefined,
            document: prefixDoc,
            now: () => fixedTimestamp,
        }),
        `/dist/app/tauri-specific/helper.js?tt_retry=2&t=${fixedTimestamp}`,
    );
    assert.equal(
        resolveRetrySpecifier('./scripts/tauri/exact.js', 1, {
            metaResolve: undefined,
            document: prefixDoc,
            now: () => fixedTimestamp,
        }),
        `/dist/app/exact.js?v=2&tt_retry=1&t=${fixedTimestamp}`,
    );
});
