import { expect, test } from '@rstest/core';
import { createObservation, interact } from '@tauritavern/app-use';
import { createInteractionOptions } from '../../src/scripts/extensions/in-app-agent/src/tools.ts';
import { importFrontend } from '../helpers/frontend.mjs';

const { initDrawers, toggleInlineDrawer } = await importFrontend('scripts/drawers.js');
const { initLegacyControls } = await importFrontend('scripts/legacy-controls.js');

const loaded = frame => new Promise(resolve => frame.addEventListener('load', resolve, { once: true }));
const interactionOptions = createInteractionOptions(() => { throw new Error('Nested #chat must not use the host scroller'); });

function ref(page, name) {
    const line = page.tree.split('\n').find(line => line.includes(`[ref=`) && line.includes(`"${name}"`));
    const value = line?.match(/\[ref=([^\]]+)\]/)?.[1];
    if (!value) throw new Error(`Missing ${name}: ${page.tree}`);
    return value;
}

function throws(action, message) {
    try { action(); } catch (error) { return error; }
    throw new Error(message);
}

async function mountFrame(parent, title, html, { blob = false } = {}) {
    const frame = parent.ownerDocument.createElement('iframe');
    frame.title = title;
    frame.style.cssText = 'width:90%;height:300px;border:4px solid gray;padding:6px;transform:scale(.85);transform-origin:top left';
    const url = blob ? URL.createObjectURL(new Blob([html], { type: 'text/html' })) : null;
    if (url) frame.src = url;
    else frame.srcdoc = html;
    const ready = loaded(frame);
    parent.append(frame);
    await ready;
    if (url) URL.revokeObjectURL(url);
    return frame;
}

test('app-use enters frames explicitly, respects outer obstruction, follows navigation and keeps parked pages out', async () => {
    const fixture = document.createElement('div');
    fixture.style.cssText = 'position:fixed;left:12px;top:100px;width:calc(100% - 24px);height:420px;background:white';
    document.body.append(fixture);
    const observation = createObservation();
    observation.enterRun('iframe-check');
    const main = () => observation.snapshot({ depth: 6 });
    const enter = (page, name) => observation.snapshot({ root: ref(page, name), depth: 6 });
    const act = (page, name, args) => interact({ ...args, ref: ref(page, name) }, observation, interactionOptions);
    try {
        const frame = await mountFrame(fixture, 'Embedded form', `<!doctype html>
            <section aria-label="Child form">
            <label>Child text<input oninput="document.querySelector('output').value=this.value"></label>
            <button onclick="this.textContent='Clicked'">Child action</button>
            <output>before</output></section>`);
        const overview = main();
        expect(!overview.tree.includes('Child text'), 'overview entered a frame implicitly').toBeTruthy();
        const filled = interact({ action: 'fill', root: ref(overview, 'Embedded form'), selector: 'input', value: 'changed' }, observation, interactionOptions);
        expect(filled.observed.connected, 'selector readback used the main document for an iframe target').toBeTruthy();
        const page = enter(overview, 'Embedded form');
        const child = frame.contentDocument;
        expect(child.querySelector('output').value === 'changed', 'child did not receive the input event').toBeTruthy();
        // ST's compositor workaround also changes fixed positioning; scope it to this scenario.
        document.documentElement.style.cssText = '-webkit-transform:translateZ(0);-webkit-backface-visibility:hidden;-webkit-perspective:1000';
        try {
            const clicked = act(page, 'Child action', { action: 'click' });
            expect(clicked.dispatched && child.querySelector('button').textContent === 'Clicked', 'ST root perspective prevented the iframe click').toBeTruthy();
        } finally { document.documentElement.style.cssText = ''; }

        const childRef = ref(page, 'Child text');
        const childFormRef = ref(page, 'Child form');
        const overlay = document.createElement('div');
        overlay.id = 'app-use-blocker';
        overlay.style.cssText = 'position:fixed;inset:0;background:#ffffff01;z-index:99999';
        document.body.append(overlay);
        try {
            const error = throws(() => interact({ action: 'fill', root: childFormRef, selector: 'input', value: 'blocked' }, observation, interactionOptions), 'outer overlay was bypassed');
            expect(error.message.includes('app-use-blocker') && error.message.includes('main page'), 'diagnostic did not identify the outer obstruction').toBeTruthy();
            expect(child.querySelector('output').value === 'changed', 'blocked action changed the child').toBeTruthy();
        }
        finally { overlay.remove(); }
        frame.style.transform = 'translateY(-1000px)';
        try {
            const error = throws(() => interact({ action: 'fill', ref: childRef, value: 'outside' }, observation, interactionOptions), 'offscreen frame was operated');
            expect(error.message.includes('outside the visible area') && error.message.includes('main page'), 'offscreen diagnostic lost the containing page').toBeTruthy();
            expect(child.querySelector('output').value === 'changed', 'offscreen action changed the child').toBeTruthy();
        } finally { frame.style.transform = 'scale(.85)'; }
        act(page, 'Child text', { action: 'fill', value: 'recovered' });
        expect(child.querySelector('output').value === 'recovered', 'action did not recover after removing the overlay').toBeTruthy();

        const adopted = child.createElement('input');
        adopted.setAttribute('aria-label', 'Adopted input');
        fixture.prepend(adopted);
        const mainResult = interact({ action: 'fill', selector: 'input[aria-label="Adopted input"]', value: 'adopted' }, observation, interactionOptions);
        expect(adopted.value === 'adopted' && mainResult.observed.connected, 'unscoped selector did not use the main document').toBeTruthy();
        act(page, 'Child text', { action: 'fill', value: 'after main-page action' });
        expect(child.querySelector('output').value === 'after main-page action', 'selector changed the existing snapshot scope').toBeTruthy();

        initDrawers();
        initLegacyControls();
        const drawer = child.createElement('div');
        drawer.className = 'inline-drawer';
        drawer.innerHTML = '<div class="inline-drawer-toggle"><i class="inline-drawer-icon down"></i></div><div class="inline-drawer-content" style="display:none">Adopted panel</div>';
        fixture.prepend(drawer);
        expect(drawer.ownerDocument === document && !(drawer instanceof HTMLElement), 'fixture must retain the iframe prototype after adoption').toBeTruthy();
        await new Promise(requestAnimationFrame);
        const icon = drawer.querySelector('.inline-drawer-icon');
        const content = drawer.querySelector('.inline-drawer-content');
        expect(document.getElementById(icon.getAttribute('aria-controls')) === content && icon.tabIndex === 0, 'adopted drawer was not discovered').toBeTruthy();
        icon.addEventListener('click', () => toggleInlineDrawer(drawer, 0));
        icon.click();
        expect(content.style.display === 'block' && icon.getAttribute('aria-expanded') === 'true', 'adopted drawer did not open').toBeTruthy();
        icon.focus();
        icon.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
        expect(content.style.display === 'none' && icon.getAttribute('aria-expanded') === 'false', 'adopted drawer did not close through keyboard activation').toBeTruthy();
        icon.classList.replace('down', 'up');
        content.style.display = 'flex';
        await new Promise(requestAnimationFrame);
        expect(icon.getAttribute('aria-expanded') === 'true' && content.style.display === 'flex', 'adopted drawer lost external state projection').toBeTruthy();
        drawer.remove();

        const wrapper = document.createElement('div');
        wrapper.style.cssText = 'width:0;height:0';
        wrapper.innerHTML = `<iframe title="Zero frame" style="width:0;height:0;border:0"></iframe>
            <button style="position:fixed;left:20px;top:70px">Floating child</button>`;
        fixture.append(wrapper);
        const layout = main();
        expect(!layout.tree.includes('Zero frame') && layout.tree.includes('Floating child'), 'zero-size filtering removed a visible descendant or exposed an empty frame').toBeTruthy();
        wrapper.remove();

        child.body.replaceChildren();
        const nested = await mountFrame(child.body, 'Nested page', `<!doctype html><style>body{margin:0}#chat{height:60px;overflow:auto}</style>
            <input aria-label="Nested text"><div id="chat" role="region" aria-label="Local scroller"><div style="height:400px">Content</div></div>`, { blob: true });
        const outer = enter(main(), 'Embedded form');
        let inner = observation.snapshot({ root: ref(outer, 'Nested page'), selector: 'body', depth: 6 });
        act(inner, 'Nested text', { action: 'fill', value: 'nested' });
        const oldInput = nested.contentDocument.querySelector('input');
        expect(oldInput.value === 'nested', 'nested input failed').toBeTruthy();
        act(inner, 'Local scroller', { action: 'scroll', direction: 'down' });
        expect(nested.contentDocument.querySelector('#chat').scrollTop > 0, 'nested #chat used the host scroller').toBeTruthy();

        nested.contentDocument.body.insertAdjacentHTML('beforeend', '<button>Many</button>'.repeat(100));
        inner = enter(enter(main(), 'Embedded form'), 'Nested page');
        const oldRef = ref(inner, 'Nested text');
        const cursor = inner.nextCursor;
        expect(cursor, 'fixture did not create a continuation').toBeTruthy();
        const reload = loaded(nested);
        nested.srcdoc = '<input aria-label="Replacement">';
        await reload;
        throws(() => observation.captureLayout({ marks: true }), 'navigated snapshot silently lost all screenshot marks');
        throws(() => interact({ action: 'fill', ref: oldRef, value: 'stale' }, observation, interactionOptions), 'old document ref remained actionable');
        expect(oldInput.value === 'nested', 'old document was mutated').toBeTruthy();
        throws(() => observation.snapshot({ cursor }), 'old document cursor remained readable');
        const replacement = enter(enter(main(), 'Embedded form'), 'Nested page');
        act(replacement, 'Replacement', { action: 'fill', value: 'recovered' });
        const replacementInput = nested.contentDocument.querySelector('input');
        expect(replacementInput.value === 'recovered', 'fresh observation did not recover after navigation').toBeTruthy();
        const replacementRef = ref(replacement, 'Replacement');
        const reloadOuter = loaded(frame);
        frame.srcdoc = '<p>Outer replacement</p>';
        await reloadOuter;
        throws(() => interact({ action: 'fill', ref: replacementRef, value: 'stale' }, observation, interactionOptions), 'ancestor reload left a live ref');
        expect(replacementInput.value === 'recovered', 'ancestor reload allowed an old document mutation').toBeTruthy();

        const parked = await mountFrame(fixture, 'Parked page', '<input aria-label="Parked input">');
        const parkedRef = ref(enter(main(), 'Parked page'), 'Parked input');
        const inertHost = document.createElement('div');
        inertHost.setAttribute('aria-hidden', 'true');
        inertHost.inert = true;
        inertHost.style.cssText = 'position:fixed;left:0;top:0;width:0;height:0;overflow:hidden;pointer-events:none;opacity:0;z-index:-1';
        document.body.append(inertHost);
        inertHost.append(parked);
        try {
            throws(() => observation.captureLayout({ marks: true }), 'parked snapshot silently lost all screenshot marks');
            throws(() => interact({ action: 'fill', ref: parkedRef, value: 'hidden' }, observation, interactionOptions), 'parked page remained actionable');
            expect(!main().tree.includes('Parked page'), 'parked page leaked into observation').toBeTruthy();
            act(main(), 'Adopted input', { action: 'fill', value: 'still works' });
            expect(adopted.value === 'still works', 'frame failures prevented main-page operations').toBeTruthy();
        } finally {
            inertHost.remove();
        }
    } finally {
        fixture.remove();
    }
});

test('app-use rejects non-axis-aligned iframe transforms, blocks sandboxed opaque-origin frames, and masks sensitive content inside same-origin frames', async () => {
    const fixture = document.createElement('div');
    fixture.style.cssText = 'position:fixed;left:40px;top:100px;width:600px;height:420px;background:white';
    document.body.append(fixture);
    const observation = createObservation({ sensitiveSelector: '[data-private]' });
    observation.enterRun('iframe-security');
    try {
        const wrapper = document.createElement('div');
        wrapper.style.cssText = 'position:fixed;left:40px;top:100px;width:440px;height:320px';
        fixture.append(wrapper);

        const frame = document.createElement('iframe');
        frame.title = 'Mapped child';
        frame.style.cssText = 'position:absolute;left:0;top:0;width:400px;height:280px;border:4px solid gray;padding:6px;box-sizing:content-box;transform:scale(0.5);transform-origin:top left';
        frame.srcdoc = `<!doctype html><style>body{margin:0}</style>
            <button id="child-btn" style="position:fixed;left:10px;top:10px;width:120px;height:40px" onclick="this.dataset.clicks=String(Number(this.dataset.clicks||0)+1)">Child button</button>
            <input id="child-pw" type="password" value="secret" style="position:fixed;left:20px;top:70px;width:100px;height:40px;margin:0;box-sizing:border-box">
            <div id="child-priv" data-private style="position:fixed;left:160px;top:70px;width:80px;height:30px;margin:0;box-sizing:border-box">Private inside frame</div>
            <div id="child-offscreen" data-private style="position:fixed;left:600px;top:600px;width:80px;height:30px">Offscreen secret</div>`;
        const frameReady = loaded(frame);
        wrapper.append(frame);
        await frameReady;

        const sandboxed = document.createElement('iframe');
        sandboxed.title = 'Sandboxed frame';
        sandboxed.setAttribute('sandbox', '');
        sandboxed.style.cssText = 'position:fixed;left:300px;top:100px;width:200px;height:140px;border:1px solid gray';
        sandboxed.srcdoc = '<!doctype html><button>Hidden in sandbox</button>';
        const sandboxReady = loaded(sandboxed);
        fixture.append(sandboxed);
        await sandboxReady;
        expect(sandboxed.contentDocument).toBeNull();

        const overview = observation.snapshot({ depth: 6 });
        const sandboxLine = overview.tree.split('\n').find(line => line.includes('"Sandboxed frame"'));
        expect(sandboxLine).toContain('omitted="content is not accessible from this page; it may be isolated or cross-origin"');
        expect(overview.tree).not.toContain('Hidden in sandbox');
        const sandboxRef = ref(overview, 'Sandboxed frame');
        const enteredSandbox = observation.snapshot({ root: sandboxRef, depth: 6 });
        expect(enteredSandbox.tree).not.toContain('Hidden in sandbox');
        expect(enteredSandbox.tree).toContain('omitted="content is not accessible');
        const enteredSandboxRef = ref(enteredSandbox, 'Sandboxed frame');
        const sandboxSelectorErr = throws(() => observation.snapshot({ root: enteredSandboxRef, selector: 'button' }), 'sandboxed frame allowed selector traversal');
        expect(sandboxSelectorErr.message).toContain('omitted');
        const sandboxInteractErr = throws(() => interact({ action: 'click', root: enteredSandboxRef, selector: 'button' }, observation), 'sandboxed frame allowed interaction');
        expect(sandboxInteractErr.message).toContain('omitted');

        // Same-origin iframe sensitive content is traversed and mapped into top-viewport coordinates by captureLayout.
        // Frame left=40, top=100, border=4, padding=6, scale=0.5 => origin offset (45, 105).
        const layout = observation.captureLayout({});
        expect(layout.masks).toEqual([
            { x: 55, y: 140, width: 50, height: 20 },
            { x: 125, y: 140, width: 40, height: 15 },
        ]);

        const childPage = observation.snapshot({ root: ref(observation.snapshot({ depth: 6 }), 'Mapped child'), depth: 6 });
        const childBtnRef = ref(childPage, 'Child button');
        const childBtn = frame.contentDocument.getElementById('child-btn');

        const rejectedTransforms = [
            { target: frame, prop: 'transform', value: 'rotate(15deg)' },
            { target: frame, prop: 'rotate', value: '15deg' },
            { target: frame, prop: 'transform', value: 'skewX(15deg)' },
            { target: frame, prop: 'transform', value: 'skewY(15deg)' },
            { target: frame, prop: 'transform', value: 'scaleX(-1)' },
            { target: frame, prop: 'transform', value: 'scaleY(-1)' },
            { target: frame, prop: 'scale', value: '-1 1' },
            { target: frame, prop: 'transform', value: 'translate3d(0, 0, 10px)' },
            { target: wrapper, prop: 'transform', value: 'rotate(10deg)' },
        ];
        for (const { target, prop, value } of rejectedTransforms) {
            const prev = target.style[prop];
            target.style[prop] = value;
            try {
                const err = throws(() => interact({ action: 'click', ref: childBtnRef }, observation), `transform ${prop}: ${value} was not rejected`);
                expect(err.message).toContain('rotation, skew, or 3D transform');
                expect(childBtn.dataset.clicks ?? '0').toBe('0');
            } finally {
                target.style[prop] = prev;
            }
        }

        // Restored to positive axis-aligned scale, the iframe becomes interactive again.
        const clicked = interact({ action: 'click', ref: childBtnRef }, observation);
        expect(clicked.dispatched).toBe(true);
        expect(childBtn.dataset.clicks).toBe('1');
    } finally {
        fixture.remove();
    }
});
