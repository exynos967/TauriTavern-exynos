/**
 * Minimal compatibility shim for third-party SillyTavern extensions that
 * statically import NovelAI symbols (removed from TauriTavern's text backends).
 * Generation entrypoints fail fast instead of degrading silently.
 */
export const novelai_settings = Object.freeze([]);
export const novelai_setting_names = Object.freeze([]);
export const nai_settings = Object.freeze({});

function unsupportedNovelAI() {
    return new Error('NovelAI text generation is not supported in TauriTavern.');
}

export function getNovelGenerationData() {
    throw unsupportedNovelAI();
}

export async function generateNovelWithStreaming() {
    throw unsupportedNovelAI();
}
