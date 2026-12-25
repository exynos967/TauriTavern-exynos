// @ts-check

/**
 * The only native `#chat` scroll writer for both upstream calls and the bounded
 * virtualizer. Geometry policy stays outside this adapter.
 *
 * @param {HTMLElement} root
 * @param {{ animateTop?: (top: number, duration: number) => void }} [options]
 */
export function createChatScrollAdapter(root, { animateTop } = {}) {
    if (!(root instanceof HTMLElement)) {
        throw new TypeError('ChatSurface scroll root must be an HTMLElement');
    }

    /** @type {number | null} */
    let programmaticTop = null;
    let programmaticSeq = 0;

    /** @param {number} before */
    function recordProgrammaticWrite(before) {
        const after = root.scrollTop;
        if (after !== before) {
            programmaticTop = after;
            programmaticSeq += 1;
        }
    }

    return Object.freeze({
        top: () => root.scrollTop,
        height: () => root.scrollHeight,
        readProgrammaticScroll: () => Object.freeze({ top: programmaticTop, seq: programmaticSeq }),
        /** @param {number} top */
        setTop(top) {
            if (!Number.isFinite(top)) {
                throw new TypeError('ChatSurface scroll top must be finite');
            }
            const before = root.scrollTop;
            root.scrollTop = top;
            recordProgrammaticWrite(before);
        },
        /** @param {number} offset */
        offsetTop(offset) {
            if (!Number.isFinite(offset)) {
                throw new TypeError('ChatSurface scroll offset must be finite');
            }
            const before = root.scrollTop;
            root.scrollTop += offset;
            recordProgrammaticWrite(before);
        },
        /** @param {ScrollToOptions} options */
        scrollTo(options) {
            const before = root.scrollTop;
            root.scrollTo(options);
            recordProgrammaticWrite(before);
        },
        /** @param {number} offset @param {{ adjustments?: number; behavior?: ScrollBehavior }} options */
        virtualScrollTo(offset, { adjustments = 0, behavior } = {}) {
            if (!Number.isFinite(offset) || !Number.isFinite(adjustments)) {
                throw new TypeError('ChatSurface virtual scroll requires finite offsets');
            }
            const before = root.scrollTop;
            const top = offset + adjustments;
            // CSS `scroll-behavior: smooth` animates `'auto'`; virtualizer jumps must stay synchronous unless `'smooth'` is requested.
            root.scrollTo({ top, behavior: behavior === 'smooth' ? 'smooth' : 'instant' });
            recordProgrammaticWrite(before);
        },
        /** @param {number} top @param {number} duration */
        animateTop(top, duration) {
            if (!Number.isFinite(top) || !Number.isFinite(duration) || duration < 0) {
                throw new TypeError('ChatSurface animated scroll requires finite top and duration');
            }
            if (animateTop) {
                animateTop(top, duration);
                return;
            }
            root.scrollTo({ top, behavior: 'smooth' });
        },
    });
}
