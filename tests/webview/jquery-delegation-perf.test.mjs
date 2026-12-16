import { afterEach, beforeAll, expect, test } from '@rstest/core';
import { frontendText, importFrontend } from '../helpers/frontend.mjs';

const { installJQueryDelegationPerf } = await importFrontend('tauri/main/compat/jquery-delegation-perf.js');

let $;

beforeAll(async () => {
    if (!window.jQuery) {
        window.eval(await frontendText('lib/jquery-3.5.1.min.js'));
    }
    $ = window.jQuery;
    installJQueryDelegationPerf(window);
    // Repeated installation must stay idempotent.
    installJQueryDelegationPerf(window);
});

afterEach(() => {
    $(document).off('.jqDelegationPerfTest');
    document.body.innerHTML = '';
});

test('raises Sizzle cacheLength and preserves order across native, duplicate, needsContext and Sizzle-only selectors', () => {
    expect($.expr.cacheLength).toBeGreaterThanOrEqual(2048);

    const log = [];
    const root = document.createElement('div');
    root.id = 'delegation-root';
    root.innerHTML = `
        <div class="direct-item target-a target-b vis-btn" data-kind="ok">
            <span class="leaf">Click</span>
        </div>
        <button type="button" class="disabled-btn target-a" disabled>Disabled</button>
    `;
    document.body.append(root);

    // Register >60 distinct selectors to exceed Sizzle's default 50-entry FIFO cache.
    for (let i = 0; i < 65; i += 1) {
        $(root).on('click.jqDelegationPerfTest', `.unused-sel-${i}`, () => log.push(`unused-${i}`));
    }
    $(root).on('click.jqDelegationPerfTest', '.target-a', () => log.push('a-1'));
    $(root).on('click.jqDelegationPerfTest', '> .direct-item', () => log.push('needs-context'));
    $(root).on('click.jqDelegationPerfTest', '[data-kind!="skip"]', () => log.push('sizzle-neq'));
    $(root).on('click.jqDelegationPerfTest', '.target-a', () => log.push('a-2'));
    $(root).on('click.jqDelegationPerfTest', '.vis-btn:visible', () => log.push('sizzle-visible'));
    $(root).on('click.jqDelegationPerfTest', '.target-b', () => log.push('b'));
    $(root).on('click.jqDelegationPerfTest', () => log.push('direct'));

    root.querySelector('.leaf').dispatchEvent(new MouseEvent('click', { bubbles: true, button: 0 }));
    expect(log).toEqual([
        'sizzle-neq',
        'a-1',
        'needs-context',
        'sizzle-neq',
        'a-2',
        'sizzle-visible',
        'b',
        'direct',
    ]);

    // Non-primary mouse buttons skip delegated click handlers just like jQuery 3.5.1.
    log.length = 0;
    root.querySelector('.leaf').dispatchEvent(new MouseEvent('click', { bubbles: true, button: 2 }));
    expect(log).toEqual(['direct']);

    // Disabled elements skip delegated click handlers on the disabled node itself.
    log.length = 0;
    root.querySelector('.disabled-btn').dispatchEvent(new MouseEvent('click', { bubbles: true, button: 0 }));
    expect(log).toEqual(['direct']);
});

test('invalidates the combined gate when off() and on() swap selectors at the same delegateCount', () => {
    const log = [];
    document.body.innerHTML = '<div id="swap-a" class="swap-a"></div><div id="swap-b" class="swap-b"></div>';

    const onA = () => log.push('a');
    $(document).on('click.jqDelegationPerfTest', '.swap-a', onA);
    $(document).on('click.jqDelegationPerfTest', '.swap-keep', () => log.push('keep'));

    document.getElementById('swap-a').dispatchEvent(new MouseEvent('click', { bubbles: true }));
    expect(log).toEqual(['a']);

    $(document).off('click.jqDelegationPerfTest', '.swap-a', onA);
    $(document).on('click.jqDelegationPerfTest', '.swap-b', () => log.push('b'));

    log.length = 0;
    document.getElementById('swap-a').dispatchEvent(new MouseEvent('click', { bubbles: true }));
    document.getElementById('swap-b').dispatchEvent(new MouseEvent('click', { bubbles: true }));
    expect(log).toEqual(['b']);
});
