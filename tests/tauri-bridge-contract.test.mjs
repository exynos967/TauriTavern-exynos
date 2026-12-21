import { installHostIdentity, HOSTS } from './helpers/host-identity.mjs';
import test from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

test.beforeEach(t => t.after(installHostIdentity()));

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

function createInternalsHarness(invokeImpl) {
    let nextCbId = 1;
    let nextEventId = 100;
    const callbacks = new Map();
    const listeners = new Map();
    const unregisteredListeners = [];
    const unregisteredCallbacks = [];
    const invokeCalls = [];

    const internals = {
        metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main' } },
        convertFileSrc: (filePath, protocol = 'asset') => `${protocol}://localhost/${encodeURIComponent(filePath)}`,
        transformCallback: (cb) => {
            const id = nextCbId++;
            callbacks.set(id, cb);
            return id;
        },
        unregisterCallback: (id) => {
            unregisteredCallbacks.push(id);
            callbacks.delete(id);
        },
        runCallback: (id, data) => callbacks.get(id)?.(data),
        invoke: async (command, args, options) => {
            invokeCalls.push({ command, args, options });
            if (command === 'plugin:event|listen') {
                const eventId = nextEventId++;
                listeners.set(eventId, { event: args.event, target: args.target, handlerId: args.handler });
                return eventId;
            }
            if (command === 'plugin:event|unlisten') {
                listeners.delete(args.eventId);
                return null;
            }
            return invokeImpl ? invokeImpl(command, args, options) : { success: true };
        },
    };

    const eventInternals = {
        unregisterListener: (event, eventId) => {
            unregisteredListeners.push({ event, eventId });
            const entry = listeners.get(eventId);
            if (entry) {
                listeners.delete(eventId);
                internals.unregisterCallback(entry.handlerId);
            }
        },
    };

    global.window = {
        __TAURI_INTERNALS__: internals,
        __TAURI_EVENT_PLUGIN_INTERNALS__: eventInternals,
    };

    return { internals, eventInternals, callbacks, listeners, unregisteredListeners, unregisteredCallbacks, invokeCalls };
}

createInternalsHarness();

// Import the bridge under test
const tauriBridgePath = path.join(REPO_ROOT, 'src/tauri-bridge.js');
const barcodeScannerServicePath = path.join(
    REPO_ROOT,
    'src/tauri/main/services/barcode-scanner/barcode-scanner-service.js',
);
const {
    convertFileSrc,
    createChannel,
    getBarcodeScanner,
    getCurrentWindow,
    hasRealTauriSandboxProtocol,
    invoke,
    isTauriHostRuntime,
    listen,
    updateTauriTavernSettings,
} = await import(pathToFileURL(tauriBridgePath).href);
const {
    scanQrCodeWithBackCancellation,
} = await import(pathToFileURL(barcodeScannerServicePath).href);

test('updateTauriTavernSettings contract validation (without window.__TAURI__)', async (t) => {
    await t.test('accepts valid plain object', async () => {
        const harness = createInternalsHarness();
        assert.equal(global.window.__TAURI__, undefined);
        const dto = { theme: 'dark' };
        await updateTauriTavernSettings(dto);
        assert.equal(harness.invokeCalls[0].command, 'update_tauritavern_settings');
        assert.deepEqual(harness.invokeCalls[0].args.dto, dto);
    });

    await t.test('rejects null', async () => {
        await assert.rejects(
            updateTauriTavernSettings(null),
            /Invalid TauriTavern settings DTO/
        );
    });

    await t.test('rejects class instances', async () => {
        class Settings {}
        await assert.rejects(
            updateTauriTavernSettings(new Settings()),
            /Invalid TauriTavern settings DTO/
        );
    });
});

test('tauri-bridge primitives operate strictly over __TAURI_INTERNALS__ with __TAURI__ undefined', async () => {
    const harness = createInternalsHarness(async (command, args) => {
        switch (command) {
            case 'plugin:window|is_fullscreen': return false;
            case 'plugin:window|set_fullscreen': return null;
            case 'plugin:window|inner_size': return { Physical: { width: 1440, height: 900 } };
            case 'plugin:window|outer_position': return { x: 10, y: 20 };
            case 'plugin:window|destroy': return null;
            case 'plugin:barcode-scanner|request_permissions': return { camera: 'granted' };
            case 'plugin:barcode-scanner|check_permissions': return { camera: 'granted' };
            case 'plugin:barcode-scanner|scan': return { content: `scanned:${args.formats.join(',')}` };
            case 'plugin:barcode-scanner|cancel': return null;
            default: return { ok: true };
        }
    });

    assert.equal(global.window.__TAURI__, undefined);
    assert.equal(await invoke('ping', { snake_key: 1 }).then(r => r.ok), true);
    assert.deepEqual(harness.invokeCalls[0].args, { snake_key: 1, snakeKey: 1 });

    // convertFileSrc
    assert.equal(convertFileSrc('abc', 'tt-sandbox'), 'tt-sandbox://localhost/abc');
    assert.equal(convertFileSrc('path/to/file'), 'asset://localhost/path%2Fto%2Ffile');

    // createChannel: ordered reassembly, __TAURI_TO_IPC_KEY__/toJSON, and end cleanup
    const received = [];
    const channel = createChannel((msg) => received.push(msg));
    assert.equal(channel.__TAURI_TO_IPC_KEY__(), `__CHANNEL__:${channel.id}`);
    assert.equal(channel.toJSON(), `__CHANNEL__:${channel.id}`);
    harness.internals.runCallback(channel.id, { index: 1, message: 'second' });
    assert.deepEqual(received, []);
    harness.internals.runCallback(channel.id, { index: 0, message: 'first' });
    assert.deepEqual(received, ['first', 'second']);
    harness.internals.runCallback(channel.id, { index: 2, end: true });
    assert.deepEqual(harness.unregisteredCallbacks, [channel.id]);

    // listen & unlisten
    const events = [];
    const unlisten = await listen('custom:evt', (evt) => events.push(evt));
    const [[eventId, listener]] = Array.from(harness.listeners.entries());
    assert.equal(listener.event, 'custom:evt');
    assert.deepEqual(listener.target, { kind: 'Any' });
    harness.internals.runCallback(listener.handlerId, { event: 'custom:evt', id: eventId, payload: 42 });
    assert.deepEqual(events, [{ event: 'custom:evt', id: eventId, payload: 42 }]);
    await unlisten();
    assert.deepEqual(harness.unregisteredListeners, [{ event: 'custom:evt', eventId }]);
    assert.ok(harness.invokeCalls.some(c => c.command === 'plugin:event|unlisten' && c.args.eventId === eventId));

    // getCurrentWindow
    const win = getCurrentWindow();
    assert.equal(win.label, 'main');
    assert.equal(await win.isFullscreen(), false);
    await win.setFullscreen(true);
    assert.deepEqual(await win.innerSize(), { type: 'Physical', width: 1440, height: 900 });
    assert.deepEqual(await win.outerPosition(), { type: 'Physical', x: 10, y: 20 });
    const resized = [];
    const unlistenResize = await win.onResized((e) => resized.push(e.payload));
    const resizeEntry = Array.from(harness.listeners.values()).find(l => l.event === 'tauri://resize');
    assert.deepEqual(resizeEntry.target, { kind: 'Window', label: 'main' });
    harness.internals.runCallback(resizeEntry.handlerId, { event: 'tauri://resize', payload: { width: 800, height: 600 } });
    assert.deepEqual(resized, [{ type: 'Physical', width: 800, height: 600 }]);
    await unlistenResize();
    await win.destroy();

    // getBarcodeScanner: null on desktop, functional facade on mobile
    assert.equal(getBarcodeScanner(), null);
    const restoreMobile = installHostIdentity(HOSTS.android);
    try {
        const scanner = getBarcodeScanner();
        assert.ok(scanner);
        assert.equal(scanner.Format.QRCode, 'QR_CODE');
        assert.equal(await scanner.requestPermissions(), 'granted');
        assert.equal(await scanner.checkPermissions(), 'granted');
        assert.deepEqual(await scanner.scan({ formats: [scanner.Format.QRCode] }), { content: 'scanned:QR_CODE' });
        await scanner.cancel();
    } finally {
        restoreMobile();
    }

    // isTauriHostRuntime separates host identity from tt-sandbox protocol capability
    assert.equal(isTauriHostRuntime(), false);
    assert.equal(hasRealTauriSandboxProtocol(), false);
    global.window.isTauri = true;
    assert.equal(isTauriHostRuntime(), true);
    assert.equal(hasRealTauriSandboxProtocol(), true);
    const savedInternals = global.window.__TAURI_INTERNALS__;
    global.window.__TAURI_INTERNALS__ = { invoke: savedInternals.invoke };
    assert.equal(isTauriHostRuntime(), true);
    assert.equal(hasRealTauriSandboxProtocol(), false);
    global.window.__TAURI_INTERNALS__ = { convertFileSrc: savedInternals.convertFileSrc };
    assert.equal(isTauriHostRuntime(), true);
    assert.equal(hasRealTauriSandboxProtocol(), false);
    global.window.__TAURI_INTERNALS__ = savedInternals;
});

test('Phase B R1 (P2-02): barcode-scanner strictly requires "granted" camera permission and blocks scan() on denied/prompt/unknown values', async () => {
    const restoreMobile = installHostIdentity(HOSTS.android);
    try {
        const cases = [
            { raw: { camera: 'denied' }, expectedPerm: 'denied', shouldScan: false },
            { raw: 'denied', expectedPerm: 'denied', shouldScan: false },
            { raw: { camera: 'prompt' }, expectedPerm: 'prompt', shouldScan: false },
            { raw: 'prompt', expectedPerm: 'prompt', shouldScan: false },
            { raw: { camera: 'prompt-with-rationale' }, expectedPerm: 'prompt', shouldScan: false },
            { raw: { camera: true }, expectedPerm: 'denied', shouldScan: false },
            { raw: null, expectedPerm: 'denied', shouldScan: false },
            { raw: 'unexpected-state', expectedPerm: 'denied', shouldScan: false },
            { raw: { camera: 'granted' }, expectedPerm: 'granted', shouldScan: true },
            { raw: 'granted', expectedPerm: 'granted', shouldScan: true },
        ];

        for (const testCase of cases) {
            let scanCalls = 0;
            createInternalsHarness(async (command) => {
                if (command === 'plugin:barcode-scanner|request_permissions') return testCase.raw;
                if (command === 'plugin:barcode-scanner|check_permissions') return testCase.raw;
                if (command === 'plugin:barcode-scanner|scan') {
                    scanCalls += 1;
                    return { content: 'tt-pair://verified' };
                }
                if (command === 'plugin:barcode-scanner|cancel') return null;
                return { ok: true };
            });

            const scanner = getBarcodeScanner();
            assert.ok(scanner);
            assert.equal(await scanner.checkPermissions(), testCase.expectedPerm);
            assert.equal(await scanner.requestPermissions(), testCase.expectedPerm);

            if (testCase.shouldScan) {
                const scanned = await scanQrCodeWithBackCancellation();
                assert.equal(scanned, 'tt-pair://verified');
                assert.equal(scanCalls, 1, `expected scan() to run once for ${JSON.stringify(testCase.raw)}`);
            } else {
                await assert.rejects(
                    () => scanQrCodeWithBackCancellation(),
                    /Camera permission is required to scan QR codes/,
                );
                assert.equal(scanCalls, 0, `expected scan() to NEVER run for ${JSON.stringify(testCase.raw)}`);
            }
        }
    } finally {
        restoreMobile();
    }
});
