#!/usr/bin/env node

import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { stageFrontendDist, verifyStagedFrontendDist } from "./stage-frontend-dist.mjs";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const srcBundleSentinel = path.join(repoRoot, "src", "dist", "app-importmap.json");

function runStageFrontendDist() {
    const stats = stageFrontendDist();
    const copiedMiB = (stats.copiedBytes / (1024 * 1024)).toFixed(2);
    const excludedMiB = (stats.excludedBytes / (1024 * 1024)).toFixed(2);
    console.log(
        `Staged frontendDist (${stats.copiedFiles} files, ${copiedMiB} MiB; excluded ${stats.excludedFiles} files, ${excludedMiB} MiB).`,
    );
}

if (process.env.TAURITAVERN_FRONTEND_STAGED === "1") {
    console.log("Reusing staged frontendDist from this build invocation; verifying assets.");
    verifyStagedFrontendDist();
    process.exit(0);
}

if (process.env.TAURITAVERN_SKIP_WEB_BUILD === "1") {
    console.log("Skipping frontend bundle build by request.");
    // Even when skipping Rspack (e.g. `pnpm web:build && build-portable --skip-web-build`),
    // ensure `dist-frontend` stays staged and verified when built bundles exist.
    if (existsSync(srcBundleSentinel)) {
        runStageFrontendDist();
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

runStageFrontendDist();
process.exit(0);
