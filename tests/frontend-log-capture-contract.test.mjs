import test from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

async function importFresh(modulePath) {
    const url = `${pathToFileURL(modulePath).href}?t=${Date.now()}-${Math.random()}`;
    return import(url);
}

test('captureWindowErrors formats Rust CommandError and plain object rejections instead of [object Object]', async () => {
    const listeners = new Map();
    const prevAddEventListener = globalThis.addEventListener;
    const prevWindow = globalThis.window;

    globalThis.window = globalThis.window ?? {};
    globalThis.addEventListener = (type, handler) => {
        const list = listeners.get(type) ?? [];
        list.push(handler);
        listeners.set(type, list);
    };

    try {
        const mod = await importFresh(
            path.join(REPO_ROOT, 'src/tauri/main/services/dev-logging/frontend-log-capture.js'),
        );
        mod.installFrontendLogCapture();

        const rejectionListeners = listeners.get('unhandledrejection') ?? [];
        const errorListeners = listeners.get('error') ?? [];
        assert.ok(rejectionListeners.length >= 1, 'unhandledrejection listener must be registered');
        assert.ok(errorListeners.length >= 1, 'error listener must be registered');

        const dispatchRejection = (reason) => {
            for (const handler of rejectionListeners) {
                handler({ reason });
            }
        };
        const dispatchError = (message, error) => {
            for (const handler of errorListeners) {
                handler({ message, error });
            }
        };

        // 1. Rust CommandError BadRequest plain object
        dispatchRejection({ BadRequest: 'context_compiler.invalid_preset_document: bad field' });
        // 2. Rust CommandError NotFound plain object
        dispatchRejection({ NotFound: 'Chat missing' });
        // 3. Rust CommandError UpstreamFailure structured payload
        dispatchRejection({
            UpstreamFailure: {
                code: 'network.timeout',
                category: 'network',
                endpoint: 'https://api.example',
                message_key: 'tauritavern.error.network.timeout',
            },
        });
        // 4. Generic plain object without stack/message
        dispatchRejection({ code: 'E_CUSTOM', detail: 42 });
        // 5. Circular object (JSON.stringify throws)
        const circular = { label: 'loop' };
        circular.self = circular;
        dispatchRejection(circular);
        // 6. Standard Error retains stack
        const stdError = new Error('boom');
        dispatchRejection(stdError);
        // 7. Window error event carrying a plain CommandError object
        dispatchError('Uncaught error', { BadRequest: 'bad payload' });

        const entries = mod.getFrontendLogEntries();
        assert.equal(entries.length, 7);

        assert.equal(
            entries[0].message,
            'Unhandled rejection: Bad request: context_compiler.invalid_preset_document: bad field',
        );
        assert.ok(!entries[0].message.includes('[object Object]'));

        assert.equal(entries[1].message, 'Unhandled rejection: Not found: Chat missing');
        assert.ok(!entries[1].message.includes('[object Object]'));

        assert.match(entries[2].message, /timed out/i);
        assert.match(entries[2].message, /https:\/\/api\.example/);
        assert.ok(!entries[2].message.includes('[object Object]'));

        assert.equal(entries[3].message, 'Unhandled rejection: {"code":"E_CUSTOM","detail":42}');
        assert.ok(!entries[3].message.includes('[object Object]'));

        assert.match(entries[4].message, /Object\{label,self\}/);
        assert.ok(!entries[4].message.includes('[object Object]'));

        assert.match(entries[5].message, /Unhandled rejection: Error: boom/);

        assert.equal(entries[6].message, 'Uncaught error\nBad request: bad payload');
        assert.ok(!entries[6].message.includes('[object Object]'));
    } finally {
        globalThis.addEventListener = prevAddEventListener;
        if (prevWindow === undefined) {
            delete globalThis.window;
        } else {
            globalThis.window = prevWindow;
        }
    }
});
