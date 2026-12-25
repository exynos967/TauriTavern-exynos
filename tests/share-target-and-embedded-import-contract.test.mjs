import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { installNativeShareBridge } from '../src/tauri/main/share-target-bridge.js';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const I18N_PATH = path.join(REPO_ROOT, 'src/scripts/i18n.js');
const POPUP_PATH = path.join(REPO_ROOT, 'src/scripts/popup.js');
const ACCOUNT_STORAGE_PATH = path.join(REPO_ROOT, 'src/scripts/util/AccountStorage.js');

const storageMap = new Map();
const popupInvocations = [];
let popupBehavior = async () => 1; // POPUP_RESULT.AFFIRMATIVE

globalThis.__ttEmbeddedImportMocks = {
    accountStorage: {
        getItem(key) {
            return storageMap.has(key) ? storageMap.get(key) : null;
        },
        setItem(key, value) {
            storageMap.set(key, String(value));
        },
        removeItem(key) {
            storageMap.delete(key);
        },
        getState() {
            return Object.fromEntries(storageMap.entries());
        },
    },
    POPUP_RESULT: { AFFIRMATIVE: 1, NEGATIVE: 0, CANCELLED: null },
    POPUP_TYPE: { TEXT: 1, CONFIRM: 2 },
    Popup: class FakePopup {
        constructor(root, type, inputValue, options) {
            this.root = root;
            this.type = type;
            this.inputValue = inputValue;
            this.options = options;
            this.dlg = { classList: createClassList() };
        }
        async show() {
            popupInvocations.push({
                root: this.root,
                type: this.type,
                options: this.options,
                popupClasses: Array.from(this.dlg.classList),
            });
            return popupBehavior(this.root, this.type, this.options);
        }
    },
};

function createClassList() {
    const classes = new Set();
    return {
        add(...names) {
            for (const name of names) classes.add(name);
        },
        contains(name) {
            return classes.has(name);
        },
        [Symbol.iterator]() {
            return classes[Symbol.iterator]();
        },
    };
}

class FakeElement {
    constructor(tagName) {
        this.tagName = tagName.toUpperCase();
        this.classList = createClassList();
        this.style = {};
        this.children = [];
        this.attributes = new Map();
        this.textContent = '';
        this.dataset = new Proxy({}, {
            set: (_target, prop, value) => {
                const attr = `data-${String(prop).replace(/[A-Z]/g, (m) => `-${m.toLowerCase()}`)}`;
                this.attributes.set(attr, String(value));
                return true;
            },
            get: (_target, prop) => {
                const attr = `data-${String(prop).replace(/[A-Z]/g, (m) => `-${m.toLowerCase()}`)}`;
                return this.attributes.get(attr);
            },
        });
    }
    append(...nodes) {
        for (const node of nodes) {
            this.children.push(node);
        }
    }
    querySelector(selector) {
        const attrMatch = /^\[([^=\]]+)="([^"]*)"\]$/.exec(selector);
        if (!attrMatch) return null;
        const [, attrName, attrVal] = attrMatch;
        const stack = [...this.children];
        while (stack.length > 0) {
            const node = stack.shift();
            if (node && typeof node === 'object') {
                if (node.attributes?.get(attrName) === attrVal) {
                    return node;
                }
                if (Array.isArray(node.children)) {
                    stack.unshift(...node.children);
                }
            }
        }
        return null;
    }
}

class FakeHTMLInputElement extends FakeElement {
    constructor() {
        super('input');
        this.type = 'text';
        this.checked = false;
    }
}

class FakeHTMLSelectElement extends FakeElement {
    constructor() {
        super('select');
        this.value = '';
    }
    append(...nodes) {
        for (const node of nodes) {
            this.children.push(node);
            if (this.children.length === 1 && node?.tagName === 'OPTION') {
                this.value = node.value;
            }
        }
    }
}

function createFakeDocument() {
    return {
        createElement(tag) {
            const lower = tag.toLowerCase();
            if (lower === 'input') return new FakeHTMLInputElement();
            if (lower === 'select') return new FakeHTMLSelectElement();
            const el = new FakeElement(lower);
            if (lower === 'option') {
                el.value = '';
            }
            return el;
        },
    };
}

const hook = registerHooks({
    resolve(specifier, context, nextResolve) {
        if (context.parentURL && (specifier.startsWith('.') || specifier.startsWith('/'))) {
            const resolved = path.resolve(path.dirname(fileURLToPath(context.parentURL)), specifier);
            if (resolved === I18N_PATH) return { url: 'tt-embedded-mock:i18n.js', shortCircuit: true };
            if (resolved === POPUP_PATH) return { url: 'tt-embedded-mock:popup.js', shortCircuit: true };
            if (resolved === ACCOUNT_STORAGE_PATH) return { url: 'tt-embedded-mock:account-storage.js', shortCircuit: true };
        }
        return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
        if (url === 'tt-embedded-mock:i18n.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function t(strings, ...values) {
                        return strings.reduce((acc, part, idx) => acc + part + (idx < values.length ? String(values[idx]) : ''), '');
                    }
                    export function translate(text) { return String(text); }
                `,
            };
        }
        if (url === 'tt-embedded-mock:popup.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    const m = globalThis.__ttEmbeddedImportMocks;
                    export const POPUP_RESULT = m.POPUP_RESULT;
                    export const POPUP_TYPE = m.POPUP_TYPE;
                    export const Popup = m.Popup;
                `,
            };
        }
        if (url === 'tt-embedded-mock:account-storage.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: 'export const accountStorage = globalThis.__ttEmbeddedImportMocks.accountStorage;',
            };
        }
        return nextLoad(url, context);
    },
});

const skillsImportModule = await import(
    pathToFileURL(path.join(REPO_ROOT, 'src/scripts/tauri/agent-skills/embedded-import.js')).href
);
const profilesImportModule = await import(
    pathToFileURL(path.join(REPO_ROOT, 'src/scripts/tauri/agent-profiles/embedded-import.js')).href
);

test.after(() => {
    hook.deregister();
    delete globalThis.__ttEmbeddedImportMocks;
});

async function withEmbeddedEnv({ hostAbi, onPopup } = {}, fn) {
    storageMap.clear();
    popupInvocations.length = 0;
    popupBehavior = onPopup ?? (async () => 1);

    const toastrCalls = { success: [], info: [], error: [], warning: [] };
    const consoleErrors = [];
    const prevWindow = globalThis.window;
    const prevDocument = globalThis.document;
    const prevToastr = globalThis.toastr;
    const prevInput = globalThis.HTMLInputElement;
    const prevSelect = globalThis.HTMLSelectElement;
    const prevConsoleError = console.error;

    globalThis.window = hostAbi === undefined ? {} : { __TAURITAVERN__: hostAbi };
    globalThis.document = createFakeDocument();
    globalThis.HTMLInputElement = FakeHTMLInputElement;
    globalThis.HTMLSelectElement = FakeHTMLSelectElement;
    globalThis.toastr = {
        success: (...args) => toastrCalls.success.push(args),
        info: (...args) => toastrCalls.info.push(args),
        error: (...args) => toastrCalls.error.push(args),
        warning: (...args) => toastrCalls.warning.push(args),
    };
    console.error = (...args) => consoleErrors.push(args);

    try {
        return await fn({ toastrCalls, consoleErrors });
    } finally {
        if (prevWindow === undefined) delete globalThis.window;
        else globalThis.window = prevWindow;
        if (prevDocument === undefined) delete globalThis.document;
        else globalThis.document = prevDocument;
        if (prevToastr === undefined) delete globalThis.toastr;
        else globalThis.toastr = prevToastr;
        if (prevInput === undefined) delete globalThis.HTMLInputElement;
        else globalThis.HTMLInputElement = prevInput;
        if (prevSelect === undefined) delete globalThis.HTMLSelectElement;
        else globalThis.HTMLSelectElement = prevSelect;
        console.error = prevConsoleError;
    }
}

async function withCleanWindow(fn) {
    const prevWindow = globalThis.window;
    const prevConsoleError = console.error;
    const consoleErrors = [];
    globalThis.window = {};
    console.error = (...args) => consoleErrors.push(args);
    try {
        return await fn(consoleErrors);
    } finally {
        if (prevWindow === undefined) delete globalThis.window;
        else globalThis.window = prevWindow;
        console.error = prevConsoleError;
    }
}

// ============================================================================
// 1. share-target-bridge.js
// ============================================================================

test('share-target-bridge accepts only http/https URLs and non-empty string PNG ids, rejecting dangerous schemes', async () => {
    // Returns null when window is undefined
    const prevWindow = globalThis.window;
    delete globalThis.window;
    try {
        assert.equal(installNativeShareBridge(), null);
    } finally {
        if (prevWindow !== undefined) globalThis.window = prevWindow;
    }

    await withCleanWindow(() => {
        const bridge = installNativeShareBridge();
        assert.ok(bridge);
        assert.equal(installNativeShareBridge(), bridge, 'repeated install must return existing bridge');

        const received = [];
        bridge.subscribe((payload) => received.push(payload));

        // Rejected URL schemes & malformed URLs
        const rejectedPayloads = [
            null,
            undefined,
            'https://example.com',
            { kind: 'url', url: '' },
            { kind: 'url', url: '   ' },
            { kind: 'url', url: 'not-a-url' },
            { kind: 'url', url: 'javascript:alert(1)' },
            { kind: 'url', url: 'JAVASCRIPT:alert(1)' },
            { kind: 'url', url: 'data:text/html,<script>alert(1)</script>' },
            { kind: 'url', url: 'file:///etc/passwd' },
            { kind: 'url', url: 'tauri://localhost/index.html' },
            { kind: 'url', url: 'tt-ext://plugin/main.js' },
            { kind: 'url', url: 'blob:https://example.com/1234' },
            { kind: 'url', url: 'ftp://example.com/file' },
            { kind: 'png', id: '' },
            { kind: 'png', id: 42, name: 'x.png' },
            { kind: 'png', id: null },
            { kind: 'pdf', id: 'abc' },
        ];
        for (const raw of rejectedPayloads) {
            assert.equal(bridge.push(raw), false, `must reject payload: ${JSON.stringify(raw)}`);
        }
        assert.deepEqual(received, []);

        // Accepted http/https URLs (including `type` alias and trimming) & valid PNG payloads
        assert.equal(bridge.push({ kind: 'url', url: '  https://example.com/card?a=1  ' }), true);
        assert.equal(bridge.push({ type: 'URL', url: 'http://127.0.0.1:8080/char' }), true);
        assert.equal(bridge.push({ kind: 'png', id: 'share-1', name: 'Alice.png' }), true);
        assert.equal(bridge.push({ kind: 'png', id: 'share-2' }), true);

        assert.deepEqual(received, [
            { kind: 'url', url: 'https://example.com/card?a=1' },
            { kind: 'url', url: 'http://127.0.0.1:8080/char' },
            { kind: 'png', id: 'share-1', name: 'Alice.png' },
            { kind: 'png', id: 'share-2', name: '' },
        ]);
    });
});

test('share-target-bridge buffers when zero subscribers, flushes once via splice, resumes buffering on unsubscribe, and isolates throwing subscribers', async () => {
    await withCleanWindow((consoleErrors) => {
        const bridge = installNativeShareBridge();

        // Buffer with zero subscribers
        assert.equal(bridge.push({ kind: 'url', url: 'https://example.com/1' }), true);
        assert.equal(bridge.push({ kind: 'png', id: 'p1', name: 'first.png' }), true);

        // Non-function subscribe returns safe noop and keeps buffering
        const noopUnsub = bridge.subscribe(/** @type {any} */ ('not-a-fn'));
        noopUnsub();
        assert.equal(bridge.push({ kind: 'url', url: 'https://example.com/2' }), true);

        // First subscriber consumes entire backlog via splice; throwing on one item does not drop subsequent queued items
        const sub1Events = [];
        const unsub1 = bridge.subscribe((payload) => {
            sub1Events.push(payload);
            if (payload.kind === 'png' && payload.id === 'p1') {
                throw new Error('backlog handler boom');
            }
        });
        assert.deepEqual(sub1Events, [
            { kind: 'url', url: 'https://example.com/1' },
            { kind: 'png', id: 'p1', name: 'first.png' },
            { kind: 'url', url: 'https://example.com/2' },
        ]);

        // Second subscriber must NOT receive already-spliced backlog
        const sub2Events = [];
        const unsub2 = bridge.subscribe((payload) => sub2Events.push(payload));
        assert.deepEqual(sub2Events, []);

        // Live push: throwing first subscriber must not block second subscriber
        assert.equal(bridge.push({ kind: 'png', id: 'p1', name: 'live-throw' }), true);
        assert.equal(sub1Events.length, 4);
        assert.deepEqual(sub2Events, [{ kind: 'png', id: 'p1', name: 'live-throw' }]);

        // Unsubscribing all subscribers back to zero resumes buffering
        unsub1();
        unsub2();
        assert.equal(bridge.push({ kind: 'url', url: 'https://example.com/after-unsub' }), true);

        const sub3Events = [];
        const unsub3 = bridge.subscribe((payload) => sub3Events.push(payload));
        assert.deepEqual(sub3Events, [{ kind: 'url', url: 'https://example.com/after-unsub' }]);
        unsub3();

        assert.equal(consoleErrors.length, 2);
    });
});

// ============================================================================
// 2. agent-profiles/embedded-import.js
// ============================================================================

test('agent-profiles embedded import forbids overwriting default-writer, strips local connection bindings, validates version, and handles character embedded payloads', async () => {
    const {
        extractPresetEmbeddedProfiles,
        maybePromptForCharacterEmbeddedProfiles,
    } = profilesImportModule;

    // Missing embedded payload returns []
    assert.deepEqual(extractPresetEmbeddedProfiles({}), []);

    // Forbids overwriting built-in default-writer (including trimmed variants)
    for (const badId of ['default-writer', ' default-writer ']) {
        assert.throws(
            () => extractPresetEmbeddedProfiles({
                extensions: {
                    tauritavern: {
                        agentProfiles: {
                            version: 1,
                            items: [{ profile: { id: badId, displayName: 'Hijack' } }],
                        },
                    },
                },
            }),
            /cannot replace built-in profile: default-writer/,
        );
        await withEmbeddedEnv({
            hostAbi: {
                api: {
                    agent: {
                        profiles: {
                            load: async () => ({ profile: null }),
                            save: async () => {
                                throw new Error('save must not be called for default-writer');
                            },
                        },
                    },
                },
            },
            onPopup: async () => 1,
        }, async ({ toastrCalls }) => {
            await maybePromptForCharacterEmbeddedProfiles({
                avatarFileName: 'Alice.png',
                label: 'Alice',
                embedded: {
                    version: 1,
                    items: [{ profile: { id: badId } }],
                },
            });
            assert.equal(popupInvocations.length, 0);
            assert.equal(toastrCalls.error.length, 1);
            assert.match(String(toastrCalls.error[0][0]), /cannot replace built-in profile: default-writer/);
        });
    }

    // Validates schema version === 1 and item structure
    assert.throws(
        () => extractPresetEmbeddedProfiles({
            extensions: { tauritavern: { agentProfiles: { version: 2, items: [] } } },
        }),
        /Unsupported embedded Agent Profile schema version: 2/,
    );
    assert.throws(
        () => extractPresetEmbeddedProfiles({
            extensions: { tauritavern: { agentProfiles: { version: 1, items: 'not-array' } } },
        }),
        /items must be an array/,
    );
    assert.throws(
        () => extractPresetEmbeddedProfiles({
            extensions: { tauritavern: { agentProfiles: { version: 1, items: [{ profile: { id: '   ' } }] } } },
        }),
        /items\[0\]\.profile\.id is required/,
    );

    // Strips local connectionRef bindings via sanitizePortableAgentProfile without mutating source
    const sourceProfile = {
        id: 'story-editor',
        displayName: 'Story Editor',
        model: {
            mode: 'connectionRef',
            connectionRef: 'secret-local-conn',
            modelId: 'gpt-private',
        },
    };
    const presetItems = extractPresetEmbeddedProfiles({
        extensions: {
            tauritavern: {
                agentProfiles: {
                    version: 1,
                    items: [
                        { profile: sourceProfile },
                        { profile: { id: 'ambient', model: { mode: 'currentPromptSnapshot' } } },
                    ],
                },
            },
        },
    });
    assert.deepEqual(presetItems, [
        {
            index: 0,
            profile: {
                id: 'story-editor',
                displayName: 'Story Editor',
                model: { mode: 'requiresConfiguration' },
            },
        },
        {
            index: 1,
            profile: {
                id: 'ambient',
                model: { mode: 'currentPromptSnapshot' },
            },
        },
    ]);
    assert.equal(sourceProfile.model.mode, 'connectionRef', 'source object must not be mutated');

    // Character embedded prompt accepts backend-extracted `agent_assets.agentProfiles` directly
    const savedCharProfiles = [];
    await withEmbeddedEnv({
        hostAbi: {
            api: {
                agent: {
                    profiles: {
                        load: async () => ({ profile: null }),
                        save: async ({ profile }) => {
                            savedCharProfiles.push(profile);
                        },
                    },
                },
            },
        },
        onPopup: async () => 1,
    }, async () => {
        await maybePromptForCharacterEmbeddedProfiles({
            avatarFileName: 'Alice.png',
            label: 'Alice',
            embedded: {
                version: 1,
                items: [{ profile: { id: 'from-agent-assets' } }],
            },
        });
        assert.deepEqual(savedCharProfiles, [{ id: 'from-agent-assets' }]);
    });
});

test('maybePromptForPresetEmbeddedProfiles detects new/same/different conflicts, honors popup choices, and suppresses repeat prompts via reminder', async () => {
    const { maybePromptForPresetEmbeddedProfiles } = profilesImportModule;
    const saved = [];
    const loadedIds = [];

    const existingMap = new Map([
        ['same-prof', { model: { mode: 'requiresConfiguration' }, id: 'same-prof' }],
        ['diff-prof', { id: 'diff-prof', displayName: 'Old Name' }],
    ]);

    const preset = {
        extensions: {
            tauritavern: {
                agentProfiles: {
                    version: 1,
                    items: [
                        { profile: { id: 'new-prof', displayName: 'New' } },
                        { profile: { id: 'same-prof', model: { mode: 'requiresConfiguration' } } },
                        { profile: { id: 'diff-prof', displayName: 'Updated Name' } },
                    ],
                },
            },
        },
    };

    await withEmbeddedEnv({
        hostAbi: {
            api: {
                agent: {
                    profiles: {
                        load: async ({ profileId }) => {
                            loadedIds.push(profileId);
                            return { profile: existingMap.get(profileId) ?? null };
                        },
                        save: async ({ profile }) => {
                            saved.push(profile);
                        },
                    },
                },
            },
        },
        onPopup: async (root) => {
            // new-prof renders import checkbox (default true), same-prof renders neither checkbox nor conflict select,
            // and diff-prof renders conflict select defaulting to 'skip'.
            const newCheckbox = root.querySelector('[data-profile-import-index="0"]');
            assert.ok(newCheckbox, 'new profile must render import checkbox');
            assert.equal(newCheckbox.checked, true);
            assert.equal(root.querySelector('[data-profile-conflict-index="1"]'), null, 'same profile must NOT render conflict select');
            assert.equal(root.querySelector('[data-profile-import-index="1"]'), null, 'same profile must NOT render import checkbox');

            const select = root.querySelector('[data-profile-conflict-index="2"]');
            assert.ok(select, 'different profile must render conflict select');
            assert.equal(select.value, 'skip');
            select.value = 'replace';
            return 1;
        },
    }, async ({ toastrCalls }) => {
        await maybePromptForPresetEmbeddedProfiles({ apiId: 'openai', name: 'MyPreset', preset });
        assert.equal(popupInvocations.length, 1);
        assert.equal(popupInvocations[0].type, 2, 'mixed new/different preset must open POPUP_TYPE.CONFIRM');
        assert.deepEqual(loadedIds, ['new-prof', 'same-prof', 'diff-prof']);
        assert.deepEqual(saved.map((p) => p.id), ['new-prof', 'diff-prof']);
        assert.equal(toastrCalls.success.length, 1);

        // Second call with identical embedded payload is suppressed by reminder flag
        await maybePromptForPresetEmbeddedProfiles({ apiId: 'openai', name: 'MyPreset', preset });
        assert.equal(popupInvocations.length, 1);
        assert.equal(saved.length, 2);
    });

    // When ALL embedded profiles already match installed profiles ('same'), popup opens in POPUP_TYPE.TEXT
    // informational mode without conflict selects or import checkboxes.
    const allSameSaved = [];
    const allSamePreset = {
        extensions: {
            tauritavern: {
                agentProfiles: {
                    version: 1,
                    items: [
                        { profile: { id: 'same-prof', model: { mode: 'requiresConfiguration' } } },
                    ],
                },
            },
        },
    };
    await withEmbeddedEnv({
        hostAbi: {
            api: {
                agent: {
                    profiles: {
                        load: async ({ profileId }) => ({ profile: existingMap.get(profileId) ?? null }),
                        save: async ({ profile }) => { allSameSaved.push(profile); },
                    },
                },
            },
        },
        onPopup: async (root) => {
            assert.equal(root.querySelector('[data-profile-conflict-index="0"]'), null, 'all-same profile must not render conflict select');
            assert.equal(root.querySelector('[data-profile-import-index="0"]'), null, 'all-same profile must not render import checkbox');
            return 1;
        },
    }, async ({ toastrCalls }) => {
        await maybePromptForPresetEmbeddedProfiles({ apiId: 'openai', name: 'AllSamePreset', preset: allSamePreset });
        assert.equal(popupInvocations.length, 1);
        assert.equal(popupInvocations[0].type, 1, 'all-same embedded profiles must take POPUP_TYPE.TEXT path');
        assert.equal(popupInvocations[0].options.cancelButton, false);
        assert.equal(allSameSaved.length, 0);
        assert.equal(toastrCalls.success.length, 0);
    });
});

// ============================================================================
// 3. agent-skills/embedded-import.js & embedded-import-shared.js
// ============================================================================

test('agent-skills embedded import validates bundleFormats, prevents source spoofing, and rejects path-like .png avatar names', async () => {
    const {
        extractPresetEmbeddedSkills,
        maybePromptForCharacterEmbeddedSkills,
    } = skillsImportModule;

    // Validates inline-files-v1 and ttskill-archive-base64-v1; fallback source kind/id overrides untrusted item.source
    const preset = {
        extensions: {
            tauritavern: {
                skills: {
                    version: 1,
                    items: [
                        {
                            bundleFormat: 'inline-files-v1',
                            skillName: 'combat-hud',
                            source: { kind: 'builtin', id: 'spoofed', label: 'Custom Label' },
                            files: [{ path: 'SKILL.md', encoding: 'utf8', content: '# HUD' }],
                        },
                        {
                            bundleFormat: 'ttskill-archive-base64-v1',
                            fileName: 'pack.ttskill',
                            contentBase64: 'UEsDBBQ=',
                            sha256: ' deadbeef ',
                        },
                    ],
                },
            },
        },
    };
    const presetItems = extractPresetEmbeddedSkills(preset, { apiId: 'openai', name: 'RPG' });
    assert.deepEqual(presetItems, [
        {
            index: 0,
            skillName: 'combat-hud',
            input: {
                kind: 'inlineFiles',
                files: [{ path: 'SKILL.md', encoding: 'utf8', content: '# HUD' }],
                source: { kind: 'preset', id: 'preset:openai:RPG', label: 'Custom Label' },
            },
        },
        {
            index: 1,
            input: {
                kind: 'archiveBase64',
                fileName: 'pack.ttskill',
                contentBase64: 'UEsDBBQ=',
                sha256: 'deadbeef',
                source: { kind: 'preset', id: 'preset:openai:RPG', label: 'RPG' },
            },
        },
    ]);

    // Allows null/undefined items list (allowNullItems: true)
    assert.deepEqual(
        extractPresetEmbeddedSkills({
            extensions: { tauritavern: { skills: { version: 1, items: null } } },
        }, { apiId: 'openai', name: 'Empty' }),
        [],
    );

    // Rejects unknown bundleFormat, empty inline files, missing archive fields, wrong version
    assert.throws(
        () => extractPresetEmbeddedSkills({
            extensions: {
                tauritavern: {
                    skills: { version: 1, items: [{ bundleFormat: 'zip-url-v1', url: 'https://evil.example/a.zip' }] },
                },
            },
        }, { apiId: 'openai', name: 'Bad' }),
        /Unsupported embedded Agent Skill bundle format: zip-url-v1/,
    );
    assert.throws(
        () => extractPresetEmbeddedSkills({
            extensions: {
                tauritavern: {
                    skills: { version: 1, items: [{ bundleFormat: 'inline-files-v1', files: [] }] },
                },
            },
        }, { apiId: 'openai', name: 'Bad' }),
        /requires at least one file/,
    );
    assert.throws(
        () => extractPresetEmbeddedSkills({
            extensions: {
                tauritavern: {
                    skills: { version: 1, items: [{ bundleFormat: 'ttskill-archive-base64-v1', fileName: 'a.zip' }] },
                },
            },
        }, { apiId: 'openai', name: 'Bad' }),
        /contentBase64 is required/,
    );

    // Character embedded prompt: valid .png avatar strips extension; path-like / forbidden .png avatar names fail closed
    const embeddedSkills = {
        version: 1,
        items: [{
            bundleFormat: 'inline-files-v1',
            files: [{ path: 'SKILL.md', content: 'hi' }],
        }],
    };
    const seenPreviewCalls = [];
    await withEmbeddedEnv({
        hostAbi: {
            api: {
                skill: {
                    previewImport: async (req) => {
                        seenPreviewCalls.push(req);
                        return {
                            skill: { name: 'hi', fileCount: 1, totalBytes: 2 },
                            conflict: { kind: 'new' },
                            files: [{ path: 'SKILL.md', sizeBytes: 2 }],
                        };
                    },
                    installImport: async () => ({ action: 'installed' }),
                },
            },
        },
        onPopup: async () => 1,
    }, async () => {
        await maybePromptForCharacterEmbeddedSkills({
            avatarFileName: 'Alice.png',
            label: 'Alice',
            embedded: embeddedSkills,
        });
        assert.equal(seenPreviewCalls.length, 1);
        assert.equal(seenPreviewCalls[0].input.source.id, 'character:Alice');
        assert.deepEqual(seenPreviewCalls[0].targetScope, { kind: 'character', characterId: 'Alice' });
    });

    for (const badAvatar of ['../evil.png', 'sub/Alice.png', 'sub\\Alice.png', 'Alice?.png', 'Alice*.png', 'Alice\0.png']) {
        let previewCalled = false;
        await withEmbeddedEnv({
            hostAbi: {
                api: {
                    skill: {
                        previewImport: async () => {
                            previewCalled = true;
                            return { skill: {}, conflict: { kind: 'new' }, files: [] };
                        },
                        installImport: async () => ({ action: 'installed' }),
                    },
                },
            },
            onPopup: async () => 1,
        }, async ({ toastrCalls }) => {
            await maybePromptForCharacterEmbeddedSkills({
                avatarFileName: badAvatar,
                label: 'Alice',
                embedded: embeddedSkills,
            });
            assert.equal(previewCalled, false, `must not preview path-like avatar: ${badAvatar}`);
            assert.equal(toastrCalls.error.length, 1, `must report error for path-like avatar: ${badAvatar}`);
            assert.match(String(toastrCalls.error[0][0]), /invalid avatarFileName/);
        });
    }
});

test('maybePromptForPresetEmbeddedSkills does NOT suppress reminder when partial preview or install entries fail, allowing retry', async () => {
    const { maybePromptForPresetEmbeddedSkills } = skillsImportModule;
    const preset = {
        extensions: {
            tauritavern: {
                skills: {
                    version: 1,
                    items: [
                        {
                            bundleFormat: 'inline-files-v1',
                            skillName: 'skill-ok',
                            files: [{ path: 'SKILL.md', content: 'ok' }],
                        },
                        {
                            bundleFormat: 'inline-files-v1',
                            skillName: 'skill-flaky',
                            files: [{ path: 'SKILL.md', content: 'flaky' }],
                        },
                    ],
                },
            },
        },
    };

    // Case A: Partial previewImport failure -> reminder MUST NOT be written even after confirming install of surviving item!
    let previewFailSecond = true;
    let previewCalls = 0;
    let installCalls = 0;

    await withEmbeddedEnv({
        hostAbi: {
            api: {
                skill: {
                    previewImport: async ({ input }) => {
                        previewCalls += 1;
                        if (previewFailSecond && input.files[0].content === 'flaky') {
                            throw new Error('transient preview failure');
                        }
                        return {
                            skill: { name: input.files[0].content, fileCount: 1, totalBytes: 10 },
                            conflict: { kind: 'new' },
                            files: [{ path: 'SKILL.md', sizeBytes: 10 }],
                        };
                    },
                    installImport: async () => {
                        installCalls += 1;
                        return { action: 'installed' };
                    },
                },
            },
        },
        onPopup: async () => 1,
    }, async ({ toastrCalls }) => {
        await maybePromptForPresetEmbeddedSkills({ apiId: 'openai', name: 'RetryPreset', preset });
        assert.equal(previewCalls, 2);
        assert.equal(installCalls, 1);
        assert.equal(toastrCalls.error.length, 1);
        assert.equal(storageMap.size, 0, 'partial preview failure must NOT set reminder suppression flag');

        // Retry after transient error clears -> prompts again, installs both, AND now sets reminder!
        previewFailSecond = false;
        await maybePromptForPresetEmbeddedSkills({ apiId: 'openai', name: 'RetryPreset', preset });
        assert.equal(previewCalls, 4);
        assert.equal(installCalls, 3);
        assert.equal(storageMap.size, 1, 'clean run must set reminder suppression flag');

        // Subsequent call after clean run IS suppressed by reminder
        await maybePromptForPresetEmbeddedSkills({ apiId: 'openai', name: 'RetryPreset', preset });
        assert.equal(previewCalls, 4);
    });

    // Case B: Partial installImport failure -> reminder MUST NOT be written; even if user cancels after partial preview failure, reminder MUST NOT be written!
    let installFailSecond = true;
    let caseBPreviewCalls = 0;
    let caseBInstallCalls = 0;

    await withEmbeddedEnv({
        hostAbi: {
            api: {
                skill: {
                    previewImport: async ({ input }) => {
                        caseBPreviewCalls += 1;
                        return {
                            skill: { name: input.files[0].content, fileCount: 1, totalBytes: 10 },
                            conflict: { kind: 'new' },
                            files: [{ path: 'SKILL.md', sizeBytes: 10 }],
                        };
                    },
                    installImport: async ({ input }) => {
                        caseBInstallCalls += 1;
                        if (installFailSecond && input.files[0].content === 'flaky') {
                            throw new Error('disk write failed');
                        }
                        return { action: 'installed' };
                    },
                },
            },
        },
        onPopup: async () => 1,
    }, async ({ toastrCalls }) => {
        await maybePromptForPresetEmbeddedSkills({ apiId: 'openai', name: 'InstallRetry', preset });
        assert.equal(caseBPreviewCalls, 2);
        assert.equal(caseBInstallCalls, 2);
        assert.equal(toastrCalls.error.length, 1);
        assert.equal(toastrCalls.success.length, 1);
        assert.equal(storageMap.size, 0, 'partial install failure must NOT set reminder suppression flag');

        // Retry succeeds -> sets reminder
        installFailSecond = false;
        await maybePromptForPresetEmbeddedSkills({ apiId: 'openai', name: 'InstallRetry', preset });
        assert.equal(caseBInstallCalls, 4);
        assert.equal(storageMap.size, 1);
    });

    // Case C: Partial preview failure followed by user cancelling popup -> reminder MUST NOT be written either!
    await withEmbeddedEnv({
        hostAbi: {
            api: {
                skill: {
                    previewImport: async ({ input }) => {
                        if (input.files[0].content === 'flaky') {
                            throw new Error('preview failed before cancel');
                        }
                        return {
                            skill: { name: 'ok', fileCount: 1, totalBytes: 5 },
                            conflict: { kind: 'new' },
                            files: [],
                        };
                    },
                    installImport: async () => ({ action: 'installed' }),
                },
            },
        },
        onPopup: async () => null, // POPUP_RESULT.CANCELLED
    }, async () => {
        await maybePromptForPresetEmbeddedSkills({ apiId: 'openai', name: 'CancelAfterPartial', preset });
        assert.equal(popupInvocations.length, 1);
        assert.equal(storageMap.size, 0, 'cancel after partial preview error must NOT set reminder suppression flag');
    });
});
