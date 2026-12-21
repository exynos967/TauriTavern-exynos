function mergeDefaults(defaults, saved) {
    const result = { ...defaults, ...saved };
    for (const key of Object.keys(defaults)) {
        if (defaults[key] !== null && typeof defaults[key] === 'object' && !Array.isArray(defaults[key])) {
            result[key] = mergeDefaults(defaults[key], saved?.[key]);
        }
    }
    return result;
}

export function createSettings(store, loadDefaults) {
    function applyOptions(target, patch, shape) {
        for (const key of Object.keys(shape)) {
            const value = patch[key];
            if (value == null) continue;
            if (shape[key] !== null && typeof shape[key] === 'object' && !Array.isArray(shape[key])) {
                applyOptions(target[key], value, shape[key]);
            } else target[key] = value;
        }
    }
    const read = initial => structuredClone(mergeDefaults(initial, store.load() ?? {}));
    return {
        async get() { return read(await loadDefaults()); },
        async update(patch) {
            patch = structuredClone(patch);
            const initial = await loadDefaults();
            const value = read(initial);
            const { allow_keys_exposure: _keys, request_proxy: _proxy, ...options } = patch;
            applyOptions(value, options, initial);
            store.save(value);
            return structuredClone(value);
        },
    };
}
