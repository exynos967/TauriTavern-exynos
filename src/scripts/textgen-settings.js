// Retired Text Completion WebUI backend compatibility stub for third-party extensions.
const RETIRED_MESSAGE = 'TauriTavern: Text Completion WebUI backend has been retired; use Chat Completion.';

export const textgenerationwebui_settings = Object.freeze({});

export function getTextGenGenerationData() {
    throw new Error(RETIRED_MESSAGE);
}

export function generateTextGenWithStreaming() {
    throw new Error(RETIRED_MESSAGE);
}
