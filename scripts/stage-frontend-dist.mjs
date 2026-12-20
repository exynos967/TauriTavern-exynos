#!/usr/bin/env node

import {
    copyFileSync,
    existsSync,
    lstatSync,
    mkdirSync,
    readdirSync,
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

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const SRC_DIR = path.join(REPO_ROOT, "src");
const STAGE_DIR = path.join(REPO_ROOT, "dist-frontend");

const EXCLUDED_DIR_NAMES = new Set(["__tests__"]);
const TEST_FILE_PATTERN = /\.(?:test|spec)\.(?:[cm]?js|tsx?)$/i;
const SOURCE_ONLY_EXT_PATTERN = /\.(?:d\.ts|tsx?)$/i;
const EXCLUDED_EXACT_RELATIVE_PATHS = new Set([
    "jsconfig.json",
]);

export const REQUIRED_RUNTIME_PATHS = [
    "index.html",
    "native.html",
    "init.js",
    "dist/app-importmap.js",
    "dist/app-styles.bundle.css",
    "dist/fonts-icons.bundle.css",
    "dist/lib.core.bundle.js",
    "dist/lib.optional.bundle.js",
    "dist/lib.editor.bundle.js",
    "dist/lib.react.bundle.js",
    "dist/app/app-main-core.js",
    "dist/app/tauri-main-core.js",
    "scripts/tauri/ui/tokens.css",
    "scripts/tauri/ui/native-shell/dist/native-shell.bundle.js",
    "scripts/tauri/ui/native-shell/dist/native-shell.bundle.css",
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

export function shouldExcludeFrontendPath(relativePosixPath) {
    if (EXCLUDED_EXACT_RELATIVE_PATHS.has(relativePosixPath)) {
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

function copyFilteredTree(srcRoot, dstRoot, relativeDir, stats) {
    const currentSrc = relativeDir ? path.join(srcRoot, relativeDir) : srcRoot;
    let copiedAnyInDir = false;

    for (const entry of readdirSync(currentSrc, { withFileTypes: true })) {
        const relPosix = relativeDir ? `${relativeDir}/${entry.name}` : entry.name;
        if (entry.isDirectory()) {
            if (EXCLUDED_DIR_NAMES.has(entry.name)) {
                stats.excludedDirs += 1;
                continue;
            }
            if (copyFilteredTree(srcRoot, dstRoot, relPosix, stats)) {
                copiedAnyInDir = true;
            }
            continue;
        }

        if (!entry.isFile()) {
            continue;
        }

        if (shouldExcludeFrontendPath(relPosix)) {
            stats.excludedFiles += 1;
            stats.excludedBytes += statSync(path.join(srcRoot, relPosix)).size;
            continue;
        }

        const srcFile = path.join(srcRoot, relPosix);
        const dstFile = path.join(dstRoot, relPosix);
        mkdirSync(path.dirname(dstFile), { recursive: true });
        copyFileSync(srcFile, dstFile);
        stats.copiedFiles += 1;
        stats.copiedBytes += statSync(srcFile).size;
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
}

export function stageFrontendDist({ srcDir = SRC_DIR, stageDir = STAGE_DIR } = {}) {
    const { resolvedSrc, resolvedStage } = validateStageDirectories(srcDir, stageDir);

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
        copyFilteredTree(resolvedSrc, tempDir, "", stats);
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
