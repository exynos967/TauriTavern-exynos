import assert from 'node:assert/strict';
import test from 'node:test';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { createLatestTaskScheduler } from '../src/scripts/util/latest-task-scheduler.js';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

function deferred() {
    let resolve;
    const promise = new Promise(resolvePromise => {
        resolve = resolvePromise;
    });
    return { promise, resolve };
}

async function flushMicrotasks() {
    await Promise.resolve();
    await Promise.resolve();
}

test('a preview consumes edits while waiting for idle, but not edits during evaluation', async () => {
    const idle = deferred();
    const runs = [];
    let current = 'old';
    const schedule = createLatestTaskScheduler(async () => {
        runs.push(current);
        if (current === 'evaluating') {
            current = 'updated by hook';
            schedule();
        }
    }, assert.fail, () => idle.promise);

    schedule();
    current = 'latest';
    schedule();
    schedule();
    assert.deepEqual(runs, []);
    idle.resolve(true);
    await flushMicrotasks();
    await flushMicrotasks();
    assert.deepEqual(runs, ['latest']);

    current = 'evaluating';
    schedule();
    await flushMicrotasks();
    await flushMicrotasks();
    assert.deepEqual(runs, ['latest', 'evaluating', 'updated by hook']);
});

test('requests during a running task coalesce into one latest rerun', async () => {
    const runs = [];
    const first = deferred();
    const second = deferred();
    const schedule = createLatestTaskScheduler(async () => {
        const run = runs.length;
        runs.push(run);
        await [first, second][run].promise;
    });

    schedule();
    schedule();
    schedule();
    assert.deepEqual(runs, [0]);

    first.resolve();
    await flushMicrotasks();
    assert.deepEqual(runs, [0, 1]);

    second.resolve();
    await flushMicrotasks();
    assert.deepEqual(runs, [0, 1]);
});

test('a request during the latest rerun schedules one more pass', async () => {
    const gates = [deferred(), deferred(), deferred()];
    let runCount = 0;
    const schedule = createLatestTaskScheduler(async () => {
        await gates[runCount++].promise;
    });

    schedule();
    schedule();
    gates[0].resolve();
    await flushMicrotasks();
    schedule();
    gates[1].resolve();
    await flushMicrotasks();

    assert.equal(runCount, 3);
    gates[2].resolve();
    await flushMicrotasks();
});

test('task failures are reported without wedging future requests', async () => {
    const errors = [];
    let runCount = 0;
    const schedule = createLatestTaskScheduler(async () => {
        runCount += 1;
        if (runCount === 1) throw new Error('expected failure');
    }, error => errors.push(error));

    schedule();
    await flushMicrotasks();
    schedule();
    await flushMicrotasks();

    assert.equal(runCount, 2);
    assert.equal(errors.length, 1);
    assert.match(errors[0].message, /expected failure/);
});
