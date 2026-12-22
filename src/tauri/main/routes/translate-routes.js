import { translateText } from '../../../scripts/tauri/ipc/translate-ipc.js';

export function registerTranslateRoutes(router, context, { textResponse }) {
    for (const provider of ['google', 'libre', 'lingva', 'deepl', 'deeplx', 'onering']) {
        router.post('/api/translate/' + provider, async ({ body }) =>
            textResponse(await translateText(provider, body, context.safeInvoke)));
    }
}
