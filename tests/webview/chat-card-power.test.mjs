import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend, importFrontend } from '../helpers/frontend.mjs';

test('equal stylesheet replacements do not trigger projection work; real changes still do', async () => {
    const { observeThemeLayout } = await importFrontend('tauri/main/adapters/chat-surface/theme-layout.js');
    const root = document.createElement('div');
    const style = document.createElement('style');
    document.head.append(style);
    let refreshes = 0;
    const stop = observeThemeLayout(root, () => true, () => {}, () => refreshes++);
    onTestFinished(() => { stop(); style.remove(); });
    style.textContent = '.mes { color: red; }';
    await Promise.resolve();
    expect(refreshes).toBe(1);
    style.textContent = style.textContent;
    await Promise.resolve();
    expect(refreshes).toBe(1);
    style.textContent = '.mes { color: tan; }';
    await Promise.resolve();
    expect(refreshes).toBe(2);
});

test('card motion requires opt-in, yields on interaction and restores existing cards on opt-out', async () => {
    const { window, load, close } = await createFrontend();
    onTestFinished(close);
    const { setChatCardReducedMotion } = await load('scripts/tauri/perf/chat-card-motion.js');
    const doc = window.document;
    const root = doc.createElement('div');
    root.className = 'mes';
    doc.body.append(root);
    const callbacks = new Map();
    let id = 0;
    window.setTimeout = callback => { callbacks.set(++id, callback); return id; };
    window.clearTimeout = key => callbacks.delete(key);
    setChatCardReducedMotion(root, false);
    const frame = doc.createElement('iframe');
    frame.srcdoc = `<style>
        @keyframes pulse { from {opacity: .4} to {opacity: 1} }
        span {display:inline-block; width:8px; height:8px; box-shadow:0 0 3px orange; animation:pulse 2.4s infinite}
        .finite {animation-iteration-count:2} .paused {animation-play-state:paused}
    </style><span></span><button><span></span></button><span class="finite"></span><span class="paused"></span>`;
    const loaded = new Promise(resolve => frame.addEventListener('load', resolve, { once: true }));
    root.append(frame);
    await loaded;
    const animations = [...frame.contentDocument.querySelectorAll('span')].map(el => el.getAnimations()[0]);
    const states = () => animations.map(a => a.playState);
    const timing = () => animations.map(a => a.effect.getTiming().easing);
    const original = timing();
    expect(states()).toEqual(['running', 'running', 'running', 'paused']);
    const flush = () => {
        const pending = [...callbacks.values()];
        callbacks.clear();
        for (const callback of pending) callback();
    };
    flush();
    expect(timing()).toEqual(original);
    setChatCardReducedMotion(root, true);
    setChatCardReducedMotion(root, true);
    flush();
    expect(states()).toEqual(['running', 'running', 'running', 'paused']);
    expect(timing()[0]).not.toBe(original[0]);
    expect(timing().slice(1)).toEqual(original.slice(1));
    frame.contentDocument.dispatchEvent(new window.Event('pointerdown'));
    expect(timing()).toEqual(original);
    expect(states()).toEqual(['running', 'running', 'running', 'paused']);
    flush();
    expect(timing()[0]).not.toBe(original[0]);
    setChatCardReducedMotion(root, false);
    expect(timing()).toEqual(original);
    frame.contentDocument.dispatchEvent(new window.Event('pointerdown'));
    root.dispatchEvent(new window.Event('scroll'));
    expect(callbacks.size).toBe(0);
    setChatCardReducedMotion(root, true);
    setChatCardReducedMotion(root, false);
    flush();
    expect(timing()).toEqual(original);
});
