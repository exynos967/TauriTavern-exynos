import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { splitStreamingMessageBlocks } from '../src/scripts/tauri/message/message-blocks.js';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const LIB_PATH = path.join(REPO_ROOT, 'src/lib.js');
const PIPELINE_URL = pathToFileURL(path.join(REPO_ROOT, 'src/scripts/tauri/message/linear-pipeline.js')).href;

const purifyCalls = [];
let purifyHandler = (input, config) => {
    if (typeof input === 'string') {
        return `PURIFIED(${input})`;
    }
    input.innerHTML = `INPLACE(${input.innerHTML})`;
    return input;
};

globalThis.__ttLinearPipelineTestPurify = {
    sanitize(input, config) {
        purifyCalls.push({ input, config: { ...config } });
        return purifyHandler(input, config);
    },
};

const hook = registerHooks({
    resolve(specifier, context, nextResolve) {
        if (context.parentURL && specifier.endsWith('lib.js')) {
            const resolved = path.resolve(path.dirname(fileURLToPath(context.parentURL)), specifier);
            if (resolved === LIB_PATH) {
                return { url: 'tt-linear-pipeline-mock:lib.js', shortCircuit: true };
            }
        }
        return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
        if (url === 'tt-linear-pipeline-mock:lib.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const DOMPurify = globalThis.__ttLinearPipelineTestPurify;',
            };
        }
        return nextLoad(url, context);
    },
});

test.after(() => {
    hook.deregister();
    delete globalThis.__ttLinearPipelineTestPurify;
});

let importSeq = 0;
async function loadFreshPipeline() {
    importSeq += 1;
    return import(`${PIPELINE_URL}?case=${importSeq}`);
}

function resetPurifySpy(customHandler) {
    purifyCalls.length = 0;
    purifyHandler = customHandler ?? ((input) => {
        if (typeof input === 'string') {
            return `PURIFIED(${input})`;
        }
        input.innerHTML = `INPLACE(${input.innerHTML})`;
        return input;
    });
}

function createStubInertDocument() {
    const createdContainers = [];
    const inertDoc = {
        createElement(tag) {
            const node = {
                tagName: String(tag).toUpperCase(),
                innerHTML: '',
                set textContent(value) {
                    this.innerHTML = String(value);
                },
                get textContent() {
                    return this.innerHTML;
                },
                replaceChildren() {
                    this.innerHTML = '';
                },
            };
            createdContainers.push(node);
            return node;
        },
    };
    const hostDoc = {
        createElement(tag) {
            if (tag === 'template') {
                return { content: { ownerDocument: inertDoc } };
            }
            return { tagName: tag.toUpperCase() };
        },
    };
    return { hostDoc, inertDoc, createdContainers };
}

async function withStubDocument(doc, fn) {
    const prev = globalThis.document;
    if (doc === undefined) {
        delete globalThis.document;
    } else {
        globalThis.document = doc;
    }
    try {
        return await fn();
    } finally {
        if (prev === undefined) delete globalThis.document;
        else globalThis.document = prev;
    }
}

test('sanitizeMessageHtml fast-path accepts strictly balanced attribute-free safe prose and normalizes void tags', async () => {
    const { sanitizeMessageHtml } = await loadFreshPipeline();
    resetPurifySpy();

    const fullProse = '<blockquote><p><strong>Bold</strong> <em>italic</em> <q>quote</q> <del>del</del> <u>u</u> <b>b</b> <i>i</i> <s>s</s></p>'
        + '<ul><li><h1>H1</h1><h2>H2</h2><h3>H3</h3><h4>H4</h4><h5>H5</h5><h6>H6</h6></li></ul>'
        + '<ol><li>Item<br>next<br/>line<br   />end<hr><hr/><hr /></li></ol></blockquote>';

    const result = sanitizeMessageHtml(fullProse, { MESSAGE_SANITIZE: true, ADD_TAGS: ['custom-style'] });
    assert.equal(
        result,
        '<blockquote><p><strong>Bold</strong> <em>italic</em> <q>quote</q> <del>del</del> <u>u</u> <b>b</b> <i>i</i> <s>s</s></p>'
            + '<ul><li><h1>H1</h1><h2>H2</h2><h3>H3</h3><h4>H4</h4><h5>H5</h5><h6>H6</h6></li></ul>'
            + '<ol><li>Item<br>next<br>line<br>end<hr><hr><hr></li></ol></blockquote>',
    );
    assert.equal(purifyCalls.length, 0, 'balanced attribute-free prose must stay on fast-path');

    assert.equal(sanitizeMessageHtml('', { MESSAGE_SANITIZE: true }), '');
    assert.equal(sanitizeMessageHtml('plain text without angle brackets', { MESSAGE_SANITIZE: true }), 'plain text without angle brackets');
    assert.equal(purifyCalls.length, 0);
});

test('sanitizeMessageHtml falls back to DOMPurify for any disallowed prose markup or restrictive config', async () => {
    const { sanitizeMessageHtml } = await loadFreshPipeline();

    const unsafeOrNonPlainCases = [
        '<p onclick=1>x</p>',
        '<p class="a">x</p>',
        '<p >x</p>',
        '<br class="x"/>',
        '<P>upper</P>',
        '<BR>',
        '<H1>upper</H1>',
        '<p<script>>x</p>',
        '<<p>x</p>',
        '<>',
        '</>',
        '< />',
        '<p>unclosed<',
        '</br>',
        '</hr>',
        '<p/>',
        '<p />',
        '<p/>hello</p>',
        '<strong/>',
        '<p><em>mismatch</p></em>',
        '<p>unclosed',
        '</p>',
        '<p>extra</p></p>',
        '<!-- comment --><p>x</p>',
        '<p><!-- comment --></p>',
        '<a href="https://example.com">link</a>',
        '<a>link</a>',
        '<img src="x">',
        '<img>',
        '<script>alert(1)</script>',
        '<svg></svg>',
        '<style>body{}</style>',
        '<div>block</div>',
        '<span>inline</span>',
        '<h7>bad heading</h7>',
    ];

    await withStubDocument(undefined, async () => {
        for (const html of unsafeOrNonPlainCases) {
            resetPurifySpy();
            const out = sanitizeMessageHtml(html, { MESSAGE_SANITIZE: true });
            assert.equal(purifyCalls.length, 1, `expected DOMPurify fallback for: ${html}`);
            assert.equal(out, `PURIFIED(${html})`, `unexpected fast-path bypass for: ${html}`);
        }

        const safeProse = '<p><strong>safe</strong><br/></p>';
        // Note: FORBID_TAGS, ALLOWED_TAGS, SAFE_FOR_TEMPLATES, and RETURN_DOM are covered end-to-end
        // against real DOMPurify in tests/webview/message-sanitize-security.test.mjs.
        const disqualifyingConfigs = [
            {},
            { MESSAGE_SANITIZE: false },
            { MESSAGE_SANITIZE: true, FORBID_ATTR: ['id'] },
            { MESSAGE_SANITIZE: true, ALLOWED_ATTR: ['href'] },
            { MESSAGE_SANITIZE: true, RETURN_DOM_FRAGMENT: true },
            { MESSAGE_SANITIZE: true, WHOLE_DOCUMENT: true },
            { MESSAGE_SANITIZE: true, RETURN_TRUSTED_TYPE: true },
        ];

        for (const config of disqualifyingConfigs) {
            resetPurifySpy();
            sanitizeMessageHtml(safeProse, config);
            assert.equal(purifyCalls.length, 1, `expected DOMPurify call for config ${JSON.stringify(config)}`);
        }

        // Non-string output configs must delegate even when html has no '<'
        resetPurifySpy(() => ({ nodeType: 11 }));
        const domRes = sanitizeMessageHtml('plain text', { RETURN_DOM_FRAGMENT: true });
        assert.deepEqual(domRes, { nodeType: 11 });
        assert.equal(purifyCalls.length, 1);
    });
});

test('sanitizeMessageHtml routes UNSAFE_INPLACE_HTML_RE tags to string DOMPurify, leaves no residual markup across calls, and falls back on throw', async () => {
    const { sanitizeMessageHtml } = await loadFreshPipeline();
    const { hostDoc, createdContainers } = createStubInertDocument();

    await withStubDocument(hostDoc, async () => {
        const unsafeInplacePayloads = [
            '<form id="innerHTML"><input name="x"></form>',
            '<FORM action="x"></FORM>',
            '<math><mi>x</mi></math>',
            '<noscript><img src=x onerror=1></noscript>',
            '<template><script>1</script></template>',
        ];

        for (const html of unsafeInplacePayloads) {
            resetPurifySpy();
            const out = sanitizeMessageHtml(html, { MESSAGE_SANITIZE: true });
            assert.equal(out, `PURIFIED(${html})`);
            assert.equal(purifyCalls.length, 1);
            assert.equal(typeof purifyCalls[0].input, 'string', `must bypass IN_PLACE for: ${html}`);
            assert.equal(purifyCalls[0].config.IN_PLACE, undefined);
        }
        assert.equal(createdContainers.length, 0);

        // Consecutive IN_PLACE calls leave no residual markup and never bleed earlier HTML into later outputs.
        resetPurifySpy();
        const firstOut = sanitizeMessageHtml('<div class="a">first</div>', { MESSAGE_SANITIZE: true });
        assert.equal(firstOut, 'INPLACE(<div class="a">first</div>)');
        assert.equal(purifyCalls.length, 1);
        assert.equal(purifyCalls[0].config.IN_PLACE, true);
        assert.equal(
            createdContainers.every((node) => node.innerHTML === ''),
            true,
            'inert containers must not retain residual markup after sanitization',
        );

        resetPurifySpy();
        const secondOut = sanitizeMessageHtml('<span class="b">second</span>', { MESSAGE_SANITIZE: true });
        assert.equal(secondOut, 'INPLACE(<span class="b">second</span>)');
        assert.equal(secondOut.includes('first'), false);

        // When IN_PLACE sanitization throws, fallback routes to string DOMPurify without retaining residual markup.
        resetPurifySpy((input) => {
            if (typeof input !== 'string') {
                throw new TypeError('root node is forbidden');
            }
            return `FALLBACK(${input})`;
        });
        const fallbackOut = sanitizeMessageHtml('<div class="c">retry</div>', { MESSAGE_SANITIZE: true });
        assert.equal(fallbackOut, 'FALLBACK(<div class="c">retry</div>)');
        assert.equal(purifyCalls.length, 2);
        assert.equal(purifyCalls[0].config.IN_PLACE, true);
        assert.equal(typeof purifyCalls[1].input, 'string');
        assert.equal(
            createdContainers.every((node) => node.innerHTML === ''),
            true,
            'inert containers must not retain residual markup after IN_PLACE throw',
        );

        // A subsequent call after an IN_PLACE throw still runs cleanly with zero residual markup.
        resetPurifySpy();
        const postThrowOut = sanitizeMessageHtml('<span class="d">after-throw</span>', { MESSAGE_SANITIZE: true });
        assert.equal(postThrowOut, 'INPLACE(<span class="d">after-throw</span>)');
        assert.equal(postThrowOut.includes('retry'), false);
    });
});

test('extractTopLevelFencedCodeBlocks, renderFencedCodeBlockHtml, and restoreFencedCodePlaceholders enforce escaping and boundary rules', async () => {
    const {
        extractTopLevelFencedCodeBlocks,
        renderFencedCodeBlockHtml,
        restoreFencedCodePlaceholders,
    } = await loadFreshPipeline();

    // Escapes <, >, & so closing tags / HTML cannot break out of <pre><code>.
    const dangerousCode = '</code></pre><script>alert(1)</script>&amp;\n\tconst x = a < b && c > d;\r\n';
    const rendered = renderFencedCodeBlockHtml({ language: 'js', code: `\n${dangerousCode}\n` });
    assert.equal(
        rendered,
        '<pre><code class="custom-js custom-language-js">&lt;/code&gt;&lt;/pre&gt;&lt;script&gt;alert(1)&lt;/script&gt;&amp;amp;\n    const x = a &lt; b &amp;&amp; c &gt; d;\n</code></pre>',
    );

    // Prefixing rules: fa-*, note-*, monospace keep unprefixed first token; prefixClasses: false skips prefixing.
    assert.equal(
        renderFencedCodeBlockHtml({ language: 'monospace', code: 'x' }, { prefixClasses: true }),
        '<pre><code class="monospace custom-language-monospace">x\n</code></pre>',
    );
    assert.equal(
        renderFencedCodeBlockHtml({ language: 'fa-code', code: 'x' }, { prefixClasses: true }),
        '<pre><code class="fa-code custom-language-fa-code">x\n</code></pre>',
    );
    assert.equal(
        renderFencedCodeBlockHtml({ language: 'note-info', code: 'x' }, { prefixClasses: true }),
        '<pre><code class="note-info custom-language-note-info">x\n</code></pre>',
    );
    assert.equal(
        renderFencedCodeBlockHtml({ language: 'js', code: 'x' }, { prefixClasses: false }),
        '<pre><code class="js language-js">x\n</code></pre>',
    );
    assert.equal(
        renderFencedCodeBlockHtml({ language: '', code: 'plain' }),
        '<pre><code>plain\n</code></pre>',
    );

    // Rejects unsafe info strings (whitespace, quotes, backticks, tildes, punctuation).
    for (const badInfo of ['js extra', 'js" onclick="alert(1)', "js'x", 'js`x', 'js~x', 'text/html', '<script>']) {
        const md = `\`\`\`${badInfo}\ncode\n\`\`\``;
        const extracted = extractTopLevelFencedCodeBlocks(md);
        assert.deepEqual(extracted.blocks, [], `must reject unsafe info string: ${badInfo}`);
        assert.equal(extracted.text, md);
    }

    // Accepts valid info strings (0-3 spaces, backticks & tildes, longer fences containing shorter fences).
    const validMd = 'intro\n   ````c_sharp-2\n```\ninside\n```\n````\noutro\n~~~py\nprint(1)\n~~~';
    const validExtracted = extractTopLevelFencedCodeBlocks(validMd);
    assert.equal(validExtracted.blocks.length, 2);
    assert.deepEqual(validExtracted.blocks[0], { language: 'c_sharp-2', code: '```\ninside\n```' });
    assert.deepEqual(validExtracted.blocks[1], { language: 'py', code: 'print(1)' });
    assert.ok(validExtracted.text.includes('<pre data-tt-code-fence="0"></pre>'));
    assert.ok(validExtracted.text.includes('<pre data-tt-code-fence="1"></pre>'));

    // 4-space indented fence is not top-level; unclosed fence is preserved verbatim.
    const indented = '    ```js\n    not top level\n    ```';
    assert.deepEqual(extractTopLevelFencedCodeBlocks(indented), { text: indented, blocks: [] });
    const unclosed = '```js\nnever closed';
    assert.deepEqual(extractTopLevelFencedCodeBlocks(unclosed), { text: unclosed, blocks: [] });

    // Fences inside multi-line HTML comments and multi-line <style> blocks stay untouched.
    const commentedAndStyled = [
        '<!--',
        '```js',
        'ignored in comment',
        '```',
        '-->',
        '<style>',
        '```css',
        'body { color: red; }',
        '```',
        '</style>',
        '```js',
        'real()',
        '```',
    ].join('\n');
    const shielded = extractTopLevelFencedCodeBlocks(commentedAndStyled);
    assert.deepEqual(shielded.blocks, [{ language: 'js', code: 'real()' }]);
    assert.ok(shielded.text.includes('ignored in comment'));
    assert.ok(shielded.text.includes('body { color: red; }'));

    // Literal placeholder in user prose without any real block stays untouched; out-of-range index stays untouched.
    const literalOnly = 'Literal <pre data-tt-code-fence="0"></pre> text';
    const extractedLiteralOnly = extractTopLevelFencedCodeBlocks(literalOnly);
    assert.deepEqual(extractedLiteralOnly, { text: literalOnly, blocks: [] });
    assert.equal(restoreFencedCodePlaceholders(literalOnly, []), literalOnly);
    assert.equal(
        restoreFencedCodePlaceholders('<pre data-tt-code-fence="99"></pre>', [{ language: 'js', code: 'a' }]),
        '<pre data-tt-code-fence="99"></pre>',
    );

    // Restoring multiple placeholders preserves surrounding HTML and unprefixed class option.
    const restoredMulti = restoreFencedCodePlaceholders(
        '<p>One</p><pre data-tt-code-fence="0"></pre><p>Two</p><pre data-tt-code-fence="1"></pre>',
        [
            { language: 'js', code: 'a < b' },
            { language: '', code: 'raw & plain' },
        ],
        { prefixClasses: false },
    );
    assert.equal(
        restoredMulti,
        '<p>One</p><pre><code class="js language-js">a &lt; b\n</code></pre><p>Two</p><pre><code>raw &amp; plain\n</code></pre>',
    );
});

test('streaming tag boundaries ignore quoted closers and recover valid tags after broken attributes', () => {
    for (const head of ['<div title="a > b">first', '<broken value="bad <div>first', "<broken value='bad <div>first"]) {
        const split = splitStreamingMessageBlocks(head + '\n\nsecond', []);
        assert.deepEqual(split.openContainer?.openTags, ['div']);
        assert.deepEqual(split.openContainer?.children, ['second']);
    }
    const comment = '<!-- partial\n\nnot a paragraph';
    assert.deepEqual(splitStreamingMessageBlocks('first\n\n' + comment, []).blocks, ['first\n', comment]);
});

test('multiline spans keep quoted delimiters literal and protect subsequent code and styles', async () => {
    const { collectMultilineQuoteSpans } = await loadFreshPipeline();
    const code = '`inside\n\na span`';
    const fenced = '~~~md\n\n"quoted"\n~~~';
    const style = '<STYLE>.x {\n\ncolor: red; }</style>';
    const text = ['「未闭合 “`”', code, '«~~~»', fenced, '「<style>」', style, '<style>unfinished'].join('\n\n');
    const spans = [];
    collectMultilineQuoteSpans(text, spans);
    assert.deepEqual(spans.map(([start, end]) => text.slice(start, end)), [code, fenced, style]);
});

test('wrapDialogueQuotesLinear handles all 6 quote pairs, HTML tag shielding, style/code skipping, and newline boundaries', async () => {
    const { wrapDialogueQuotesLinear } = await loadFreshPipeline();

    // All 6 quote pairs
    const pairs = [
        ['"ascii"', '<q>"ascii"</q>'],
        ['\u201Ccurly\u201D', '<q>\u201Ccurly\u201D</q>'],
        ['\u00ABguillemet\u00BB', '<q>\u00ABguillemet\u00BB</q>'],
        ['\u300Ccorner\u300D', '<q>\u300Ccorner\u300D</q>'],
        ['\u300Ewhite\u300F', '<q>\u300Ewhite\u300F</q>'],
        ['\uFF02fullwidth\uFF02', '<q>\uFF02fullwidth\uFF02</q>'],
    ];
    for (const [input, expected] of pairs) {
        assert.equal(wrapDialogueQuotesLinear(`Say ${input} now`), `Say ${expected} now`);
    }

    // protectHtmlTags shields ASCII quotes inside <tag attr="..."> (including nested tag inside spoken dialogue)
    assert.equal(
        wrapDialogueQuotesLinear('<a href="https://example.com" title="go">hi</a> "spoken"'),
        '<a href="https://example.com" title="go">hi</a> <q>"spoken"</q>',
    );
    assert.equal(
        wrapDialogueQuotesLinear('She said "hello <span class="em">world</span>" softly'),
        'She said <q>"hello <span class="em">world</span>"</q> softly',
    );
    assert.equal(
        wrapDialogueQuotesLinear('<span title="x">y</span>', { protectHtmlTags: false }),
        '<span title=<q>"x"</q>>y</span>',
    );

    // Skips <style>...</style> (case-insensitive), inline backticks, double backticks, fenced ``` and ~~~ blocks
    assert.equal(
        wrapDialogueQuotesLinear('<style>p::before { content: "x"; }</style> "after"'),
        '<style>p::before { content: "x"; }</style> <q>"after"</q>',
    );
    assert.equal(
        wrapDialogueQuotesLinear('<STYLE>.a { content: "y"; }</STYLE> "ok"'),
        '<STYLE>.a { content: "y"; }</STYLE> <q>"ok"</q>',
    );
    assert.equal(
        wrapDialogueQuotesLinear('`"inline"` and ``"double"`` and ```\n"fenced"\n``` and ~~~\n"tilde"\n~~~ and "real"'),
        '`"inline"` and ``"double"`` and ```\n"fenced"\n``` and ~~~\n"tilde"\n~~~ and <q>"real"</q>',
    );

    // Never closes quotes across \n or \r
    assert.equal(wrapDialogueQuotesLinear('"line one\nline two"'), '"line one\nline two"');
    assert.equal(wrapDialogueQuotesLinear('"line one\r\nline two"'), '"line one\r\nline two"');
    assert.equal(wrapDialogueQuotesLinear('"unclosed\n"closed"'), '"unclosed\n<q>"closed"</q>');
    assert.equal(
        wrapDialogueQuotesLinear('「「「未完 “完整”\r「下一行」\n『『未完\n『完整』'),
        '「「「未完 <q>“完整”</q>\r<q>「下一行」</q>\n『『未完\n<q>『完整』</q>',
    );
    assert.equal(wrapDialogueQuotesLinear('no quotes here'), 'no quotes here');
});
