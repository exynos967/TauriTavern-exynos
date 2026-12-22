import { TTS_ACTIONS, invokeTtsAction } from '../../../scripts/tauri/ipc/tts-ipc.js';

export function registerTtsRoutes(router, context) {
    for (const action of TTS_ACTIONS) {
        const handle = ({ body }) => invokeTtsAction(action, body, context.safeInvoke);
        router.post('/api/tts/' + action, handle);
        if (!/^(grok|mimo)\//.test(action)) router.post('/api/' + action, handle);
    }
}
