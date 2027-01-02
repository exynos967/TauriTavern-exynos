import assert from 'node:assert/strict';
import { mkdir, mkdtemp, readdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import test from 'node:test';

import { collectReleaseAssets } from '../scripts/ci/collect-release-assets.mjs';

const ARTIFACTS = new Map([
    ['ohos-aarch64-hap', 'entry-default-unsigned.hap'],
    ['android-arm-apk', 'app-armeabi-v7a-release.apk'],
    ['android-arm64-apk', 'app-arm64-v8a-release.apk'],
    ['darwin-aarch64-app', 'LumenTavern.app/Contents/MacOS/LumenTavern'],
    ['darwin-aarch64-dmg', 'LumenTavern_aarch64.dmg'],
    ['darwin-x64-app', 'LumenTavern.app/Contents/MacOS/LumenTavern'],
    ['darwin-x64-dmg', 'LumenTavern_x64.dmg'],
    ['debug-darwin-aarch64-app', 'LumenTavern.app/Contents/MacOS/LumenTavern'],
    ['debug-darwin-aarch64-dmg', 'LumenTavern_aarch64.dmg'],
    ['debug-darwin-x64-app', 'LumenTavern.app/Contents/MacOS/LumenTavern'],
    ['debug-darwin-x64-dmg', 'LumenTavern_x64.dmg'],
    ['debug-windows-x64-nsis', 'LumenTavern_2.5.1_x64-setup.exe'],
    ['ios-arm64-ipa', 'LumenTavern.ipa'],
    ['linux-aarch64-rpm', 'LumenTavern-2.5.1-1.aarch64.rpm'],
    ['linux-amd64-appimage', 'LumenTavern_2.5.1_amd64.AppImage'],
    ['linux-amd64-deb', 'LumenTavern_2.5.1_amd64.deb'],
    ['linux-arm64-deb', 'LumenTavern_2.5.1_arm64.deb'],
    ['linux-arm64-portable', 'LumenTavern-linux-arm64-portable'],
    ['linux-x64-portable', 'LumenTavern-linux-x64-portable'],
    ['linux-x86_64-rpm', 'LumenTavern-2.5.1-1.x86_64.rpm'],
    ['web', 'web.zip'],
    ['windows-x64-msi', 'LumenTavern_2.5.1_x64_en-US.msi'],
    ['windows-x64-nsis', 'LumenTavern_2.5.1_x64-setup.exe'],
    ['windows-x64-portable', 'LumenTavern-windows-x64-portable.exe'],
]);

const DEBUG_ARTIFACT_SUFFIXES = [
    'debug-darwin-aarch64-app',
    'debug-darwin-aarch64-dmg',
    'debug-darwin-x64-app',
    'debug-darwin-x64-dmg',
    'debug-windows-x64-nsis',
];

const EXPECTED_STANDARD_RELEASE_ASSETS = [
    'LumenTavern-2.5.1-ohos-arm64-v8a.hap',
    'LumenTavern-2.5.1-android-arm64-v8a.apk',
    'LumenTavern-2.5.1-android-armeabi-v7a.apk',
    'LumenTavern-2.5.1-ios-arm64.ipa',
    'LumenTavern-2.5.1-linux-arm64-portable',
    'LumenTavern-2.5.1-linux-arm64.deb',
    'LumenTavern-2.5.1-linux-arm64.rpm',
    'LumenTavern-2.5.1-linux-x64-portable',
    'LumenTavern-2.5.1-linux-x64.AppImage',
    'LumenTavern-2.5.1-linux-x64.deb',
    'LumenTavern-2.5.1-linux-x64.rpm',
    'LumenTavern-2.5.1-macos-arm64.dmg',
    'LumenTavern-2.5.1-macos-x64.dmg',
    'LumenTavern-2.5.1-web.zip',
    'LumenTavern-2.5.1-windows-x64-portable.exe',
    'LumenTavern-2.5.1-windows-x64-setup.exe',
    'LumenTavern-2.5.1-windows-x64.msi',
].sort();

const EXPECTED_DEBUG_RELEASE_ASSETS = [
    ...EXPECTED_STANDARD_RELEASE_ASSETS,
    'LumenTavern-2.5.1-macos-arm64-DEBUG.dmg',
    'LumenTavern-2.5.1-macos-x64-DEBUG.dmg',
    'LumenTavern-2.5.1-windows-x64-setup-DEBUG.exe',
].sort();

async function createArtifacts(root, prefix, omittedSuffixes = []) {
    const omitted = new Set(Array.isArray(omittedSuffixes) ? omittedSuffixes : [omittedSuffixes]);
    for (const [suffix, relativeFile] of ARTIFACTS) {
        if (omitted.has(suffix)) {
            continue;
        }
        const file = join(root, `${prefix}${suffix}`, relativeFile);
        await mkdir(dirname(file), { recursive: true });
        await writeFile(file, suffix);
    }
}

test('collectReleaseAssets publishes the standard Stable naming contract without debug bundles', async (t) => {
    const root = await mkdtemp(join(tmpdir(), 'lumentavern-release-assets-'));
    t.after(() => rm(root, { recursive: true, force: true }));

    const inputDirectory = join(root, 'dist');
    const outputDirectory = join(root, 'release-assets');
    const artifactPrefix = 'LumenTavern-2.5.1-';
    await createArtifacts(inputDirectory, artifactPrefix, DEBUG_ARTIFACT_SUFFIXES);

    const assets = await collectReleaseAssets({
        inputDirectory,
        outputDirectory,
        artifactPrefix,
    });

    assert.deepEqual(assets.map((asset) => basename(asset)), EXPECTED_STANDARD_RELEASE_ASSETS);
    assert.deepEqual((await readdir(outputDirectory)).sort(), EXPECTED_STANDARD_RELEASE_ASSETS);
});

test('collectReleaseAssets publishes the complete naming contract with optional debug artifacts', async (t) => {
    const root = await mkdtemp(join(tmpdir(), 'lumentavern-release-assets-'));
    t.after(() => rm(root, { recursive: true, force: true }));

    const inputDirectory = join(root, 'dist');
    const outputDirectory = join(root, 'release-assets');
    const artifactPrefix = 'LumenTavern-2.5.1-';
    await createArtifacts(inputDirectory, artifactPrefix);

    const assets = await collectReleaseAssets({
        inputDirectory,
        outputDirectory,
        artifactPrefix,
        requireDebug: true,
    });

    assert.deepEqual(assets.map((asset) => basename(asset)), EXPECTED_DEBUG_RELEASE_ASSETS);
    assert.deepEqual((await readdir(outputDirectory)).sort(), EXPECTED_DEBUG_RELEASE_ASSETS);
});

test('collectReleaseAssets fails before publishing an incomplete release set', async (t) => {
    const root = await mkdtemp(join(tmpdir(), 'lumentavern-release-assets-'));
    t.after(() => rm(root, { recursive: true, force: true }));

    const inputDirectory = join(root, 'dist');
    const outputDirectory = join(root, 'release-assets');
    const artifactPrefix = 'LumenTavern-2.5.1-';
    await createArtifacts(inputDirectory, artifactPrefix, [
        'web',
        ...DEBUG_ARTIFACT_SUFFIXES,
    ]);

    await assert.rejects(
        collectReleaseAssets({
            inputDirectory,
            outputDirectory,
            artifactPrefix,
        }),
        { message: 'Missing workflow artifacts: LumenTavern-2.5.1-web' },
    );
    await assert.rejects(readdir(outputDirectory), { code: 'ENOENT' });
});

test('collectReleaseAssets requires every debug artifact when requireDebug is enabled', async (t) => {
    const root = await mkdtemp(join(tmpdir(), 'lumentavern-release-assets-'));
    t.after(() => rm(root, { recursive: true, force: true }));

    const inputDirectory = join(root, 'dist');
    const outputDirectory = join(root, 'release-assets');
    const artifactPrefix = 'LumenTavern-2.5.1-';
    await createArtifacts(inputDirectory, artifactPrefix, 'debug-windows-x64-nsis');

    await assert.rejects(
        collectReleaseAssets({ inputDirectory, outputDirectory, artifactPrefix, requireDebug: true }),
        /Missing workflow artifacts: LumenTavern-2\.5\.1-debug-windows-x64-nsis/,
    );
});
