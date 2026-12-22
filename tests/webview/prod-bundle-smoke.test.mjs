import { expect, onTestFinished, test } from '@rstest/core';

async function getDistFrontendInfo() {
    const response = await fetch('/__test/dist-frontend-info.json');
    expect(response.ok).toBe(true);
    return response.json();
}

test('staged dist-frontend/index.html embeds static importmap and production CSP preserves unsafe-inline without sha256 script hashes', async () => {
    const { origin, csp } = await getDistFrontendInfo();
    const response = await fetch(`${origin}/index.html`);
    expect(response.ok).toBe(true);

    const headerCsp = response.headers.get('content-security-policy') || '';
    expect(headerCsp).toBe(csp);

    const scriptSrcDirective = headerCsp
        .split(';')
        .map((part) => part.trim())
        .find((part) => part.startsWith('script-src '));
    expect(scriptSrcDirective).toBeTruthy();
    expect(scriptSrcDirective).not.toMatch(/'sha256-[^']+'/);
    expect(scriptSrcDirective.split(/\s+/)).toEqual(expect.arrayContaining([
        "'self'", "'unsafe-inline'", "'unsafe-eval'", "'wasm-unsafe-eval'", "blob:", "data:", "https:",
    ]));
    expect(headerCsp).toContain("object-src 'none'");
    expect(headerCsp).toContain("base-uri 'self'");
    expect(headerCsp).toMatch(/frame-src [^;]*tt-sandbox: [^;]*https?:\/\/tt-sandbox\.localhost/);

    const html = await response.text();
    expect(html).toContain('<script type="importmap">');
    expect(html).not.toContain('<!-- TAURITAVERN_IMPORTMAP -->');
    expect(html).not.toContain('app-importmap.js');

    const doc = new DOMParser().parseFromString(html, 'text/html');
    const inlineExecutableScripts = [...doc.querySelectorAll('script:not([src])')].filter((script) => {
        const type = (script.getAttribute('type') || '').trim().toLowerCase();
        return type !== 'importmap' && type !== 'text/html';
    });
    expect(inlineExecutableScripts).toHaveLength(0);
    expect(doc.querySelectorAll('style')).toHaveLength(0);
});

test('staged dist-frontend strips raw bundled sources and dev-only files while serving bundles', async () => {
    const { origin } = await getDistFrontendInfo();

    for (const strippedPath of [
        '/script.js',
        '/tauri-main.js',
        '/tt-ext-sw.js',
        '/dev-sw-bootstrap.js',
        '/scripts/tauri/regex/v8-regex-worker.js',
    ]) {
        const res = await fetch(`${origin}${strippedPath}`);
        expect(res.status, strippedPath).toBe(404);
    }

    for (const runtimePath of [
        '/dist/app/script.js',
        '/dist/app/tauri-main.js',
        '/dist/workers/v8-regex-worker.bundle.js',
        '/css/fontawesome.min.css',
        '/scripts/nai-settings.js',
        '/scripts/horde.js',
        '/scripts/textgen-settings.js',
    ]) {
        const res = await fetch(`${origin}${runtimePath}`);
        expect(res.status, runtimePath).toBe(200);
    }
});

test('staged dist-frontend boots cleanly through init -> lib -> tauri-main -> script under production CSP', async () => {
    const { origin } = await getDistFrontendInfo();
    const frame = document.createElement('iframe');
    const resultPromise = new Promise((resolve, reject) => {
        const timeout = setTimeout(() => {
            reject(new Error('Timed out waiting for staged production bundle smoke boot'));
        }, 25_000);
        const onMessage = (event) => {
            if (event.origin !== origin || event.data?.type !== 'tt:prod-smoke-result') {
                return;
            }
            clearTimeout(timeout);
            window.removeEventListener('message', onMessage);
            resolve(event.data);
        };
        window.addEventListener('message', onMessage);
        onTestFinished(() => {
            clearTimeout(timeout);
            window.removeEventListener('message', onMessage);
        });
    });

    onTestFinished(() => frame.remove());
    frame.src = `${origin}/?smoke=1`;
    document.documentElement.append(frame);

    const result = await resultPromise;
    expect(result.cspViolations).toEqual([]);
    expect(result.errors).toEqual([]);
    expect(result.startupStage).toBe('full');
    expect(result.hasSillyTavernContext).toBe(true);
    expect(result.hasImportMap).toBe(true);
    expect(result.workerOutput).toEqual([{ text: 'hello-csp' }]);
    expect(result.srcdocInlineScriptResult).toBe('inline-ok');

    const loaded = new Set(result.loadedResources);
    expect(loaded.has('/dist/app/script.js')).toBe(true);
    expect(loaded.has('/dist/app/tauri-main.js')).toBe(true);
    expect(loaded.has('/dist/app/shared-core.js')).toBe(true);
    expect(loaded.has('/dist/app/tauri-main-core.js')).toBe(true);
    expect(loaded.has('/dist/app/app-main-core.js')).toBe(true);
    expect(loaded.has('/dist/workers/v8-regex-worker.bundle.js')).toBe(true);
    expect(loaded.has('/script.js')).toBe(false);
    expect(loaded.has('/tauri-main.js')).toBe(false);
    expect(loaded.has('/scripts/tauri/regex/gated-replace.js')).toBe(false);
});
