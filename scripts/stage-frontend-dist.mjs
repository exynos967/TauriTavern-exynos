#!/usr/bin/env node

import {
    copyFileSync,
    existsSync,
    lstatSync,
    mkdirSync,
    readdirSync,
    readFileSync,
    realpathSync,
    renameSync,
    rmSync,
    statSync,
    writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { IMPORTMAP_MARKER, injectStaticImportMap } from "./build/inject-importmap.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const SRC_DIR = path.join(REPO_ROOT, "src");
const STAGE_DIR = path.join(REPO_ROOT, "dist-frontend");

const EXCLUDED_DIR_NAMES = new Set(["__tests__"]);
const TEST_FILE_PATTERN = /\.(?:test|spec)\.(?:[cm]?js|tsx?)$/i;
const SOURCE_ONLY_EXT_PATTERN = /\.(?:d\.ts|tsx?)$/i;
const EXCLUDED_EXACT_RELATIVE_PATHS = new Set([
    "jsconfig.json",
    "dist/app-importmap.js",
    // Dev-server-only Service Worker bridge (production uses native tt-ext:// protocol).
    "tt-ext-sw.js",
    "dev-sw-bootstrap.js",
    // Rspack entrypoints bundled into dist/lib.*.bundle.js.
    "lib-bundle-core.js",
    "lib-bundle-optional.js",
    "lib-bundle-editor.js",
    "lib-bundle-react.js",
    "editor-search-panel.js",
    // Embedded directly into Rust via include_str! from src/.
    "tauri/main/compat/android-speech-synthesis.js",
    // Bundled as self-contained dist/workers/v8-regex-worker.bundle.js.
    "scripts/tauri/regex/v8-regex-worker.js",
]);
// Fetched directly at runtime by fetchFa() in src/scripts/utils.js.
const PRESERVED_BUNDLED_CSS_PATHS = new Set([
    "css/fontawesome.min.css",
]);

export const REQUIRED_RUNTIME_PATHS = [
    "index.html",
    "init.js",
    "lib.js",
    "dist/app-importmap.json",
    "dist/app-bundled-manifest.json",
    "dist/app-styles.bundle.css",
    "dist/fonts-icons.bundle.css",
    "dist/lib.core.bundle.js",
    "dist/lib.optional.bundle.js",
    "dist/lib.editor.bundle.js",
    "dist/lib.react.bundle.js",
    "dist/workers/v8-regex-worker.bundle.js",
    "dist/app/shared-core.js",
    "dist/app/app-main-core.js",
    "dist/app/tauri-main-core.js",
    "scripts/tauri/startup/oled-boot.js",
    "css/oled-boot.css",
    "css/fontawesome.min.css",
    "scripts/tauri/setting/dist/script-manager.bundle.js",
    "scripts/tauri/setting/dist/script-action-bar.bundle.js",
];

function isExcludedWebfont(relativePosixPath) {
    if (!relativePosixPath.startsWith("webfonts/")) {
        return false;
    }
    if (relativePosixPath.endsWith(".woff")) {
        return true;
    }
    // Mirror `.taurignore`: skip legacy top-level `.ttf` fonts while preserving `.woff2`.
    return /^webfonts\/[^/]+\.ttf$/i.test(relativePosixPath);
}

export function shouldExcludeFrontendPath(relativePosixPath, extraExcludedPaths = null) {
    if (EXCLUDED_EXACT_RELATIVE_PATHS.has(relativePosixPath)) {
        return true;
    }
    if (extraExcludedPaths?.has(relativePosixPath)) {
        return true;
    }
    if (TEST_FILE_PATTERN.test(relativePosixPath)) {
        return true;
    }
    if (SOURCE_ONLY_EXT_PATTERN.test(relativePosixPath)) {
        return true;
    }
    if (isExcludedWebfont(relativePosixPath)) {
        return true;
    }
    return false;
}

function loadBuildMetadata(resolvedSrc) {
    const manifestPath = path.join(resolvedSrc, "dist", "app-bundled-manifest.json");
    const importMapPath = path.join(resolvedSrc, "dist", "app-importmap.json");
    if (!existsSync(manifestPath)) {
        throw new Error(`Missing build manifest (${manifestPath}). Run \`pnpm run web:build\` first.`);
    }
    if (!existsSync(importMapPath)) {
        throw new Error(`Missing import map JSON (${importMapPath}). Run \`pnpm run web:build\` first.`);
    }

    const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
    if (!Array.isArray(manifest?.bundledJs) || !Array.isArray(manifest?.bundledCss)) {
        throw new Error(`Malformed build manifest at ${manifestPath}`);
    }

    const importMapJson = readFileSync(importMapPath, "utf8");
    const excludedBundledPaths = new Set();
    for (const rel of manifest.bundledJs) {
        if (typeof rel === "string" && rel) {
            excludedBundledPaths.add(rel);
        }
    }
    for (const rel of manifest.bundledCss) {
        if (typeof rel === "string" && rel && !PRESERVED_BUNDLED_CSS_PATHS.has(rel)) {
            excludedBundledPaths.add(rel);
        }
    }

    return { excludedBundledPaths, importMapJson };
}

const STAGE_MARKER_FILE = ".tauritavern-stage-root";

function isOutsideRelativePath(rel) {
    return rel === ".." || rel.startsWith(`..${path.sep}`) || path.isAbsolute(rel);
}

function isSameOrNested(parentPath, childPath) {
    const rel = path.relative(parentPath, childPath);
    return rel === "" || !isOutsideRelativePath(rel);
}

function isStrictlyNested(parentPath, childPath) {
    const rel = path.relative(parentPath, childPath);
    return rel !== "" && !isOutsideRelativePath(rel);
}

function validateStageDirectories(srcDir, stageDir) {
    const resolvedSrc = path.resolve(srcDir);
    const resolvedStage = path.resolve(stageDir);

    if (!existsSync(resolvedSrc)) {
        throw new Error(`Frontend source directory not found: ${resolvedSrc}`);
    }
    const srcStat = lstatSync(resolvedSrc);
    if (!srcStat.isDirectory() || srcStat.isSymbolicLink()) {
        throw new Error(`Frontend source path must be a real directory: ${resolvedSrc}`);
    }

    const realSrc = realpathSync(resolvedSrc);
    const realRepo = realpathSync(REPO_ROOT);

    if (existsSync(resolvedStage)) {
        const stageStat = lstatSync(resolvedStage);
        if (stageStat.isSymbolicLink() || !stageStat.isDirectory()) {
            throw new Error(`Unsafe frontend staging target (must be a real directory, not symlink): ${resolvedStage}`);
        }
    }

    const parentDir = path.dirname(resolvedStage);
    mkdirSync(parentDir, { recursive: true });
    const realStage = existsSync(resolvedStage)
        ? realpathSync(resolvedStage)
        : path.join(realpathSync(parentDir), path.basename(resolvedStage));

    if (realStage === realRepo || realStage === path.parse(realStage).root) {
        throw new Error(`Refusing to stage frontend into repository or filesystem root: ${realStage}`);
    }
    const defaultStageReal = path.join(realRepo, "dist-frontend");
    const realTmp = realpathSync(os.tmpdir());
    const isDefaultStage = realStage === defaultStageReal;
    if (realStage === realTmp) {
        throw new Error(`Unsafe frontend staging target outside dist-frontend or nested OS temp dir: ${realStage}`);
    }
    if (isSameOrNested(realSrc, realStage) || isSameOrNested(realStage, realSrc)) {
        throw new Error(`Frontend source (${realSrc}) and staging target (${realStage}) must not overlap`);
    }
    if (!isDefaultStage && isSameOrNested(realRepo, realStage)) {
        throw new Error(`Unsafe frontend staging target outside dist-frontend or nested OS temp dir: ${realStage}`);
    }
    const isTempStage = isStrictlyNested(realTmp, realStage);
    if (!isDefaultStage && !isTempStage) {
        throw new Error(`Unsafe frontend staging target outside dist-frontend or nested OS temp dir: ${realStage}`);
    }
    if (!isDefaultStage && isTempStage && existsSync(realStage)) {
        const existingEntries = readdirSync(realStage);
        if (existingEntries.length > 0 && !existsSync(path.join(realStage, STAGE_MARKER_FILE))) {
            throw new Error(
                `Refusing to replace non-empty temp directory without staging marker (${STAGE_MARKER_FILE}): ${realStage}`,
            );
        }
    }

    return { resolvedSrc: realSrc, resolvedStage: realStage };
}

function copyFilteredTree(srcRoot, dstRoot, relativeDir, stats, { excludedBundledPaths, importMapJson }) {
    const currentSrc = relativeDir ? path.join(srcRoot, relativeDir) : srcRoot;
    let copiedAnyInDir = false;

    for (const entry of readdirSync(currentSrc, { withFileTypes: true })) {
        const relPosix = relativeDir ? `${relativeDir}/${entry.name}` : entry.name;
        if (entry.isDirectory()) {
            if (EXCLUDED_DIR_NAMES.has(entry.name)) {
                stats.excludedDirs += 1;
                continue;
            }
            if (copyFilteredTree(srcRoot, dstRoot, relPosix, stats, { excludedBundledPaths, importMapJson })) {
                copiedAnyInDir = true;
            }
            continue;
        }

        if (!entry.isFile()) {
            continue;
        }

        if (shouldExcludeFrontendPath(relPosix, excludedBundledPaths)) {
            stats.excludedFiles += 1;
            stats.excludedBytes += statSync(path.join(srcRoot, relPosix)).size;
            continue;
        }

        const srcFile = path.join(srcRoot, relPosix);
        const dstFile = path.join(dstRoot, relPosix);
        mkdirSync(path.dirname(dstFile), { recursive: true });
        if (relPosix === "index.html") {
            const transformed = injectStaticImportMap(readFileSync(srcFile, "utf8"), importMapJson);
            writeFileSync(dstFile, transformed, "utf8");
            stats.copiedFiles += 1;
            stats.copiedBytes += Buffer.byteLength(transformed, "utf8");
        } else {
            copyFileSync(srcFile, dstFile);
            stats.copiedFiles += 1;
            stats.copiedBytes += statSync(srcFile).size;
        }
        copiedAnyInDir = true;
    }

    return copiedAnyInDir;
}

export function verifyStagedFrontendDist(stageDir = STAGE_DIR) {
    for (const required of REQUIRED_RUNTIME_PATHS) {
        const candidate = path.join(stageDir, required);
        if (!existsSync(candidate)) {
            throw new Error(`Staged frontendDist is missing required runtime asset: ${required}`);
        }
        const stat = statSync(candidate);
        if (!stat.isFile() || stat.size === 0) {
            throw new Error(`Staged frontendDist runtime asset must be a non-empty file: ${required}`);
        }
    }

    const indexHtml = readFileSync(path.join(stageDir, "index.html"), "utf8");
    if (!indexHtml.includes('<script type="importmap">')) {
        throw new Error('Staged frontendDist index.html is missing static <script type="importmap">');
    }
    if (indexHtml.includes(IMPORTMAP_MARKER)) {
        throw new Error(`Staged frontendDist index.html still contains unresolved ${IMPORTMAP_MARKER}`);
    }
    if (indexHtml.includes("app-importmap.js")) {
        throw new Error("Staged frontendDist index.html must not reference legacy app-importmap.js");
    }
}

export function stageFrontendDist({ srcDir = SRC_DIR, stageDir = STAGE_DIR } = {}) {
    const { resolvedSrc, resolvedStage } = validateStageDirectories(srcDir, stageDir);
    const buildMeta = loadBuildMetadata(resolvedSrc);

    const stats = {
        copiedFiles: 0,
        copiedBytes: 0,
        excludedFiles: 0,
        excludedBytes: 0,
        excludedDirs: 0,
    };

    // Build and verify in an isolated sibling temporary directory before swapping into place
    // so a failure never leaves a partial or corrupted `dist-frontend`.
    const uniqueSuffix = `${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`;
    const tempDir = path.join(path.dirname(resolvedStage), `.${path.basename(resolvedStage)}.tmp-${uniqueSuffix}`);
    const backupDir = path.join(path.dirname(resolvedStage), `.${path.basename(resolvedStage)}.old-${uniqueSuffix}`);

    mkdirSync(tempDir, { recursive: true });
    try {
        writeFileSync(path.join(tempDir, ".gitkeep"), "");
        writeFileSync(path.join(tempDir, STAGE_MARKER_FILE), "tauritavern-frontend-dist\n");
        copyFilteredTree(resolvedSrc, tempDir, "", stats, buildMeta);
        verifyStagedFrontendDist(tempDir);

        const hadExisting = existsSync(resolvedStage);
        if (hadExisting) {
            renameSync(resolvedStage, backupDir);
        }
        try {
            renameSync(tempDir, resolvedStage);
        } catch (swapError) {
            if (hadExisting && existsSync(backupDir) && !existsSync(resolvedStage)) {
                renameSync(backupDir, resolvedStage);
            }
            throw swapError;
        }
        if (existsSync(backupDir)) {
            rmSync(backupDir, { recursive: true, force: true });
        }
    } catch (error) {
        rmSync(tempDir, { recursive: true, force: true });
        throw error;
    }

    return stats;
}

const isDirectExecution = process.argv[1]
    && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);

if (isDirectExecution) {
    const stats = stageFrontendDist();
    const copiedMiB = (stats.copiedBytes / (1024 * 1024)).toFixed(2);
    const excludedMiB = (stats.excludedBytes / (1024 * 1024)).toFixed(2);
    console.log(
        `Staged frontendDist (${stats.copiedFiles} files, ${copiedMiB} MiB; excluded ${stats.excludedFiles} files, ${excludedMiB} MiB).`,
    );
}
