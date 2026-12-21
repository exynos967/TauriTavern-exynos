import { useState, type FormEvent } from 'react';
import { secretKeyForChatCompletionSource } from '../ipc/managementClient.ts';
import { toErrorMessage } from '../store/storeHelpers.ts';
import type {
    LlmConnectionConfig, LlmConnectionSecretRef, NativeShellState, NativeShellStore,
} from '../types.ts';

export type LlmConnectionPanelProps = { state: NativeShellState; store: NativeShellStore };

type StandardProviderOption = 'openai' | 'claude' | 'deepseek' | 'openrouter' | 'makersuite' | 'ollama' | 'custom';

const PROVIDER_OPTIONS: ReadonlyArray<{ value: StandardProviderOption; label: string }> = [
    { value: 'openai', label: 'OpenAI' },
    { value: 'claude', label: 'Anthropic Claude' },
    { value: 'deepseek', label: 'DeepSeek' },
    { value: 'openrouter', label: 'OpenRouter' },
    { value: 'makersuite', label: 'Google Gemini (AI Studio)' },
    { value: 'ollama', label: 'Local Ollama (OpenAI-Compatible)' },
    { value: 'custom', label: 'Custom Endpoint' },
];

const STANDARD_PROVIDER_SOURCES = new Set<string>(['openai', 'claude', 'deepseek', 'openrouter', 'makersuite', 'custom']);

const CUSTOM_API_FORMATS: ReadonlyArray<{ value: string; label: string }> = [
    { value: 'openai_compat', label: 'OpenAI Compatible' },
    { value: 'openai_responses', label: 'OpenAI Responses' },
    { value: 'claude_messages', label: 'Claude Messages' },
    { value: 'gemini_generate_content', label: 'Gemini GenerateContent' },
    { value: 'gemini_interactions', label: 'Gemini Interactions' },
];

const STANDARD_API_FORMATS = new Set<string>(CUSTOM_API_FORMATS.map((fmt) => fmt.value));
const CONNECTION_ID_RE = /^[a-z0-9_-]{1,128}$/u;
const DEFAULT_OLLAMA_URL = 'http://127.0.0.1:11434/v1';

function slugifyConnectionId(displayName: string): string {
    return displayName
        .trim()
        .toLowerCase()
        .replace(/[^a-z0-9_-]+/gu, '-')
        .replace(/^-+|-+$/gu, '')
        .slice(0, 64);
}

function listPreservedAdvancedFields(config: LlmConnectionConfig | null): string[] {
    if (!config) return [];
    const fields: string[] = [];
    if (config.endpoint?.sourceSpecific && Object.keys(config.endpoint.sourceSpecific).length > 0) fields.push('sourceSpecific');
    if (config.routing && Object.keys(config.routing).length > 0) fields.push('routing');
    if (config.adapterHints && Object.keys(config.adapterHints).length > 0) fields.push('adapterHints');
    if (config.capabilities && Object.keys(config.capabilities).length > 0) fields.push('capabilities');
    return fields;
}

export function LlmConnectionPanel({ state, store }: LlmConnectionPanelProps) {
    const [formMode, setFormMode] = useState<'closed' | 'create' | 'edit'>('closed');
    const [busy, setBusy] = useState(false);
    const [loadingId, setLoadingId] = useState<string | null>(null);
    const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
    const [error, setError] = useState<string | null>(null);
    const [notice, setNotice] = useState<string | null>(null);

    const [originalConfig, setOriginalConfig] = useState<LlmConnectionConfig | null>(null);
    const [preservedSource, setPreservedSource] = useState<string | null>(null);
    const [connId, setConnId] = useState('');
    const [idTouched, setIdTouched] = useState(false);
    const [displayName, setDisplayName] = useState('');
    const [description, setDescription] = useState('');
    const [providerOption, setProviderOption] = useState<string>('openai');
    const [customApiFormat, setCustomApiFormat] = useState('openai_compat');
    const [baseUrl, setBaseUrl] = useState('');
    const [apiKey, setApiKey] = useState('');
    const [existingSecretRef, setExistingSecretRef] = useState<LlmConnectionSecretRef | null>(null);

    const isPreservedSelected = preservedSource !== null && providerOption === preservedSource;
    const isCustomSource = !isPreservedSelected && (providerOption === 'custom' || providerOption === 'ollama');
    const effectiveSource = isCustomSource ? 'custom' : providerOption;
    const switchedProviderInForm = formMode === 'edit' && originalConfig !== null
        && effectiveSource !== originalConfig.provider.chatCompletionSource;
    const vertexAuthMode = formMode === 'edit' && !switchedProviderInForm && effectiveSource === 'vertexai'
        ? originalConfig?.endpoint?.sourceSpecific?.['vertexai_auth_mode']
        : undefined;
    const expectedSecretKey = effectiveSource === 'vertexai'
        && typeof vertexAuthMode === 'string'
        && vertexAuthMode.trim().toLowerCase() === 'full'
        ? 'vertexai_service_account_json'
        : secretKeyForChatCompletionSource(effectiveSource);
    const preservedAdvancedFields = formMode === 'edit' ? listPreservedAdvancedFields(originalConfig) : [];
    const preservedFormatOption = customApiFormat && !STANDARD_API_FORMATS.has(customApiFormat) ? customApiFormat : null;

    const resetForm = () => {
        setOriginalConfig(null);
        setPreservedSource(null);
        setConnId('');
        setIdTouched(false);
        setDisplayName('');
        setDescription('');
        setProviderOption('openai');
        setCustomApiFormat('openai_compat');
        setBaseUrl('');
        setApiKey('');
        setExistingSecretRef(null);
        setError(null);
    };

    const openCreateForm = () => {
        resetForm();
        setNotice(null);
        setFormMode('create');
    };

    const handleEditConnection = async (connectionId: string) => {
        setLoadingId(connectionId);
        setError(null);
        setNotice(null);
        try {
            const loaded = await store.client.loadLlmConnection(connectionId);
            const fallback = state.llmConnections.find((c) => c.id === connectionId);
            const rawSource = (loaded?.provider.chatCompletionSource ?? fallback?.source ?? 'custom').trim() || 'custom';
            setOriginalConfig(loaded);
            setPreservedSource(STANDARD_PROVIDER_SOURCES.has(rawSource) ? null : rawSource);
            setConnId(loaded?.id ?? connectionId);
            setIdTouched(true);
            setDisplayName(loaded?.displayName ?? fallback?.name ?? connectionId);
            setDescription(loaded?.description ?? fallback?.description ?? '');
            setProviderOption(rawSource);
            setCustomApiFormat(loaded?.provider.customApiFormat ?? fallback?.apiFormat ?? 'openai_compat');
            setBaseUrl(loaded?.endpoint?.baseUrl ?? fallback?.endpoint ?? '');
            setApiKey('');
            setExistingSecretRef(loaded?.auth.secretRef ?? null);
            setFormMode('edit');
        } catch (err) {
            setError(toErrorMessage(err));
        } finally {
            setLoadingId(null);
        }
    };

    const handleProviderChange = (next: string) => {
        setProviderOption(next);
        if (next === 'ollama' && !baseUrl.trim()) setBaseUrl(DEFAULT_OLLAMA_URL);
        if (next === 'ollama') setCustomApiFormat('openai_compat');
    };

    const handleDisplayNameChange = (value: string) => {
        setDisplayName(value);
        if (formMode === 'create' && !idTouched) setConnId(slugifyConnectionId(value));
    };

    const handleSaveSubmit = async (event: FormEvent<HTMLFormElement>) => {
        event.preventDefault();
        const isCreate = formMode === 'create';
        const targetId = isCreate ? connId.trim().toLowerCase() : (originalConfig?.id ?? connId.trim());
        const trimmedName = displayName.trim();
        const trimmedBaseUrl = baseUrl.trim();
        const trimmedDesc = description.trim();
        const trimmedKey = apiKey.trim();

        if (isCreate && !CONNECTION_ID_RE.test(targetId)) {
            setError('Connection ID must use 1–128 lowercase ASCII letters, digits, "-" or "_".');
            return;
        }
        if (!isCreate && !targetId) {
            setError('Connection ID is required.');
            return;
        }
        if (!trimmedName) {
            setError('Display Name is required.');
            return;
        }
        if (isCustomSource && !trimmedBaseUrl) {
            setError('Base URL is required for Custom / Ollama connections.');
            return;
        }

        setBusy(true);
        setError(null);
        setNotice(null);
        try {
            if (isCreate) {
                const existsInState = state.llmConnections.some((c) => c.id.trim().toLowerCase() === targetId);
                const existingRemote = existsInState ? null : await store.client.loadLlmConnection(targetId);
                if (existsInState || existingRemote !== null) {
                    setError(`Connection ID "${targetId}" already exists. Use a different ID or edit the existing connection.`);
                    return;
                }
            }

            const switchedProvider = !isCreate && originalConfig !== null
                && effectiveSource !== originalConfig.provider.chatCompletionSource;
            const secretWrite = trimmedKey
                ? { key: expectedSecretKey, value: trimmedKey, label: trimmedName }
                : undefined;
            const secretRef = !secretWrite
                && existingSecretRef
                && (!switchedProvider || existingSecretRef.key === expectedSecretKey)
                ? existingSecretRef
                : undefined;

            const nextProvider: LlmConnectionConfig['provider'] = isCustomSource
                ? { chatCompletionSource: 'custom', customApiFormat }
                : (!isCreate && !switchedProvider && originalConfig
                    ? { ...originalConfig.provider, chatCompletionSource: effectiveSource }
                    : { chatCompletionSource: effectiveSource });

            const preservedSourceSpecific = !isCreate ? originalConfig?.endpoint?.sourceSpecific : undefined;
            const nextBaseUrl = isCustomSource
                ? trimmedBaseUrl
                : (!isCreate && !switchedProvider ? originalConfig?.endpoint?.baseUrl?.trim() : undefined);
            const nextEndpoint: NonNullable<LlmConnectionConfig['endpoint']> = {
                ...(preservedSourceSpecific ? { sourceSpecific: preservedSourceSpecific } : {}),
                ...(nextBaseUrl ? { baseUrl: nextBaseUrl } : {}),
            };

            const config: LlmConnectionConfig = {
                ...(!isCreate && originalConfig ? originalConfig : {}),
                schemaVersion: (!isCreate ? originalConfig?.schemaVersion : undefined) ?? 1,
                kind: (!isCreate ? originalConfig?.kind : undefined) ?? 'tauritavern.llmConnection',
                id: targetId,
                displayName: trimmedName,
                provider: nextProvider,
                endpoint: nextEndpoint,
                auth: secretRef ? { secretRef } : {},
            };
            if (trimmedDesc) config.description = trimmedDesc;
            else delete config.description;

            const saveOptions = isCreate || secretWrite
                ? {
                    ...(isCreate ? { createOnly: true } : {}),
                    ...(secretWrite ? { secret: secretWrite } : {}),
                }
                : undefined;
            const saved = saveOptions
                ? await store.client.saveLlmConnection(config, saveOptions)
                : await store.client.saveLlmConnection(config);
            await store.refreshLlmConnections();
            setNotice(`Saved connection "${saved.name}" (${saved.id}).`);
            setFormMode('closed');
            resetForm();
        } catch (err) {
            setError(toErrorMessage(err));
        } finally {
            setBusy(false);
        }
    };

    const handleConfirmDelete = async (connectionId: string) => {
        setBusy(true);
        setError(null);
        setNotice(null);
        try {
            await store.client.deleteLlmConnection(connectionId);
            setConfirmDeleteId(null);
            if (formMode === 'edit' && connId === connectionId) {
                setFormMode('closed');
                resetForm();
            }
            await store.refreshLlmConnections();
            setNotice(`Deleted connection "${connectionId}".`);
        } catch (err) {
            setError(toErrorMessage(err));
        } finally {
            setBusy(false);
        }
    };

    return (
        <div className="tt-ns-card">
            <div className="tt-ns-card-header">
                <div className="tt-ns-row">
                    <h2 className="tt-ns-card-title">LLM Connections</h2>
                    <span className="tt-ns-pill">{state.llmConnections.length} configured</span>
                </div>
                <button
                    type="button"
                    className="tt-ns-btn is-primary is-sm"
                    disabled={busy}
                    onClick={formMode === 'closed' ? openCreateForm : () => { setFormMode('closed'); resetForm(); }}
                >
                    {formMode === 'closed' ? '+ New Connection' : 'Close Form'}
                </button>
            </div>

            {error ? <div className="tt-ns-alert-inline is-danger" role="alert">{error}</div> : null}
            {notice ? <div className="tt-ns-alert-inline" aria-live="polite">{notice}</div> : null}

            {formMode !== 'closed' ? (
                <form
                    className="tt-ns-audit-entry"
                    style={{ gap: '10px', padding: '12px' }}
                    aria-label={formMode === 'edit' ? 'Edit LLM Connection' : 'Create LLM Connection'}
                    onSubmit={(event) => { void handleSaveSubmit(event); }}
                >
                    <div className="tt-ns-row-between">
                        <span className="tt-ns-item-title">
                            {formMode === 'edit' ? `Edit Connection: ${connId}` : 'New LLM Connection'}
                        </span>
                        <span className="tt-ns-pill is-accent">{effectiveSource}</span>
                    </div>

                    {preservedAdvancedFields.length > 0 ? (
                        <div className="tt-ns-row" aria-label="Preserved advanced configuration">
                            <span className="tt-ns-pill is-info">Preserved advanced config</span>
                            <span className="tt-ns-item-sub">{preservedAdvancedFields.join(', ')} kept intact on save.</span>
                        </div>
                    ) : null}

                    <div className="tt-ns-grid-2">
                        <div className="tt-ns-field">
                            <label htmlFor="tt-llm-display-name" className="tt-ns-field-label">Display Name *</label>
                            <input id="tt-llm-display-name" className="tt-ns-input" placeholder="e.g. OpenAI Main" value={displayName} disabled={busy} onChange={(e) => handleDisplayNameChange(e.target.value)} required />
                        </div>
                        <div className="tt-ns-field">
                            <label htmlFor="tt-llm-conn-id" className="tt-ns-field-label">Connection ID *</label>
                            <input id="tt-llm-conn-id" className="tt-ns-input" placeholder="e.g. openai-main" value={connId} disabled={busy || formMode === 'edit'} readOnly={formMode === 'edit'} onChange={(e) => { setIdTouched(true); setConnId(e.target.value); }} required />
                        </div>
                    </div>

                    <div className="tt-ns-grid-2">
                        <div className="tt-ns-field">
                            <label htmlFor="tt-llm-provider" className="tt-ns-field-label">Provider</label>
                            <select id="tt-llm-provider" className="tt-ns-select" value={providerOption} disabled={busy} onChange={(e) => handleProviderChange(e.target.value)}>
                                {preservedSource ? <option value={preservedSource}>{preservedSource} (preserved)</option> : null}
                                {PROVIDER_OPTIONS.filter((opt) => opt.value !== preservedSource).map((opt) => <option key={opt.value} value={opt.value}>{opt.label}</option>)}
                            </select>
                        </div>
                        {isCustomSource ? (
                            <div className="tt-ns-field">
                                <label htmlFor="tt-llm-api-format" className="tt-ns-field-label">Custom API Format</label>
                                <select id="tt-llm-api-format" className="tt-ns-select" value={customApiFormat} disabled={busy} onChange={(e) => setCustomApiFormat(e.target.value)}>
                                    {preservedFormatOption ? <option value={preservedFormatOption}>{preservedFormatOption} (preserved)</option> : null}
                                    {CUSTOM_API_FORMATS.map((fmt) => <option key={fmt.value} value={fmt.value}>{fmt.label}</option>)}
                                </select>
                            </div>
                        ) : (
                            <div className="tt-ns-field">
                                <label htmlFor="tt-llm-description" className="tt-ns-field-label">Description</label>
                                <input id="tt-llm-description" className="tt-ns-input" placeholder="Optional notes…" value={description} disabled={busy} onChange={(e) => setDescription(e.target.value)} />
                            </div>
                        )}
                    </div>

                    {isCustomSource ? (
                        <div className="tt-ns-grid-2">
                            <div className="tt-ns-field">
                                <label htmlFor="tt-llm-base-url" className="tt-ns-field-label">Base URL *</label>
                                <input id="tt-llm-base-url" className="tt-ns-input" placeholder="https://api.example.com/v1" value={baseUrl} disabled={busy} onChange={(e) => setBaseUrl(e.target.value)} required />
                            </div>
                            <div className="tt-ns-field">
                                <label htmlFor="tt-llm-description" className="tt-ns-field-label">Description</label>
                                <input id="tt-llm-description" className="tt-ns-input" placeholder="Optional notes…" value={description} disabled={busy} onChange={(e) => setDescription(e.target.value)} />
                            </div>
                        </div>
                    ) : null}

                    <div className="tt-ns-field">
                        <label htmlFor="tt-llm-api-key" className="tt-ns-field-label">
                            API Key ({expectedSecretKey})
                        </label>
                        <input
                            id="tt-llm-api-key"
                            type="password"
                            autoComplete="off"
                            className="tt-ns-input"
                            placeholder={existingSecretRef ? 'Leave blank to keep existing stored key…' : 'Optional API key (stored in Secret Vault)'}
                            value={apiKey}
                            disabled={busy}
                            onChange={(e) => setApiKey(e.target.value)}
                        />
                        {existingSecretRef ? (
                            <div className="tt-ns-row-between">
                                <span className="tt-ns-item-sub">
                                    Bound secret: {existingSecretRef.key} ({existingSecretRef.labelSnapshot ?? existingSecretRef.id})
                                </span>
                                <button type="button" className="tt-ns-btn is-sm" disabled={busy} onClick={() => setExistingSecretRef(null)}>
                                    Unbind Key
                                </button>
                            </div>
                        ) : null}
                    </div>

                    <div className="tt-ns-row" style={{ justifyContent: 'flex-end' }}>
                        <button type="button" className="tt-ns-btn is-sm" disabled={busy} onClick={() => { setFormMode('closed'); resetForm(); }}>
                            Cancel
                        </button>
                        <button type="submit" className="tt-ns-btn is-primary is-sm" disabled={busy}>
                            {busy ? 'Saving…' : 'Save Connection'}
                        </button>
                    </div>
                </form>
            ) : null}

            {state.llmConnections.length > 0 ? (
                <ul className="tt-ns-list">
                    {state.llmConnections.map((conn) => (
                        <li key={conn.id} className="tt-ns-audit-entry">
                            <div className="tt-ns-row-between">
                                <div className="tt-ns-row">
                                    <span className="tt-ns-item-title">{conn.name}</span>
                                    <span className="tt-ns-pill is-accent">{conn.source}</span>
                                    <span className="tt-ns-pill is-info">{conn.apiFormat ?? 'default'}</span>
                                    <span className="tt-ns-pill is-success">{conn.statusLabel}</span>
                                </div>
                                <div className="tt-ns-row">
                                    <button type="button" className="tt-ns-btn is-sm" disabled={busy || loadingId === conn.id} onClick={() => { void handleEditConnection(conn.id); }}>
                                        {loadingId === conn.id ? 'Loading…' : 'Edit'}
                                    </button>
                                    {confirmDeleteId === conn.id ? (
                                        <>
                                            <button type="button" className="tt-ns-btn is-sm is-danger" disabled={busy} onClick={() => { void handleConfirmDelete(conn.id); }}>
                                                Confirm Delete
                                            </button>
                                            <button type="button" className="tt-ns-btn is-sm" disabled={busy} onClick={() => setConfirmDeleteId(null)}>
                                                Cancel
                                            </button>
                                        </>
                                    ) : (
                                        <button type="button" className="tt-ns-btn is-sm is-danger" disabled={busy} onClick={() => setConfirmDeleteId(conn.id)}>
                                            Delete
                                        </button>
                                    )}
                                </div>
                            </div>
                            <span className="tt-ns-item-sub">
                                {conn.id}{conn.description ? ` · ${conn.description}` : ''}
                            </span>
                            {conn.endpoint !== null ? <span className="tt-ns-kv-val">{conn.endpoint}</span> : null}
                        </li>
                    ))}
                </ul>
            ) : (
                <p className="tt-ns-item-sub">
                    No LLM connections configured yet. Click &ldquo;+ New Connection&rdquo; to add a provider route.
                </p>
            )}
        </div>
    );
}
