import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { access, mkdir, mkdtemp, readdir, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';
import { REQUIRED_RUNTIME_PATHS, stageFrontendDist } from '../scripts/stage-frontend-dist.mjs';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

const NATIVE_SHELL_RUNTIME_ARTIFACTS = [
    'index.html',
    'favicon.ico',
    'tauri-bridge.js',
    'dist/lib.react.bundle.js',
    'scripts/tauri/ui/native-shell/dist/native-shell.bundle.js',
    'scripts/tauri/ui/native-shell/dist/native-shell.bundle.css',
    'tauri/main/api/agent-tools.js',
    'tauri/main/services/tavern-helper/sandbox-host-controller.js',
    'tauri/main/services/tavern-helper/scoped-script-runtime.js',
];

const RETIRED_LEGACY_RUNTIME_ARTIFACTS = [
    'dist/lib.core.bundle.js',
    'dist/lib.optional.bundle.js',
    'dist/app-importmap.js',
    'init.js',
];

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
    await access(path.join(distDir, 'lib.react.bundle.js'));

    for (const runtimePath of REQUIRED_RUNTIME_PATHS) {
        await access(path.join(stageDir, runtimePath));
    }

    for (const artifact of NATIVE_SHELL_RUNTIME_ARTIFACTS) {
        await access(path.join(stageDir, artifact));
    }

    const stagedFiles = await walkFiles(stageDir);
    for (const retired of RETIRED_LEGACY_RUNTIME_ARTIFACTS) {
        assert.equal(
            REQUIRED_RUNTIME_PATHS.includes(retired),
            false,
            `REQUIRED_RUNTIME_PATHS must not include retired legacy artifact: ${retired}`,
        );
        assert.equal(
            stagedFiles.includes(retired),
            false,
            `dist-frontend must not contain retired legacy artifact: ${retired}`,
        );
    }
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
    const result = spawnSync(process.execPath, [hookPath], {
        cwd: REPO_ROOT,
        env: { ...process.env, TAURITAVERN_SKIP_WEB_BUILD: '1' },
        encoding: 'utf8',
    });

    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /Skipping frontend bundle build by request\./);
    for (const runtimePath of REQUIRED_RUNTIME_PATHS) {
        await access(path.join(stageDir, runtimePath));
    }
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
        assert.throws(() => stageFrontendDist({ stageDir: unrelatedTmp }), /without staging marker/i);
    } finally {
        await rm(unrelatedTmp, { recursive: true, force: true });
    }
});
