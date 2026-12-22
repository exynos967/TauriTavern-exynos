// Retired NovelAI Text Completion backend compatibility stub for third-party extensions.
const RETIRED_MESSAGE = 'TauriTavern: NovelAI Text Completion backend has been retired; use Chat Completion.';

export const nai_settings = Object.freeze({});

export function getNovelGenerationData() {
    throw new Error(RETIRED_MESSAGE);
}

export function generateNovelWithStreaming() {
    throw new Error(RETIRED_MESSAGE);
}
