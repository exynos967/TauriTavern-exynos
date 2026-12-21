import { isPlainObject } from '../../ui/host';

/**
 * Ensures a JS host boundary payload is a plain object carrying a `tr` function.
 *
 * Kept separate from `ui/mount`'s `assertTranslator` so `*Contract.ts` modules
 * remain free of React and `react-dom/client` imports.
 */
export function requireTranslator(
    options: unknown,
    message: string,
): asserts options is Record<string, unknown> {
    if (!isPlainObject(options) || typeof options.tr !== 'function') {
        throw new Error(message);
    }
}

/** Ensures every named member on a host port object is a function. */
export function requireMethods(
    target: unknown,
    names: readonly string[],
    label: string,
): void {
    const methods = isPlainObject(target) ? target : null;
    for (const name of names) {
        if (!methods || typeof methods[name] !== 'function') {
            throw new Error(`${label} is unavailable: ${name}`);
        }
    }
}
