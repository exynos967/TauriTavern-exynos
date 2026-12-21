import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';

import { assertMountElement, assertTranslator } from '../../ui/mount';
import { formatBytes } from '../format-bytes.js';

/**
 * Sync progress popup island. `setting-panel/sync-listeners.js` owns the sync:job
 * event listener and the popup lifecycle, and pushes state through `update()`;
 * this root only projects the latest snapshot into DOM and holds no state of
 * its own beyond the current projection.
 */

export type SyncProgressPayload = {
    direction?: string | null;
    phase?: string | null;
    files_done?: number | null;
    files_total?: number | null;
    bytes_done?: number | null;
    bytes_total?: number | null;
    current_path?: string | null;
};

export type SyncProgressState = {
    title?: string | null;
    payload?: SyncProgressPayload | null;
};

export type SyncProgressOptions = SyncProgressState & {
    tr: (key: string) => string;
};

export type SyncProgressHandle = {
    update(next: SyncProgressState): void;
    unmount(): void;
};

type SyncProgressViewProps = {
    title: string;
    payload: SyncProgressPayload;
    tr: (key: string) => string;
};

function finalizingHint(
    phase: string,
    filesDone: number,
    filesTotal: number,
    tr: (key: string) => string,
): string {
    if (filesTotal <= 0 || filesDone < filesTotal) {
        return '';
    }
    if (phase === 'Uploading') {
        return tr('Transfer buffered; waiting for the server to write and commit...');
    }
    if (phase === 'Downloading' || phase === 'Deleting') {
        return tr('Transfer finished; applying changes to local database...');
    }
    return '';
}

function SyncProgressView({ title, payload, tr }: SyncProgressViewProps) {
    const direction = payload.direction || null;
    const phase = payload.phase || 'Starting';
    const filesDone = Number(payload.files_done) || 0;
    const filesTotal = Number(payload.files_total) || 0;
    const phaseText = direction
        ? `${tr('Phase')}: ${tr(direction)} / ${tr(phase)}`
        : `${tr('Phase')}: ${tr(phase)}`;
    const countsText = `${tr('Files')}: ${filesDone}/${filesTotal}`;
    const bytesText = `${tr('Bytes')}: ${formatBytes(Number(payload.bytes_done) || 0)}/${formatBytes(Number(payload.bytes_total) || 0)}`;
    const currentPath = payload.current_path || '';
    const hint = finalizingHint(phase, filesDone, filesTotal, tr);

    return (
        <div className="tt-sync-progress-root">
            <b>{tr(title)}</b>
            <div>{phaseText}</div>
            <div>{countsText}</div>
            <div>{bytesText}</div>
            <div className="tt-sync-progress-current">
                {currentPath ? `${tr('Current')}: ${currentPath}` : ''}
            </div>
            {hint ? <div className="tt-sync-progress-hint">{hint}</div> : null}
        </div>
    );
}

export function mountTauriTavernSyncProgressApp(
    mount: unknown,
    options: Partial<SyncProgressOptions> | undefined,
): SyncProgressHandle {
    const element = assertMountElement(mount, 'TauriTavern Sync progress mount element is required');
    assertTranslator(options?.tr, 'TauriTavern Sync progress translator is required');
    const { tr } = options;

    let current = {
        title: options.title || 'Sync progress',
        payload: options.payload || {},
    };
    const root = createRoot(element);

    function render(): void {
        root.render(
            <StrictMode>
                <SyncProgressView title={current.title} payload={current.payload} tr={tr} />
            </StrictMode>,
        );
    }

    render();

    return {
        update(next) {
            // The listener pushes whole snapshots; only provided fields replace
            // the projection, everything else keeps its previous value.
            if (next.title) {
                current = { ...current, title: next.title };
            }
            if (next.payload) {
                current = { ...current, payload: next.payload };
            }
            render();
        },
        unmount() {
            root.unmount();
        },
    };
}
