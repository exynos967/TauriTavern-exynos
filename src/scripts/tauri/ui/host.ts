type SillyTavernWindow = Window & {
    SillyTavern?: { getContext?: () => unknown };
};

export function isPlainObject(value: unknown): value is Record<string, unknown> {
    return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

export function requirePlainObject(value: unknown, label: string): Record<string, unknown> {
    if (!isPlainObject(value)) {
        throw new Error(`${label} must be an object`);
    }
    return value;
}

export function waitForHostReady(unavailableMessage = 'TauriTavern host readiness is unavailable'): Promise<void> {
    const ready = window.__TAURITAVERN__?.ready;
    if (ready == null) {
        throw new Error(unavailableMessage);
    }
    return ready;
}

export function requireHostApi<K extends keyof TauriTavernHostApi>(
    name: K,
    unavailableMessage = `TauriTavern host API is unavailable: ${String(name)}`,
): NonNullable<TauriTavernHostApi[K]> {
    const api = window.__TAURITAVERN__?.api?.[name];
    if (!api) {
        throw new Error(unavailableMessage);
    }
    return api;
}

export function getSillyTavernContext<T = Record<string, unknown>>(): T | null {
    const context = (window as SillyTavernWindow).SillyTavern?.getContext?.();
    return context == null ? null : context as T;
}

export function requireSillyTavernContext<T = Record<string, unknown>>(
    unavailableMessage = 'SillyTavern context is unavailable',
): T {
    const context = getSillyTavernContext<T>();
    if (context == null) {
        throw new Error(unavailableMessage);
    }
    return context;
}

type SillyTavernTranslate = (fallback: string, key: string) => string;

export type TemplateParamValue = string | number | boolean | null | undefined;
export type TemplateParams = Readonly<Record<string, TemplateParamValue>>;

export function formatTemplate(
    message: string,
    params?: TemplateParams,
): string {
    if (!params) {
        return message;
    }
    return message.replace(/\{(\w+)\}/g, (match, name: string) => (
        Object.prototype.hasOwnProperty.call(params, name) ? String(params[name]) : match
    ));
}

export function createSillyTavernTranslator<TMessages extends Readonly<Record<string, string>>>(
    prefix: string,
    messages: TMessages,
): (key: keyof TMessages & string, params?: TemplateParams) => string {
    // SillyTavern's translate stays the same function for the page's lifetime.
    let translate: SillyTavernTranslate | undefined;
    return (key, params) => {
        const fallback = messages[key] ?? '';
        if (translate === undefined && typeof window !== 'undefined') {
            const candidate = getSillyTavernContext<{ translate?: SillyTavernTranslate }>()?.translate;
            if (typeof candidate === 'function') {
                translate = candidate;
            }
        }
        const message = translate ? (translate(fallback, `${prefix}${key}`) ?? fallback) : fallback;
        return formatTemplate(message, params);
    };
}

export function errorText(error: unknown, fallback = 'Unknown error'): string {
    const value = typeof error === 'object' && error !== null && 'message' in error
        ? error.message
        : error;
    if (typeof value === 'string') {
        return value || fallback;
    }
    if (typeof value === 'number' || typeof value === 'boolean' || typeof value === 'bigint') {
        return String(value);
    }
    return fallback;
}
