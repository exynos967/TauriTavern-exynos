const IDLE_MS = 3500;
const IDLE_EASING = 'steps(4, end)';
const activeRoots = new WeakMap();
const timingFields = new Set(['offset', 'computedOffset', 'easing', 'composite', 'opacity']);

// Keep the animation clock and iteration events running. Only quantize small
// opacity pulses; don't change keyframes, controls or finite transitions.
function isDecorativePulse(animation) {
    const effect = animation.effect;
    const target = effect?.target;
    if (!target || !effect.updateTiming || !('animationName' in animation) || animation.playState !== 'running'
        || !target.matches('span:empty, i:empty, div:empty')
        || target.closest('button, a, label, [tabindex], [role], [aria-live], [aria-busy], [onclick], [contenteditable]')) return false;
    const timing = effect.getTiming();
    if (timing.iterations !== Infinity || !(timing.duration >= 1000)) return false;
    const frames = effect.getKeyframes();
    if (!frames.length || !frames.every(frame => 'opacity' in frame && Object.keys(frame).every(key => timingFields.has(key)))) return false;
    const { width, height } = target.getBoundingClientRect();
    return width > 0 && height > 0 && width <= 16 && height <= 16
        && target.ownerDocument.defaultView.getComputedStyle(target).boxShadow !== 'none';
}

/** @param {HTMLElement} root @param {boolean} enabled */
export function setChatCardReducedMotion(root, enabled) {
    if (!enabled) {
        activeRoots.get(root)?.();
        activeRoots.delete(root);
        return;
    }
    if (activeRoots.has(root)) return;
    const controller = new AbortController();
    const { signal } = controller;
    // Never hold an old frame alive across virtual eviction or navigation.
    const bound = new WeakSet();
    const limited = new WeakMap();
    let timer;
    let idle = false;

    function sync() {
        for (const frame of root.querySelectorAll('.mes iframe')) {
            const doc = frame.contentDocument;
            if (!doc?.getAnimations) continue;
            if (idle) {
                const pulses = doc.getAnimations().filter(isDecorativePulse);
                if (!pulses.length) continue;
                limited.set(doc, pulses.map(pulse => {
                    const effect = pulse.effect;
                    const original = effect.getTiming().easing;
                    effect.updateTiming({ easing: IDLE_EASING });
                    return { effect, original, applied: effect.getTiming().easing };
                }));
            } else {
                for (const { effect, original, applied } of limited.get(doc) ?? []) {
                    if (effect.getTiming().easing === applied) effect.updateTiming({ easing: original });
                }
                limited.delete(doc);
            }
        }
    }

    function rest() {
        if (idle) return;
        idle = true;
        sync();
    }

    function activity() {
        clearTimeout(timer);
        if (root.ownerDocument.hidden) {
            rest();
            return;
        }
        if (idle) {
            idle = false;
            sync();
        }
        timer = setTimeout(rest, IDLE_MS);
    }

    function bindFrame(frame) {
        if (!frame.matches?.('.mes iframe')) return;
        const doc = frame.contentDocument;
        if (!doc?.getAnimations || bound.has(doc)) return;
        bound.add(doc);
        for (const type of ['pointerdown', 'keydown', 'wheel']) {
            doc.addEventListener(type, activity, { capture: true, passive: true, signal });
        }
        doc.addEventListener('animationstart', activity, { capture: true, signal });
        activity();
    }

    root.addEventListener('load', event => bindFrame(event.target), { capture: true, signal });
    for (const type of ['pointerdown', 'keydown', 'scroll']) {
        root.addEventListener(type, activity, { passive: true, signal });
    }
    root.ownerDocument.addEventListener('visibilitychange', activity, { signal });
    activeRoots.set(root, () => {
        controller.abort();
        clearTimeout(timer);
        idle = false;
        sync();
    });
    for (const frame of root.querySelectorAll('.mes iframe')) bindFrame(frame);
}
