import type { Tr } from './AgentSystemPanelContract';

export type RunTitleTarget = {
    chatRef: TauriTavernChatRef;
    stableChatId: string;
};

export type FormatRunTitleOptions = {
    includeChatFileName?: boolean;
    fallbackEmptyGroupToStableId?: boolean;
};

export function stripChatFileName(value: string): string {
    return value
        .trim()
        .replace(/\.(jsonl?|chat)$/i, '');
}

export function shortValue(value: string): string {
    const text = value.trim();
    return text.length <= 14 ? text : `${text.slice(0, 10)}...`;
}

export function formatRunTitle(
    run: RunTitleTarget,
    tr: Tr,
    options: FormatRunTitleOptions = {},
): string {
    const ref = run.chatRef;
    if (ref.kind === 'character') {
        const characterId = ref.characterId.trim();
        const fileName = stripChatFileName(ref.fileName);
        if (options.includeChatFileName && characterId && fileName && characterId !== fileName) {
            return `${characterId} / ${fileName}`;
        }
        return characterId || fileName || tr('runHistoryUnknownChat');
    }
    if (ref.kind === 'group') {
        if (ref.chatId) {
            return tr('runHistoryGroupTitle', { id: ref.chatId });
        }
        if (!options.fallbackEmptyGroupToStableId) {
            return tr('runHistoryUnknownChat');
        }
    }
    return run.stableChatId ? shortValue(run.stableChatId) : tr('runHistoryUnknownChat');
}
