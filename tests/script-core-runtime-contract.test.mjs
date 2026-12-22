import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { init as initEsModuleLexer, parse as parseEsModule } from 'es-module-lexer';
import ts from 'typescript';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SRC_DIR = path.join(REPO_ROOT, 'src');
const CORE_DIR = path.join(REPO_ROOT, 'src', 'scripts', 'core');
const SCRIPT_JS_PATH = path.join(REPO_ROOT, 'src', 'script.js');
const SOURCE_EXTENSIONS = new Set(['.js', '.mjs', '.cjs', '.ts', '.tsx', '.jsx']);
const EXCLUDED_SRC_DIRS = new Set(['dist', 'lib', 'node_modules']);

/**
 * Collects all `src/scripts/core/*.js` filenames sorted lexicographically.
 */
function listCoreFiles() {
    return fs.readdirSync(CORE_DIR).filter(file => file.endsWith('.js')).sort();
}

/**
 * Extracts all property reads and writes on `getScriptRuntime()` handles across `src/scripts/core/*.js`.
 */
function collectCoreRuntimeAccesses() {
    const reads = new Map();
    const writes = new Map();

    for (const file of listCoreFiles()) {
        if (file === 'script-runtime.js') continue;
        const fullPath = path.join(CORE_DIR, file);
        const source = fs.readFileSync(fullPath, 'utf8');
        const sf = ts.createSourceFile(fullPath, source, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS);
        const runtimeBindings = new Set();

        function findBindings(node) {
            if (ts.isVariableDeclaration(node) && node.initializer && node.initializer.getText(sf) === 'getScriptRuntime()') {
                if (ts.isIdentifier(node.name)) {
                    runtimeBindings.add(node.name.text);
                } else if (ts.isObjectBindingPattern(node.name)) {
                    for (const el of node.name.elements) {
                        const key = el.propertyName ? el.propertyName.getText(sf) : el.name.getText(sf);
                        if (!reads.has(key)) reads.set(key, new Set());
                        reads.get(key).add(file);
                    }
                }
            }
            ts.forEachChild(node, findBindings);
        }
        findBindings(sf);

        function visit(node) {
            if (ts.isPropertyAccessExpression(node)) {
                const target = node.expression.getText(sf);
                if (runtimeBindings.has(target) || target === 'getScriptRuntime()') {
                    const key = node.name.text;
                    const parent = node.parent;
                    const isWrite = (
                        (ts.isBinaryExpression(parent) && parent.left === node && parent.operatorToken.kind >= ts.SyntaxKind.FirstAssignment && parent.operatorToken.kind <= ts.SyntaxKind.LastAssignment) ||
                        (ts.isPrefixUnaryExpression(parent) && (parent.operator === ts.SyntaxKind.PlusPlusToken || parent.operator === ts.SyntaxKind.MinusMinusToken)) ||
                        (ts.isPostfixUnaryExpression(parent) && (parent.operator === ts.SyntaxKind.PlusPlusToken || parent.operator === ts.SyntaxKind.MinusMinusToken))
                    );
                    const bucket = isWrite ? writes : reads;
                    if (!bucket.has(key)) bucket.set(key, new Set());
                    bucket.get(key).add(file);
                }
            }
            if (ts.isVariableDeclaration(node) && node.initializer && runtimeBindings.has(node.initializer.getText(sf)) && ts.isObjectBindingPattern(node.name)) {
                for (const el of node.name.elements) {
                    const key = el.propertyName ? el.propertyName.getText(sf) : el.name.getText(sf);
                    if (!reads.has(key)) reads.set(key, new Set());
                    reads.get(key).add(file);
                }
            }
            ts.forEachChild(node, visit);
        }
        visit(sf);
    }

    return { reads, writes };
}

/**
 * Parses the `registerScriptRuntime({...})` object literal in `src/script.js`
 * and collects bootstrap ordering metadata from the same AST.
 */
function parseRegisteredScriptRuntime() {
    const source = fs.readFileSync(SCRIPT_JS_PATH, 'utf8');
    const sf = ts.createSourceFile(SCRIPT_JS_PATH, source, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS);
    const registerCalls = [];

    function findCall(node) {
        if (ts.isCallExpression(node) && node.expression.getText(sf) === 'registerScriptRuntime') {
            registerCalls.push(node);
        }
        ts.forEachChild(node, findCall);
    }
    findCall(sf);

    assert.equal(
        registerCalls.length,
        1,
        `src/script.js must call registerScriptRuntime({...}) exactly once (found ${registerCalls.length})`,
    );

    const registerCall = registerCalls[0];
    const foundObject = registerCall.arguments[0] ?? null;
    assert.ok(foundObject && ts.isObjectLiteralExpression(foundObject), 'src/script.js must call registerScriptRuntime({...}) with an object literal');

    const getters = new Set();
    const setters = new Set();
    const valueProps = new Set();
    const nonAccessorProps = [];
    const duplicateKeys = [];

    for (const prop of foundObject.properties) {
        const key = prop.name?.getText(sf);
        if (ts.isGetAccessorDeclaration(prop)) {
            assert.ok(key, 'registerScriptRuntime getters must have static names');
            if (getters.has(key) || valueProps.has(key)) duplicateKeys.push(`get:${key}`);
            getters.add(key);
        } else if (ts.isSetAccessorDeclaration(prop)) {
            assert.ok(key, 'registerScriptRuntime setters must have static names');
            if (setters.has(key) || valueProps.has(key)) duplicateKeys.push(`set:${key}`);
            setters.add(key);
        } else {
            const { line } = sf.getLineAndCharacterOfPosition(prop.getStart(sf));
            const label = key ?? prop.getText(sf).slice(0, 40);
            nonAccessorProps.push(`${label} (line ${line + 1})`);
            if (key && (ts.isPropertyAssignment(prop) || ts.isShorthandPropertyAssignment(prop) || ts.isMethodDeclaration(prop))) {
                if (getters.has(key) || setters.has(key) || valueProps.has(key)) duplicateKeys.push(`prop:${key}`);
                valueProps.add(key);
            }
        }
    }

    return { sf, registerCall, getters, setters, valueProps, nonAccessorProps, duplicateKeys };
}

/**
 * Unwraps parentheses/type assertions around an expression.
 */
function unwrapExpression(expr) {
    let current = expr;
    while (
        ts.isParenthesizedExpression(current) ||
        ts.isAsExpression(current) ||
        ts.isNonNullExpression(current)
    ) {
        current = current.expression;
    }
    return current;
}

/**
 * Walks only AST nodes evaluated eagerly at module top level (skipping deferred
 * function/method/arrow bodies unless immediately invoked as an IIFE, and skipping
 * instance class members while still inspecting static initializers/blocks).
 */
function visitTopLevelEager(root, visitor) {
    function walk(node) {
        visitor(node);

        if (ts.isCallExpression(node)) {
            const callee = unwrapExpression(node.expression);
            if (ts.isFunctionExpression(callee) || ts.isArrowFunction(callee)) {
                if (callee.body) walk(callee.body);
                for (const arg of node.arguments) walk(arg);
                return;
            }
        }

        if (ts.isFunctionLike(node)) {
            return;
        }

        if (ts.isClassDeclaration(node) || ts.isClassExpression(node)) {
            if (node.heritageClauses) {
                for (const clause of node.heritageClauses) walk(clause);
            }
            for (const member of node.members) {
                if (member.name && ts.isComputedPropertyName(member.name)) {
                    walk(member.name.expression);
                }
                if (ts.isClassStaticBlockDeclaration(member)) {
                    walk(member.body);
                } else if (
                    ts.isPropertyDeclaration(member) &&
                    member.modifiers?.some(m => m.kind === ts.SyntaxKind.StaticKeyword) &&
                    member.initializer
                ) {
                    walk(member.initializer);
                }
            }
            return;
        }

        ts.forEachChild(node, walk);
    }

    ts.forEachChild(root, walk);
}

/**
 * Recursively collects source files under `src/`, skipping build output and vendor dirs.
 */
function collectSrcFiles(dir, result = []) {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        if (entry.isDirectory()) {
            if (EXCLUDED_SRC_DIRS.has(entry.name)) continue;
            collectSrcFiles(path.join(dir, entry.name), result);
        } else if (entry.isFile() && SOURCE_EXTENSIONS.has(path.extname(entry.name))) {
            result.push(path.join(dir, entry.name));
        }
    }
    return result;
}

/**
 * Extracts a leading static string prefix from a URL expression when determinable.
 */
function extractStaticUrlPrefix(expr) {
    if (!expr) return null;
    const unwrapped = unwrapExpression(expr);
    if (ts.isStringLiteral(unwrapped) || ts.isNoSubstitutionTemplateLiteral(unwrapped)) {
        return unwrapped.text;
    }
    if (ts.isTemplateExpression(unwrapped)) {
        return unwrapped.head.text;
    }
    if (ts.isBinaryExpression(unwrapped) && unwrapped.operatorToken.kind === ts.SyntaxKind.PlusToken) {
        return extractStaticUrlPrefix(unwrapped.left);
    }
    return null;
}

function getScriptKindForFile(filePath) {
    switch (path.extname(filePath)) {
        case '.ts':
            return ts.ScriptKind.TS;
        case '.tsx':
            return ts.ScriptKind.TSX;
        case '.jsx':
            return ts.ScriptKind.JSX;
        default:
            return ts.ScriptKind.JS;
    }
}

test('src/scripts/core/* internal subgraph never directly imports src/script.js and is acyclic', async () => {
    await initEsModuleLexer;
    const coreFiles = listCoreFiles();
    assert.ok(coreFiles.length >= 10, `expected at least 10 core modules, got ${coreFiles.length}`);

    const adjacency = new Map();

    for (const file of coreFiles) {
        const fullPath = path.join(CORE_DIR, file);
        const source = fs.readFileSync(fullPath, 'utf8');
        const [imports] = parseEsModule(source);
        const deps = [];

        for (const imp of imports) {
            if (!imp.n) continue;
            assert.equal(
                imp.n.endsWith('/script.js') || imp.n === '../../script.js',
                false,
                `${file} must not directly import src/script.js (${imp.n}); use getScriptRuntime() instead`,
            );
            if (imp.n.startsWith('./') && imp.n.endsWith('.js')) {
                deps.push(path.basename(imp.n));
            }
        }
        adjacency.set(file, deps);
    }

    // DFS cycle check scoped to the src/scripts/core/* internal subgraph
    const visiting = new Set();
    const visited = new Set();
    function dfs(node, trail) {
        if (visiting.has(node)) {
            assert.fail(`Cyclic import detected within src/scripts/core/* internal subgraph: ${[...trail, node].join(' -> ')}`);
        }
        if (visited.has(node)) return;
        visiting.add(node);
        for (const next of adjacency.get(node) ?? []) {
            if (adjacency.has(next)) {
                dfs(next, [...trail, node]);
            }
        }
        visiting.delete(node);
        visited.add(node);
    }
    for (const file of coreFiles) {
        dfs(file, []);
    }
});

test('script-runtime.js throws before registration and exposes live getter/setter mutations after registration', async () => {
    const runtimeMod = await import('../src/scripts/core/script-runtime.js');

    assert.throws(
        () => runtimeMod.getScriptRuntime(),
        /registerScriptRuntime\(\) has not been called/,
        'getScriptRuntime() must throw before registerScriptRuntime() is invoked',
    );

    let counter = 1;
    let status = 'booting';
    const messages = ['hello'];

    const bridge = {
        get counter() { return counter; },
        set counter(value) { counter = value; },
        get status() { return status; },
        get messages() { return messages; },
    };

    runtimeMod.registerScriptRuntime(bridge);

    const rt = runtimeMod.getScriptRuntime();
    assert.strictEqual(rt, bridge);
    assert.equal(rt.counter, 1);
    assert.equal(rt.status, 'booting');

    // Live read reflects external host state mutation
    status = 'ready';
    assert.equal(rt.status, 'ready');

    // Live write mutates host backing variable and reads back consistently
    rt.counter = 42;
    assert.equal(counter, 42);
    assert.equal(rt.counter, 42);

    // Reference mutation through live getter propagates to host array
    rt.messages.push('world');
    assert.deepEqual(messages, ['hello', 'world']);
});

test('no src/scripts/core/*.js module invokes getScriptRuntime() eagerly at module top level', () => {
    const eagerCalls = [];

    for (const file of listCoreFiles()) {
        const fullPath = path.join(CORE_DIR, file);
        const source = fs.readFileSync(fullPath, 'utf8');
        const sf = ts.createSourceFile(fullPath, source, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS);

        visitTopLevelEager(sf, (node) => {
            if (!ts.isCallExpression(node)) return;
            const callee = unwrapExpression(node.expression);
            const isRuntimeCall = (
                (ts.isIdentifier(callee) && callee.text === 'getScriptRuntime') ||
                (ts.isPropertyAccessExpression(callee) && callee.name.text === 'getScriptRuntime')
            );
            if (isRuntimeCall) {
                const { line } = sf.getLineAndCharacterOfPosition(node.getStart(sf));
                eagerCalls.push(`${file}:${line + 1}`);
            }
        });
    }

    assert.deepEqual(
        eagerCalls,
        [],
        `Core modules must not call getScriptRuntime() during module top-level evaluation: ${eagerCalls.join(', ')}`,
    );
});

test('src/script.js registers accessor-only runtime before first top-level await and globalThis.SillyTavern', () => {
    const { sf, registerCall, nonAccessorProps } = parseRegisteredScriptRuntime();

    assert.deepEqual(
        nonAccessorProps,
        [],
        `Every property in registerScriptRuntime({...}) must be a getter/setter accessor to prevent TDZ ReferenceErrors: ${nonAccessorProps.join(', ')}`,
    );

    let registerTopLevelPos = null;
    let firstTopLevelAwaitPos = null;
    let sillyTavernAssignPos = null;

    visitTopLevelEager(sf, (node) => {
        if (node === registerCall && registerTopLevelPos === null) {
            registerTopLevelPos = node.getStart(sf);
        }
        if (ts.isAwaitExpression(node) && firstTopLevelAwaitPos === null) {
            firstTopLevelAwaitPos = node.getStart(sf);
        }
        if (
            sillyTavernAssignPos === null &&
            ts.isBinaryExpression(node) &&
            node.operatorToken.kind === ts.SyntaxKind.EqualsToken &&
            ts.isPropertyAccessExpression(node.left) &&
            ts.isIdentifier(node.left.expression) &&
            node.left.expression.text === 'globalThis' &&
            node.left.name.text === 'SillyTavern'
        ) {
            sillyTavernAssignPos = node.getStart(sf);
        }
    });

    assert.notEqual(registerTopLevelPos, null, 'registerScriptRuntime({...}) must execute at module top level in src/script.js');
    assert.notEqual(firstTopLevelAwaitPos, null, 'src/script.js expected to contain top-level bootstrap await');
    assert.notEqual(sillyTavernAssignPos, null, 'src/script.js expected to assign globalThis.SillyTavern at module top level');

    const registerLine = sf.getLineAndCharacterOfPosition(registerTopLevelPos).line + 1;
    const awaitLine = sf.getLineAndCharacterOfPosition(firstTopLevelAwaitPos).line + 1;
    const stLine = sf.getLineAndCharacterOfPosition(sillyTavernAssignPos).line + 1;

    assert.ok(
        registerTopLevelPos < firstTopLevelAwaitPos,
        `registerScriptRuntime() (line ${registerLine}) must execute strictly before first top-level await (line ${awaitLine})`,
    );
    assert.ok(
        registerTopLevelPos < sillyTavernAssignPos,
        `registerScriptRuntime() (line ${registerLine}) must execute strictly before globalThis.SillyTavern assignment (line ${stLine})`,
    );
});

test('src/script.js registers every runtime getter/setter accessed by src/scripts/core/*', () => {
    const { reads, writes } = collectCoreRuntimeAccesses();
    const { getters, setters, valueProps, duplicateKeys } = parseRegisteredScriptRuntime();

    assert.deepEqual(duplicateKeys, [], `Duplicate keys in registerScriptRuntime: ${duplicateKeys.join(', ')}`);

    const missingReaders = [];
    for (const [key, files] of reads.entries()) {
        if (!getters.has(key) && !valueProps.has(key)) {
            missingReaders.push(`${key} (used in ${[...files].join(', ')})`);
        }
    }
    assert.deepEqual(missingReaders, [], `Missing readable runtime bindings: ${missingReaders.join('; ')}`);

    const missingWriters = [];
    for (const [key, files] of writes.entries()) {
        if (!setters.has(key)) {
            missingWriters.push(`${key} (written in ${[...files].join(', ')})`);
        }
    }
    assert.deepEqual(missingWriters, [], `Missing writable runtime setters: ${missingWriters.join('; ')}`);
});

test('src/script.js preserves backward-compatible re-exports for extracted core APIs', async () => {
    await initEsModuleLexer;
    const source = fs.readFileSync(SCRIPT_JS_PATH, 'utf8');
    const [, exportsList] = parseEsModule(source);
    const exportedNames = new Set(exportsList.map(e => e.n));

    const requiredCoreReExports = [
        'invalidateMessageDepths',
        'messageFormatting',
        'invalidateMessageFormattingCache',
        'createStreamingMessageFormatter',
        'createStreamingMesTextWriter',
        'balanceStreamingMarkup',
        'createModelIcon',
        'addCopyToCodeBlocks',
        'updateMessageBlock',
        'ensureMessageMediaIsArray',
        'getMediaDisplay',
        'getMediaIndex',
        'appendMediaToMessage',
        'appendImageToMessage',
        'addOneMessage',
        'updateMessageElement',
        'getCharacterAvatar',
        'formatCharacterAvatar',
        'scrollChatToBottom',
        'substituteParamsExtended',
        'substituteParamsLegacy',
        'substituteParams',
        'getStoppingStrings',
        'generateQuietPrompt',
        'processCommands',
        'extractMessageBias',
        'getExtensionPromptByName',
        'getExtensionPromptMaxDepth',
        'getInChatInjectionDepths',
        'getExtensionPrompt',
        'baseChatReplace',
        'createLazyFields',
        'getCharacterCardFieldsSource',
        'createCharacterCardFields',
        'getCharacterCardFieldsLazy',
        'getCharacterCardFields',
        'parseMesExamples',
        'isStreamingEnabled',
        'extractMessageFromData',
        'extractJsonFromData',
        'cleanUpMessage',
        'captureVariableProjectionCommitContext',
        'applyCommittedVariableProjection',
        'updateViewMessageIds',
        'resetChatSurfaceView',
        'rerenderChatMessage',
        'isBoundedChatSurfaceView',
        'jumpBoundedChatSurfaceToMessage',
        'syncChatSurfaceProjectionHold',
        'withChatSurfaceStructureMutation',
        'getChatScrollTop',
        'getChatScrollHeight',
        'setChatScrollTop',
        'offsetChatScrollTop',
        'scrollChatSurfaceTo',
        'animateChatScrollTop',
        'getFirstDisplayedMessageId',
        'ensureSwipes',
        'syncMesToSwipe',
        'syncSwipeToMes',
        'updateSwipeCounter',
        'isSwipingAllowed',
        'isMessageSwipeable',
        'getOverswipeBehavior',
        'refreshSwipeButtons',
        'refreshActiveSwipeButtons',
        'showSwipeButtons',
        'hideSwipeButtons',
        'deleteSwipe',
        'swipe',
        'swipe_left',
        'swipe_right',
        'messageEdit',
        'getChatsFromFiles',
        'getPastCharacterChats',
        'getCurrentChatDetails',
        'displayPastChats',
        'setChatHistoryOpen',
        'updateEditArrowClasses',
        'closeMessageEditor',
    ];

    const missing = requiredCoreReExports.filter(name => !exportedNames.has(name));
    assert.deepEqual(missing, [], `src/script.js missing required backward-compatible exports: ${missing.join(', ')}`);
});

test('fake-HTTP /api/* bus modules stay retired from src/tauri/main', () => {
    const retiredPaths = [
        'src/tauri/main/routes',
        'src/tauri/main/interceptors.js',
        'src/tauri/main/router.js',
        'src/tauri/main/http-utils.js',
        'src/tauri/main/abortable-response.js',
        'src/tauri/main/services/ai/fetch-rewrite-observer.js',
    ];
    for (const rel of retiredPaths) {
        assert.equal(
            fs.existsSync(path.join(REPO_ROOT, rel)),
            false,
            `Retired fake-HTTP bus artifact must not be re-introduced: ${rel}`,
        );
    }
});

test('no source file under src/ performs local /api/* fetch or jQuery AJAX fake-HTTP calls', () => {
    const files = collectSrcFiles(SRC_DIR);
    assert.ok(files.length >= 100, `expected to scan at least 100 source files under src/, got ${files.length}`);

    const jqueryAjaxMethods = new Set(['ajax', 'get', 'post', 'getJSON']);
    const violations = [];

    function findObjectUrlPrefix(arg) {
        if (!arg) return null;
        const unwrapped = unwrapExpression(arg);
        if (!ts.isObjectLiteralExpression(unwrapped)) return null;
        for (const prop of unwrapped.properties) {
            if (!ts.isPropertyAssignment(prop)) continue;
            const propName = ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name) ? prop.name.text : null;
            if (propName === 'url') {
                return extractStaticUrlPrefix(prop.initializer);
            }
        }
        return null;
    }

    for (const fullPath of files) {
        const source = fs.readFileSync(fullPath, 'utf8');
        if (!source.includes('/api/')) continue;

        const sf = ts.createSourceFile(fullPath, source, ts.ScriptTarget.Latest, true, getScriptKindForFile(fullPath));
        const relPath = path.relative(REPO_ROOT, fullPath);

        function visit(node) {
            if (ts.isCallExpression(node)) {
                const callee = unwrapExpression(node.expression);
                const isFetchCall = (
                    (ts.isIdentifier(callee) && callee.text === 'fetch') ||
                    (
                        ts.isPropertyAccessExpression(callee) &&
                        callee.name.text === 'fetch' &&
                        ts.isIdentifier(callee.expression) &&
                        (callee.expression.text === 'window' || callee.expression.text === 'globalThis' || callee.expression.text === 'self')
                    )
                );

                if (isFetchCall) {
                    const prefix = extractStaticUrlPrefix(node.arguments[0]);
                    if (prefix && prefix.startsWith('/api/')) {
                        const { line } = sf.getLineAndCharacterOfPosition(node.getStart(sf));
                        violations.push(`${relPath}:${line + 1} (${prefix})`);
                    }
                }

                const isJQueryAjaxCall = (
                    ts.isPropertyAccessExpression(callee) &&
                    ts.isIdentifier(callee.expression) &&
                    (callee.expression.text === '$' || callee.expression.text === 'jQuery') &&
                    jqueryAjaxMethods.has(callee.name.text)
                );

                if (isJQueryAjaxCall) {
                    const directPrefix = extractStaticUrlPrefix(node.arguments[0]);
                    const optUrlPrefix = findObjectUrlPrefix(node.arguments[0]) ?? findObjectUrlPrefix(node.arguments[1]);
                    const matched = [directPrefix, optUrlPrefix].find(p => p && p.startsWith('/api/'));
                    if (matched) {
                        const { line } = sf.getLineAndCharacterOfPosition(node.getStart(sf));
                        violations.push(`${relPath}:${line + 1} (${callee.getText(sf)} -> ${matched})`);
                    }
                }
            } else if (ts.isNewExpression(node)) {
                const callee = unwrapExpression(node.expression);
                if (ts.isIdentifier(callee) && callee.text === 'Request') {
                    const prefix = extractStaticUrlPrefix(node.arguments?.[0]);
                    if (prefix && prefix.startsWith('/api/')) {
                        const { line } = sf.getLineAndCharacterOfPosition(node.getStart(sf));
                        violations.push(`${relPath}:${line + 1} (new Request ${prefix})`);
                    }
                }
            }

            ts.forEachChild(node, visit);
        }

        visit(sf);
    }

    assert.deepEqual(
        violations,
        [],
        `Found retired local /api/* fake-HTTP requests under src/:\n  ${violations.join('\n  ')}`,
    );
});
