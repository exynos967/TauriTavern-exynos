// @ts-check

import {
    createActionHandle,
    isPlainObject,
    normalizeOptionalString,
    requireRunId,
} from './api-helpers.js';

/**
 * @param {{ safeInvoke: (command: string, args?: any) => Promise<any> }} deps
 */
export function createAgentRunGuidanceApi({ safeInvoke }) {
    const runHandle = createActionHandle(safeInvoke, 'agent_run_handle');

    async function submitGuidance(input = {}) {
        if (!isPlainObject(input)) {
            throw new Error('Agent submitGuidance input must be an object');
        }

        const runId = requireRunId(input.runId);
        const text = String(input.text || '').trim();
        if (!text) {
            throw new Error('guidance text is required');
        }
        const clientGuidanceId = normalizeOptionalString(input.clientGuidanceId ?? input.client_guidance_id);

        return runHandle('submit_guidance', {
            runId,
            text,
            ...(clientGuidanceId ? { clientGuidanceId } : {}),
        });
    }

    return {
        submitGuidance,
    };
}
