import { useId, useState, type FormEvent } from 'react';

import {
    isScriptApproved,
    resolveDefaultOwnerForScope,
    type ScriptDraft,
} from './ScriptManagerContract';

export type ScriptEditorFormProps = {
    mode: 'create' | 'edit';
    initialDraft: ScriptDraft;
    existingScript: TauriTavernScriptRecord | null;
    context: TauriTavernHelperChatContext;
    busy: boolean;
    onSave: (draft: ScriptDraft) => Promise<void>;
    onCancel: () => void;
    tr: (key: string) => string;
};

export function ScriptEditorForm({
    mode,
    initialDraft,
    existingScript,
    context,
    busy,
    onSave,
    onCancel,
    tr,
}: ScriptEditorFormProps) {
    const idPrefix = useId();
    const [draft, setDraft] = useState<ScriptDraft>(initialDraft);
    const [newButtonName, setNewButtonName] = useState('');
    const [validationError, setValidationError] = useState<string | null>(null);

    const contentChangedOnApproved = Boolean(
        mode === 'edit'
        && existingScript
        && isScriptApproved(existingScript)
        && draft.content !== existingScript.content,
    );

    const handleScopeChange = (nextScope: TauriTavernScriptScopeKind) => {
        setDraft((prev) => ({
            ...prev,
            scopeKind: nextScope,
            ownerId: resolveDefaultOwnerForScope(nextScope, context),
        }));
        setValidationError(null);
    };

    const handleAddButton = () => {
        const trimmed = newButtonName.trim();
        if (!trimmed) {
            return;
        }
        setDraft((prev) => ({
            ...prev,
            buttons: [...prev.buttons, { name: trimmed, visible: true }],
        }));
        setNewButtonName('');
    };

    const handleButtonNameChange = (index: number, name: string) => {
        setDraft((prev) => ({
            ...prev,
            buttons: prev.buttons.map((btn, i) => (i === index ? { ...btn, name } : btn)),
        }));
    };

    const handleButtonVisibleChange = (index: number, visible: boolean) => {
        setDraft((prev) => ({
            ...prev,
            buttons: prev.buttons.map((btn, i) => (i === index ? { ...btn, visible } : btn)),
        }));
    };

    const handleRemoveButton = (index: number) => {
        setDraft((prev) => ({
            ...prev,
            buttons: prev.buttons.filter((_, i) => i !== index),
        }));
    };

    const handleSubmit = (event: FormEvent<HTMLFormElement>) => {
        event.preventDefault();
        if (!draft.name.trim()) {
            setValidationError(tr('Script name is required.'));
            return;
        }
        if (draft.scopeKind !== 'global' && !draft.ownerId.trim()) {
            setValidationError(
                draft.scopeKind === 'preset'
                    ? tr('Preset scope requires a preset name (ownerId).')
                    : tr('Character scope requires a character ID (ownerId).'),
            );
            return;
        }
        setValidationError(null);
        void onSave(draft);
    };

    const nameId = `${idPrefix}-name`;
    const scopeId = `${idPrefix}-scope`;
    const ownerIdField = `${idPrefix}-owner`;
    const infoId = `${idPrefix}-info`;
    const contentId = `${idPrefix}-content`;
    const enabledId = `${idPrefix}-enabled`;
    const buttonEnabledId = `${idPrefix}-btn-enabled`;
    const addButtonId = `${idPrefix}-add-btn`;

    return (
        <form className="tt-sm-card tt-sm-editor" onSubmit={handleSubmit} aria-label={mode === 'create' ? tr('Create Script') : tr('Edit Script')}>
            <div className="tt-sm-card-header">
                <h3 className="tt-sm-card-title">
                    {mode === 'create' ? tr('New Scoped Script') : tr('Edit Script')}
                </h3>
                <div className="tt-sm-actions">
                    <button
                        type="button"
                        className="menu_button tt-sm-btn"
                        disabled={busy}
                        onClick={onCancel}
                    >
                        {tr('Cancel')}
                    </button>
                    <button
                        type="submit"
                        className="menu_button tt-sm-btn tt-sm-btn-primary"
                        disabled={busy}
                    >
                        {busy ? tr('Saving...') : tr('Save Script')}
                    </button>
                </div>
            </div>

            {validationError ? (
                <div className="tt-sm-notice tt-sm-notice-danger" role="alert">
                    {validationError}
                </div>
            ) : null}

            {contentChangedOnApproved ? (
                <div className="tt-sm-notice tt-sm-notice-warning" role="status">
                    {tr('Modifying script source code changes its SHA-256 digest and requires re-approval before executing.')}
                </div>
            ) : null}

            <div className="tt-sm-form-grid">
                <div className="tt-sm-field">
                    <label htmlFor={nameId}>{tr('Script Name')}</label>
                    <input
                        id={nameId}
                        type="text"
                        className="text_pole"
                        value={draft.name}
                        placeholder={tr('e.g. Combat Tracker')}
                        onChange={(e) => setDraft((prev) => ({ ...prev, name: e.target.value }))}
                        disabled={busy}
                    />
                </div>

                <div className="tt-sm-field">
                    <label htmlFor={scopeId}>{tr('Scope')}</label>
                    {mode === 'create' ? (
                        <select
                            id={scopeId}
                            className="text_pole"
                            value={draft.scopeKind}
                            onChange={(e) => handleScopeChange(e.target.value as TauriTavernScriptScopeKind)}
                            disabled={busy}
                        >
                            <option value="global">{tr('Global')}</option>
                            <option value="preset">{tr('Preset')}</option>
                            <option value="character">{tr('Character')}</option>
                        </select>
                    ) : (
                        <input
                            id={scopeId}
                            type="text"
                            className="text_pole"
                            value={draft.scopeKind}
                            readOnly
                            disabled
                        />
                    )}
                </div>

                {draft.scopeKind !== 'global' ? (
                    <div className="tt-sm-field tt-sm-field-full">
                        <label htmlFor={ownerIdField}>
                            {draft.scopeKind === 'preset' ? tr('Preset Owner Name') : tr('Character Owner ID')}
                        </label>
                        <input
                            id={ownerIdField}
                            type="text"
                            className="text_pole"
                            value={draft.ownerId}
                            placeholder={draft.scopeKind === 'preset' ? tr('Active preset name') : tr('Character avatar stem')}
                            onChange={(e) => setDraft((prev) => ({ ...prev, ownerId: e.target.value }))}
                            readOnly={mode === 'edit'}
                            disabled={busy || mode === 'edit'}
                        />
                    </div>
                ) : null}

                <div className="tt-sm-field tt-sm-field-full">
                    <label htmlFor={infoId}>{tr('Description')}</label>
                    <input
                        id={infoId}
                        type="text"
                        className="text_pole"
                        value={draft.info}
                        placeholder={tr('Optional notes about what this script does')}
                        onChange={(e) => setDraft((prev) => ({ ...prev, info: e.target.value }))}
                        disabled={busy}
                    />
                </div>
            </div>

            <div className="tt-sm-checkbox-row">
                <label className="checkbox_label" htmlFor={enabledId}>
                    <input
                        id={enabledId}
                        type="checkbox"
                        checked={draft.enabled}
                        onChange={(e) => setDraft((prev) => ({ ...prev, enabled: e.target.checked }))}
                        disabled={busy}
                    />
                    <span>{tr('Script Enabled')}</span>
                </label>

                <label className="checkbox_label" htmlFor={buttonEnabledId}>
                    <input
                        id={buttonEnabledId}
                        type="checkbox"
                        checked={draft.buttonEnabled}
                        onChange={(e) => setDraft((prev) => ({ ...prev, buttonEnabled: e.target.checked }))}
                        disabled={busy}
                    />
                    <span>{tr('Show Declarative Toolbar Buttons')}</span>
                </label>
            </div>

            <div className="tt-sm-field">
                <span className="tt-sm-field-label">{tr('Declarative Buttons')}</span>
                {draft.buttons.length > 0 ? (
                    <ul className="tt-sm-button-editor-list">
                        {draft.buttons.map((btn, idx) => (
                            <li key={idx} className="tt-sm-button-editor-row">
                                <input
                                    type="text"
                                    className="text_pole"
                                    aria-label={`${tr('Button Name')} ${idx + 1}`}
                                    value={btn.name}
                                    onChange={(e) => handleButtonNameChange(idx, e.target.value)}
                                    disabled={busy}
                                />
                                <label className="checkbox_label tt-sm-inline-check">
                                    <input
                                        type="checkbox"
                                        checked={btn.visible !== false}
                                        onChange={(e) => handleButtonVisibleChange(idx, e.target.checked)}
                                        disabled={busy}
                                    />
                                    <span>{tr('Visible')}</span>
                                </label>
                                <button
                                    type="button"
                                    className="menu_button tt-sm-btn"
                                    disabled={busy}
                                    onClick={() => handleRemoveButton(idx)}
                                >
                                    {tr('Remove')}
                                </button>
                            </li>
                        ))}
                    </ul>
                ) : (
                    <p className="tt-sm-muted">{tr('No declarative buttons configured.')}</p>
                )}
                <div className="tt-sm-add-button-row">
                    <label className="tt-sm-sr-only" htmlFor={addButtonId}>
                        {tr('New Button Label')}
                    </label>
                    <input
                        id={addButtonId}
                        type="text"
                        className="text_pole"
                        value={newButtonName}
                        placeholder={tr('Add button label...')}
                        onChange={(e) => setNewButtonName(e.target.value)}
                        onKeyDown={(e) => {
                            if (e.key === 'Enter') {
                                e.preventDefault();
                                handleAddButton();
                            }
                        }}
                        disabled={busy}
                    />
                    <button
                        type="button"
                        className="menu_button tt-sm-btn"
                        disabled={busy || !newButtonName.trim()}
                        onClick={handleAddButton}
                    >
                        {tr('Add Button')}
                    </button>
                </div>
            </div>

            <div className="tt-sm-field tt-sm-field-full">
                <label htmlFor={contentId}>{tr('Source Code')}</label>
                <textarea
                    id={contentId}
                    className="text_pole tt-sm-code-textarea"
                    rows={12}
                    value={draft.content}
                    placeholder={tr('// JavaScript executed inside the isolated TavernHelper sandbox')}
                    onChange={(e) => setDraft((prev) => ({ ...prev, content: e.target.value }))}
                    disabled={busy}
                    spellCheck={false}
                />
            </div>
        </form>
    );
}
