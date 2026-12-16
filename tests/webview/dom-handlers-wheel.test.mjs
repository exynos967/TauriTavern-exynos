import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

test('attaches non-passive document wheel listener only while a number input is focused', async () => {
    const { window: win, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    const doc = win.document;

    const originalAdd = doc.addEventListener.bind(doc);
    const originalRemove = doc.removeEventListener.bind(doc);
    const activeNonPassiveWheel = new Set();

    doc.addEventListener = function spyAdd(type, listener, options) {
        if (type === 'wheel' && typeof options === 'object' && options?.passive === false) {
            activeNonPassiveWheel.add(listener);
        }
        return originalAdd(type, listener, options);
    };
    doc.removeEventListener = function spyRemove(type, listener, options) {
        if (type === 'wheel') {
            activeNonPassiveWheel.delete(listener);
        }
        return originalRemove(type, listener, options);
    };

    try {
        const { initDomHandlers } = await load('scripts/dom-handlers.js');
        initDomHandlers();
        expect(activeNonPassiveWheel.size).toBe(0);

        const num = doc.createElement('input');
        num.type = 'number';
        num.step = '1';
        num.value = '5';
        const txt = doc.createElement('input');
        txt.type = 'text';
        doc.body.append(num, txt);

        num.focus();
        expect(activeNonPassiveWheel.size).toBe(1);

        const wheelOnNum = new win.WheelEvent('wheel', { deltaY: -100, bubbles: true, cancelable: true });
        num.dispatchEvent(wheelOnNum);
        expect(wheelOnNum.defaultPrevented).toBe(true);
        expect(num.value).toBe('6');

        txt.focus();
        expect(activeNonPassiveWheel.size).toBe(0);

        const wheelOnTxt = new win.WheelEvent('wheel', { deltaY: 100, bubbles: true, cancelable: true });
        txt.dispatchEvent(wheelOnTxt);
        expect(wheelOnTxt.defaultPrevented).toBe(false);

        // Removing a focused number input does not fire focusout; the first wheel detaches it.
        num.focus();
        expect(activeNonPassiveWheel.size).toBe(1);
        num.remove();
        const wheelAfterRemove = new win.WheelEvent('wheel', { deltaY: 100, bubbles: true, cancelable: true });
        doc.body.dispatchEvent(wheelAfterRemove);
        expect(wheelAfterRemove.defaultPrevented).toBe(false);
        expect(activeNonPassiveWheel.size).toBe(0);
    } finally {
        doc.addEventListener = originalAdd;
        doc.removeEventListener = originalRemove;
    }
});
