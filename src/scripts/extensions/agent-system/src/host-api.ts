import {
    errorText as sharedErrorText,
    getSillyTavernContext,
    requireHostApi as sharedRequireHostApi,
    requireSillyTavernContext as sharedRequireSillyTavernContext,
    waitForHostReady as sharedWaitForHostReady,
} from '../../../tauri/ui/host';
import { translateAgentSystem as tr } from './i18n';

type SillyTavernPopupContext = {
    Popup?: {
        show?: {
            confirm?: (title: string | null, message: string) => unknown;
        };
    };
    POPUP_RESULT?: { AFFIRMATIVE: unknown };
};

const PANEL_STYLE_ID = 'tauritavern-agent-panel-style';
const PANEL_STYLE_HREF = '/scripts/extensions/agent-system/panel-popup.css';

export function ensureAgentPanelStylesheet(): void {
    if (typeof document === 'undefined' || document.getElementById(PANEL_STYLE_ID)) {
        return;
    }
    const link = document.createElement('link');
    link.id = PANEL_STYLE_ID;
    link.rel = 'stylesheet';
    link.href = PANEL_STYLE_HREF;
    document.head.appendChild(link);
}

export function waitForHostReady(): Promise<void> {
    return sharedWaitForHostReady(tr('hostReadyUnavailable'));
}

export function requireHostApi<K extends keyof TauriTavernHostApi>(name: K): NonNullable<TauriTavernHostApi[K]> {
    return sharedRequireHostApi(name, tr('hostApiUnavailable', { name }));
}

export function requireAgentApi(): TauriTavernAgentApi {
    const agent = requireHostApi('agent');
    if (!agent.profiles) {
        throw new Error(tr('hostAgentProfileApiUnavailable'));
    }
    return agent;
}

export function requireSkillApi(): TauriTavernSkillApi {
    return requireHostApi('skill');
}

export function loadCodeMirrorEditor() {
    // Keep the initialized host module shared with the unbundled frontend.
    const url = '/scripts/tauri/codemirror-editor.js';
    return import(url /* webpackIgnore: true */) as Promise<typeof import('../../../tauri/codemirror-editor.js')>;
}

export function requireLlmConnectionsApi(): TauriTavernLlmConnectionsApi {
    return requireHostApi('llmConnections');
}

export function requireSillyTavernContext(): unknown {
    return sharedRequireSillyTavernContext(tr('sillyTavernContextUnavailable'));
}

/** The user's streaming FPS setting, which paces every streaming preview. */
let cachedContextGetter: unknown = null;
let cachedPowerUserSettings: { streaming_fps: unknown } | null = null;

export function readStreamingFps(): unknown {
    const getter = (window as { SillyTavern?: { getContext?: unknown } }).SillyTavern?.getContext;
    if (cachedPowerUserSettings === null || getter !== cachedContextGetter) {
        cachedContextGetter = getter;
        cachedPowerUserSettings = (requireSillyTavernContext() as { powerUserSettings: { streaming_fps: unknown } }).powerUserSettings;
    }
    return cachedPowerUserSettings.streaming_fps;
}

export async function confirmAction(message: string): Promise<boolean> {
    const context = getSillyTavernContext<SillyTavernPopupContext>();
    const Popup = context?.Popup;
    const POPUP_RESULT = context?.POPUP_RESULT;
    if (!Popup?.show?.confirm || !POPUP_RESULT) {
        throw new Error(tr('hostPopupApiUnavailable'));
    }

    return await Popup.show.confirm(null, message) === POPUP_RESULT.AFFIRMATIVE;
}

export function clone<T>(value: T): T {
    return structuredClone(value);
}

export function prettyJson(value: unknown): string {
    return JSON.stringify(value, null, 2);
}

export function errorText(error: unknown): string {
    return sharedErrorText(error, tr('unknownError'));
}

export function reportAgentSystemError(error: unknown): string {
    const message = errorText(error);
    console.error('[AgentSystem]', error);
    window.toastr?.error?.(message);
    return message;
}
