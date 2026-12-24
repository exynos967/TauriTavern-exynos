import { expect, onTestFinished, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

const MESSAGE_SANITIZE_CONFIG = Object.freeze({
    RETURN_DOM: false,
    RETURN_DOM_FRAGMENT: false,
    RETURN_TRUSTED_TYPE: false,
    MESSAGE_SANITIZE: true,
    ADD_TAGS: ['custom-style'],
});

async function openSanitizerHarness() {
    const frontend = await createFrontend();
    const { window, load, startHost, close } = frontend;
    onTestFinished(close);
    await startHost();
    const { DOMPurify } = await load('lib.js');
    const { addDOMPurifyHooks } = await load('scripts/chats.js');
    addDOMPurifyHooks();
    const pipeline = await load('scripts/tauri/message/linear-pipeline.js');
    return { window, DOMPurify, pipeline };
}

function assertDomFreeOfExecutableMarkup(root, label) {
    const forbiddenTags = new Set(['script', 'iframe', 'object', 'embed', 'base', 'meta']);
    for (const el of root.querySelectorAll('*')) {
        const tag = el.localName.toLowerCase();
        expect(forbiddenTags.has(tag), `${label}: unexpected forbidden tag <${tag}>`).toBe(false);
        for (const attr of Array.from(el.attributes)) {
            const name = attr.name.toLowerCase();
            const value = attr.value.trim().toLowerCase().replace(/[\u0000-\u0020]+/g, '');
            expect(name.startsWith('on'), `${label}: unexpected event handler ${tag}[${name}]`).toBe(false);
            if (name === 'href' || name === 'xlink:href' || name === 'src' || name === 'action' || name === 'formaction') {
                expect(/^(?:javascript|vbscript|data:text\/html)/i.test(value), `${label}: dangerous URI ${tag}[${name}=${attr.value}]`).toBe(false);
            }
        }
    }
}

function verifyLiveReparseSafe(window, html, label) {
    window.__ttXssProbe = 0;
    const first = window.document.createElement('div');
    const second = window.document.createElement('div');
    window.document.body.append(first, second);
    try {
        first.innerHTML = html;
        assertDomFreeOfExecutableMarkup(first, `${label} (pass 1)`);
        second.innerHTML = first.innerHTML;
        assertDomFreeOfExecutableMarkup(second, `${label} (pass 2 mXSS reparse)`);
        expect(window.__ttXssProbe, `${label}: script executed`).toBe(0);
    } finally {
        first.remove();
        second.remove();
    }
}

test('sanitizeMessageHtml neutralizes SVG mXSS payloads identically to direct DOMPurify.sanitize across live re-parses', async () => {
    const { window, DOMPurify, pipeline } = await openSanitizerHarness();
    const { sanitizeMessageHtml } = pipeline;

    const svgPayloads = [
        ['svg-style-img', '<svg><style><img src=x onerror="window.__ttXssProbe=1"></style></svg>'],
        ['svg-desc-img', '<svg><desc><img src=x onerror="window.__ttXssProbe=1"></desc></svg>'],
        ['svg-p-style-title-breakout', '<svg><p><style><g title="</style><img src=x onerror=window.__ttXssProbe=1>">'],
        ['svg-style-comment-breakout', '<svg><style><!--</style><img src=x onerror=window.__ttXssProbe=1>--></style></svg>'],
        ['svg-style-anchor-breakout', '<svg><style><a id="</style><img src=x onerror=window.__ttXssProbe=1>"></a></style></svg>'],
        ['svg-desc-style-breakout', '<svg><desc><style><g title="</style><img src=x onerror=window.__ttXssProbe=1>"></g></style></desc></svg>'],
        ['svg-title-img', '<svg><title><img src=x onerror=window.__ttXssProbe=1></title></svg>'],
        ['svg-foreignObject-style', '<svg><foreignObject><style><g title="</style><img src=x onerror=window.__ttXssProbe=1>"></g></style></foreignObject></svg>'],
        ['svg-desc-cdata', '<svg><desc><![CDATA[</desc><script>window.__ttXssProbe=1</script>]]></desc></svg>'],
        ['svg-style-cdata', '<svg><style><![CDATA[</style><img src=x onerror=window.__ttXssProbe=1>]]></style></svg>'],
        ['svg-desc-textarea', '<svg><desc><textarea></desc><img src=x onerror=window.__ttXssProbe=1></textarea></svg>'],
        ['svg-style-g-entity-img', '<svg><style><g></g>&lt;/style&gt;&lt;img src=x onerror=window.__ttXssProbe=1&gt;</style></svg>'],
        ['svg-style-custom-style', '<svg><style><custom-style></style><img src=x onerror=window.__ttXssProbe=1></custom-style></style></svg>'],
        ['svg-xlink-js', '<svg><a xlink:href="javascript:window.__ttXssProbe=1"><text>x</text></a></svg>'],
        ['svg-animate-onbegin', '<svg><animate onbegin="window.__ttXssProbe=1" attributeName=x dur=1s></svg>'],
        ['svg-onload-script', '<svg onload="window.__ttXssProbe=1"><script>window.__ttXssProbe=1</script></svg>'],
        ['table-svg-style', '<table><svg><style><a title="</style><img src=x onerror=window.__ttXssProbe=1>"></a></style></svg></table>'],
    ];

    for (const [label, payload] of svgPayloads) {
        const sanitized = sanitizeMessageHtml(payload, MESSAGE_SANITIZE_CONFIG);
        const direct = String(DOMPurify.sanitize(payload, MESSAGE_SANITIZE_CONFIG));
        expect(sanitized, `${label}: must match direct DOMPurify.sanitize`).toBe(direct);
        verifyLiveReparseSafe(window, sanitized, label);
    }
});

test('sanitizeMessageHtml handles form DOM clobbering, math, noscript, template, and avoids inert container node leakage', async () => {
    const { window, DOMPurify, pipeline } = await openSanitizerHarness();
    const { sanitizeMessageHtml } = pipeline;

    const unsafeInplacePayloads = [
        ['form-clobber-innerHTML', '<form id="innerHTML"><input name="nodeName"><input name="childNodes"><img src=x onerror=window.__ttXssProbe=1></form>'],
        ['form-clobber-attributes', '<form id="attributes"><input name="removeChild"><script>window.__ttXssProbe=1</script></form>'],
        ['math-mxss', '<math><mtext><table><mglyph><style><!--</style><img title="--&gt;&lt;img src=1 onerror=window.__ttXssProbe=1&gt;"></style></mglyph></table></mtext></math>'],
        ['noscript-breakout', '<noscript><p title="</noscript><img src=x onerror=window.__ttXssProbe=1>"></noscript>'],
        ['template-script', '<template><script>window.__ttXssProbe=1</script><img src=x onerror=window.__ttXssProbe=1></template>'],
    ];

    for (const [label, payload] of unsafeInplacePayloads) {
        const sanitized = sanitizeMessageHtml(payload, MESSAGE_SANITIZE_CONFIG);
        const direct = String(DOMPurify.sanitize(payload, MESSAGE_SANITIZE_CONFIG));
        expect(sanitized, `${label}: must match direct DOMPurify.sanitize`).toBe(direct);
        verifyLiveReparseSafe(window, sanitized, label);
    }

    // Reused inert HTMLDocument container must never leak residual nodes across calls or after fallback errors.
    const first = sanitizeMessageHtml('<div class="alpha">First payload</div>', MESSAGE_SANITIZE_CONFIG);
    const second = sanitizeMessageHtml('<span class="beta">Second payload</span>', MESSAGE_SANITIZE_CONFIG);
    const forbidRoot = sanitizeMessageHtml('<div class="gamma"><p>After forbid div</p></div>', {
        ...MESSAGE_SANITIZE_CONFIG,
        FORBID_TAGS: ['div'],
    });
    const third = sanitizeMessageHtml('<span class="delta">Third payload</span>', MESSAGE_SANITIZE_CONFIG);

    expect(first).toBe('<div class="custom-alpha">First payload</div>');
    expect(second).toBe('<span class="custom-beta">Second payload</span>');
    expect(second).not.toContain('First payload');
    expect(forbidRoot).toBe('<p>After forbid div</p>');
    expect(third).toBe('<span class="custom-delta">Third payload</span>');
    expect(third).not.toContain('After forbid div');
});

test('sanitizeMessageHtml preserves DOMPurify hook semantics and config overrides while normalizing safe prose', async () => {
    const { window, pipeline } = await openSanitizerHarness();
    const { sanitizeMessageHtml } = pipeline;

    // Fast-path safe prose normalization matches HTML5 output
    expect(sanitizeMessageHtml('<p><strong>Hello</strong><br/><em>world</em><hr /></p>', MESSAGE_SANITIZE_CONFIG))
        .toBe('<p><strong>Hello</strong><br><em>world</em><hr></p>');

    // Attribute-bearing prose triggers DOMPurify hooks (strips onclick, prefixes custom-* classes)
    const attrHtml = sanitizeMessageHtml('<p class="hero fa-star" onclick="window.__ttXssProbe=1">Hi</p>', MESSAGE_SANITIZE_CONFIG);
    expect(attrHtml).toBe('<p class="custom-hero fa-star">Hi</p>');
    verifyLiveReparseSafe(window, attrHtml, 'prose-with-attrs');

    // Non-prose tags trigger DOMPurify hooks (target="_blank" rel="noopener", external img blocking, unknown-tag newlines)
    const linkHtml = sanitizeMessageHtml('<a href="https://example.com">Link</a>', MESSAGE_SANITIZE_CONFIG);
    expect(linkHtml).toContain('target="_blank"');
    expect(linkHtml).toContain('rel="noopener"');

    const unknownHtml = sanitizeMessageHtml('<statusbox>\nline1\nline2\n</statusbox>', MESSAGE_SANITIZE_CONFIG);
    expect(unknownHtml).toBe('line1<br>line2');

    // External media hook blocks remote <img> while preserving same-origin relative <img>
    const blockedImg = sanitizeMessageHtml('<img src="https://evil.example/track.png"><img src="/safe.png">', MESSAGE_SANITIZE_CONFIG);
    expect(blockedImg).not.toContain('evil.example');
    expect(blockedImg).toContain('src="/safe.png"');

    // Restrictive configs bypass fast-path
    expect(sanitizeMessageHtml('<p><em>drop</em></p>', { ...MESSAGE_SANITIZE_CONFIG, FORBID_TAGS: ['em'] }))
        .toBe('<p>drop</p>');
    expect(sanitizeMessageHtml('<p><strong>keep</strong></p>', { ...MESSAGE_SANITIZE_CONFIG, ALLOWED_TAGS: ['p'] }))
        .toBe('<p>keep</p>');
    expect(sanitizeMessageHtml('<p>{{template}}</p>', { ...MESSAGE_SANITIZE_CONFIG, SAFE_FOR_TEMPLATES: true }))
        .toBe('<p> </p>');
    const domFragment = sanitizeMessageHtml('<p>dom</p>', { ...MESSAGE_SANITIZE_CONFIG, RETURN_DOM: true });
    expect(domFragment).toBeInstanceOf(window.Node);
    expect(domFragment.textContent).toBe('dom');
});

test('fenced code extraction, sanitization, and restoration prevent HTML injection into live DOM', async () => {
    const { window, pipeline } = await openSanitizerHarness();
    const {
        extractTopLevelFencedCodeBlocks,
        restoreFencedCodePlaceholders,
        sanitizeMessageHtml,
    } = pipeline;

    const raw = [
        '<p>Before</p>',
        '```html',
        '</code></pre><img src=x onerror="window.__ttXssProbe=1"><script>window.__ttXssProbe=1</script>',
        '```',
    ].join('\n');

    const extracted = extractTopLevelFencedCodeBlocks(raw);
    expect(extracted.blocks).toHaveLength(1);
    const sanitized = sanitizeMessageHtml(extracted.text, MESSAGE_SANITIZE_CONFIG);
    const restored = restoreFencedCodePlaceholders(sanitized, extracted.blocks, { prefixClasses: true });

    verifyLiveReparseSafe(window, restored, 'restored-fenced-code');

    const container = window.document.createElement('div');
    container.innerHTML = restored;
    const codeEl = container.querySelector('pre > code');
    expect(codeEl).not.toBeNull();
    expect(codeEl.className).toBe('custom-html custom-language-html');
    expect(codeEl.textContent).toContain('<script>window.__ttXssProbe=1</script>');
    expect(container.querySelector('img, script')).toBeNull();
});
