#!/usr/bin/env node

import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { stageFrontendDist, verifyStagedFrontendDist } from "./stage-frontend-dist.mjs";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const srcBundleSentinels = [
    path.join(repoRoot, "src", "dist", "lib.react.bundle.js"),
    path.join(repoRoot, "src", "scripts", "tauri", "ui", "native-shell", "dist", "native-shell.bundle.js"),
];

if (process.env.TAURITAVERN_SKIP_WEB_BUILD === "1") {
    console.log("Skipping frontend bundle build by request.");
    // Even when skipping Rspack (e.g. `pnpm web:build && build-portable --skip-web-build`),
    // ensure `dist-frontend` stays staged and verified when built bundles exist.
    if (srcBundleSentinels.every((sentinel) => existsSync(sentinel))) {
        const stats = stageFrontendDist();
        const copiedMiB = (stats.copiedBytes / (1024 * 1024)).toFixed(2);
        const excludedMiB = (stats.excludedBytes / (1024 * 1024)).toFixed(2);
        console.log(
            `Staged frontendDist (${stats.copiedFiles} files, ${copiedMiB} MiB; excluded ${stats.excludedFiles} files, ${excludedMiB} MiB).`,
        );
    } else {
        verifyStagedFrontendDist();
    }
    process.exit(0);
}

const result = spawnSync("pnpm run web:build", {
    cwd: repoRoot,
    stdio: "inherit",
    shell: true,
});

if (result.error) {
    console.error(result.error.message);
    process.exit(1);
}

if ((result.status ?? 1) !== 0) {
    process.exit(result.status ?? 1);
}

const stats = stageFrontendDist();
const copiedMiB = (stats.copiedBytes / (1024 * 1024)).toFixed(2);
const excludedMiB = (stats.excludedBytes / (1024 * 1024)).toFixed(2);
console.log(
    `Staged frontendDist (${stats.copiedFiles} files, ${copiedMiB} MiB; excluded ${stats.excludedFiles} files, ${excludedMiB} MiB).`,
);
process.exit(0);
