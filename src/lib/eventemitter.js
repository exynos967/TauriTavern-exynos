import { maybeYieldActiveBurst, trackMacrotaskBurst } from '../scripts/util/main-thread-yield.js';

/* Polyfill indexOf. */
var indexOf;

if (typeof Array.prototype.indexOf === 'function') {
    indexOf = function (haystack, needle) {
        return haystack.indexOf(needle);
    };
} else {
    indexOf = function (haystack, needle) {
        var i = 0, length = haystack.length, idx = -1, found = false;

        while (i < length && !found) {
            if (haystack[i] === needle) {
                idx = i;
                found = true;
            }

            i++;
        }

        return idx;
    };
};


/* Polyfill EventEmitter. */
/**
 * Creates an event emitter.
 * @param {string[]} autoFireAfterEmit Auto-fire event names
 */
var EventEmitter = function (autoFireAfterEmit = []) {
    this.events = {};
    this.autoFireLastArgs = new Map();
    this.autoFireAfterEmit = new Set(autoFireAfterEmit);
    this.activeAutoFirePending = new Map();
};

/**
 * Starts index-aligned tracking for an initial `autoFireAfterEmit` emit.
 * Each slot in the returned boolean array mirrors the same slot in `emitter.events[event]`:
 * `false` for listeners already captured in the initial emit snapshot, and `true` for
 * registrations added while that emit is still in flight.
 * @param {EventEmitter} emitter
 * @param {string} event
 * @param {number} initialLength
 * @returns {boolean[] | null}
 */
function beginAutoFireTracking(emitter, event, initialLength) {
    if (!emitter.autoFireAfterEmit.has(event)
        || emitter.autoFireLastArgs.has(event)
        || emitter.activeAutoFirePending.has(event)) {
        return null;
    }
    const pendingFlags = new Array(initialLength).fill(false);
    emitter.activeAutoFirePending.set(event, pendingFlags);
    return pendingFlags;
}

/**
 * Finalizes an `autoFireAfterEmit` emit and returns any still-registered late listeners
 * that were added after the initial snapshot.
 * @param {EventEmitter} emitter
 * @param {string} event
 * @param {any[]} args
 * @param {boolean[] | null} pendingFlags
 * @returns {Function[]}
 */
function finishAutoFireTracking(emitter, event, args, pendingFlags) {
    if (emitter.autoFireAfterEmit.has(event)) {
        emitter.autoFireLastArgs.set(event, args);
    }
    if (!pendingFlags || emitter.activeAutoFirePending.get(event) !== pendingFlags) {
        return [];
    }
    emitter.activeAutoFirePending.delete(event);
    const currentEvents = emitter.events[event];
    if (!Array.isArray(currentEvents)) {
        return [];
    }
    const lateListeners = [];
    for (let i = 0; i < pendingFlags.length && i < currentEvents.length; i++) {
        if (pendingFlags[i]) {
            lateListeners.push(currentEvents[i]);
        }
    }
    return lateListeners;
}

/**
 * Fires immediately for newly registered listeners on an already-emitted `autoFireAfterEmit` event.
 * @param {EventEmitter} emitter
 * @param {string} event
 * @param {function} listener
 * @param {boolean} existed
 */
function autoFireIfAlreadyEmitted(emitter, event, listener, existed) {
    if (!existed && emitter.autoFireAfterEmit.has(event) && emitter.autoFireLastArgs.has(event)) {
        listener.apply(emitter, emitter.autoFireLastArgs.get(event));
    }
}

/**
 * Adds a listener to an event.
 * @param {string} event Event name
 * @param {function} listener Event listener
 * @returns
 */
EventEmitter.prototype.on = function (event, listener) {
    // Unknown event used by external libraries?
    if (event === undefined) {
        console.trace('EventEmitter: Cannot listen to undefined event');
        return;
    }

    if (typeof this.events[event] !== 'object') {
        this.events[event] = [];
    }

    this.events[event].push(listener);
    this.activeAutoFirePending.get(event)?.push(true);

    autoFireIfAlreadyEmitted(this, event, listener, false);
};

/**
 * Makes the listener the last to be called when the event is emitted
 * @param {string} event Event name
 * @param {function} listener Event listener
 */
EventEmitter.prototype.makeLast = function (event, listener) {
    if (typeof this.events[event] !== 'object') {
        this.events[event] = [];
    }

    const events = this.events[event];
    const pendingFlags = this.activeAutoFirePending.get(event);
    const idx = events.indexOf(listener);
    const existed = idx > -1;
    let wasPending = false;

    if (existed) {
        events.splice(idx, 1);
        if (pendingFlags) {
            wasPending = Boolean(pendingFlags.splice(idx, 1)[0]);
        }
    }

    events.push(listener);
    if (pendingFlags) {
        pendingFlags.push(existed ? wasPending : true);
    }

    autoFireIfAlreadyEmitted(this, event, listener, existed);
}

/**
 * Makes the listener the first to be called when the event is emitted
 * @param {string} event Event name
 * @param {function} listener Event listener
 */
EventEmitter.prototype.makeFirst = function (event, listener) {
    if (typeof this.events[event] !== 'object') {
        this.events[event] = [];
    }

    const events = this.events[event];
    const pendingFlags = this.activeAutoFirePending.get(event);
    const idx = events.indexOf(listener);
    const existed = idx > -1;
    let wasPending = false;

    if (existed) {
        events.splice(idx, 1);
        if (pendingFlags) {
            wasPending = Boolean(pendingFlags.splice(idx, 1)[0]);
        }
    }

    events.unshift(listener);
    if (pendingFlags) {
        pendingFlags.unshift(existed ? wasPending : true);
    }

    autoFireIfAlreadyEmitted(this, event, listener, existed);
}

/**
 * Removes a listener from an event.
 * @param {string} event Event name
 * @param {function} listener Event listener
 */
EventEmitter.prototype.removeListener = function (event, listener) {
    var idx;

    if (typeof this.events[event] === 'object') {
        idx = indexOf(this.events[event], listener);

        if (idx > -1) {
            this.events[event].splice(idx, 1);
            this.activeAutoFirePending.get(event)?.splice(idx, 1);
        }
    }
};

/**
 * Returns the number of registered listeners for an event.
 * @param {string} event Event name
 * @returns {number}
 */
EventEmitter.prototype.listenerCount = function (event) {
    return Array.isArray(this.events[event]) ? this.events[event].length : 0;
};

function traceEmit(event, args) {
    if (localStorage.getItem('eventTracing') === 'true') {
        console.trace('Event emitted: ' + event, args);
    }
}

/**
 * Emits an event with optional arguments.
 * @param {string} event Event name
 */
EventEmitter.prototype.emit = async function (event) {
    let args = [].slice.call(arguments, 1);
    traceEmit(event, args);

    let i;
    const listeners = typeof this.events[event] === 'object' ? this.events[event].slice() : [];
    const length = listeners.length;
    const pendingFlags = beginAutoFireTracking(this, event, length);
    let lateListeners = [];

    try {
        if (length > 1) {
            trackMacrotaskBurst();
        }
        for (i = 0; i < length; i++) {
            try {
                await listeners[i].apply(this, args);
            }
            catch (err) {
                console.error(err);
                console.trace('Error in event listener');
            }
            if (i + 1 < length) {
                const pendingYield = maybeYieldActiveBurst();
                if (pendingYield) {
                    await pendingYield;
                }
                trackMacrotaskBurst();
            }
        }
    } finally {
        lateListeners = finishAutoFireTracking(this, event, args, pendingFlags);
    }

    for (i = 0; i < lateListeners.length; i++) {
        try {
            await lateListeners[i].apply(this, args);
        }
        catch (err) {
            console.error(err);
            console.trace('Error in event listener');
        }
    }
};

EventEmitter.prototype.emitAndWait = function (event) {
    let args = [].slice.call(arguments, 1);
    traceEmit(event, args);

    let i;
    const listeners = typeof this.events[event] === 'object' ? this.events[event].slice() : [];
    const length = listeners.length;
    const pendingFlags = beginAutoFireTracking(this, event, length);
    let lateListeners = [];

    try {
        for (i = 0; i < length; i++) {
            try {
                listeners[i].apply(this, args);
            }
            catch (err) {
                console.error(err);
                console.trace('Error in event listener');
            }
        }
    } finally {
        lateListeners = finishAutoFireTracking(this, event, args, pendingFlags);
    }

    for (i = 0; i < lateListeners.length; i++) {
        try {
            lateListeners[i].apply(this, args);
        }
        catch (err) {
            console.error(err);
            console.trace('Error in event listener');
        }
    }
};

EventEmitter.prototype.once = function (event, listener) {
    let called = false;
    this.on(event, function g() {
        if (called) {
            return;
        }
        called = true;
        this.removeListener(event, g);
        listener.apply(this, arguments);
    });
};

export { EventEmitter }
