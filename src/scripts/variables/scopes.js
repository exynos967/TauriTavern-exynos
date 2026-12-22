import { chat_metadata, notifyGlobalVariablesMutated, notifyLocalVariablesMutated } from '../../script.js';
import { registerLifecycleFlushHandler } from '../../tauri/main/services/lifecycle/lifecycle-flush-service.js';
import { extension_settings, saveMetadataDebounced } from '../extensions.js';
import {
    createDebouncedGlobalVariablesPersister,
    flushGlobalVariables,
    registerGlobalVariablesCanceller,
    registerGlobalVariablesFlusher,
} from '../tauri/setting/global-variables-persistence.js';
import { convertValueType } from '../utils.js';
import { normalizeVariableValue } from './values.js';

function setOwnVariableProperty(target, key, value) {
    Object.defineProperty(target, key, {
        value,
        writable: true,
        enumerable: true,
        configurable: true,
    });
}

/** Bind the same variable operations to live storage or an assembly's working values. */
function createVariableScope(getValues, onChange, scopeName) {
    const scope = {
        get(name, args = {}) {
            const values = getValues();
            const key = args.key ?? name;
            let value = Object.hasOwn(values, key) ? values[key] : undefined;
            if (args.index !== undefined) {
                try {
                    value = JSON.parse(value);
                    const index = Number(args.index);
                    value = value[Number.isNaN(index) ? args.index : index];
                    if (typeof value === 'object') value = JSON.stringify(value);
                } catch {
                    // Preserve the existing indexed-read behavior for non-JSON values.
                }
            }
            return normalizeVariableValue(value);
        },
        set(name, value, args = {}) {
            if (!name) throw new Error('Variable name cannot be empty or undefined.');
            const values = getValues();
            if (args.index !== undefined) {
                try {
                    const currentRaw = Object.hasOwn(values, name) ? values[name] : undefined;
                    let container = JSON.parse(currentRaw ?? 'null');
                    const index = Number(args.index);
                    const isKey = Number.isNaN(index);
                    container ??= isKey ? {} : [];
                    const coerced = convertValueType(value, args.as);
                    if (isKey) {
                        setOwnVariableProperty(container, args.index, coerced);
                    } else {
                        container[index] = coerced;
                    }
                    setOwnVariableProperty(values, name, JSON.stringify(container));
                } catch {
                    // Preserve the existing indexed-write behavior for non-JSON values.
                }
            } else {
                setOwnVariableProperty(values, name, value);
            }
            const nextValue = Object.hasOwn(values, name) ? values[name] : undefined;
            onChange?.({ op: 'set', key: name, value: nextValue });
            return value;
        },
        add(name, value) {
            const currentValue = scope.get(name) || 0;
            try {
                const array = JSON.parse(currentValue);
                if (Array.isArray(array)) {
                    array.push(value);
                    scope.set(name, JSON.stringify(array));
                    return array;
                }
            } catch {
                // A non-array value is added numerically or concatenated below.
            }
            const increment = Number(value);
            if (isNaN(increment) || isNaN(Number(currentValue))) {
                const result = String(currentValue || '') + value;
                scope.set(name, result);
                return result;
            }
            const result = Number(currentValue) + increment;
            if (isNaN(result)) return '';
            scope.set(name, result);
            return result;
        },
        inc: name => scope.add(name, 1),
        dec: name => scope.add(name, -1),
        has: name => {
            const values = getValues();
            return Object.hasOwn(values, name) && values[name] !== undefined;
        },
        del(name) {
            if (!scope.has(name)) {
                console.warn(`The ${scopeName} variable "${name}" does not exist.`);
                return '';
            }
            delete getValues()[name];
            onChange?.({ op: 'delete', key: name });
            return '';
        },
    };
    return scope;
}

const saveGlobalVariablesDebounced = createDebouncedGlobalVariablesPersister({
    getVariables: () => extension_settings.variables?.global,
});

registerGlobalVariablesFlusher(() => saveGlobalVariablesDebounced.flush());
registerGlobalVariablesCanceller(() => saveGlobalVariablesDebounced.reset());

if (typeof window !== 'undefined' && typeof document !== 'undefined') {
    registerLifecycleFlushHandler(
        'global-variables',
        reason => flushGlobalVariables(reason),
        { priority: -110 },
    );
}

// Resolve the canonical stores when an operation runs, including after chat switches.
export const liveVariables = {
    local: createVariableScope(() => chat_metadata.variables ??= {}, () => {
        notifyLocalVariablesMutated();
        saveMetadataDebounced();
    }, 'local'),
    global: createVariableScope(() => extension_settings.variables.global, (change) => {
        notifyGlobalVariablesMutated();
        if (change?.op === 'delete') {
            saveGlobalVariablesDebounced.recordDelete(change.key);
        } else if (change?.op === 'set') {
            saveGlobalVariablesDebounced.recordSet(change.key, change.value);
        } else {
            saveGlobalVariablesDebounced();
        }
    }, 'global'),
};

/** Bind an assembly's already-detached raw variable values without persisting them. */
export function createMacroVariables(values) {
    return {
        local: createVariableScope(() => values.local, null, 'local'),
        global: createVariableScope(() => values.global, null, 'global'),
    };
}
