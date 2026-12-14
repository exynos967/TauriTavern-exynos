import { AgentSystemPanelApp } from './AgentSystemPanelApp';
import { createAgentSystemPanelController } from './AgentSystemPanelController';
import { CHAT_COMPLETION_PRESET_API_ID } from './AgentSystemPanelContract';
import { createRunHistoryController, type RunHistoryListInput } from './RunHistoryController';
import { createRunRetentionController } from './RunRetentionController';
import { openReactDialog } from './dialog-host';
import {
    confirmAction,
    errorText,
    reportAgentSystemError,
    requireAgentApi,
    requireHostApi,
    requireSillyTavernContext,
} from './host-api';
import { translateAgentSystem as tr } from './i18n';
import {
    listSavedModelTargets,
    saveModelTargetAsLlmConnection,
    subscribeModelTargetChanges,
} from './model-target-connection';
import { isPlainObject } from './plain-object';
import { openAgentRunTimelineDialog } from './run-timeline-panel';
import { deliverBlob } from '../../../file-export.js';
import {
    loadAgentSystemSettings as loadSettings,
    patchAgentSystemSettings as patchSettings,
} from '../../../tauritavern/agent/agent-system-settings.js';
import { subscribeAgentProfilesChanged } from '../../../tauritavern/agent/agent-profile-events.js';
import { subscribeLlmConnectionsChanged } from '../../../tauritavern/agent/llm-connection-events.js';
import { resumeAgentRun } from '../../../tauritavern/agent/agent-run-retry.js';

let activePanel: HTMLDialogElement | null = null;

type SillyTavernPresetManager = {
    getAllPresets: () => string[];
    findPreset: (name: string) => unknown;
};

function listPresetOptions(): string[] {
    const context = requireSillyTavernContext() as {
        getPresetManager?: (apiId: string) => SillyTavernPresetManager | null | undefined;
    };
    const manager = context.getPresetManager?.(CHAT_COMPLETION_PRESET_API_ID);
    if (!manager) {
        throw new Error(tr('presetManagerUnavailable'));
    }
    return manager
        .getAllPresets()
        .map((name) => String(name || '').trim())
        .filter((name) => name && manager.findPreset(name) !== 'gui')
        .sort((a, b) => a.localeCompare(b));
}

async function currentChatRunFilter(): Promise<{ chatRef: TauriTavernChatRef; stableChatId: string }> {
    const chat = requireHostApi('chat');
    const chatRef = chat.current.ref();
    if (!isPlainObject(chatRef)) {
        throw new Error('agent.run_history_current_chat_invalid: current chat ref must be an object');
    }
    const stableChatId = await chat.current.handle().stableId();
    if (typeof stableChatId !== 'string' || stableChatId.length === 0) {
        throw new Error('agent.run_history_current_chat_invalid: stableChatId must be a non-empty string');
    }
    return { chatRef, stableChatId };
}

function requireRetentionApi(): TauriTavernAgentRetentionApi {
    const agent = requireHostApi('agent');
    const api = agent.retention;
    if (typeof api?.readSettings !== 'function'
        || typeof api.updateSettings !== 'function'
        || typeof api.planPrune !== 'function'
        || typeof api.applyPrune !== 'function') {
        throw new Error(tr('hostAgentRetentionApiUnavailable'));
    }
    return api;
}

export function openAgentSystemPanel(): void {
    if (activePanel?.open) {
        activePanel.focus();
        return;
    }

    let closeDialog: () => void = () => {};

    const runHistory = createRunHistoryController({
        listRuns: (input: RunHistoryListInput) => {
            const agent = requireHostApi('agent');
            return agent.listRuns(input);
        },
        currentChatRunFilter,
        async resumeRun(runId) {
            closeDialog();
            try {
                return await resumeAgentRun(runId);
            } catch (error) {
                reportAgentSystemError(error);
                throw error;
            }
        },
        openRun: (run) => {
            try {
                openAgentRunTimelineDialog(run);
            } catch (error) {
                console.error('[AgentSystem] Failed to open Agent run timeline', error);
                window.toastr?.error?.(errorText(error), tr('agentSystem'));
            }
        },
    });

    const runRetention = createRunRetentionController({
        getRetentionApi: requireRetentionApi,
        confirmAction,
        notifySuccess: (message) => window.toastr?.success?.(message, tr('agentSystem')),
        notifyWarning: (message) => window.toastr?.warning?.(message, tr('agentSystem')),
        tr,
    });

    const controller = createAgentSystemPanelController({
        loadSettings,
        patchSettings,
        getProfilesApi: () => requireAgentApi().profiles,
        listTools: async (options) => {
            const api = requireAgentApi().tools;
            if (typeof api?.list !== 'function') {
                throw new Error(tr('hostAgentToolApiUnavailable'));
            }
            const result = await api.list(options);
            return {
                tools: result.tools,
                diagnostics: Array.isArray(result.diagnostics) ? result.diagnostics : [],
            };
        },
        listPresetOptions,
        listModelTargets: listSavedModelTargets,
        saveModelTargetConnection: saveModelTargetAsLlmConnection,
        subscribeProfilesChanged: subscribeAgentProfilesChanged,
        subscribeModelTargetsChanged: subscribeModelTargetChanges,
        subscribeLlmConnectionsChanged,
        confirmAction,
        downloadBlob: (blob, fileName) => deliverBlob(blob, fileName),
        notifyError: reportAgentSystemError,
        notifyWarning: (message) => window.toastr?.warning?.(message),
        notifySuccess: (message) => window.toastr?.success?.(message),
        onRunsTabActivated: () => {
            void runHistory.refresh();
            void runRetention.refresh();
        },
        tr,
    });

    let dialog: HTMLDialogElement | null = null;
    dialog = openReactDialog({
        dialogClassName: 'ttas-dialog',
        mountClassName: 'ttas-popup-mount',
        elementUnsupportedMessage: tr('agentSystemElementUnsupported'),
        showModalUnsupportedMessage: tr('agentSystemDialogUnsupported'),
        render: (close) => {
            closeDialog = close;
            return (
                <AgentSystemPanelApp
                    controller={controller}
                    runHistory={runHistory}
                    runRetention={runRetention}
                    tr={tr}
                    onRequestClose={close}
                />
            );
        },
        onDispose: () => {
            controller.dispose();
            runHistory.dispose();
            runRetention.dispose();
            if (activePanel === dialog) {
                activePanel = null;
            }
        },
    });
    activePanel = dialog;

    // The composition root owns one initialization. The controller reports
    // failures; the asynchronous rethrow also feeds the dev-log capture.
    void controller.init().catch((error: unknown) => {
        queueMicrotask(() => {
            throw error;
        });
    });
}
