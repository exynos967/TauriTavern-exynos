/* eslint-disable @typescript-eslint/no-explicit-any, @typescript-eslint/no-unsafe-assignment, @typescript-eslint/no-unsafe-member-access, @typescript-eslint/no-unsafe-argument, @typescript-eslint/no-unsafe-call, @typescript-eslint/no-unsafe-return, react-hooks/set-state-in-effect */
import { useEffect, useState } from 'react';
import type { EngineOptions } from './WorldInfoEngineContract';

export function EntryDetailPane({ entry, book, engine, onSaved }: { entry: any; book: string; engine: EngineOptions['engine']; onSaved: () => void }) {
    const [draft, setDraft] = useState(''); const [saving, setSaving] = useState(false); const [error, setError] = useState('');
    useEffect(() => setDraft(entry?.l1Card ?? ''), [entry]);
    if (!entry) return <article>Select an entry to inspect it.</article>;
    const save = async () => { setSaving(true); setError(''); try { await engine.updateEntryL1({ bookName: book, uid: entry.uid, l1Card: draft, source: 'manual' }); onSaved(); } catch (reason) { setError(String(reason)); } finally { setSaving(false); } };
    return <article className="tt-wie-detail"><h3>{entry.l0Line}</h3><label>L1 summary card<textarea value={draft} onChange={event => setDraft(event.target.value)} /></label><button disabled={saving} onClick={() => void save()}>{saving ? 'Saving…' : 'Save L1'}</button>{error && <output role="alert">{error}</output>}{entry.tokenCount <= 250 && <p>Short entries (250 tokens or fewer) always retain their original L2 text as L1 on the backend.</p>}<details><summary>L2 original text</summary><pre>{entry.content}</pre></details></article>;
}
/* eslint-disable @typescript-eslint/no-explicit-any, @typescript-eslint/no-unsafe-assignment, @typescript-eslint/no-unsafe-member-access, @typescript-eslint/no-unsafe-argument, @typescript-eslint/no-unsafe-call, @typescript-eslint/no-unsafe-return */
