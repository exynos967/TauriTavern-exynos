import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';

import { RunTimelineApp } from './RunTimelineApp';
import { createRunTimelineController } from './RunTimelineController';
import type { TimelineReadInput } from './RunTimelineContract';
import { openReactDialog } from './dialog-host';
import { errorText, readStreamingFps, requireAgentApi } from './host-api';
import { translateAgentSystem as tr } from './i18n';
import {
    loadAgentSystemSettings as loadSettings,
    patchAgentSystemSettings as patchSettings,
    subscribeAgentSystemSettings as subscribeSettings,
} from '../../../tauritavern/agent/agent-system-settings.js';
import {
    getActiveAgentRun,
    retryAgentRunPresentation,
    subscribeAgentRunEvents,
    subscribeAgentRunState,
} from '../../../tauritavern/agent/agent-run-controller.js';
import { resumeAgentRun, retryAgentRunFailure } from '../../../tauritavern/agent/agent-run-retry.js';
import { createStreamingRenderScheduler } from '../../../tauri/perf/streaming-render-policy.js';

const MOUNT_ID = 'ttas_agent_run_timeline_mount';
let historyTimelineDialogCounter = 0;

function reportTimelineError(error: unknown): void {
    console.error('[AgentSystem] Timeline operation failed', error);
    window.toastr?.error?.(errorText(error), tr('agentSystem'));
}

function readEvents(input: TimelineReadInput) {
    return requireAgentApi().readEvents(input);
}

export function openAgentRunTimelineDialog(run: TauriTavernAgentRunSummary): void {
    const runId = run.runId.trim();
    if (!runId) throw new Error('Agent run id is required.');

    let closeDialog: () => void = () => {};
    const controller = createRunTimelineController({
        mode: 'history',
        rootId: `ttas_agent_run_timeline_history_${++historyTimelineDialogCounter}`,
        run: { ...run, runId },
        requestClose: () => closeDialog(),
        deps: { readEvents, reportError: reportTimelineError, tr },
    });
    openReactDialog({
        dialogClassName: 'ttas-dialog ttas-run-history-dialog',
        mountClassName: 'ttas-run-history-dialog-mount',
        elementUnsupportedMessage: tr('runHistoryDialogUnsupported'),
        render: (close) => {
            closeDialog = close;
            return <RunTimelineApp controller={controller} tr={tr} />;
        },
        onDispose: () => {
            controller.dispose();
        },
    });
    void controller.init().catch(error => queueMicrotask(() => { throw error; }));
}

export async function mountAgentRunTimelinePanel(): Promise<void> {
    const sendForm = document.getElementById('send_form');
    if (!(sendForm instanceof HTMLElement) || !(sendForm.parentElement instanceof HTMLElement)) {
        throw new Error(tr('sendFormNotFound'));
    }
    if (document.getElementById(MOUNT_ID)) return;

    const mount = document.createElement('div');
    mount.id = MOUNT_ID;
    mount.className = 'ttas-run-timeline-mount';
    sendForm.parentElement.insertBefore(mount, sendForm);
    const controller = createRunTimelineController({
        mode: 'active',
        deps: {
            readEvents,
            reportError: reportTimelineError,
            tr,
            loadSettings,
            patchSettings,
            subscribeSettings,
            getActiveRun: () => getActiveAgentRun(),
            subscribeRunState: listener => subscribeAgentRunState(listener),
            subscribeRunEvents: listener => subscribeAgentRunEvents(listener),
            liveSource: {
                subscribe: (runId, handler, options) => requireAgentApi().subscribeLiveProjection(runId, handler, options),
                scheduleFrame: createStreamingRenderScheduler(readStreamingFps),
            },
            retryFailure: input => retryAgentRunFailure(input),
            resumeRun: runId => resumeAgentRun(runId),
            retryPresentation: runId => retryAgentRunPresentation(runId),
        },
    });
    const root = createRoot(mount);
    root.render(
        <StrictMode>
            <RunTimelineApp controller={controller} tr={tr} />
        </StrictMode>,
    );
    try {
        await controller.init();
    } catch (error) {
        controller.dispose();
        root.unmount();
        mount.remove();
        throw error;
    }
}
