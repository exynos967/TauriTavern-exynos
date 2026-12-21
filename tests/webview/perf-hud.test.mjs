import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

test('Perf HUD exports timed activations and ignores records while disabled', async () => {
    const { load, close } = await createFrontend();
    const { installPerfHud } = await load('tauri/main/perf/perf-hud.js');
    const hud = installPerfHud();
    onTestFinished(() => {
        hud.disable();
        close();
    });
    hud.disable();
    hud.recordExtensionActivation({ name: 'ignored', durationMs: 200 });
    hud.enable();
    const slow = { name: 'third-party/slow', durationMs: 105, thirdParty: true, ok: true, error: null };
    const failed = { name: 'failed', durationMs: 7, thirdParty: false, ok: false, error: 'load failed' };
    hud.recordExtensionActivation(failed);
    hud.recordExtensionActivation(slow);
    expect(hud.getSlowestExtensions(1)).toEqual([slow]);
    const report = JSON.parse(hud.exportJson());
    expect(report.snapshot.topExtensions).toEqual([slow, failed]);
    expect(report.extensionActivations).toEqual([failed, slow]);
});
