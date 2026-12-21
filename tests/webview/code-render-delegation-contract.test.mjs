import { expect, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

const { createHtmlCodePreviewParticipant, isInteractiveHtmlSnippet } = await importFrontend('scripts/html-code-preview.js');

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
