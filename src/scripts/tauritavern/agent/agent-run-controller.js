import { presentAgentRunFailure } from './agent-error-presenter.js';

const AGENT_RUN_STATE_CHANGED = 'tauritavern-agent-run-state-changed';
export const AGENT_RUN_STATE_CHANGED_EVENT = AGENT_RUN_STATE_CHANGED;
const AGENT_RUN_EVENT = 'tauritavern-agent-run-event';
const TERMINAL_EVENTS = new Set(['run_completed', 'run_partial_success', 'run_cancelled', 'run_failed']);

let activeRun = null;
let startingRun = false;
let guidanceSequence = 0;

function requireAgentApi() {
    const agent = window.__TAURITAVERN__?.api?.agent;
    if (!agent) {
        throw new Error('TauriTavern Agent API is unavailable');
    }
    return agent;
}

function emitRunStateChanged(lastEvent = null, presentationError = '') {
    window.dispatchEvent(new CustomEvent(AGENT_RUN_STATE_CHANGED, {
        detail: {
            activeRun,
            lastEvent,
            presentationError,
        },
    }));
}

function emitRunEvent(event) {
    window.dispatchEvent(new CustomEvent(AGENT_RUN_EVENT, {
        detail: { event },
    }));
}

function errorFromRunEvent(event) {
    const presentation = presentAgentRunFailure(event);
    const error = new Error(presentation.message);
    error.name = 'AgentRunError';
    error.event = event;
    error.agentErrorCode = presentation.code;
    error.userMessage = presentation.message;
    error.technicalMessage = presentation.technicalMessage;
    error.retryable = presentation.retryable;
    error.userRetryable = presentation.userRetryable;
    return error;
}

export function getActiveAgentRun() {
    return activeRun;
}

export function hasActiveAgentRun() {
    return Boolean(activeRun?.runId);
}

export async function cancelActiveAgentRun() {
    if (!activeRun?.runId) {
        return false;
    }

    await requireAgentApi().cancel(activeRun.runId);
    return true;
}

export async function retryAgentRunPresentation(runId) {
    await requireAgentApi().settleChatPresentation({ runId });
    emitRunStateChanged();
}

export async function submitGuidanceToActiveAgentRun(text) {
    const runId = String(activeRun?.runId || '').trim();
    if (!runId) {
        throw new Error('agent.guidance_active_run_missing: no active Agent run');
    }

    return requireAgentApi().submitGuidance({
        runId,
        text,
        clientGuidanceId: createClientGuidanceId(),
    });
}

export async function startAndWaitForAgentRun(input) {
    return runAndWait(agent => agent.startRunWithPromptSnapshot(input));
}

export async function resumeAndWaitForAgentRun(input, abortController = null) {
    return runAndWait(agent => agent.resume(input), abortController);
}

async function runAndWait(start, abortController = null) {
    if (abortController?.signal.aborted) return;
    if (activeRun || startingRun) throw new Error('An Agent run is already active');
    const agent = requireAgentApi();
    startingRun = true;
    let handle;
    try {
        handle = await start(agent);
    } catch (error) {
        if (error?.name === 'AbortError') return;
        throw error;
    } finally {
        startingRun = false;
    }
    activeRun = handle;
    emitRunStateChanged();

    return new Promise((resolve, reject) => {
        let stop = () => {};

        const clearActiveRun = (lastEvent = null, presentationError = '') => {
            abortController?.removeEventListener('abort', cancel);
            activeRun = null;
            emitRunStateChanged(lastEvent, presentationError);
        };
        const onError = error => {
            stop();
            clearActiveRun();
            reject(error);
        };
        const cancel = () => { void agent.cancel({ runId: handle.runId }).catch(onError); };

        try {
            stop = agent.subscribe(handle.runId, (event) => {
                emitRunEvent(event);

                if (!TERMINAL_EVENTS.has(event?.type)) {
                    return;
                }

                stop();
                void agent.settleChatPresentation(handle).then(() => {
                    clearActiveRun(event);

                    if (event.type === 'run_failed') {
                        reject(errorFromRunEvent(event));
                        return;
                    }

                    resolve({
                        handle,
                        terminalEvent: event,
                    });
                }).catch((error) => {
                    clearActiveRun(event, String(error?.message ?? error));
                    reject(error);
                });
            }, {
                afterSeq: handle.afterSeq ?? 0,
                onError,
            });
            abortController?.addEventListener('abort', cancel);
            // A slash command can be stopped while the backend is admitting the run.
            if (abortController?.signal.aborted) cancel();
        } catch (error) {
            clearActiveRun();
            reject(error);
        }
    });
}

function createClientGuidanceId() {
    const randomId = globalThis.crypto?.randomUUID?.();
    if (randomId) {
        return `client_guidance_${randomId}`;
    }

    guidanceSequence += 1;
    return `client_guidance_${Date.now()}_${guidanceSequence}`;
}

export function subscribeAgentRunState(listener) {
    const handler = (event) => listener(event.detail);
    window.addEventListener(AGENT_RUN_STATE_CHANGED, handler);
    return () => window.removeEventListener(AGENT_RUN_STATE_CHANGED, handler);
}

export function subscribeAgentRunEvents(listener) {
    const handler = (event) => listener(event.detail.event);
    window.addEventListener(AGENT_RUN_EVENT, handler);
    return () => window.removeEventListener(AGENT_RUN_EVENT, handler);
}
