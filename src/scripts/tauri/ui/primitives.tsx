export type ToggleSwitchProps = {
    checked: boolean;
    disabled?: boolean;
    ariaLabel: string;
    title?: string;
    className?: string;
    trackClassName?: string;
    onChange: (checked: boolean) => void;
};

export function ToggleSwitch({
    checked,
    disabled = false,
    ariaLabel,
    title,
    className = '',
    trackClassName = '',
    onChange,
}: ToggleSwitchProps) {
    const labelClass = ['tt-ui-switch', className, disabled ? 'is-disabled' : '']
        .filter(Boolean)
        .join(' ');
    const trackClass = ['tt-ui-switch-track', trackClassName].filter(Boolean).join(' ');

    return (
        <label className={labelClass} title={title}>
            <input
                type="checkbox"
                checked={checked}
                disabled={disabled}
                aria-label={ariaLabel}
                onChange={event => onChange(event.target.checked)}
            />
            <span className={trackClass} aria-hidden="true"></span>
        </label>
    );
}

export type IconActionButtonProps = {
    label: string;
    icon?: string;
    title?: string;
    ariaLabel?: string;
    className?: string;
    disabled?: boolean;
    iconOnly?: boolean;
    onClick: () => void;
};

export function IconActionButton({
    label,
    icon = '',
    title = '',
    ariaLabel,
    className = '',
    disabled = false,
    iconOnly = false,
    onClick,
}: IconActionButtonProps) {
    const resolvedTitle = title || label;
    return (
        <button
            type="button"
            className={className}
            title={resolvedTitle}
            aria-label={ariaLabel}
            disabled={disabled}
            onClick={onClick}
        >
            {icon && <i className={`fa-solid ${icon}`} aria-hidden="true"></i>}
            {!iconOnly && <span>{label}</span>}
        </button>
    );
}

export type HelpIconButtonProps = {
    title: string;
    ariaLabel?: string;
    className?: string;
    onClick: () => void;
};

export function HelpIconButton({
    title,
    ariaLabel,
    className = '',
    onClick,
}: HelpIconButtonProps) {
    const buttonClass = ['tt-ui-icon-button', className].filter(Boolean).join(' ');
    return (
        <button
            type="button"
            className={buttonClass}
            title={title}
            aria-label={ariaLabel}
            onClick={onClick}
        >
            <i className="fa-solid fa-circle-question" aria-hidden="true"></i>
        </button>
    );
}
