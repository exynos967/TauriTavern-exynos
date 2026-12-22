// External same-origin ('self') bootstrap harness for prod-bundle-smoke.test.mjs.
// Runs before init.js without any inline script so strict production CSP is enforced verbatim.
(function () {
    const cspViolations = [];
    const errors = [];

    document.addEventListener('securitypolicyviolation', (event) => {
        cspViolations.push({
            violatedDirective: event.violatedDirective,
            effectiveDirective: event.effectiveDirective,
            blockedURI: event.blockedURI,
            sourceFile: event.sourceFile,
            lineNumber: event.lineNumber,
            columnNumber: event.columnNumber,
            disposition: event.disposition,
        });
    });

    window.addEventListener('error', (event) => {
        const message = event.error?.stack || event.error?.message || event.message || String(event);
        errors.push(message);
    });

    window.addEventListener('unhandledrejection', (event) => {
        const reason = event.reason;
        const message = reason?.stack || reason?.message || String(reason);
        errors.push(message);
    });

    // init.js awaits __TAURITAVERN_DEV_SW_READY__ before importing lib.js, tauri-main.js, and script.js.
    window.__TAURITAVERN_DEV_SW_READY__ = (async () => {
        const [contentResponse, fixtureMod, installMod] = await Promise.all([
            fetch('/__test/frontend-content.json'),
            import('/__test/mock-host/fixture.mjs'),
            import('/__test/mock-host/install.js'),
        ]);
        const { settings, theme, extensions } = await contentResponse.json();
        const fixture = fixtureMod.createMockTauriFixture(settings, theme, extensions);
        installMod.installMockTauriHost({
            identity: { platform: 'windows', kind: 'desktop' },
            backend: fixture.backend,
            store: fixture.store,
        });
    })();

    function runWorkerSmoke() {
        return new Promise((resolve, reject) => {
            const worker = new Worker('/dist/workers/v8-regex-worker.bundle.js', { type: 'module' });
            const timeout = setTimeout(() => {
                worker.terminate();
                reject(new Error('v8-regex-worker.bundle.js timed out'));
            }, 5000);
            worker.onmessage = (event) => {
                const msg = event.data;
                if (msg?.type === 'script-start') return;
                clearTimeout(timeout);
                worker.terminate();
                if (msg?.type === 'result') {
                    resolve(msg.tasks);
                } else {
                    reject(new Error(msg?.message || 'v8-regex-worker.bundle.js failed'));
                }
            };
            worker.onerror = (event) => {
                clearTimeout(timeout);
                worker.terminate();
                reject(new Error(event.message || 'v8-regex-worker.bundle.js error'));
            };
            worker.postMessage({
                tasks: [{
                    text: 'hello-world',
                    scripts: [{
                        scriptKey: 'csp-smoke',
                        pattern: '(?<word>\\w+)-world',
                        flags: 'g',
                        replacement: '$<word>-csp',
                        trimStrings: [],
                    }],
                }],
            });
        });
    }

    function runSameOriginSrcdocInlineScriptSmoke() {
        return new Promise((resolve, reject) => {
            const iframe = document.createElement('iframe');
            const token = `tt-srcdoc-${Math.random().toString(36).slice(2)}`;
            const timeout = setTimeout(() => {
                window.removeEventListener('message', onMessage);
                iframe.remove();
                reject(new Error('Same-origin iframe[srcdoc] inline script did not execute under production CSP'));
            }, 5000);
            const onMessage = (event) => {
                if (event.origin !== window.location.origin || event.data?.type !== 'tt:srcdoc-inline-smoke' || event.data?.token !== token) {
                    return;
                }
                clearTimeout(timeout);
                window.removeEventListener('message', onMessage);
                iframe.remove();
                resolve(event.data.result);
            };
            window.addEventListener('message', onMessage);
            iframe.srcdoc = `<!doctype html><html><body><script>window.parent.postMessage({ type: 'tt:srcdoc-inline-smoke', token: ${JSON.stringify(token)}, result: 'inline-ok' }, window.parent.location.origin);</script></body></html>`;
            document.body.append(iframe);
        });
    }

    async function waitForStartupAndReport() {
        const deadline = Date.now() + 20_000;
        let workerOutput = null;
        let srcdocInlineScriptResult = null;
        try {
            await window.__TAURITAVERN_DEV_SW_READY__;
            while (Date.now() < deadline) {
                if (
                    window.__TAURITAVERN_STARTUP_STAGE__ === 'full'
                    && Boolean(window.SillyTavern?.getContext)
                ) {
                    break;
                }
                await new Promise((resolve) => setTimeout(resolve, 50));
            }
            if (window.__TAURITAVERN_MAIN_READY__) {
                await window.__TAURITAVERN_MAIN_READY__;
            }
            workerOutput = await runWorkerSmoke();
            srcdocInlineScriptResult = await runSameOriginSrcdocInlineScriptSmoke();
            // Allow any deferred/microtask CSP violation events to flush.
            await new Promise((resolve) => setTimeout(resolve, 100));
        } catch (error) {
            errors.push(error instanceof Error ? (error.stack || error.message) : String(error));
        }

        const loadedResources = performance
            .getEntriesByType('resource')
            .map((entry) => {
                try {
                    return new URL(entry.name).pathname;
                } catch {
                    return entry.name;
                }
            });

        window.parent.postMessage({
            type: 'tt:prod-smoke-result',
            cspViolations,
            errors,
            startupStage: window.__TAURITAVERN_STARTUP_STAGE__ ?? null,
            hasSillyTavernContext: Boolean(window.SillyTavern?.getContext),
            hasImportMap: Boolean(document.querySelector('script[type="importmap"]')),
            loadedResources,
            workerOutput,
            srcdocInlineScriptResult,
        }, '*');
    }

    void waitForStartupAndReport();
})();
