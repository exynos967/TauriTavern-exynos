const MAX_FAST_CLONE_DEPTH = 24;
const FALLBACK_TO_STRUCTURED_CLONE = Symbol('FALLBACK_TO_STRUCTURED_CLONE');

/**
 * Recursive fast-path cloner for plain JSON-like trees (such as World Info documents).
 * Returns {@link FALLBACK_TO_STRUCTURED_CLONE} if any node has a non-plain prototype
 * or exceeds {@link MAX_FAST_CLONE_DEPTH}, letting the top-level caller fall back cleanly
 * to `structuredClone` on the whole root value.
 * @param {unknown} value
 * @param {number} depth
 * @returns {unknown}
 */
function clonePlainTree(value, depth) {
    if (typeof value === 'function' || typeof value === 'symbol') {
        return FALLBACK_TO_STRUCTURED_CLONE;
    }
    if (value === null || typeof value !== 'object') {
        return value;
    }
    if (depth >= MAX_FAST_CLONE_DEPTH) {
        return FALLBACK_TO_STRUCTURED_CLONE;
    }
    if (Array.isArray(value)) {
        const copy = new Array(value.length);
        for (let i = 0; i < value.length; i += 1) {
            if (!(i in value)) {
                continue;
            }
            const clonedItem = clonePlainTree(value[i], depth + 1);
            if (clonedItem === FALLBACK_TO_STRUCTURED_CLONE) {
                return FALLBACK_TO_STRUCTURED_CLONE;
            }
            copy[i] = clonedItem;
        }
        return copy;
    }
    const proto = Object.getPrototypeOf(value);
    if (proto !== Object.prototype) {
        return FALLBACK_TO_STRUCTURED_CLONE;
    }
    const copy = {};
    for (const key in value) {
        if (!Object.hasOwn(value, key)) {
            continue;
        }
        const clonedField = clonePlainTree(/** @type {Record<string, unknown>} */ (value)[key], depth + 1);
        if (clonedField === FALLBACK_TO_STRUCTURED_CLONE) {
            return FALLBACK_TO_STRUCTURED_CLONE;
        }
        if (key === '__proto__') {
            Object.defineProperty(copy, key, {
                value: clonedField,
                enumerable: true,
                writable: true,
                configurable: true,
            });
        } else {
            copy[key] = clonedField;
        }
    }
    return copy;
}

/**
 * Fast deep clone for plain JSON-like trees (e.g. World Info documents),
 * falling back to native `structuredClone` for non-plain prototypes or deep/cyclic graphs.
 * @template T
 * @param {T} value
 * @returns {T}
 */
function cloneValue(value) {
    const cloned = clonePlainTree(value, 0);
    return cloned === FALLBACK_TO_STRUCTURED_CLONE ? structuredClone(value) : /** @type {T} */ (cloned);
}

/**
 * A specialized Map class that provides consistent data storage by performing deep cloning of values.
 *
 * @template K, V
 * @extends Map<K, V>
 */
export class StructuredCloneMap extends Map {
    /**
     * Constructs a new StructuredCloneMap.
     * @param {object} options - Options for the map
     * @param {boolean} options.cloneOnGet - Whether to clone the value when getting it from the map
     * @param {boolean} options.cloneOnSet - Whether to clone the value when setting it in the map
     */
    constructor({ cloneOnGet, cloneOnSet } = { cloneOnGet: true, cloneOnSet: true }) {
        super();
        this.cloneOnGet = cloneOnGet;
        this.cloneOnSet = cloneOnSet;
    }

    /**
     * Adds a new element with a specified key and value to the Map. If an element with the same key already exists, the element will be updated.
     *
     * The set value will always be a deep clone of the provided value to provide consistent data storage.
     *
     * @param {K} key - The key to set
     * @param {V} value - The value to set
     * @returns {this} The updated map
     */
    set(key, value) {
        if (!this.cloneOnSet) {
            return super.set(key, value);
        }

        const clonedValue = cloneValue(value);
        super.set(key, clonedValue);
        return this;
    }

    /**
     * Returns a specified element from the Map object.
     * If the value that is associated to the provided key is an object, then you will get a reference to that object and any change made to that object will effectively modify it inside the Map.
     *
     * The returned value will always be a deep clone of the cached value.
     *
     * @param {K} key - The key to get the value for
     * @returns {V | undefined} Returns the element associated with the specified key. If no element is associated with the specified key, undefined is returned.
     */
    get(key) {
        if (!this.cloneOnGet) {
            return super.get(key);
        }

        const value = super.get(key);
        return cloneValue(value);
    }

    /**
     * Returns part of a specified element, cloned like {@link get} clones the whole element.
     *
     * @template T
     * @param {K} key - The key to get the value for
     * @param {(value: V) => T} select - Picks the part to return; it must not modify the value
     * @returns {T | undefined} The selected part, or undefined if no element is associated with the key
     */
    getPart(key, select) {
        if (!super.has(key)) {
            return undefined;
        }

        const part = select(super.get(key));
        return this.cloneOnGet ? cloneValue(part) : part;
    }
}
