// The test server serves src/ at the origin root, as the native host serves it to the WebView. Frontend code is
// loaded from there, never bundled into the test.

/**
 * @param {string} path relative to src/
 * @param {Window} [realm]
 * @returns {Promise<unknown>}
 */
export function importFrontend(path, realm = window) {
    return realm.eval(`import(${JSON.stringify(`/${path}`)})`);
}

export async function frontendText(path) {
    const response = await fetch(`/${path}`);
    if (!response.ok) throw new Error(`No frontend file at ${path}: ${response.status}`);
    return response.text();
}

export function captureBrowserErrors(window) {
    const errors = [];
    const failed = Promise.withResolvers();
    const record = error => { errors.push(error); failed.reject(error); };
    window.addEventListener('error', event => record(event.error ?? event.message));
    window.addEventListener('unhandledrejection', event => record(event.reason));
    return { errors, failed: failed.promise };
}
