import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from 'react';
import { isIdle } from './controller';
import type { AssistantActions, AssistantController } from './host';
import { CopyButton, Icon, isSubmitKey } from './components';
import { tr } from './i18n';

const SUPPORTS_FIELD_SIZING = typeof CSS !== 'undefined' && typeof CSS.supports === 'function' && CSS.supports('field-sizing', 'content');

function MessageEditor({ entry, text, modelReady, controller, actions, onClose }: {
    entry: TauriTavernAgentSessionMessage; text: string; modelReady: boolean; controller: AssistantController; actions: AssistantActions; onClose: () => void;
}) {
    const snapshot = useSyncExternalStore(listener => controller.subscribe(listener), controller.getSnapshot);
    const [draft, setDraft] = useState(text);
    const input = useRef<HTMLTextAreaElement>(null);
    const canSend = isIdle(snapshot) && modelReady && Boolean(draft.trim());
    useEffect(() => {
        input.current?.focus({ preventScroll: true });
        input.current?.setSelectionRange(text.length, text.length);
    }, [text]);
    useLayoutEffect(() => {
        if (SUPPORTS_FIELD_SIZING || !input.current) return;
        input.current.style.height = 'auto';
        input.current.style.height = `${input.current.scrollHeight}px`;
    }, [draft]);
    function submit() {
        // Once sent, a new Run takes this message's place; until then the edit stays open.
        if (canSend) void controller.editMessage(entry.seq, draft).catch(() => { /* The controller reports the failure. */ });
    }
    return <form className="ttia-composer ttia-user-editor" data-message-seq={entry.seq} onSubmit={event => { event.preventDefault(); submit(); }}>
        <textarea ref={input} rows={1} aria-label={tr('editMessage')} value={draft} readOnly={snapshot.startingSessionId !== undefined}
            onChange={event => setDraft(event.target.value)} onKeyDown={event => {
                if (event.key === 'Escape' && !event.nativeEvent.isComposing) { event.preventDefault(); onClose(); }
                if (isSubmitKey(event) && actions.shouldSendOnEnter()) { event.preventDefault(); submit(); }
            }} />
        <div className="ttia-composer-footer">
            <button type="button" className="ttia-icon-button" aria-label={tr('cancel')} title={tr('cancel')} onClick={onClose}><Icon name="xmark" /></button>
            <button type="submit" className="ttia-send" aria-label={tr('resend')} title={tr('resend')} disabled={!canSend}><Icon name="arrow-up" /></button>
        </div>
    </form>;
}

export function UserMessage({ entry, isNew, modelReady, controller, actions, editing, onEditingChange }: {
    entry: TauriTavernAgentSessionMessage; isNew: boolean; modelReady: boolean; controller: AssistantController; actions: AssistantActions;
    editing: boolean; onEditingChange: (editing: boolean) => void;
}) {
    const text = entry.message.parts.filter(part => part.type === 'text').map(part => part.text).join('\n');
    const edit = useRef<HTMLButtonElement>(null);
    const closed = useRef(false);
    useEffect(() => {
        if (editing || !closed.current) return;
        closed.current = false;
        edit.current?.focus({ preventScroll: true });
    }, [editing]);
    if (editing) return <MessageEditor entry={entry} text={text} modelReady={modelReady} controller={controller} actions={actions}
        onClose={() => { closed.current = true; onEditingChange(false); }} />;
    return <div className="ttia-user" data-message-seq={entry.seq} data-new={isNew}>
        <div className="ttia-user-text">{text}</div>
        <div className="ttia-message-actions">
            <CopyButton text={text} copy={actions.copy} />
            <button type="button" ref={edit} className="ttia-icon-button" aria-label={tr('editMessage')} title={tr('editMessage')} onClick={() => onEditingChange(true)}><Icon name="pen" /></button>
        </div>
    </div>;
}
