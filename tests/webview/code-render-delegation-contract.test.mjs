import { expect, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

const { createHtmlCodePreviewParticipant, isInteractiveHtmlSnippet } = await importFrontend('scripts/html-code-preview.js');

test('floor approval follows executable content, not visible text, and revokes across active previews', async () => {
    const { hashFloorScripts, revokeFloorScript, isFloorScriptTrusted } =
        await importFrontend('tauri/main/services/tavern-helper/floor-script-trust.js');
    const card = '<button onclick="go()">A</button><script>function go(){return 1} try { TavernHelper.getParentDocument() } catch {}</script>';
    const hash = await hashFloorScripts(card);
    expect(hash).toMatch(/^[a-f0-9]{64}$/);
    expect(await hashFloorScripts('<div>text only</div>')).toBeNull();
    expect(await hashFloorScripts(card.replace('>A<', '>B<'))).toBe(hash);
    expect(await hashFloorScripts(card.replace('go()', 'stop()'))).not.toBe(hash);
    const external = '<script src="/widget.js" integrity="sha256-example"></script>';
    expect(await hashFloorScripts(external)).not.toBe(await hashFloorScripts('<script src="/widget.js"></script>'));
    const svg = '<svg><script src="unused" href="/one.js"></script></svg>';
    expect(await hashFloorScripts(svg)).not.toBe(await hashFloorScripts(svg.replace('one.js', 'two.js')));
    const changed = await hashFloorScripts(card.replace('return 1', 'return 2'));
    expect(changed).not.toBe(hash);
    const participant = createHtmlCodePreviewParticipant({
        decorateCodeBlocks() {}, releaseCodeBlocks() {}, isEnabled: () => true,
        isSuppressed: () => false, shouldReplaceLastMessageByDefault: () => false,
    });
    const cards = [createMessageWithFrontendCode(card), createMessageWithFrontendCode(card.replace('>A<', '>B<'))];
    const cleanups = [];
    const confirm = window.confirm;
    revokeFloorScript(hash);
    try {
        for (const item of cards) {
            document.body.append(item.message);
            cleanups.push(activatePreview(participant, item, new AbortController().signal));
        }
        const tiers = () => cards.map(({ message }) => message.querySelector('iframe')?.sandbox.contains('allow-same-origin'));
        await expect.poll(tiers).toEqual([false, false]);
        const bannerButton = () => cards[0].message.querySelector('.tt-th-violation-banner button');
        await expect.poll(() => Boolean(bannerButton())).toBe(true);
        let prompt;
        window.confirm = text => { prompt = text; return false; };
        bannerButton().click();
        expect(prompt).toContain(hash.slice(0, 12));
        expect(tiers()).toEqual([false, false]);
        window.confirm = () => true;
        cards[0].message.querySelector('.mes-code-preview-trust').click();
        expect(isFloorScriptTrusted(changed)).toBe(false);
        await expect.poll(tiers).toEqual([true, true]);
        cards[0].message.querySelector('.mes-code-preview-trust').click();
        await expect.poll(tiers).toEqual([false, false]);
        expect(isFloorScriptTrusted(hash)).toBe(false);
    } finally {
        window.confirm = confirm;
        for (const cleanup of cleanups) cleanup();
        for (const item of cards) item.message.remove();
        revokeFloorScript(hash);
    }
});

function createMessageWithFrontendCode(source = '<html><body>preview</body></html>', codeClass = '') {
    const message = document.createElement('div');
    message.classList.add('mes');
    const content = document.createElement('div');
    content.classList.add('mes_text');
    const pre = document.createElement('pre');
    const code = document.createElement('code');
    if (codeClass) {
        code.className = codeClass;
    }
    code.textContent = source;
    pre.append(code);
    content.append(pre);
    message.append(content);
    return { message, content, pre };
}

function activatePreview(participant, { message, content }, signal) {
    const candidates = [];
    participant.prepareContent(
        { mesid: 0, content },
        { claim: (runtimeSource, activate) => candidates.push({ source: runtimeSource, activate }) },
    );
    return candidates[0].activate({ source: candidates[0].source, mesid: 0, element: message, content, signal });
}

test('code preview source or target lease cleanup collapses relocation and repeated mounts plateau', () => {
    const participant = createHtmlCodePreviewParticipant({
        decorateCodeBlocks() {},
        releaseCodeBlocks() {},
        isEnabled: () => true,
        isSuppressed: () => false,
        shouldReplaceLastMessageByDefault: () => false,
    });

    const source = createMessageWithFrontendCode();
    const target = createMessageWithFrontendCode();
    target.message.classList.add('last_mes');
    document.body.append(source.message, target.message);
    const signal = new AbortController().signal;
    const sourceCleanup = participant.didMount({ mesid: 0, element: source.message, content: source.content, signal });
    const targetCleanup = participant.didMount({ mesid: 1, element: target.message, content: target.content, signal });
    const sourceContentCleanup = participant.didCommitContent({ mesid: 0, element: source.message, content: source.content, signal });
    const targetContentCleanup = participant.didCommitContent({ mesid: 1, element: target.message, content: target.content, signal });

    const runtimeCleanup = activatePreview(participant, source, signal);
    const container = source.message.querySelector('.mes-code-preview');
    const toggle = container.querySelector('.mes-code-preview-toggle');
    toggle.dispatchEvent(new Event('click', { bubbles: true, cancelable: true }));
    expect(container.closest('.mes')).toBe(target.message);

    expect(target.content.isConnected, 'target content must never be parked in a fragment').toBe(true);
    targetContentCleanup();
    expect(container.closest('.mes'), 'target cleanup must restore the source preview').toBe(source.message);
    runtimeCleanup();
    sourceContentCleanup();
    sourceCleanup();
    targetCleanup();
    expect(source.pre.parentElement).toBe(source.content);

    for (let index = 0; index < 50; index += 1) {
        activatePreview(participant, source, new AbortController().signal)();
    }
    expect(document.querySelectorAll('iframe')).toHaveLength(0);
    expect(source.pre.parentElement).toBe(source.content);
});

test('isInteractiveHtmlSnippet detects full HTML, scripted snippets, and pure <style> + HTML cards while rejecting CSS and plain text', () => {
    // Positive cases: existing roots and community <style> + HTML layout cards.
    expect(isInteractiveHtmlSnippet('<!DOCTYPE html><div>hi</div>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<html lang="zh"><body>card</body></html>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<div>hud</div><script>console.log(1)</script>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<style>.card { color: red; }</style><div class="card">HP: 100</div>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<style type="text/css">section { padding: 8px; }</style>\n<section>Status</section>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<style>.x{}</style><article>Story</article>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<style>.x{}</style><main>Sheet</main>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<style>table{width:100%}</style><table><tr><td>1</td></tr></table>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<style>header{font-weight:700}</style><header>Title</header>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<style>body{margin:0}</style><body><p>Body</p></body>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<style>svg{width:40px}</style><svg viewBox="0 0 10 10"><circle cx="5" cy="5" r="4"/></svg>')).toBe(true);
    expect(isInteractiveHtmlSnippet('<div class="card">Order reversed</div><style>.card{border:1px solid #fff}</style>')).toBe(true);

    // Negative cases: ordinary CSS demos, plain text, comments inside <style>, unstyled HTML snippets.
    expect(isInteractiveHtmlSnippet('')).toBe(false);
    expect(isInteractiveHtmlSnippet('plain text without markup')).toBe(false);
    expect(isInteractiveHtmlSnippet('.card { display: flex; color: red; }\ndiv.panel { margin: 8px; }')).toBe(false);
    expect(isInteractiveHtmlSnippet('<style>.card { color: red; } div { padding: 4px; }</style>')).toBe(false);
    expect(isInteractiveHtmlSnippet('<style>/* <div>not rendered</div> */ .a { color: blue; }</style>')).toBe(false);
    expect(isInteractiveHtmlSnippet('Use <style> and <div> tags to format status cards.')).toBe(false);
    expect(isInteractiveHtmlSnippet('<div class="note">Plain HTML example without style or script</div>')).toBe(false);
});

test('prepareContent claims styled HTML cards and skips explicit CSS or plaintext code blocks', () => {
    const participant = createHtmlCodePreviewParticipant({
        decorateCodeBlocks() {},
        releaseCodeBlocks() {},
        isEnabled: () => true,
        isSuppressed: () => false,
        shouldReplaceLastMessageByDefault: () => false,
    });

    const collectClaims = (source, codeClass = '') => {
        const msg = createMessageWithFrontendCode(source, codeClass);
        const claimed = [];
        participant.prepareContent(
            { mesid: 0, content: msg.content },
            { claim: (runtimeSource) => claimed.push(runtimeSource) },
        );
        return claimed;
    };

    const styledCard = '<style>.hud { padding: 8px; }</style><div class="hud">HP 100/100</div>';
    expect(collectClaims(styledCard)).toHaveLength(1);
    expect(collectClaims(styledCard, 'language-html')).toHaveLength(1);
    expect(collectClaims(styledCard, 'language-css')).toHaveLength(0);
    expect(collectClaims(styledCard, 'language-plaintext')).toHaveLength(0);
    expect(collectClaims('.hud { color: red; }', 'language-css')).toHaveLength(0);
    expect(collectClaims('Just a normal text block', 'language-text')).toHaveLength(0);
});

test('hashFloorScripts fails closed on <noscript> and detects base/object/embed/meta-refresh/SMIL/dangerous protocols', async () => {
    const { hashFloorScripts } =
        await importFrontend('tauri/main/services/tavern-helper/floor-script-trust.js');

    // <noscript> parsing divergence bypass fails closed by hashing normalized raw HTML.
    const noscriptSmuggle = '<noscript><p title="</noscript><img src=x onerror=alert(1)>"></noscript>';
    const noscriptHash = await hashFloorScripts(noscriptSmuggle);
    expect(noscriptHash).toMatch(/^[a-f0-9]{64}$/);
    expect(await hashFloorScripts(noscriptSmuggle.replace('alert(1)', 'alert(2)'))).not.toBe(noscriptHash);

    // Additional executable / hijack carriers.
    const carriers = [
        ['<base href="https://a.example/">', '<base href="https://b.example/">'],
        ['<object data="/a.svg"></object>', '<object data="/b.svg"></object>'],
        ['<embed src="/a.svg">', '<embed src="/b.svg">'],
        ['<iframe src="https://a.example/frame.html"></iframe>', '<iframe src="https://b.example/frame.html"></iframe>'],
        ['<frameset><frame src="https://a.example/frame.html"></frameset>', '<frameset><frame src="https://b.example/frame.html"></frameset>'],
        ['<meta http-equiv="refresh" content="0;url=https://a.example">', '<meta http-equiv="refresh" content="0;url=https://b.example">'],
        ['<a href="blob:https://a.example/1">x</a>', '<a href="blob:https://a.example/2">x</a>'],
        ['<svg><script id="s"></script><set href="#s" attributeName="href" to="https://evil.test/pwn.js"/></svg>', '<svg><script id="s"></script><set href="#s" attributeName="href" to="/other.js"/></svg>'],
        ['<svg><script id="a"></script></svg>', '<svg><script id="b"></script></svg>'],
        ['<svg><a><set attributeName="href" to="javascript:alert(1)"/></a></svg>', '<svg><a><set attributeName="href" to="javascript:alert(2)"/></a></svg>'],
        ['<svg><a><animate attributeName="href" values="https://ok;data:text/html,1"/></a></svg>', '<svg><a><animate attributeName="href" values="https://ok;data:text/html,2"/></a></svg>'],
        ['<svg><a><animate attributeName="xlink:href" from="vbscript:msgbox(1)"/></a></svg>', '<svg><a><animate attributeName="xlink:href" from="vbscript:msgbox(2)"/></a></svg>'],
        ['<svg><a><animateTransform attributeName="href" to="blob:https://evil.test/1"/></a></svg>', '<svg><a><animateTransform attributeName="href" to="blob:https://evil.test/2"/></a></svg>'],
        ['<a href="jav&#x09;ascript:alert(1)">x</a>', '<a href="jav&#x09;ascript:alert(2)">x</a>'],
        ['<iframe src="data:text/html,<script>1</script>"></iframe>', '<iframe src="data:text/html,<script>2</script>"></iframe>'],
    ];
    for (const [a, b] of carriers) {
        const ha = await hashFloorScripts(a);
        const hb = await hashFloorScripts(b);
        expect(ha, a).toMatch(/^[a-f0-9]{64}$/);
        expect(hb, b).toMatch(/^[a-f0-9]{64}$/);
        expect(ha).not.toBe(hb);
    }

    // MathML mXSS payload fails closed (hashes normalized raw HTML) without breaking visible-text stability for ordinary HTML.
    const mathMxss = '<math><mtext><table><mglyph><style><!--</style><img title="--&gt;&lt;img src=1 onerror=alert(1)&gt;"></mglyph></table></mtext></math>';
    const mathHash = await hashFloorScripts(mathMxss);
    expect(mathHash).toMatch(/^[a-f0-9]{64}$/);
    expect(await hashFloorScripts(mathMxss.replace('alert(1)', 'alert(2)'))).not.toBe(mathHash);

    // Passive inline bitmap image on <img> remains non-scriptable (null).
    expect(await hashFloorScripts('<img src="data:image/png;base64,iVBORw0KGgo=">')).toBeNull();
});

test('buildTavernHelperSrcdoc preserves MathML and <head><noscript> losslessly and falls back to location.href when origin is null', async () => {
    const { buildTavernHelperSrcdoc, resolveTrustedBaseOrigin } =
        await importFrontend('tauri/main/services/tavern-helper/sandbox-prelude.js');

    // Lossless preservation: no DOMParser -> outerHTML re-serialization mutating MathML or <head><noscript>.
    const mathMxss = '<math><mtext><table><mglyph><style><!--</style><img title="--&gt;&lt;img src=1 onerror=alert(1)&gt;"></mglyph></table></mtext></math>';
    const mathSrcdoc = buildTavernHelperSrcdoc({ html: mathMxss, sessionNonce: 'nonce-math', trustTier: 'isolated' });
    expect(mathSrcdoc).toContain(mathMxss);
    expect(mathSrcdoc).not.toContain('<img src=1 onerror=alert(1)>');

    const validNoscriptHead = '<html><head><noscript><div>ok</div></noscript></head><body>hi</body></html>';
    const noscriptSrcdoc = buildTavernHelperSrcdoc({ html: validNoscriptHead, sessionNonce: 'nonce-ns', trustTier: 'isolated' });
    expect(noscriptSrcdoc).toContain('<noscript><div>ok</div></noscript>');
    expect(noscriptSrcdoc.indexOf('id="tt-th-prelude"')).toBeLessThan(noscriptSrcdoc.indexOf('<noscript><div>ok</div></noscript>'));

    // Fallback to location.href when location.origin === 'null' (e.g. custom scheme WebViews).
    expect(resolveTrustedBaseOrigin('trusted', {
        origin: 'null',
        href: 'tauri://localhost/chat/index.html?x=1',
    })).toBe('tauri://localhost');
    expect(resolveTrustedBaseOrigin('trusted', {
        origin: 'null',
        href: 'app://localhost:8443/app',
    })).toBe('app://localhost:8443');
    expect(resolveTrustedBaseOrigin('trusted', {
        origin: 'null',
        href: 'about:blank',
    })).toBeNull();
    expect(resolveTrustedBaseOrigin('isolated', {
        origin: 'https://tauri.localhost',
    })).toBeNull();
});

test('html-code-preview claim activation uses latest mesid instead of stale prepareContent mesid', async () => {
    const participant = createHtmlCodePreviewParticipant({
        decorateCodeBlocks() {},
        releaseCodeBlocks() {},
        isEnabled: () => true,
        isSuppressed: () => false,
        shouldReplaceLastMessageByDefault: () => false,
    });
    const prevBridge = window.__tauritavernTavernHelper;
    const seenMesIds = [];
    window.__tauritavernTavernHelper = {
        getContextSnapshot: async (ctx) => {
            seenMesIds.push(ctx.messageId);
            return null;
        },
    };
    const item = createMessageWithFrontendCode('<style>.x{color:red}</style><div class="x">hi</div>');
    document.body.append(item.message);
    let dispose;
    try {
        const candidates = [];
        participant.prepareContent(
            { mesid: 0, content: item.content },
            { claim: (source, activate) => candidates.push({ source, activate }) },
        );
        dispose = candidates[0].activate({
            source: candidates[0].source,
            mesid: 7,
            element: item.message,
            content: item.content,
            signal: new AbortController().signal,
        });
        await expect.poll(() => seenMesIds.slice()).toEqual([7]);
    } finally {
        dispose?.();
        item.message.remove();
        window.__tauritavernTavernHelper = prevBridge;
    }
});
