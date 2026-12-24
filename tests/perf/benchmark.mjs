// Repeatable multi-run baseline benchmark over the full-stack perf suite (frontend Chromium + Rust tt-perf).
// Builds frontend and tt-perf once, measures static bundle sizes, then runs N independent iterations (default 5)
// and computes median, min, max, spread, IQR, mean, and CV% for every work counter and timing metric.
//
// Usage:
//   node tests/perf/benchmark.mjs [--runs=5] [--out=path/to/report.json] [--skip-build]
import { execFileSync } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { mkdir, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { gzipSync } from 'node:zlib';
import { buildBackend, replayBackendOnce } from './backend.mjs';
import { writeDataRoot } from './dataset.mjs';
import { measureFrontend } from './frontend.mjs';

const root = fileURLToPath(new URL('../../', import.meta.url));

function parseArgs(argv) {
    let runs = 5;
    let out = null;
    let skipBuild = false;
    for (let i = 0; i < argv.length; i++) {
        const arg = argv[i];
        if (arg === '--skip-build') {
            skipBuild = true;
        } else if (arg.startsWith('--runs=')) {
            runs = Number(arg.slice('--runs='.length));
        } else if (arg === '--runs' && argv[i + 1]) {
            runs = Number(argv[++i]);
        } else if (arg.startsWith('--out=')) {
            out = arg.slice('--out='.length);
        } else if (arg === '--out' && argv[i + 1]) {
            out = argv[++i];
        } else {
            throw new Error(`Unknown argument: ${arg}`);
        }
    }
    if (!Number.isInteger(runs) || runs < 1) {
        throw new Error(`--runs must be a positive integer, got: ${runs}`);
    }
    return { runs, out, skipBuild };
}

function cmdOutput(command, args, options = {}) {
    try {
        return execFileSync(command, args, { encoding: 'utf8', cwd: root, ...options }).trim();
    } catch {
        return null;
    }
}

function collectBundleSizes() {
    const groups = [
        { name: 'vendor-libs', dir: 'src/dist', filter: rel => /^src\/dist\/lib\.[^/]+\.bundle\.js$/.test(rel) },
        { name: 'styles', dir: 'src/dist', filter: rel => /^src\/dist\/[^/]+\.css$/.test(rel) },
        { name: 'workers', dir: 'src/dist/workers', filter: () => true },
        { name: 'app-core', dir: 'src/dist/app', filter: () => true },
        { name: 'agent-system', dir: 'src/scripts/extensions/agent-system/dist', filter: () => true },
        { name: 'in-app-agent', dir: 'src/scripts/extensions/in-app-agent/dist', filter: () => true },
        { name: 'mcp-manager', dir: 'src/scripts/extensions/mcp-manager/dist', filter: () => true },
        { name: 'tauritavern-settings', dir: 'src/scripts/tauri/setting/dist', filter: () => true },
    ];
    const byGroup = {};
    const assets = [];
    for (const group of groups) {
        const files = [];
        function walk(dir) {
            if (!existsSync(dir)) return;
            for (const entry of readdirSync(dir, { withFileTypes: true })) {
                const full = path.join(dir, entry.name);
                if (entry.isDirectory()) {
                    if (group.dir === 'src/dist') continue;
                    walk(full);
                } else if (/\.(?:js|css)$/.test(entry.name)) {
                    const rel = path.relative(root, full).replace(/\\/g, '/');
                    if (!group.filter(rel)) continue;
                    const buf = readFileSync(full);
                    const item = { path: rel, group: group.name, rawBytes: buf.length, gzipBytes: gzipSync(buf, { level: 9 }).length };
                    files.push(item);
                    assets.push(item);
                }
            }
        }
        walk(path.join(root, group.dir));
        byGroup[group.name] = {
            fileCount: files.length,
            rawBytes: files.reduce((sum, item) => sum + item.rawBytes, 0),
            gzipBytes: files.reduce((sum, item) => sum + item.gzipBytes, 0),
        };
    }
    assets.sort((a, b) => b.rawBytes - a.rawBytes);
    const totalRawBytes = assets.reduce((sum, item) => sum + item.rawBytes, 0);
    const totalGzipBytes = assets.reduce((sum, item) => sum + item.gzipBytes, 0);
    return { assetCount: assets.length, totalRawBytes, totalGzipBytes, byGroup, topAssets: assets.slice(0, 20) };
}

function round(value, digits = 3) {
    const factor = 10 ** digits;
    return Math.round(value * factor) / factor;
}

function quantile(sorted, q) {
    if (sorted.length === 1) return sorted[0];
    const pos = (sorted.length - 1) * q;
    const lo = Math.floor(pos);
    const hi = Math.ceil(pos);
    return sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo);
}

function summarize(values) {
    const sorted = [...values].sort((a, b) => a - b);
    const n = sorted.length;
    const median = round(quantile(sorted, 0.5));
    const p25 = quantile(sorted, 0.25);
    const p75 = quantile(sorted, 0.75);
    const min = round(sorted[0]);
    const max = round(sorted[n - 1]);
    const spread = round(max - min);
    const iqr = round(p75 - p25);
    const mean = sorted.reduce((sum, v) => sum + v, 0) / n;
    const variance = sorted.reduce((sum, v) => sum + (v - mean) ** 2, 0) / n;
    const stdev = Math.sqrt(variance);
    const cvPct = mean === 0 ? 0 : round((stdev / mean) * 100, 2);
    return { median, min, max, spread, iqr, mean: round(mean), cvPct, samples: values.map(v => round(v)) };
}

function summarizeIterations(iterations) {
    const stepNames = [...new Set(iterations.flatMap(run => Object.keys(run.steps)))];
    const steps = {};
    for (const step of stepNames) {
        steps[step] = {};
        for (const layer of ['frontend', 'frontendTimings', 'backend', 'backendTimings']) {
            const present = iterations.map(run => run.steps[step]?.[layer]).filter(Boolean);
            if (present.length === 0) continue;
            const metricNames = [...new Set(present.flatMap(entry => Object.keys(entry)))];
            steps[step][layer] = {};
            for (const metric of metricNames) {
                const values = present.map(entry => entry[metric]).filter(v => typeof v === 'number');
                if (values.length > 0) {
                    steps[step][layer][metric] = summarize(values);
                }
            }
        }
    }
    return steps;
}

function collectEnvironment({ chromium, rust, runs, skipBuild }) {
    const cpus = os.cpus();
    return {
        timestamp: new Date().toISOString(),
        gitSha: cmdOutput('git', ['rev-parse', 'HEAD']),
        gitBranch: cmdOutput('git', ['rev-parse', '--abbrev-ref', 'HEAD']),
        gitDirty: Boolean(cmdOutput('git', ['status', '--porcelain'])),
        platform: process.platform,
        arch: process.arch,
        osRelease: os.release(),
        osVersion: typeof os.version === 'function' ? os.version() : null,
        cpuModel: cpus[0]?.model ?? null,
        cpuCores: cpus.length,
        totalMemBytes: os.totalmem(),
        nodeVersion: process.version,
        pnpmVersion: cmdOutput('pnpm', ['--version']),
        chromiumVersion: chromium,
        rustVersion: rust,
        cargoProfile: 'perf',
        runs,
        skipBuild,
        settings: {
            viewport: '1280x800',
            locale: 'en-US',
            timezone: 'UTC',
            reducedMotion: 'reduce',
            chromiumFlags: ['--disable-smooth-scrolling', ...(process.platform === 'linux' ? ['--font-render-hinting=none', '--deterministic-mode'] : [])],
            allocationSessionFlags: ['--js-flags=--single-threaded'],
            backendRuntime: 'tokio current_thread, max_blocking_threads=1, fixed FILE_TIME=2026-01-01T00:00:00Z',
        },
    };
}

function formatNumber(value) {
    if (value === undefined || value === null) return '-';
    if (Math.abs(value) >= 1_000_000) return `${(value / 1_000_000).toFixed(2)}M`;
    if (Math.abs(value) >= 10_000) return `${(value / 1_000).toFixed(1)}K`;
    return Number.isInteger(value) ? String(value) : value.toFixed(1);
}

function printSummary(summary, environment) {
    console.log(`\n=== TauriTavern Perf Baseline (${environment.runs} runs, ${environment.platform}/${environment.arch}, Chromium ${environment.chromiumVersion}, Rust ${environment.rustVersion}) ===`);
    console.log('Step'.padEnd(36)
        + 'FE taskMs (med/spr)'.padStart(22)
        + 'FE jsAlloc (med)'.padStart(18)
        + 'BE wallMs (med/spr)'.padStart(22)
        + 'BE instr (med/spr)'.padStart(24)
        + 'BE allocB (med)'.padStart(18));
    console.log('-'.repeat(140));
    for (const [step, data] of Object.entries(summary)) {
        const feTask = data.frontendTimings?.taskMs;
        const feAlloc = data.frontend?.jsAllocatedBytes;
        const beWall = data.backendTimings?.wallMs;
        const beInstr = data.backend?.instructions;
        const beAlloc = data.backend?.allocatedBytes;
        const pair = stat => stat ? `${formatNumber(stat.median)} / ${formatNumber(stat.spread)}` : '-';
        console.log(
            step.padEnd(36)
            + pair(feTask).padStart(22)
            + formatNumber(feAlloc?.median).padStart(18)
            + pair(beWall).padStart(22)
            + pair(beInstr).padStart(24)
            + formatNumber(beAlloc?.median).padStart(18),
        );
    }
}

async function main() {
    const { runs, out, skipBuild } = parseArgs(process.argv.slice(2));
    if (!skipBuild) {
        execFileSync('pnpm', ['run', 'web:build'], { cwd: root, stdio: 'inherit', shell: process.platform === 'win32' });
    }
    let binaryPath;
    let rust;
    if (skipBuild) {
        binaryPath = path.join(root, 'src-tauri/target/perf', `tt-perf${process.platform === 'win32' ? '.exe' : ''}`);
        if (!existsSync(binaryPath) || !statSync(binaryPath).isFile()) {
            throw new Error(`--skip-build specified but tt-perf binary not found at ${binaryPath}`);
        }
        rust = cmdOutput('rustc', ['--version'])?.split(' ')[1] ?? 'unknown';
    } else {
        ({ binaryPath, rust } = buildBackend({ root }));
    }

    const bundles = collectBundleSizes();
    const inputs = path.join(root, 'tests/perf/out');
    const iterations = [];
    let chromium = null;

    for (let i = 1; i <= runs; i++) {
        console.error(`[benchmark] run ${i}/${runs}: frontend...`);
        const runStart = performance.now();
        const frontend = await measureFrontend();
        chromium = frontend.chromium;

        await rm(inputs, { recursive: true, force: true });
        await mkdir(inputs, { recursive: true });
        await writeDataRoot(path.join(inputs, 'data'));
        await writeFile(
            path.join(inputs, 'trace.json'),
            JSON.stringify({ previousLaunch: frontend.previousLaunch, calls: frontend.calls }),
        );

        console.error(`[benchmark] run ${i}/${runs}: backend...`);
        const backend = replayBackendOnce({ binaryPath, root, inputs });
        const iterationWallMs = round(performance.now() - runStart, 1);
        console.error(`[benchmark] run ${i}/${runs}: done in ${(iterationWallMs / 1000).toFixed(1)}s`);

        const steps = {};
        const stepNames = new Set([
            ...Object.keys(frontend.steps),
            ...Object.keys(backend.steps ?? {}),
        ]);
        for (const step of stepNames) {
            steps[step] = {};
            if (frontend.steps[step]) steps[step].frontend = frontend.steps[step];
            if (frontend.timings?.[step]) steps[step].frontendTimings = frontend.timings[step];
            if (backend.steps?.[step]) steps[step].backend = backend.steps[step];
            if (typeof backend.timings?.[step] === 'number') {
                steps[step].backendTimings = { wallMs: backend.timings[step] };
            }
        }
        iterations.push({ run: i, iterationWallMs, steps });
    }

    const environment = collectEnvironment({ chromium, rust, runs, skipBuild });
    const summary = summarizeIterations(iterations);
    const report = { environment, bundles, summary, iterations };

    printSummary(summary, environment);
    if (out) {
        const target = path.resolve(process.cwd(), out);
        await mkdir(path.dirname(target), { recursive: true });
        await writeFile(target, `${JSON.stringify(report, null, 2)}\n`);
        console.error(`[benchmark] wrote report to ${target}`);
    }
}

await main();
