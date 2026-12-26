// @ts-check

/** @type {WeakMap<Element, Element>} */
const runtimeBoxes = new WeakMap();

/** @param {Element} source @param {Element} box */
export function setRuntimeBox(source, box) {
    runtimeBoxes.set(source, box);
}

/** @param {Element} source */
export function getRuntimeBox(source) {
    const box = runtimeBoxes.get(source);
    if (box?.isConnected) return box;
    return source.getClientRects().length ? source : source.parentElement;
}

/**
 * One long row can span many viewports. Only defer a first grant when we have
 * a measurable placeholder: hidden sources alone cannot tell us where it is.
 * @param {HTMLElement} root
 * @param {Element} source
 * @param {() => void} ready
 */
export function deferDistantRuntime(root, source, ready) {
    if (typeof IntersectionObserver !== 'function') return null;
    const host = getRuntimeBox(source);
    if (!host) return null;
    const rect = host.getBoundingClientRect();
    const viewport = root.getBoundingClientRect();
    if (!rect.height || !viewport.height) return null;
    const margin = Math.max(400, viewport.height);
    if (rect.bottom >= viewport.top - margin && rect.top <= viewport.bottom + margin) return null;
    const observer = new IntersectionObserver(entries => {
        if (!entries.some(entry => entry.isIntersecting)) return;
        observer.disconnect();
        ready();
    }, { root, rootMargin: `${margin}px 0px` });
    observer.observe(host);
    return () => observer.disconnect();
}
