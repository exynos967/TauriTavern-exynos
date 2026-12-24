import { expect, rs, test } from '@rstest/core';
import { act, render, screen } from '@testing-library/react';
import { useState } from 'react';
import { createObservation } from './snapshot.ts';
import { interact } from './interact.ts';
import { captureSummary, renderCapture } from './capture.ts';
import type { CaptureLayout } from './capture.ts';

const observationOptions = {
    sensitiveSelector: '[data-private]',
    omit: (element: Element) => element.matches('.agent-history') ? 'assistant conversation and tool logs' : null,
};

function ref(tree: string, text: string) {
    const line = tree.split('\n').find(candidate => candidate.includes(text));
    const result = line?.match(/\[ref=([^\]]+)\]/)?.[1];
    if (!result) {
        throw new Error(`Missing reference for ${text}: ${tree}`);
    }
    return result;
}
test('a paginated region stays actionable while earlier page and run refs expire', () => {
    const buttons = Array.from({ length: 109 }, (_, index) =>
        `<button>Action ${index}</button>`,
    ).join('');
    document.body.innerHTML = `<section aria-label="Actions"><div class="mes_text">
        <p>${'Opening text '.repeat(200)}</p>${buttons}
        <div class="control-surface"><button class="sr-only" aria-labelledby="last-action"></button>
            <span id="last-action">Action 109</span></div><p>omitted-body-tail</p>
    </div></section>`;
    const observation = createObservation(observationOptions);
    observation.enterRun('one');
    const overview = observation.snapshot({ depth: 1 });
    const oldRef = ref(overview.tree, 'Actions');
    const first = observation.snapshot({ root: oldRef });
    const cursor = first.nextCursor;
    if (!cursor) {
        throw new Error('Expected a continuation');
    }
    const next = observation.snapshot({ cursor });
    expect(next.tree).not.toContain('omitted-body-tail');
    // refs() lists exactly the refs the latest page shows.
    expect(observation.refs()).toEqual([...next.tree.matchAll(/\[ref=([^\]]+)\]/g)].map(match => match[1]));
    expect(() => observation.snapshot({ root: oldRef })).toThrow();
    const button = screen.getByRole('button', { name: 'Action 109' });
    button.onclick = () => button.setAttribute('aria-pressed', 'true');
    screen.getByText('Action 109').scrollIntoView();
    const action = interact({ action: 'click', ref: ref(next.tree, 'Action 109') }, observation, {
        surfaceCandidates: element => element.matches('.control-surface > .sr-only') && element.parentElement
            ? [element.parentElement] : [],
    });
    expect(action.observed).toMatchObject({ pressed: true });
    observation.enterRun('two');
    expect(() => observation.snapshot({ root: ref(next.tree, 'Actions') })).toThrow();
});

test('short refs are not reused when the page module reloads', async () => {
    document.body.innerHTML = '<button>Before reload</button>';
    rs.resetModules();
    const beforeReload = (await import('./snapshot.ts')).createObservation(observationOptions);
    beforeReload.enterRun('run');
    const oldRef = ref(beforeReload.snapshot({}).tree, 'Before reload');

    // Reload the module as a page would, keeping browser storage and conversation history.
    rs.resetModules();
    document.body.innerHTML = '<button>After reload</button>';
    const afterReload = (await import('./snapshot.ts')).createObservation(observationOptions);
    afterReload.enterRun('run');
    const newRef = ref(afterReload.snapshot({}).tree, 'After reload');
    expect(() => afterReload.snapshot({ root: oldRef })).toThrow();
    expect(afterReload.snapshot({ root: newRef }).tree).toContain('After reload');
});

test('selectors reach a replaced region beyond pagination without choosing hidden or ambiguous copies', () => {
    document.body.innerHTML = `${'<button>Background action</button>'.repeat(110)}
        <div style="display:none"><section class="phone"><button>Hidden copy</button></section></div>
        <div data-private><section class="phone"><button id="private-action">Private copy</button></section></div>
        <section class="phone" aria-label="Phone"><button>Open</button></section>`;
    const observation = createObservation(observationOptions);
    observation.enterRun('run');
    expect(observation.snapshot({ depth: 6 }).tree).not.toContain('"Phone"');
    const page = observation.snapshot({ selector: '.phone' });
    const openRef = ref(page.tree, '"Open"');
    let clicks = 0;
    screen.getByRole('button', { name: 'Open' }).onclick = () => { clicks++; };
    expect(() => interact({ action: 'click', ref: openRef, selector: '.phone button' }, observation)).toThrow();
    expect(clicks).toBe(0);
    const phone = screen.getByRole('region', { name: 'Phone' });
    phone.outerHTML = '<section class="phone" aria-label="Phone"><button>Save</button></section>';
    expect(() => interact({ action: 'click', ref: openRef }, observation)).toThrow();

    const save = screen.getByRole('button', { name: 'Save' });
    save.onclick = () => { clicks++; save.textContent = 'Saved'; };
    interact({ action: 'click', selector: '.phone button' }, observation);
    expect(save.textContent).toBe('Saved');
    expect(clicks).toBe(1);
    const fresh = observation.snapshot({ selector: '.phone' });
    expect(fresh.tree).toContain('"Saved"');
    expect(() => observation.snapshot({ selector: '#private-action' })).toThrow();
    expect(() => interact({ action: 'click', selector: '#private-action' }, observation)).toThrow();

    document.body.insertAdjacentHTML('beforeend', '<section class="phone" aria-label="Other phone"><button>Other action</button></section>');
    expect(() => observation.snapshot({ selector: '.phone' })).toThrow();
    expect(() => interact({ action: 'click', selector: '.phone button' }, observation)).toThrow();
    expect(clicks).toBe(1);
    interact({ action: 'click', root: ref(fresh.tree, '"Phone"'), selector: 'button' }, observation);
    expect(clicks).toBe(2);
    const scoped = observation.snapshot({ root: ref(fresh.tree, '"Phone"'), selector: 'button' });
    expect(scoped.tree).toContain('"Saved"');
    expect(scoped.tree).not.toContain('Background action');
});

test('long formatted messages leave embedded controls and following swipes actionable without text pagination', () => {
    const paragraph = '<p>故事正文' + '内容'.repeat(350) + '<strong>强调</strong></p>';
    document.body.innerHTML = `<section aria-label="Chat">
        <div class="mes_text">
            <span style="display:none">hidden-body-text</span><span data-private>sensitive-body-text</span>
            <h2>故事开头</h2>${paragraph.repeat(120)}
            <ul>${'<li>正文列表项</li>'.repeat(100)}</ul>
            <p>end-of-long-body</p>
            <a href="#details">Details</a><button>Embedded action</button>
        </div>
        <button>Previous swipe</button><span>11/11</span>
        <div class="mes_text"><p>第二条消息</p><p>仍然可读</p></div>
    </section>`;
    const observation = createObservation(observationOptions);
    observation.enterRun('run');
    const overview = observation.snapshot({});
    const snapshot = observation.snapshot({ root: ref(overview.tree, 'Chat') });
    expect(snapshot.nextCursor).toBeUndefined();
    expect(snapshot.truncated).toBe(true);
    expect(snapshot.tree).toContain('textTruncated=true');
    expect(snapshot.tree).toContain('故事开头');
    expect(snapshot.tree).not.toContain('end-of-long-body');
    expect(snapshot.tree).not.toContain('hidden-body-text');
    expect(snapshot.tree).not.toContain('sensitive-body-text');
    expect(snapshot.tree).toContain('11/11');
    expect(snapshot.tree).toContain('第二条消息 仍然可读');
    expect(snapshot.tree.length).toBeLessThan(3_000);
    expect(observation.resolve({ ref: ref(snapshot.tree, 'Details') }).element).toBe(screen.getByRole('link'));
    for (const name of ['Embedded action', 'Previous swipe']) {
        const button = screen.getByRole('button', { name });
        button.onclick = () => { button.textContent = 'Done'; };
        button.scrollIntoView();
        interact({ action: 'click', ref: ref(snapshot.tree, name) }, observation);
        expect(button.textContent).toBe('Done');
    }
});

test('snapshots preserve control state while bounding text and omitting sensitive content', () => {
    document.body.innerHTML = `
        <button role="menuitemradio">Model A</button>
        <button aria-label="Alice" title="Al"></button>
        <button aria-label="Delete Alice" title="Delete"></button>
        <input data-private value="secret-should-not-appear">
        <span id="public-key-label">API key</span>
        <input data-private aria-labelledby="public-key-label" value="secret-should-not-appear">
        <input id="self-key" data-private aria-labelledby="self-key" value="secret-should-not-appear">
        <button data-private>secret-should-not-appear</button>
        <div class="agent-history">assistant-history-should-not-appear</div>
        <label><input type="checkbox">Show <span id="secret-label" data-private>secret-label-should-not-appear</span></label>
        <button aria-labelledby="secret-label"></button>
        <button aria-label="Public action" aria-describedby="secret-label"></button>
        <span id="owned-description" aria-owns="secret-label">Public explanation</span>
        <button aria-label="Owned description" aria-describedby="owned-description"></button>
        <label for="described-field" data-private>secret-label-should-not-appear</label>
        <input id="described-field">
        <button aria-label="Label description" aria-describedby="described-field"></button>
        <input aria-label="Readonly" readonly aria-readonly="false">
        <input type="checkbox" aria-label="Checked" checked aria-checked="false">
        <input type="number" aria-label="Limited" min="0" max="2" step="any" value="3" aria-invalid="false">
        <span id="long-description" hidden>${'Long description '.repeat(1_000)}</span>
    `;
    const input = document.createElement('textarea');
    input.setAttribute('aria-label', 'Long value');
    input.setAttribute('aria-describedby', 'long-description');
    input.value = '\u0001\n"'.repeat(100_000);
    document.body.append(input);
    for (let index = 0; index < 8; index++) {
        const body = document.createElement('div');
        body.className = 'mes_text';
        body.textContent = 'Long message '.repeat(1_000);
        document.body.append(body);
    }
    const observation = createObservation(observationOptions);
    observation.enterRun('run');
    const snapshot = observation.snapshot({});
    expect(snapshot.tree.match(/Model A/g)).toHaveLength(1);
    expect(snapshot.tree.split('\n').find(line => line.includes('"Alice"'))).toContain('description="Al"');
    expect(snapshot.tree.split('\n').find(line => line.includes('"Delete Alice"'))).not.toContain('description=');
    expect(snapshot.tree).toContain('valueTruncated=true');
    expect(snapshot.tree).toContain('descriptionTruncated=true');
    expect(snapshot.tree).toContain('"Public action"');
    expect(snapshot.tree).toContain('"API key"');
    expect(snapshot.tree).not.toContain('secret-should-not-appear');
    expect(snapshot.tree).not.toContain('assistant-history-should-not-appear');
    expect(snapshot.tree).not.toContain('secret-label-should-not-appear');
    expect(snapshot.tree.split('\n').find(line => line.includes('"Readonly"'))).toContain('readOnly=true');
    expect(snapshot.tree.split('\n').find(line => line.includes('"Checked"'))).toContain('checked=true');
    expect(snapshot.tree.split('\n').find(line => line.includes('"Limited"'))).toContain('invalid=true');
    expect(JSON.stringify(snapshot).length).toBeLessThan(8_000);
    screen.getByRole<HTMLInputElement>('spinbutton', { name: 'Limited' }).value = '1';
    expect(observation.snapshot({}).tree.split('\n').find(line => line.includes('"Limited"'))).toContain('invalid=false');
});

test('fill updates React controlled state, not just the DOM value', () => {
    function Form() {
        const [text, setText] = useState('before');
        return (
            <>
                <input aria-label="Text" value={text} onChange={event => setText(event.target.value)} />
                <output>{text}</output>
            </>
        );
    }
    render(<Form />);
    const observation = createObservation(observationOptions);
    observation.enterRun('run');
    act(() => {
        interact({ action: 'fill', selector: 'input[aria-label="Text"]', value: 'after' }, observation);
    });
    expect(screen.getByRole('status').textContent).toBe('after');
});

test('capture layout masks private regions and clips targets to the visible viewport', () => {
    document.body.innerHTML = `<div data-private id="sensitive"><button id="sensitive-child">Private</button></div>
        <input type="password" id="password"><div class="agent-history" id="history"><div id="history-child">Conversation</div></div>
        <div class="cm-editor" id="editor">Custom CSS</div><button id="partial">Partially visible</button><button id="outside">Outside</button>`;
    const bounds: Record<string, DOMRect> = {
        sensitive: new DOMRect(10, 20, 100, 40), 'sensitive-child': new DOMRect(20, 25, 50, 20),
        password: new DOMRect(10, 80, 100, 20), history: new DOMRect(200, 20, 200, 150),
        'history-child': new DOMRect(210, 30, 100, 20), editor: new DOMRect(10, 200, 300, 100),
        partial: new DOMRect(-20, 300, 100, 30), outside: new DOMRect(window.innerWidth + 10, 300, 100, 30),
    };
    for (const [id, { x, y, width, height }] of Object.entries(bounds)) {
        document.getElementById(id)!.style.cssText = `position: fixed; box-sizing: border-box; margin: 0; left: ${x}px; top: ${y}px; width: ${width}px; height: ${height}px`;
    }
    const observation = createObservation(observationOptions);
    observation.enterRun('capture');
    expect(() => observation.captureLayout({ marks: true })).toThrow('Call app_snapshot first');
    const layout = observation.captureLayout({});
    expect(layout.masks).toEqual([
        { x: 10, y: 20, width: 100, height: 40 },
        { x: 10, y: 80, width: 100, height: 20 },
        { x: 200, y: 20, width: 200, height: 150 },
    ]);
    const partial = observation.captureLayout({ selector: '#partial' });
    expect(partial.crop).toEqual({ x: 0, y: 300, width: 80, height: 30 });
    expect(partial.cropClipped).toBe(true);
    expect(() => observation.captureLayout({ selector: '#outside' })).toThrow('outside the visible part of the page');
    observation.snapshot({ selector: '#partial' });
    expect(observation.captureLayout({ marks: true }).marks).toHaveLength(1);
    document.getElementById('partial')!.remove();
    const staleMarks = observation.captureLayout({ marks: true });
    expect(staleMarks.marks).toHaveLength(0);
    expect(captureSummary(staleMarks, { width: 800, height: 600 })).toContain('Red boxes mark 0 of the 1 refs');
});

test('interact guards reject unsupported fill targets, SVG, disabled, inert, and elements behind a modal dialog', () => {
    document.body.innerHTML = `<input id="pw" type="password" value="secret"><input id="file-in" type="file">
        <textarea id="cm-ta" class="cm-editor">editor-before</textarea><div id="cm-box" class="cm-editor" style="width:80px;height:30px">editor</div>
        <input id="ro-prop" readonly value="ro-before"><input id="ro-aria" aria-readonly="true" value="aria-ro-before">
        <textarea id="ok-ta">before</textarea>
        <svg width="40" height="40" style="display:block"><rect id="svg-rect" width="40" height="40" fill="blue"></rect></svg>
        <input id="disabled-in" disabled value="disabled-before"><button id="aria-disabled-btn" aria-disabled="true">Aria disabled</button>
        <div inert><button id="inert-btn">Inert</button><input id="inert-in" value="inert-before"></div>
        <button id="outside-modal">Outside modal</button>
        <dialog id="modal-dialog"><button id="inside-modal">Inside modal</button></dialog>`;
    const observation = createObservation(observationOptions);
    observation.enterRun('guards');
    let blockedClicks = 0;
    let insideClicks = 0;
    let outsideClicks = 0;
    for (const id of ['svg-rect', 'aria-disabled-btn', 'inert-btn']) {
        document.getElementById(id)!.addEventListener('click', () => { blockedClicks++; });
    }
    document.getElementById('outside-modal')!.addEventListener('click', () => { outsideClicks++; });
    document.getElementById('inside-modal')!.addEventListener('click', () => { insideClicks++; });
    const dialog = document.getElementById('modal-dialog') as HTMLDialogElement;

    expect(() => interact({ action: 'fill', selector: '#pw', value: 'hacked' }, observation)).toThrow('Password and file inputs are not supported');
    expect((document.getElementById('pw') as HTMLInputElement).value).toBe('secret');
    expect(() => interact({ action: 'fill', selector: '#file-in', value: 'a.txt' }, observation)).toThrow('Password and file inputs are not supported');
    expect(() => interact({ action: 'fill', selector: '#cm-ta', value: 'changed' }, observation)).toThrow('complex editor');
    expect((document.getElementById('cm-ta') as HTMLTextAreaElement).value).toBe('editor-before');
    expect(() => interact({ action: 'fill', selector: '#cm-box', value: 'changed' }, observation)).toThrow('complex editor');
    expect(() => interact({ action: 'fill', selector: '#ro-prop', value: 'changed' }, observation)).toThrow('read-only');
    expect((document.getElementById('ro-prop') as HTMLInputElement).value).toBe('ro-before');
    expect(() => interact({ action: 'fill', selector: '#ro-aria', value: 'changed' }, observation)).toThrow('read-only');
    expect((document.getElementById('ro-aria') as HTMLInputElement).value).toBe('aria-ro-before');
    interact({ action: 'fill', selector: '#ok-ta', value: 'updated' }, observation);
    expect((document.getElementById('ok-ta') as HTMLTextAreaElement).value).toBe('updated');

    expect(() => interact({ action: 'click', selector: '#svg-rect' }, observation)).toThrow('does not support this element');
    expect(() => interact({ action: 'fill', selector: '#disabled-in', value: 'changed' }, observation)).toThrow('disabled');
    expect((document.getElementById('disabled-in') as HTMLInputElement).value).toBe('disabled-before');
    expect(() => interact({ action: 'click', selector: '#aria-disabled-btn' }, observation)).toThrow('disabled');
    expect(() => interact({ action: 'click', selector: '#inert-btn' }, observation)).toThrow('inactive');
    expect(() => interact({ action: 'fill', selector: '#inert-in', value: 'changed' }, observation)).toThrow('inactive');
    expect((document.getElementById('inert-in') as HTMLInputElement).value).toBe('inert-before');
    expect(blockedClicks).toBe(0);

    dialog.showModal();
    try {
        expect(() => interact({ action: 'click', selector: '#outside-modal' }, observation)).toThrow('modal dialog');
        expect(outsideClicks).toBe(0);
        interact({ action: 'click', selector: '#inside-modal' }, observation);
        expect(insideClicks).toBe(1);
    } finally {
        dialog.close();
    }
    interact({ action: 'click', selector: '#outside-modal' }, observation);
    expect(outsideClicks).toBe(1);
});

test('select and set_checked enforce control rules and fall back to associated labels', () => {
    document.body.innerHTML = `<select id="single"><option value="a">Alpha</option><option value="b">Beta</option>
        <option value="off" disabled>Disabled</option><optgroup label="Locked" disabled><option value="group-off">Grouped</option></optgroup></select>
        <select id="multi" multiple><option value="x">X</option><option value="y">Y</option></select>
        <input id="plain-text" type="text" value="text"><input id="chk" type="checkbox">
        <input id="radio-a" type="radio" name="plan" value="a" checked><input id="radio-b" type="radio" name="plan" value="b">
        <input id="covered-chk" type="checkbox" style="position:fixed;left:20px;top:160px;width:1px;height:1px;opacity:0;pointer-events:none">
        <label for="covered-chk" style="position:fixed;left:20px;top:160px;width:140px;height:32px;display:block">Toggle via label</label>`;
    const observation = createObservation(observationOptions);
    observation.enterRun('controls');
    const single = document.getElementById('single') as HTMLSelectElement;
    const events: string[] = [];
    single.addEventListener('input', () => events.push('input'));
    single.addEventListener('change', () => events.push('change'));

    const selected = interact({ action: 'select', selector: '#single', value: 'b' }, observation);
    expect({ dispatched: selected.dispatched, value: single.value, events, observed: selected.observed }).toMatchObject({
        dispatched: true, value: 'b', events: ['input', 'change'], observed: { value: 'b' },
    });
    for (const value of ['missing', 'off', 'group-off']) {
        expect(() => interact({ action: 'select', selector: '#single', value }, observation)).toThrow('missing or disabled');
    }
    expect(single.value).toBe('b');
    expect(() => interact({ action: 'select', selector: '#multi', value: 'x' }, observation)).toThrow('single-select');
    expect(() => interact({ action: 'select', selector: '#plain-text', value: 'text' }, observation)).toThrow('single-select');

    const chk = document.getElementById('chk') as HTMLInputElement;
    const radioA = document.getElementById('radio-a') as HTMLInputElement;
    const radioB = document.getElementById('radio-b') as HTMLInputElement;
    const coveredChk = document.getElementById('covered-chk') as HTMLInputElement;
    expect(() => interact({ action: 'set_checked', selector: '#plain-text', checked: true }, observation)).toThrow('checkbox and radio');
    expect(interact({ action: 'set_checked', selector: '#chk', checked: true }, observation).dispatched).toBe(true);
    expect(chk.checked).toBe(true);
    expect(interact({ action: 'set_checked', selector: '#chk', checked: true }, observation).dispatched).toBe(false);
    expect(interact({ action: 'set_checked', selector: '#chk', checked: false }, observation).dispatched).toBe(true);
    expect(chk.checked).toBe(false);

    expect(interact({ action: 'set_checked', selector: '#radio-b', checked: true }, observation).dispatched).toBe(true);
    expect({ a: radioA.checked, b: radioB.checked }).toEqual({ a: false, b: true });
    expect(() => interact({ action: 'set_checked', selector: '#radio-b', checked: false }, observation)).toThrow('cannot be unchecked');
    expect(radioB.checked).toBe(true);

    const feedbackPoints: { x: number; y: number }[] = [];
    const viaLabel = interact({ action: 'set_checked', selector: '#covered-chk', checked: true }, observation, {
        feedback: point => { feedbackPoints.push(point); },
    });
    expect({ dispatched: viaLabel.dispatched, checked: coveredChk.checked, feedbackPoints }).toEqual({
        dispatched: true, checked: true, feedbackPoints: [{ x: 90, y: 176 }],
    });
});

test('hit-occlusion redacts sensitive or omitted blockers and cyclic aria-labelledby terminates cleanly', () => {
    document.body.innerHTML = `<button id="under-secret" style="position:fixed;left:20px;top:20px;width:120px;height:40px">Target 1</button>
        <button id="secret-blocker-id" data-private style="position:fixed;left:20px;top:20px;width:120px;height:40px;z-index:10">secret-overlay-text</button>
        <button id="under-omitted" style="position:fixed;left:20px;top:80px;width:120px;height:40px">Target 2</button>
        <div class="agent-history" style="position:fixed;left:20px;top:80px;width:120px;height:40px;z-index:10">
            <button id="omitted-blocker-id" style="width:100%;height:100%">omitted-overlay-text</button>
        </div>
        <button id="under-public" style="position:fixed;left:20px;top:140px;width:120px;height:40px">Target 3</button>
        <button id="public-blocker-id" style="position:fixed;left:20px;top:140px;width:120px;height:40px;z-index:10">Public cover</button>
        <span id="cycle-a" aria-labelledby="cycle-b">Cycle Alpha</span><span id="cycle-b" aria-labelledby="cycle-a">Cycle Beta</span>
        <button id="cycle-btn" aria-labelledby="cycle-a"></button>
        <span id="cycle-c" aria-labelledby="cycle-d">Cycle Public</span><span id="cycle-d" aria-labelledby="cycle-c cycle-secret">Cycle Link</span>
        <span id="cycle-secret" data-private>secret-cycle-leak</span><button id="cycle-secret-btn" aria-labelledby="cycle-c"></button>`;
    const observation = createObservation(observationOptions);
    observation.enterRun('redaction-cycle');
    const catchError = (action: () => unknown) => {
        try { action(); } catch (error) { return error instanceof Error ? error.message : String(error); }
        throw new Error('Expected action to throw');
    };
    const secretHit = catchError(() => interact({ action: 'click', selector: '#under-secret' }, observation));
    expect(secretHit).toContain('button (content omitted)');
    expect(secretHit).not.toContain('secret-blocker-id');
    expect(secretHit).not.toContain('secret-overlay-text');

    const omittedHit = catchError(() => interact({ action: 'click', selector: '#under-omitted' }, observation));
    expect(omittedHit).toContain('button (content omitted)');
    expect(omittedHit).not.toContain('omitted-blocker-id');
    expect(omittedHit).not.toContain('omitted-overlay-text');

    const publicHit = catchError(() => interact({ action: 'click', selector: '#under-public' }, observation));
    expect(publicHit).toContain('public-blocker-id');
    expect(publicHit).toContain('Public cover');

    const snapshot = observation.snapshot({ depth: 6 });
    expect(snapshot.tree).toContain('button "Cycle Alpha"');
    expect(snapshot.tree).not.toContain('secret-cycle-leak');
    expect(snapshot.tree).not.toContain('button "Cycle Public"');
});

test('renderCapture clamps longest edge without upscaling, maps HiDPI crops, paints masks #808080 and clamps marks', async () => {
    const makeBitmap = (width: number, height: number, paint: (ctx: CanvasRenderingContext2D) => void) => {
        const canvas = document.createElement('canvas');
        canvas.width = width;
        canvas.height = height;
        paint(canvas.getContext('2d')!);
        return createImageBitmap(canvas);
    };
    const decodePixels = async (blob: Blob) => {
        const decoded = await createImageBitmap(blob);
        try {
            const canvas = document.createElement('canvas');
            canvas.width = decoded.width;
            canvas.height = decoded.height;
            const ctx = canvas.getContext('2d')!;
            ctx.drawImage(decoded, 0, 0);
            return {
                width: decoded.width,
                height: decoded.height,
                at: (x: number, y: number): [number, number, number] => {
                    const data = ctx.getImageData(x, y, 1, 1).data;
                    return [data[0] ?? 0, data[1] ?? 0, data[2] ?? 0];
                },
            };
        } finally { decoded.close(); }
    };
    const baseLayout = (viewport: { width: number; height: number }): CaptureLayout => ({
        viewport, crop: null, cropClipped: false, masks: [], marks: [], markPage: null, markTotal: 0,
    });

    const landscape = await makeBitmap(2560, 1280, ctx => { ctx.fillStyle = '#0044ff'; ctx.fillRect(0, 0, 2560, 1280); });
    const portrait = await makeBitmap(1000, 2000, ctx => { ctx.fillStyle = '#0044ff'; ctx.fillRect(0, 0, 1000, 2000); });
    const small = await makeBitmap(400, 250, ctx => { ctx.fillStyle = '#0044ff'; ctx.fillRect(0, 0, 400, 250); });
    try {
        const landOut = await renderCapture(landscape, { ...baseLayout({ width: 1280, height: 640 }), masks: [{ x: 200, y: 100, width: 200, height: 100 }] });
        const landImg = await decodePixels(landOut.blob);
        expect({ w: landOut.width, h: landOut.height, iw: landImg.width, ih: landImg.height, type: landOut.blob.type })
            .toEqual({ w: 1280, h: 640, iw: 1280, ih: 640, type: 'image/jpeg' });
        const [lmR, lmG, lmB] = landImg.at(300, 150);
        expect(Math.abs(lmR - 128) <= 3 && Math.abs(lmG - 128) <= 3 && Math.abs(lmB - 128) <= 3).toBe(true);
        const [loR, , loB] = landImg.at(500, 250);
        expect(loB > 170 && loR < 40).toBe(true);
        const portOut = await renderCapture(portrait, baseLayout({ width: 500, height: 1000 }));
        expect({ width: portOut.width, height: portOut.height }).toEqual({ width: 640, height: 1280 });
        const smallOut = await renderCapture(small, baseLayout({ width: 400, height: 250 }));
        expect({ width: smallOut.width, height: smallOut.height }).toEqual({ width: 400, height: 250 });
    } finally { landscape.close(); portrait.close(); small.close(); }

    // 2x HiDPI (1200x800 for 600x400 viewport): green patch at CSS (200,100,100,100), mask at CSS (250,150,50,50).
    const hidpi = await makeBitmap(1200, 800, ctx => {
        ctx.fillStyle = '#0033cc';
        ctx.fillRect(0, 0, 1200, 800);
        ctx.fillStyle = '#00cc44';
        ctx.fillRect(400, 200, 200, 200);
    });
    try {
        const rendered = await renderCapture(hidpi, {
            viewport: { width: 600, height: 400 }, crop: { x: 150, y: 50, width: 200, height: 200 }, cropClipped: false,
            masks: [{ x: 250, y: 150, width: 50, height: 50 }],
            marks: [
                { label: 'e1', rect: { x: -120, y: -120, width: 40, height: 40 } },
                { label: 'e9', rect: { x: 500, y: 500, width: 40, height: 40 } },
            ],
            markPage: 's1', markTotal: 2,
        });
        expect({ width: rendered.width, height: rendered.height }).toEqual({ width: 400, height: 400 });
        const img = await decodePixels(rendered.blob);
        const [bgR, bgG, bgB] = img.at(60, 60);
        expect(bgB > 170 && bgR < 40 && bgG < 80).toBe(true);
        const [grR, grG, grB] = img.at(150, 150);
        expect(grG > 180 && grR < 40 && grB < 100).toBe(true);
        for (const [x, y] of [[225, 225], [250, 250], [275, 275]] as const) {
            const [r, g, b] = img.at(x, y);
            expect(Math.abs(r - 128) <= 3 && Math.abs(g - 128) <= 3 && Math.abs(b - 128) <= 3).toBe(true);
        }
        for (const [x, y] of [[3, 2], [397, 398]] as const) {
            const [r, g, b] = img.at(x, y);
            expect(r > 200 && g < 100 && b < 90).toBe(true);
        }
    } finally { hidpi.close(); }
});
