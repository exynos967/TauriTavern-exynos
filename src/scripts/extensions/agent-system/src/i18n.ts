import { createSillyTavernTranslator } from '../../../tauri/ui/host';
import { DEFAULT_MESSAGES as DEFAULT_AGENT_MESSAGES } from './i18n-default-messages';
import { TIMELINE_MESSAGES } from './i18n-timeline-messages';

const PREFIX = 'agent_system.';
const DEFAULT_MESSAGES = Object.freeze({
    ...DEFAULT_AGENT_MESSAGES,
    ...TIMELINE_MESSAGES,
});

export type AgentSystemMessageKey = keyof typeof DEFAULT_MESSAGES;
export type AgentSystemMessageParam = string | number | boolean | null | undefined;
export type AgentSystemMessageParams = Readonly<Record<string, AgentSystemMessageParam>>;
export type AgentSystemTr = (key: AgentSystemMessageKey, params?: AgentSystemMessageParams) => string;

const SKILL_ACTION_KEYS: Readonly<Record<string, AgentSystemMessageKey>> = Object.freeze({
    already_installed: 'skillActionAlreadyInstalled',
    installed: 'skillActionInstalled',
    replaced: 'skillActionReplaced',
    skipped: 'skillActionSkipped',
});

export const translateAgentSystem: AgentSystemTr = createSillyTavernTranslator(PREFIX, DEFAULT_MESSAGES);

export function translateSkillInstallAction(action: string): string {
    const normalized = action.trim();
    const key = SKILL_ACTION_KEYS[normalized];
    return key ? translateAgentSystem(key) : normalized;
}
