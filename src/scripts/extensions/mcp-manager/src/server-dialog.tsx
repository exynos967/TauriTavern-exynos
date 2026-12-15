import { flushSync } from 'react-dom';
import {
    useEffect,
    useImperativeHandle,
    useRef,
    useState,
    type ReactNode,
    type Ref,
} from 'react';

import { createConfirmPopup, errorText, isPopupAffirmative, tr } from './host';
import { showReactPopup } from './react-popup';

function isHttpUrl(value: string): boolean {
    try {
        const url = new URL(value);
        return url.protocol === 'http:' || url.protocol === 'https:';
    } catch {
        return false;
    }
}

/** `SavedValue` is what stands for a header value the host holds: `null` for a saved server, nothing for a new one. */
type ServerDraft<SavedValue extends null = never> = {
    displayName: string;
    endpoint: string;
    headers: Record<string, string | SavedValue>;
    protocolVersion: TauriTavernMcpProtocolVersion;
};

type HeaderRow<SavedValue extends null> = {
    id: number;
    name: string;
    value: string;
    savedValue: SavedValue | undefined;
};

type ServerDialogHandle = {
    focusActive: () => void;
    submit: () => Promise<boolean>;
};

const PROTOCOL_VERSIONS: TauriTavernMcpProtocolVersion[] = [
    'auto',
    '2026-07-28',
    '2025-11-25',
    '2025-06-18',
    '2025-03-26',
];

const JSON_PLACEHOLDER = '{\n  "exa": {\n    "url": "https://mcp.exa.ai/mcp",\n    "headers": { "x-api-key": "YOUR_EXA_API_KEY" }\n  }\n}';

function parseProtocolVersion(value: unknown): TauriTavernMcpProtocolVersion {
    const version = value ?? 'auto';
    if (typeof version !== 'string' || !PROTOCOL_VERSIONS.includes(version as TauriTavernMcpProtocolVersion)) {
        throw new Error('unsupported protocol version');
    }
    return version as TauriTavernMcpProtocolVersion;
}

function jsonObject(value: unknown, label: string): Record<string, unknown> {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
        throw new Error(`${label} must be an object`);
    }
    return value as Record<string, unknown>;
}

export function parseMcpServerJson(raw: string): ServerDraft {
    const root = jsonObject(JSON.parse(raw), 'root');
    const servers = Object.prototype.hasOwnProperty.call(root, 'mcpServers')
        ? jsonObject(root.mcpServers, 'mcpServers')
        : root;
    const entries = Object.entries(servers);
    if (entries.length !== 1) {
        throw new Error('configuration must contain exactly one server');
    }

    const entry = entries.pop();
    if (!entry) {
        throw new Error('configuration must contain exactly one server');
    }
    const [rawName, rawConfig] = entry;
    const displayName = rawName.trim();
    const config = jsonObject(rawConfig, displayName || 'server');
    const endpoint = typeof config.url === 'string' ? config.url.trim() : '';
    if (!displayName) {
        throw new Error('server name is required');
    }
    if (!isHttpUrl(endpoint)) {
        throw new Error('server url must be an HTTP(S) URL');
    }
    if (config.type !== undefined) {
        if (typeof config.type !== 'string') {
            throw new Error('transport type must be a string');
        }
        const transport = config.type.toLowerCase();
        if (!['http', 'streamable-http', 'streamable_http'].includes(transport)) {
            throw new Error(`unsupported transport type: ${config.type}`);
        }
    }

    const rawHeaders = config.headers === undefined ? {} : jsonObject(config.headers, 'headers');
    const headers = Object.fromEntries(Object.entries(rawHeaders).map(([name, value]) => {
        if (typeof value !== 'string') {
            throw new Error(`header ${name} must be a string`);
        }
        return [name, value];
    }));
    return {
        displayName,
        endpoint,
        headers,
        protocolVersion: parseProtocolVersion(config.protocolVersion),
    };
}

type ServerDialogProps<Result, SavedValue extends null> = {
    server?: ServerDraft<SavedValue> | undefined;
    save: (draft: ServerDraft<SavedValue>) => Promise<Result>;
    onSaved: (result: Result) => void;
    ref: Ref<ServerDialogHandle>;
};

function ServerDialog<Result, SavedValue extends null = never>({
    server,
    save,
    onSaved,
    ref,
}: ServerDialogProps<Result, SavedValue>): ReactNode {
    const [mode, setMode] = useState<'manual' | 'json'>('manual');
    const [displayName, setDisplayName] = useState(server?.displayName ?? '');
    const [endpoint, setEndpoint] = useState(server?.endpoint ?? '');
    const [protocolVersion, setProtocolVersion] = useState<TauriTavernMcpProtocolVersion>(
        server?.protocolVersion ?? 'auto',
    );
    const [headerRows, setHeaderRows] = useState<HeaderRow<SavedValue>[]>(() =>
        Object.entries(server?.headers ?? {}).map(([name, rawValue], index) => {
            const savedValue = typeof rawValue === 'string' ? undefined : rawValue;
            return {
                id: index + 1,
                name,
                value: rawValue ?? '',
                savedValue,
            };
        }),
    );
    const nextRowId = useRef(Object.keys(server?.headers ?? {}).length + 1);
    const [advancedOpen, setAdvancedOpen] = useState(
        () => server !== undefined
            && (Object.keys(server.headers).length > 0 || server.protocolVersion !== 'auto'),
    );
    const [error, setError] = useState('');
    const [busy, setBusy] = useState(false);

    const nameRef = useRef<HTMLInputElement>(null);
    const jsonRef = useRef<HTMLTextAreaElement>(null);
    const focusHeaderRowId = useRef<number | null>(null);
    const headerNameRefs = useRef(new Map<number, HTMLInputElement>());

    useEffect(() => {
        if (focusHeaderRowId.current === null) {
            return;
        }
        const targetId = focusHeaderRowId.current;
        focusHeaderRowId.current = null;
        headerNameRefs.current.get(targetId)?.focus();
    }, [headerRows]);

    function switchMode(next: 'manual' | 'json'): void {
        setMode(next);
        queueMicrotask(() => (next === 'manual' ? nameRef.current : jsonRef.current)?.focus());
    }

    function addHeader(): void {
        const id = nextRowId.current++;
        focusHeaderRowId.current = id;
        setHeaderRows(rows => [...rows, { id, name: '', value: '', savedValue: undefined }]);
    }

    function updateHeader(id: number, field: 'name' | 'value', nextValue: string): void {
        setHeaderRows(rows => rows.map(row => (row.id === id ? { ...row, [field]: nextValue } : row)));
    }

    function removeHeader(id: number): void {
        headerNameRefs.current.delete(id);
        setHeaderRows(rows => rows.filter(row => row.id !== id));
    }

    function manualDraft(): ServerDraft<SavedValue> {
        const name = displayName.trim();
        const target = endpoint.trim();
        if (!name) {
            throw new Error(tr('nameRequired'));
        }
        if (!isHttpUrl(target)) {
            throw new Error(tr('endpointInvalid'));
        }
        return {
            displayName: name,
            endpoint: target,
            headers: Object.fromEntries(headerRows.map(({ name, value, savedValue }) => (
                [name, savedValue !== undefined && value === '' ? savedValue : value]
            ))),
            protocolVersion: parseProtocolVersion(protocolVersion),
        };
    }

    useImperativeHandle(ref, () => ({
        focusActive: () => (mode === 'manual' ? nameRef.current : jsonRef.current)?.focus(),
        submit: async () => {
            let draft: ServerDraft<SavedValue>;
            try {
                draft = mode === 'manual'
                    ? manualDraft()
                    : parseMcpServerJson(jsonRef.current?.value ?? '');
            } catch (cause) {
                const message = errorText(cause, tr('unknownError'));
                flushSync(() => {
                    setAdvancedOpen(true);
                    setError(mode === 'json' ? tr('jsonInvalid', { message }) : message);
                });
                return false;
            }

            flushSync(() => {
                setError('');
                setBusy(true);
            });
            try {
                onSaved(await save(draft));
                return true;
            } catch (cause) {
                flushSync(() => {
                    setError(errorText(cause, tr('unknownError')));
                });
                return false;
            } finally {
                flushSync(() => {
                    setBusy(false);
                });
            }
        },
    }));

    return (
        <div className="tt-mcp-add-form">
            <h3>{tr(server ? 'editServerTitle' : 'addServerTitle')}</h3>

            {!server && (
                <div className="tt-mcp-seg tt-mcp-add-tabs" role="radiogroup" aria-label={tr('inputMode')}>
                    {([
                        ['manual', tr('manual'), 'fa-pen-to-square'],
                        ['json', tr('json'), 'fa-code'],
                    ] as const).map(([value, label, icon]) => (
                        <label key={value} className={mode === value ? 'is-selected' : undefined}>
                            <input
                                type="radio"
                                name="tt-mcp-add-mode"
                                value={value}
                                checked={mode === value}
                                disabled={busy}
                                onChange={() => switchMode(value)}
                            />
                            <span className="tt-mcp-seg-text">
                                <i className={`fa-solid ${icon}`} aria-hidden="true" />
                                {label}
                            </span>
                        </label>
                    ))}
                </div>
            )}

            <div className="tt-mcp-add-pane" hidden={!server && mode !== 'manual'}>
                <label htmlFor="tt-mcp-add-name">{tr('displayName')}</label>
                <input
                    ref={nameRef}
                    id="tt-mcp-add-name"
                    className="text_pole result-control"
                    data-result="1"
                    data-result-event="submit"
                    type="text"
                    placeholder={tr('displayNamePlaceholder')}
                    autoComplete="off"
                    disabled={busy}
                    value={displayName}
                    onChange={event => setDisplayName(event.currentTarget.value)}
                />

                <label htmlFor="tt-mcp-add-endpoint">{tr('endpoint')}</label>
                <input
                    id="tt-mcp-add-endpoint"
                    className="text_pole result-control"
                    data-result="1"
                    data-result-event="submit"
                    type="text"
                    inputMode="url"
                    placeholder="http://127.0.0.1:3000/mcp"
                    autoComplete="off"
                    aria-describedby="tt-mcp-add-endpoint-hint"
                    disabled={busy}
                    value={endpoint}
                    onChange={event => setEndpoint(event.currentTarget.value)}
                />
                <small id="tt-mcp-add-endpoint-hint" className="tt-mcp-add-hint">{tr('endpointHint')}</small>
                {!server && <small className="tt-mcp-add-hint">{tr('newServerNote')}</small>}

                {/* Keep tt-mcp-advanced separate from tt-mcp-details so form controls retain base sizing. */}
                <details
                    className="tt-mcp-advanced"
                    open={advancedOpen}
                    onToggle={event => setAdvancedOpen(event.currentTarget.open)}
                >
                    <summary>{tr('advanced')}</summary>
                    <label htmlFor="tt-mcp-protocol-version">{tr('protocolVersion')}</label>
                    <select
                        id="tt-mcp-protocol-version"
                        className="text_pole"
                        aria-describedby="tt-mcp-protocol-version-hint"
                        disabled={busy}
                        value={protocolVersion}
                        onChange={event => setProtocolVersion(parseProtocolVersion(event.currentTarget.value))}
                    >
                        {PROTOCOL_VERSIONS.map(version => (
                            <option key={version} value={version}>
                                {version === 'auto' ? tr('protocolAuto') : version}
                            </option>
                        ))}
                    </select>
                    <small id="tt-mcp-protocol-version-hint" className="tt-mcp-add-hint">{tr('protocolHint')}</small>

                    <div className="tt-mcp-header-head">
                        <span>{tr('customHeaders')}</span>
                        <button
                            type="button"
                            className="menu_button menu_button_icon"
                            disabled={busy}
                            onClick={addHeader}
                        >
                            <i className="fa-solid fa-plus" aria-hidden="true" />
                            <span>{tr('addHeader')}</span>
                        </button>
                    </div>
                    <div className="tt-mcp-header-list">
                        {headerRows.map(row => (
                            <div key={row.id} className="tt-mcp-header-row">
                                <input
                                    ref={element => {
                                        if (element) {
                                            headerNameRefs.current.set(row.id, element);
                                        } else {
                                            headerNameRefs.current.delete(row.id);
                                        }
                                    }}
                                    type="text"
                                    className="text_pole"
                                    placeholder="x-api-key"
                                    autoComplete="off"
                                    aria-label={tr('headerName')}
                                    readOnly={row.savedValue !== undefined}
                                    disabled={busy}
                                    value={row.name}
                                    onChange={event => updateHeader(row.id, 'name', event.currentTarget.value)}
                                />
                                <input
                                    type="password"
                                    className="text_pole"
                                    placeholder={tr(row.savedValue === undefined ? 'headerValue' : 'headerValueSaved')}
                                    autoComplete="off"
                                    aria-label={tr('headerValue')}
                                    disabled={busy}
                                    value={row.value}
                                    onChange={event => updateHeader(row.id, 'value', event.currentTarget.value)}
                                />
                                <button
                                    type="button"
                                    className="tt-mcp-icon-btn is-danger"
                                    title={tr('removeHeader')}
                                    aria-label={tr('removeHeader')}
                                    disabled={busy}
                                    onClick={() => removeHeader(row.id)}
                                >
                                    <i className="fa-solid fa-trash-can" aria-hidden="true" />
                                </button>
                            </div>
                        ))}
                    </div>
                    <small className="tt-mcp-add-hint">{tr('headersPlaintext')}</small>
                </details>
            </div>

            {!server && (
                <div className="tt-mcp-add-pane" hidden={mode !== 'json'}>
                    <label htmlFor="tt-mcp-add-json">{tr('jsonConfig')}</label>
                    <textarea
                        ref={jsonRef}
                        id="tt-mcp-add-json"
                        className="text_pole tt-mcp-json-input"
                        spellCheck={false}
                        placeholder={JSON_PLACEHOLDER}
                        aria-describedby="tt-mcp-add-json-hint"
                        disabled={busy}
                    />
                    <small id="tt-mcp-add-json-hint" className="tt-mcp-add-hint">{tr('jsonHint')}</small>
                    <small className="tt-mcp-add-hint">{tr('headersPlaintext')}</small>
                </div>
            )}

            {error && <p className="tt-mcp-error" role="alert">{error}</p>}
            {busy && (
                <p className="tt-mcp-note">
                    <i className="fa-solid fa-circle-notch fa-spin" aria-hidden="true" />
                    {tr(server ? 'saving' : 'adding')}
                </p>
            )}
        </div>
    );
}

/** The form hands back only the saved header values `server` came with. */
async function openServerDialog<Result, SavedValue extends null = never>(
    save: (draft: ServerDraft<SavedValue>) => Promise<Result>,
    server?: ServerDraft<SavedValue>,
): Promise<Result | null> {
    let saved: Result | null = null;
    let dialog: ServerDialogHandle | null = null;
    await showReactPopup(
        <ServerDialog
            server={server}
            save={save}
            onSaved={result => {
                saved = result;
            }}
            ref={handle => {
                dialog = handle;
            }}
        />,
        mount => createConfirmPopup(mount, {
            okButton: tr(server ? 'save' : 'addServer'),
            cancelButton: tr('cancel'),
            allowVerticalScrolling: true,
            onOpen: () => dialog?.focusActive(),
            onClosing: async popup => {
                if (!isPopupAffirmative(popup.result)) {
                    return true;
                }
                return (await dialog?.submit()) === true;
            },
        }),
    );
    return saved;
}

export function openAddServerDialog(
    create: TauriTavernMcpApi['servers']['create'],
): Promise<TauriTavernMcpServer | null> {
    return openServerDialog(draft => create(draft));
}

export function openEditServerDialog(
    server: TauriTavernMcpServer,
    update: TauriTavernMcpApi['servers']['update'],
): Promise<TauriTavernMcpServerUpdate | null> {
    return openServerDialog(draft => update({
        registrationId: server.id,
        displayName: draft.displayName,
        endpoint: draft.endpoint,
        headers: draft.headers,
        protocolVersion: draft.protocolVersion,
    }), server);
}
