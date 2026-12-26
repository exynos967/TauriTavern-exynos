#!/usr/bin/env node

import { spawnSync } from "node:child_process";
import { existsSync, realpathSync } from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const scriptDir = path.dirname(__filename);
const repoRoot = path.resolve(scriptDir, "..");
const tauriCli = path.join(repoRoot, "node_modules", "@tauri-apps", "cli", "tauri.js");
const frontendBuildHook = path.join(scriptDir, "tauri-before-build.mjs");

function isTauriDevCommand(args) {
    return args[0] === "dev"
        || (["android", "ios", "ohos"].includes(args[0]) && args[1] === "dev");
}

export function prepareTauriInvocation(rawArgs, baseEnv = process.env, { runFrontendBuildHook } = {}) {
    const args = [...rawArgs];
    if (args[0] === "--") {
        args.shift();
    }

    const env = {
        ...baseEnv,
        TAURI_APP_PATH: path.join(repoRoot, "src-tauri", "crates", "tauritavern"),
        TAURI_FRONTEND_PATH: repoRoot,
    };

    if (process.platform === "darwin") {
        env.PATH = `${path.join(scriptDir, "macos")}${path.delimiter}${env.PATH}`;
    }

    if (args[0] === "--prepare-frontend") {
        args.shift();
        // Clear any inherited marker before preparing so dev runs never claim staged output
        // and non-dev runs always execute the prepare hook once.
        delete env.TAURITAVERN_FRONTEND_STAGED;
        if (!isTauriDevCommand(args)) {
            const hookRunner = runFrontendBuildHook ?? ((hookEnv) => spawnSync(
                process.execPath,
                [frontendBuildHook],
                { cwd: repoRoot, stdio: "inherit", env: hookEnv },
            ));
            const frontendResult = hookRunner(env);
            if (frontendResult?.error) {
                throw frontendResult.error;
            }
            if ((frontendResult?.status ?? 1) !== 0) {
                return { args, env, exitStatus: frontendResult?.status ?? 1 };
            }
            env.TAURITAVERN_FRONTEND_STAGED = "1";
        }
        env.TAURITAVERN_SKIP_WEB_BUILD = "1";
    }

    return { args, env, exitStatus: 0 };
}

function main() {
    if (!existsSync(tauriCli)) {
        console.error(`Missing Tauri CLI at ${tauriCli}. Run pnpm install first.`);
        process.exit(1);
    }

    let prepared;
    try {
        prepared = prepareTauriInvocation(process.argv.slice(2), process.env);
    } catch (error) {
        console.error(error instanceof Error ? error.message : String(error));
        process.exit(1);
    }

    if (prepared.exitStatus !== 0) {
        process.exit(prepared.exitStatus);
    }

    const { args, env } = prepared;
    // OpenHarmony uses the toolchain's cargo-tauri; the npm CLI has no ohos command.
    const result = spawnSync(args[0] === "ohos" ? "cargo" : process.execPath,
        args[0] === "ohos" ? ["tauri", ...args] : [tauriCli, ...args], {
        cwd: repoRoot,
        stdio: "inherit",
        env,
    });

    if (result.error) {
        console.error(result.error.message);
        process.exit(1);
    }

    process.exit(result.status ?? 1);
}

const isDirectExecution = Boolean(
    process.argv[1]
    && (() => {
        try {
            return realpathSync(process.argv[1]) === realpathSync(__filename);
        } catch {
            return path.resolve(process.argv[1]) === __filename;
        }
    })(),
);

if (isDirectExecution) {
    main();
}
