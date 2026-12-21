import { Popper } from '../lib.js';

import { eventSource, event_types, saveSettings, saveSettingsDebounced, getRequestHeaders, CLIENT_VERSION, this_chid } from '../script.js';
import { selected_group } from './group-chats.js';
import { POPUP_TYPE, Popup } from './popup.js';
import { renderTemplate, renderTemplateAsync } from './templates.js';
import { delay, deleteValueByPath, equalsIgnoreCaseAndAccents, isSubsetOf, sanitizeSelector, setValueByPath, versionCompare } from './utils.js';
import { getContext } from './st-context.js';
import { addLocaleData, getCurrentLocale, t } from './i18n.js';
import { debounce_timeout } from './constants.js';
import { accountStorage } from './util/AccountStorage.js';
import { SimpleMutex } from './util/SimpleMutex.js';
import { initPopupMenu } from './popup-menu.js';
import { createExtensionAssetLoader } from './extensions/runtime/asset-loader.js';
import { getExtensionResourceUrl } from './extensions/runtime/resource-paths.js';

export {
    getContext,
    getApiUrl,
    SimpleMutex as ModuleWorkerWrapper,
};

/** @type {string[]} */
export let extensionNames = [];

/**
 * Holds the type of each extension.
 * Don't use this directly, use getExtensionType instead!
 * @type {Record<string, string>}
 */
export let extensionTypes = {};

/**
 * A list of active modules provided by the Extras API.
 * @type {string[]}
 */
export let modules = [];

/**
 * A set of active extensions.
 * @type {Set<string>}
 */
const activeExtensions = new Set();

/**
 * Errors that occurred while loading extensions.
 * @type {Set<string>}
 */
const extensionLoadErrors = new Set();
const extensionAssetLoader = createExtensionAssetLoader({
    sanitizeSelector,
    getExtensionResourceUrl,
});
const addExtensionScript = extensionAssetLoader.addExtensionScript;
const addExtensionStyle = extensionAssetLoader.addExtensionStyle;

const getApiUrl = () => extension_settings.apiUrl;
function getManifestLoadingOrder(manifest) {
    const raw = manifest?.loading_order;
    if (typeof raw === 'number') {
        return Number.isSafeInteger(raw) ? raw : 0;
    }
    if (typeof raw === 'string') {
        const trimmed = raw.trim();
        if (/^[+-]?\d+$/.test(trimmed)) {
            const parsed = Number(trimmed);
            return Number.isSafeInteger(parsed) ? parsed : 0;
        }
    }
    return 0;
}
const sortManifestsByOrder = (a, b) => getManifestLoadingOrder(a) - getManifestLoadingOrder(b) || String(a.display_name).localeCompare(String(b.display_name));
const sortManifestsByName = (a, b) => String(a.display_name).localeCompare(String(b.display_name)) || getManifestLoadingOrder(a) - getManifestLoadingOrder(b);
let connectedToApi = false;

/**
 * Holds manifest data for each extension.
 * @type {Record<string, object>}
 */
let manifests = {};
let offlineExtensionsDiscoveryPromise = null;
let offlineExtensionsPreparationPromise = null;
let offlineExtensionsDiscoveryGeneration = 0;
let offlineExtensionsDiscoveryCompleted = false;

/**
 * Default URL for the Extras API.
 */
const defaultUrl = 'http://localhost:5100';

let requiresReload = false;
let stateChanged = false;
let saveMetadataTimeout = null;
let pendingMetadataSaveTarget = null;
/** @type {Promise<void>} */
let metadataSaveChain = Promise.resolve();
/** @type {Map<string, unknown>} */
const failedMetadataSavesByTarget = new Map();
/** @type {Set<Promise<void>>} */
const activeMetadataSaves = new Set();

function metadataTargetKey(target) {
    if (!target || typeof target !== 'object') {
        return 'unknown';
    }
    return JSON.stringify([
        target.groupId ?? null,
        target.characterId ?? null,
        target.chatId ?? null,
    ]);
}

function captureCurrentMetadataTarget() {
    let chatId = null;
    try {
        chatId = getContext()?.chatId ?? null;
    } catch {
        chatId = null;
    }
    return {
        groupId: selected_group,
        characterId: this_chid,
        chatId,
    };
}

export function cancelDebouncedMetadataSave() {
    if (saveMetadataTimeout) {
        console.debug('Debounced metadata save cancelled');
        clearTimeout(saveMetadataTimeout);
        saveMetadataTimeout = null;
    }
    pendingMetadataSaveTarget = null;
}

function runScheduledMetadataSave(target) {
    const key = metadataTargetKey(target);
    const run = metadataSaveChain
        .catch(() => {})
        .then(async () => {
            const newContext = getContext();

            if (target.groupId !== newContext.groupId) {
                console.warn('Group changed, not saving metadata');
                return;
            }

            if (target.characterId !== newContext.characterId) {
                console.warn('Character changed, not saving metadata');
                return;
            }

            if (target.chatId !== (newContext.chatId ?? null)) {
                console.warn('Chat changed, not saving metadata');
                return;
            }

            console.debug('Saving metadata...');
            await newContext.saveMetadata();
            failedMetadataSavesByTarget.delete(key);
            console.debug('Saved metadata...');
        });

    activeMetadataSaves.add(run);
    const tracked = run.catch((error) => {
        failedMetadataSavesByTarget.set(key, error);
    }).finally(() => {
        activeMetadataSaves.delete(run);
    });
    metadataSaveChain = tracked;
    return run;
}

export async function flushPendingMetadataSave() {
    /** @type {Set<Promise<void>>} */
    const watched = new Set(activeMetadataSaves);
    if (saveMetadataTimeout && pendingMetadataSaveTarget) {
        const target = pendingMetadataSaveTarget;
        clearTimeout(saveMetadataTimeout);
        saveMetadataTimeout = null;
        pendingMetadataSaveTarget = null;
        watched.add(runScheduledMetadataSave(target));
    }

    let firstFailure = null;
    while (watched.size > 0) {
        const batch = Array.from(watched);
        watched.clear();
        const settled = await Promise.allSettled(batch);
        for (const outcome of settled) {
            if (outcome.status === 'rejected' && !firstFailure) {
                firstFailure = outcome.reason;
            }
        }
        for (const pending of activeMetadataSaves) {
            if (!batch.includes(pending)) {
                watched.add(pending);
            }
        }
    }
    await metadataSaveChain;

    if (firstFailure) {
        for (const [key, err] of failedMetadataSavesByTarget.entries()) {
            if (err === firstFailure) {
                failedMetadataSavesByTarget.delete(key);
            }
        }
        throw firstFailure;
    }
    if (failedMetadataSavesByTarget.size > 0) {
        const [firstKey, error] = failedMetadataSavesByTarget.entries().next().value;
        failedMetadataSavesByTarget.delete(firstKey);
        throw error;
    }
}

export function saveMetadataDebounced() {
    const target = captureCurrentMetadataTarget();

    clearTimeout(saveMetadataTimeout);
    pendingMetadataSaveTarget = target;

    saveMetadataTimeout = setTimeout(() => {
        saveMetadataTimeout = null;
        pendingMetadataSaveTarget = null;
        void runScheduledMetadataSave(target).catch((error) => {
            console.error('Debounced metadata save failed', error);
        });
    }, debounce_timeout.relaxed);
}

/**
 * Provides an ability for extensions to render HTML templates synchronously.
 * Templates sanitation and localization is forced.
 * @param {string} extensionName Extension name
 * @param {string} templateId Template ID
 * @param {object} templateData Additional data to pass to the template
 * @returns {string} Rendered HTML
 *
 * @deprecated Use renderExtensionTemplateAsync instead.
 */
export function renderExtensionTemplate(extensionName, templateId, templateData = {}, sanitize = true, localize = true) {
    return renderTemplate(
        getExtensionResourceUrl(extensionName, `${templateId}.html`),
        templateData,
        sanitize,
        localize,
        true,
    );
}

/**
 * Provides an ability for extensions to render HTML templates asynchronously.
 * Templates sanitation and localization is forced.
 * @param {string} extensionName Extension name
 * @param {string} templateId Template ID
 * @param {object} templateData Additional data to pass to the template
 * @returns {Promise<string>} Rendered HTML
 */
export function renderExtensionTemplateAsync(extensionName, templateId, templateData = {}, sanitize = true, localize = true) {
    return renderTemplateAsync(
        getExtensionResourceUrl(extensionName, `${templateId}.html`),
        templateData,
        sanitize,
        localize,
        true,
    );
}

export const extension_settings = {
    apiUrl: defaultUrl,
    apiKey: '',
    autoConnect: false,
    disabledExtensions: [],
    expressionOverrides: [],
    memory: {},
    note: {
        default: '',
        chara: [],
        wiAddition: [],
    },
    caption: {
        refine_mode: false,
    },
    expressions: {
        /** @type {number} see `EXPRESSION_API` */
        api: undefined,
        /** @type {string[]} */
        custom: [],
        showDefault: false,
        translate: false,
        /** @type {string} */
        fallback_expression: undefined,
        /** @type {string} */
        llmPrompt: undefined,
        allowMultiple: true,
        rerollIfSame: false,
        promptType: 'raw',
    },
    connectionManager: {
        selectedProfile: '',
        selectedItem: null,
        /** @type {import('./extensions/connection-manager/index.js').ConnectionProfile[]} */
        profiles: [],
        /** @type {import('./extensions/connection-manager/index.js').LlmModelTarget[]} */
        modelTargets: [],
    },
    dice: {},
    /** @type {import('./char-data.js').RegexScriptData[]} */
    regex: [],
    /** @type {import('./extensions/regex/index.js').RegexPreset[]} */
    regex_presets: [],
    /** @type {string[]} */
    character_allowed_regex: [],
    /** @type {Record<string, string[]>} */
    preset_allowed_regex: {},
    tts: {},
    sd: {
        prompts: {},
        character_prompts: {},
        character_negative_prompts: {},
    },
    chromadb: {},
    translate: {},
    objective: {},
    quickReply: {},
    randomizer: {
        controls: [],
        fluctuation: 0.1,
        enabled: false,
    },
    speech_recognition: {},
    rvc: {},
    hypebot: {},
    vectors: {},
    variables: {
        global: {},
    },
    /**
     * @type {import('./chats.js').FileAttachment[]}
     */
    attachments: [],
    /**
     * @type {Record<string, import('./chats.js').FileAttachment[]>}
     */
    character_attachments: {},
    /**
     * @type {string[]}
     */
    disabled_attachments: [],
    gallery: {
        /** @type {{[characterKey: string]: string}} */
        folders: {},
        /** @type {string} */
        sort: 'dateAsc',
    },
    code_render: {
        enabled: true,
        replace_last_message_by_default: false,
    },
};

export function showHideExtensionsMenu() {
    // Get the number of menu items that are not hidden
    const hasMenuItems = $('#extensionsMenu').children().filter((_, child) => $(child).css('display') !== 'none').length > 0;

    // We have menu items, so we can stop checking
    if (hasMenuItems) {
        clearInterval(menuInterval);
    }

    // Show or hide the menu button
    $('#extensionsMenuButton').toggle(hasMenuItems);
}

// Periodically check for new extensions
const menuInterval = setInterval(showHideExtensionsMenu, 1000);

/**
 * Gets the type of an extension based on its name.
 * @param {string} name Extension name
 * @returns {string} Type of the extension (system, or empty string if not found)
 */
function getExtensionType(name) {
    return Object.hasOwn(extensionTypes, name) ? extensionTypes[name] : '';
}

function isSystemExtension(name) {
    return getExtensionType(name) === 'system';
}

/**
 * Performs a fetch of the Extras API.
 * @param {string|URL} endpoint Extras API endpoint
 * @param {RequestInit} args Request arguments
 * @returns {Promise<Response>} Response from the fetch
 */
export async function doExtrasFetch(endpoint, args = {}) {
    if (!args) {
        args = {};
    }

    if (!args.method) {
        Object.assign(args, { method: 'GET' });
    }

    if (!args.headers) {
        args.headers = {};
    }

    if (extension_settings.apiKey) {
        Object.assign(args.headers, {
            'Authorization': `Bearer ${extension_settings.apiKey}`,
        });
    }

    return await fetch(endpoint, args);
}

/**
 * Discovers extensions from the API.
 * @returns {Promise<{name: string, type: string}[]>}
 */
async function discoverExtensions() {
    const response = await fetch('/api/extensions/discover');
    if (!response.ok) {
        const message = await response.text();
        throw new Error(message || `Extension discovery failed: HTTP ${response.status}`);
    }

    return response.json();
}

export function isOfflineExtensionsDiscoveryReady() {
    return offlineExtensionsDiscoveryCompleted;
}

export function startOfflineExtensionsDiscovery({ forceRefresh = false } = {}) {
    if (forceRefresh) {
        offlineExtensionsDiscoveryPromise = null;
        offlineExtensionsDiscoveryCompleted = false;
        offlineExtensionsDiscoveryGeneration += 1;
    }

    if (offlineExtensionsDiscoveryPromise) {
        return offlineExtensionsDiscoveryPromise;
    }

    const generation = offlineExtensionsDiscoveryGeneration;
    offlineExtensionsDiscoveryPromise = (async () => {
        const extensions = await discoverExtensions();
        const nextManifests = await getManifests(extensions.map(x => x.name));
        if (generation !== offlineExtensionsDiscoveryGeneration) {
            return offlineExtensionsDiscoveryPromise ?? [];
        }

        const availableExtensions = extensions.filter(x => Object.hasOwn(nextManifests, x.name));
        extensionNames = availableExtensions.map(x => x.name);
        extensionTypes = Object.fromEntries(availableExtensions.map(x => [x.name, x.type]));
        manifests = nextManifests;
        offlineExtensionsDiscoveryCompleted = true;
        return availableExtensions;
    })();

    return offlineExtensionsDiscoveryPromise;
}

async function prepareOfflineExtensionsActivation({
    forceRefresh = false,
} = {}) {
    if (forceRefresh) {
        offlineExtensionsPreparationPromise = null;
    }

    if (offlineExtensionsPreparationPromise) {
        return offlineExtensionsPreparationPromise;
    }

    offlineExtensionsPreparationPromise = (async () => {
        const uiReady = ensureExtensionsUiReady();

        extensionLoadErrors.clear();
        await eventSource.emit(event_types.EXTENSIONS_FIRST_LOAD);
        await startOfflineExtensionsDiscovery({ forceRefresh });

        await uiReady;
    })();

    return offlineExtensionsPreparationPromise;
}

function onDisableExtensionClick() {
    const name = $(this).data('name');
    disableExtension(name, false);
}

function onEnableExtensionClick() {
    const name = $(this).data('name');
    enableExtension(name, false);
}

/**
 * Calls a manifest hook for an extension.
 * Hooks are optional function names exported from the extension's JS entry point module.
 * The hook function can optionally return a Promise that will be awaited up to a diagnostic timeout.
 * @param {string} name Extension name
 * @param {'enable' | 'disable' | 'activate'} hookName The hook to call
 * @returns {Promise<void>}
 */
async function callExtensionHook(name, hookName) {
    const manifest = manifests[name];

    if (!manifest) {
        console.debug(`callExtensionHook: Extension "${name}" has no manifest, skipping hook "${hookName}"`);
        return;
    }

    if (!manifest.hooks || typeof manifest.hooks !== 'object') {
        return;
    }

    if (!Object.hasOwn(manifest.hooks, hookName)) {
        return;
    }

    const hookFunctionName = manifest.hooks[hookName];

    if (typeof hookFunctionName !== 'string' || !hookFunctionName) {
        throw new Error(`Extension "${name}" hook "${hookName}" is not a valid string`);
    }

    if (!manifest.js) {
        throw new Error(`Extension "${name}" has hook "${hookName}" but no JS entry point defined in manifest`);
    }

    const url = getExtensionResourceUrl(name, manifest.js);
    console.debug(`callExtensionHook: Calling hook "${hookName}" (function "${hookFunctionName}") for extension "${name}"`);

    const module = await import(url);

    if (typeof module[hookFunctionName] !== 'function') {
        throw new Error(`Extension "${name}" hook "${hookName}" references "${hookFunctionName}" which is not an exported function`);
    }

    const hookCallResult = module[hookFunctionName]();

    const HOOK_TIMEOUT = 5000;
    const HOOK_RESULT = {
        OK: 'ok',
        TIMEOUT: 'timeout',
    };

    const result = await Promise.race([
        (hookCallResult instanceof Promise ? hookCallResult : Promise.resolve(hookCallResult)).then(() => HOOK_RESULT.OK),
        delay(HOOK_TIMEOUT).then(() => HOOK_RESULT.TIMEOUT),
    ]);

    if (result === HOOK_RESULT.TIMEOUT) {
        console.warn(`callExtensionHook: Hook "${hookName}" for extension "${name}" timed out after ${HOOK_TIMEOUT}ms; continuing without waiting for completion`);
        return;
    }

    console.debug(`callExtensionHook: Hook "${hookName}" completed for extension "${name}"`);
}

/**
 * Enables an extension by name.
 * @param {string} name Extension name
 * @param {boolean} [reload=true] If true, reload the page after enabling the extension
 */
export async function enableExtension(name, reload = true) {
    await callExtensionHook(name, 'enable');
    extension_settings.disabledExtensions = extension_settings.disabledExtensions.filter(x => x !== name);
    stateChanged = true;
    await saveSettings();
    if (reload) {
        location.reload();
    } else {
        requiresReload = true;
    }
}

/**
 * Disables an extension by name.
 * @param {string} name Extension name
 * @param {boolean} [reload=true] If true, reload the page after disabling the extension
 */
export async function disableExtension(name, reload = true) {
    await callExtensionHook(name, 'disable');
    extension_settings.disabledExtensions.push(name);
    stateChanged = true;
    await saveSettings();
    if (reload) {
        location.reload();
    } else {
        requiresReload = true;
    }
}

/**
 * Finds an extension by name.
 *
 * @param {string} name - The name of the extension to find
 * @returns {{name: string, enabled: boolean}|null} Object with name and enabled properties, or null if not found
 */
export function findExtension(name) {
    const internalExtensionName = extensionNames.find(extName => equalsIgnoreCaseAndAccents(extName, name));
    if (!internalExtensionName) return null;
    const isEnabled = !extension_settings.disabledExtensions.includes(internalExtensionName);
    return { name: internalExtensionName, enabled: isEnabled };
}

/**
 * Returns a deep clone of the manifest for the given extension name.
 * Returns null if the extension is not found.
 * @param {string} name - Extension name
 * @returns {object|null} Cloned manifest object, or null if not found
 */
export function getExtensionManifest(name) {
    const found = extensionNames.find(extName => equalsIgnoreCaseAndAccents(extName, name));
    const manifest = found ? manifests[found] : null;
    return manifest ? structuredClone(manifest) : null;
}

/**
 * Loads manifest.json files for extensions.
 * @param {string[]} names Array of extension names
 * @returns {Promise<Record<string, object>>} Object with extension names as keys and their manifests as values
 */
async function getManifests(names) {
    const obj = {};
    await Promise.all(names.map(async name => {
        try {
            const response = await fetch(getExtensionResourceUrl(name, 'manifest.json'));
            if (!response.ok) {
                throw new Error(`HTTP ${response.status}: ${response.statusText}`);
            }

            const manifest = await response.json();
            if (!manifest || typeof manifest !== 'object' || Array.isArray(manifest)) {
                throw new Error('manifest.json must contain a JSON object');
            }

            obj[name] = manifest;
        } catch (err) {
            console.warn('Could not load manifest.json for ' + name, err);
        }
    }));

    return obj;
}

/**
 * Tries to activate all available extensions that are not already active.
 * @returns {Promise<void>}
 */
async function activateExtensions({ parallelism = 1, includeExtension = () => true, resetErrors = true, throwOnError = false } = {}) {
    if (resetErrors) {
        extensionLoadErrors.clear();
    }

    const clientVersion = CLIENT_VERSION.split(':')[1];
    const discoveredExtensionNames = Object.keys(manifests);
    const extensions = Object.entries(manifests)
        .filter(([name, manifest]) => includeExtension(name, manifest))
        .sort((a, b) => sortManifestsByOrder(a[1], b[1]));

    const shouldActivateExtension = ({ name, manifest }) => {
        if (activeExtensions.has(name)) {
            return { activate: false, reason: 'already-active' };
        }

        const isDisabled = extension_settings.disabledExtensions.includes(name);
        if (isDisabled) {
            return { activate: false, reason: 'disabled' };
        }

        const extrasRequirements = manifest.requires;
        const extensionDependencies = manifest.dependencies;
        const minClientVersion = manifest.minimum_client_version;

        // Client version requirement: pass if 'minimum_client_version' is undefined or null.
        let meetsClientMinimumVersion = true;
        if (minClientVersion !== undefined) {
            meetsClientMinimumVersion = versionCompare(clientVersion, minClientVersion);
        }

        // Module requirements: pass if 'requires' is undefined, null, or not an array; check subset if it's an array
        let meetsModuleRequirements = true;
        let missingModules = [];
        if (extrasRequirements !== undefined) {
            if (Array.isArray(extrasRequirements)) {
                meetsModuleRequirements = isSubsetOf(modules, extrasRequirements);
                missingModules = extrasRequirements.filter(req => !modules.includes(req));
            } else {
                console.warn(`Extension ${name}: manifest.json 'requires' field is not an array. Loading allowed, but any intended requirements were not verified to exist.`);
            }
        }

        // Extension dependencies: pass if 'dependencies' is undefined or not an array; check subset and disabled status if it's an array
        let meetsExtensionDeps = true;
        let missingDependencies = [];
        let disabledDependencies = [];
        if (extensionDependencies !== undefined) {
            if (Array.isArray(extensionDependencies)) {
                // Check if all dependencies exist
                meetsExtensionDeps = isSubsetOf(discoveredExtensionNames, extensionDependencies);
                missingDependencies = extensionDependencies.filter(dep => !discoveredExtensionNames.includes(dep));
                // Check for disabled dependencies
                if (meetsExtensionDeps) {
                    disabledDependencies = extensionDependencies.filter(dep => extension_settings.disabledExtensions.includes(dep));
                    if (disabledDependencies.length > 0) {
                        // Fail if any dependencies are disabled
                        meetsExtensionDeps = false;
                    }
                }
            } else {
                console.warn(`Extension ${name}: manifest.json 'dependencies' field is not an array. Loading allowed, but any intended requirements were not verified to exist.`);
            }
        }

        if (!meetsModuleRequirements) {
            return { activate: false, reason: 'missing-modules', missingModules };
        }

        if (!meetsExtensionDeps) {
            return { activate: false, reason: 'missing-deps', missingDependencies, disabledDependencies };
        }

        if (!meetsClientMinimumVersion) {
            return { activate: false, reason: 'min-client-version', minClientVersion };
        }

        return { activate: true };
    };

    const activateSingleExtension = async ({ name, manifest }) => {
        const perf = globalThis.__TAURITAVERN_PERF__;
        const trackPerf = Boolean(perf?.enabled && typeof perf.recordExtensionActivation === 'function');
        const startedAt = trackPerf ? performance.now() : 0;
        let error = null;
        let skipped = false;
        const displayName = manifest.display_name || name;

        try {
            const decision = shouldActivateExtension({ name, manifest });
            if (!decision.activate) {
                skipped = decision.reason === 'already-active' || decision.reason === 'disabled';
                error = decision.reason;
                if (decision.reason === 'missing-modules') {
                    console.warn(t`Extension "${name}" did not load. Missing required Extras module(s): "${decision.missingModules.join(', ')}"`);
                    extensionLoadErrors.add(t`Extension "${displayName}" did not load. Missing required Extras module(s): "${decision.missingModules.join(', ')}"`);
                } else if (decision.reason === 'missing-deps') {
                    if (decision.disabledDependencies.length > 0) {
                        console.warn(t`Extension "${name}" did not load. Required extensions exist but are disabled: "${decision.disabledDependencies.join(', ')}". Enable them first, then reload.`);
                        extensionLoadErrors.add(t`Extension "${displayName}" did not load. Required extensions exist but are disabled: "${decision.disabledDependencies.join(', ')}". Enable them first, then reload.`);
                    } else {
                        console.warn(t`Extension "${name}" did not load. Missing required extensions: "${decision.missingDependencies.join(', ')}"`);
                        extensionLoadErrors.add(t`Extension "${displayName}" did not load. Missing required extensions: "${decision.missingDependencies.join(', ')}"`);
                    }
                } else if (decision.reason === 'min-client-version') {
                    console.warn(t`Extension "${name}" did not load. Requires ST client version ${decision.minClientVersion}, but current version is ${clientVersion}.`);
                    extensionLoadErrors.add(t`Extension "${displayName}" did not load. Requires ST client version ${decision.minClientVersion}, but current version is ${clientVersion}.`);
                }

                return;
            }

            console.debug('Activating extension', name);
            await addExtensionLocale(name, manifest);
            await Promise.all([addExtensionScript(name, manifest), addExtensionStyle(name, manifest)]);
            await callExtensionHook(name, 'activate');
            activeExtensions.add(name);
        } catch (err) {
            if (trackPerf && perf.enabled) {
                error = String(err);
            }
            console.log('Could not activate extension', name, err);
            extensionLoadErrors.add(t`Extension "${displayName}" failed to load: ${err}`);
            if (throwOnError) {
                throw err;
            }
        } finally {
            if (trackPerf && perf.enabled && !skipped) {
                perf.recordExtensionActivation({
                    name, durationMs: performance.now() - startedAt,
                    thirdParty: false, ok: error === null, error,
                });
            }
        }
    };

    let currentGroup = [];
    let currentOrder = null;

    const flushGroup = async () => {
        if (currentGroup.length === 0) {
            return;
        }

        for (let i = 0; i < currentGroup.length; i += parallelism) {
            const chunk = currentGroup.slice(i, i + parallelism);
            await Promise.all(chunk.map((entry) => activateSingleExtension(entry)));

            await delay(0);
        }

        currentGroup = [];
    };

    for (const [name, manifest] of extensions) {
        const order = getManifestLoadingOrder(manifest);
        if (currentOrder === null) {
            currentOrder = order;
        }

        if (order !== currentOrder) {
            await flushGroup();
            currentOrder = order;
        }

        currentGroup.push({ name, manifest });
    }

    await flushGroup();
    $('#extensions_details').toggleClass('warning', extensionLoadErrors.size > 0);
}

async function connectClickHandler() {
    const baseUrl = String($('#extensions_url').val());
    extension_settings.apiUrl = baseUrl;
    const testApiKey = $('#extensions_api_key').val();
    extension_settings.apiKey = String(testApiKey);
    saveSettingsDebounced();
    await connectToApi(baseUrl);
}

function autoConnectInputHandler() {
    const value = $(this).prop('checked');
    extension_settings.autoConnect = !!value;

    if (value && !connectedToApi) {
        $('#extensions_connect').trigger('click');
    }

    saveSettingsDebounced();
}

async function addExtensionsButtonAndMenu() {
    const buttonHTML = await renderTemplateAsync('wandButton');
    const extensionsMenuHTML = await renderTemplateAsync('wandMenu');

    $(document.body).append(extensionsMenuHTML);
    $('#leftSendForm').append(buttonHTML);

    const button = $('#extensionsMenuButton');
    const dropdown = $('#extensionsMenu');

    let popper = Popper.createPopper(button.get(0), dropdown.get(0), {
        placement: 'top-start',
    });

    initPopupMenu(button[0], dropdown[0], {
        onOpen: () => { popper.update(); },
        closesOnClick: target => !target.closest('#sd_gen, #roll_dice'),
    });
}

let extensionsUiReadyPromise = null;

function syncExtensionSettingsUi() {
    $('#extensions_url').val(extension_settings.apiUrl);
    $('#extensions_api_key').val(extension_settings.apiKey);
    $('#extensions_autoconnect').prop('checked', extension_settings.autoConnect);
}

export async function ensureExtensionsUiReady() {
    if (extensionsUiReadyPromise) {
        return extensionsUiReadyPromise;
    }

    extensionsUiReadyPromise = (async () => {
        await addExtensionsButtonAndMenu();
        $('#extensionsMenuButton').css('display', 'flex');

        syncExtensionSettingsUi();

        $('#extensions_connect').on('click', connectClickHandler);
        $('#extensions_autoconnect').on('input', autoConnectInputHandler);
        $('#extensions_details').on('click', showExtensionsDetails);
        $(document).on('click', '.extensions_info .extension_block .toggle_disable', onDisableExtensionClick);
        $(document).on('click', '.extensions_info .extension_block .toggle_enable', onEnableExtensionClick);
    })();

    return extensionsUiReadyPromise;
}

/**
 * Connects to the Extras API.
 * @param {string} baseUrl Extras API base URL
 * @returns {Promise<void>}
 */
async function connectToApi(baseUrl, { parallelism = 1, includeExtension = () => true, resetErrors = true } = {}) {
    if (!baseUrl) {
        return;
    }

    const url = new URL(baseUrl);
    url.pathname = '/api/modules';

    try {
        const getExtensionsResult = await doExtrasFetch(url);

        if (getExtensionsResult.ok) {
            const data = await getExtensionsResult.json();
            modules = data.modules;
            await activateExtensions({ parallelism, includeExtension, resetErrors });
            await eventSource.emit(event_types.EXTRAS_CONNECTED, modules);
        }

        updateStatus(getExtensionsResult.ok);
    } catch {
        updateStatus(false);
    }
}

/**
 * Updates the status of Extras API connection.
 * @param {boolean} success Whether the connection was successful
 */
function updateStatus(success) {
    connectedToApi = success;
    const _text = success ? t`Connected to API` : t`Could not connect to API`;
    const _class = success ? 'success' : 'failure';
    $('#extensions_status').text(_text);
    $('#extensions_status').attr('class', _class);
}

/**
 * Adds a localization data for an extension.
 * @param {string} name Extension name
 * @param {object} manifest Manifest object
 */
function addExtensionLocale(name, manifest) {
    if (!manifest.i18n || typeof manifest.i18n !== 'object') {
        return Promise.resolve();
    }

    const currentLocale = getCurrentLocale();
    const localeFile = manifest.i18n[currentLocale] || manifest.i18n.default;
    if (!localeFile) {
        return Promise.resolve();
    }

    return fetch(getExtensionResourceUrl(name, localeFile))
        .then(async response => {
            if (!response.ok) {
                throw new Error(`HTTP ${response.status}: ${response.statusText}`);
            }

            const data = await response.json();

            if (data && typeof data === 'object') {
                addLocaleData(currentLocale, data);
            }
        })
        .catch(err => {
            console.log('Could not load extension locale data for ' + name, err);
        });
}

/**
 * Generates an element for displaying an extension in the UI.
 *
 * @param {string} name - The name of the extension.
 * @param {object} manifest - The manifest of the extension.
 * @param {boolean} isActive - Whether the extension is active or not.
 * @param {boolean} isDisabled - Whether the extension is disabled or not.
 * @param {string} checkboxClass - The class for the checkbox HTML element.
 * @return {HTMLElement} - The element that represents the extension.
 */
function generateExtensionElement(name, manifest, isActive, isDisabled, checkboxClass) {
    function getExtensionIcon() {
        const type = getExtensionType(name);
        const icon = document.createElement('i');
        icon.classList.add('fa-sm', 'fa-fw', 'fa-solid');
        switch (type) {
            case 'system':
                icon.classList.add('fa-cog');
                icon.title = t`This is a built-in extension. It cannot be deleted and updates with the app.`;
                break;
            default:
                icon.classList.add('fa-question');
                icon.title = t`Unknown extension type.`;
                break;
        }
        return icon;
    }

    const displayName = manifest.display_name;
    const displayVersion = manifest.version || '';

    // Root block
    const block = document.createElement('div');
    block.classList.add('extension_block');
    block.dataset.name = name;

    // Toggle
    const toggleDiv = document.createElement('div');
    toggleDiv.classList.add('extension_toggle');
    const toggle = document.createElement('input');
    toggle.type = 'checkbox';
    toggle.dataset.name = name;
    if (isActive || isDisabled) {
        toggle.title = t`Click to toggle`;
        toggle.classList.add(isActive ? 'toggle_disable' : 'toggle_enable');
        if (checkboxClass) toggle.classList.add(checkboxClass);
        toggle.checked = isActive;
    } else {
        toggle.title = t`Cannot enable extension`;
        toggle.classList.add('extension_missing');
        if (checkboxClass) toggle.classList.add(checkboxClass);
        toggle.disabled = true;
    }
    toggleDiv.appendChild(toggle);
    block.appendChild(toggleDiv);

    // Icon
    const iconDiv = document.createElement('div');
    iconDiv.classList.add('extension_icon');
    iconDiv.appendChild(getExtensionIcon());
    block.appendChild(iconDiv);

    // Text block
    const textBlock = document.createElement('div');
    textBlock.classList.add('flexGrow', 'extension_text_block');

    const statusSpan = document.createElement('span');
    statusSpan.className = isActive ? 'extension_enabled' : isDisabled ? 'extension_disabled' : 'extension_missing';

    const nameSpan = document.createElement('span');
    nameSpan.classList.add('extension_name');
    nameSpan.textContent = displayName;

    const versionSpan = document.createElement('span');
    versionSpan.classList.add('extension_version');
    versionSpan.textContent = displayVersion;

    statusSpan.append(nameSpan, versionSpan);

    if (isActive && Array.isArray(manifest.optional)) {
        const optional = new Set(manifest.optional);
        modules.forEach(x => optional.delete(x));
        if (optional.size > 0) {
            const modulesDiv = document.createElement('div');
            modulesDiv.classList.add('extension_modules');
            const optionalSpan = document.createElement('span');
            optionalSpan.classList.add('optional');
            optionalSpan.textContent = [...optional].join(', ');
            modulesDiv.append(t`Optional modules:`, ' ', optionalSpan);
            statusSpan.appendChild(modulesDiv);
        }
    } else if (!isDisabled) {
        // Neither active nor disabled
        const requirements = new Set(manifest.requires);
        modules.forEach(x => requirements.delete(x));
        if (requirements.size > 0) {
            const modulesDiv = document.createElement('div');
            modulesDiv.classList.add('extension_modules');
            const failureSpan = document.createElement('span');
            failureSpan.classList.add('failure');
            failureSpan.textContent = [...requirements].join(', ');
            modulesDiv.append(t`Missing modules:`, ' ', failureSpan);
            statusSpan.appendChild(modulesDiv);
        }
    }

    textBlock.appendChild(statusSpan);
    block.appendChild(textBlock);

    return block;
}

/**
 * Gets extension data and generates the corresponding element for displaying the extension.
 *
 * @param {Array} extension - An array where the first element is the extension name and the second element is the extension manifest.
 * @return {HTMLElement} - The extension's HTML element.
 */
function getExtensionData(extension) {
    const name = extension[0];
    const manifest = extension[1];
    const isActive = activeExtensions.has(name);
    const isDisabled = extension_settings.disabledExtensions.includes(name);

    const checkboxClass = isDisabled ? 'checkbox_disabled' : '';
    return generateExtensionElement(name, manifest, isActive, isDisabled, checkboxClass);
}


/**
 * Gets the module information to be displayed.
 *
 * @return {HTMLElement} - The element containing the module information.
 */
function getModuleInformation() {
    const container = document.createElement('div');

    const heading = document.createElement('h3');
    heading.textContent = t`Modules provided by your Extras API:`;
    container.appendChild(heading);

    const moduleInfo = document.createElement('p');
    if (modules.length) {
        moduleInfo.textContent = modules.join(', ');
    } else {
        moduleInfo.classList.add('failure');
        moduleInfo.textContent = t`Not connected to the API!`;
    }
    container.appendChild(moduleInfo);

    return container;
}

/**
 * Generates HTMLElement for the extension load errors.
 * @returns {HTMLElement} - The element containing the extension load errors.
 */
function getExtensionLoadErrors() {
    if (extensionLoadErrors.size === 0) {
        return document.createElement('div');
    }

    const container = document.createElement('div');
    container.classList.add('info-block', 'error');

    for (const error of extensionLoadErrors) {
        const errorElement = document.createElement('div');
        errorElement.textContent = error;
        container.appendChild(errorElement);
    }

    return container;
}

/**
 * Generates the HTML strings for all built-in extensions and displays them in a popup.
 */
async function showExtensionsDetails() {
    let popupPromise;
    try {
        let initialScrollTop = 0;
        const oldPopup = Popup.util.popups.find(popup => popup.content.querySelector('.extensions_info'));
        if (oldPopup) {
            initialScrollTop = oldPopup.content.scrollTop;
            await oldPopup.completeCancelled();
        }
        const errors = getExtensionLoadErrors();

        const defaultContainer = document.createElement('div');
        defaultContainer.classList.add('marginBot10');
        const defaultHeading = document.createElement('h3');
        defaultHeading.textContent = t`Built-in Extensions:`;
        defaultContainer.appendChild(defaultHeading);

        const sortOrderKey = 'extensions_sortByName';
        const sortByName = accountStorage.getItem(sortOrderKey) === 'true';
        const sortFn = sortByName ? sortManifestsByName : sortManifestsByOrder;
        const extensionElements = Object.entries(manifests).sort((a, b) => sortFn(a[1], b[1])).map(getExtensionData);

        extensionElements.forEach(extensionElement => {
            defaultContainer.appendChild(extensionElement);
        });

        const extensionsMenu = $('<div></div>')
            .addClass('extensions_info')
            .append(errors)
            .append(defaultContainer)
            .append(getModuleInformation());

        {
            const toolbar = document.createElement('div');
            toolbar.classList.add('extensions_toolbar');

            const flexExpander = document.createElement('div');
            flexExpander.classList.add('expander');

            const sortOrderButton = document.createElement('button');
            sortOrderButton.classList.add('menu_button', 'menu_button_icon');
            sortOrderButton.textContent = sortByName ? t`Sort: Display Name` : t`Sort: Loading Order`;
            sortOrderButton.addEventListener('click', async () => {
                accountStorage.setItem(sortOrderKey, sortByName ? 'false' : 'true');
                await showExtensionsDetails();
            });

            toolbar.append(flexExpander, sortOrderButton);
            extensionsMenu.prepend(toolbar);
        }

        let waitingForSave = false;

        const popup = new Popup(extensionsMenu, POPUP_TYPE.TEXT, '', {
            okButton: t`Close`,
            wide: true,
            large: true,
            customButtons: [],
            allowVerticalScrolling: true,
            onClosing: async () => {
                if (waitingForSave) {
                    return false;
                }

                if (stateChanged) {
                    waitingForSave = true;
                    const toast = toastr.info(t`The page will be reloaded shortly...`, t`Extensions state changed`);
                    await saveSettings();
                    toastr.clear(toast);
                    waitingForSave = false;
                    requiresReload = true;
                }

                return true;
            },
        });
        popupPromise = popup.show();
        popup.content.scrollTop = initialScrollTop;
    } catch (error) {
        toastr.error(t`Error loading extensions. See browser console for details.`);
        console.error(error);
    }
    if (popupPromise) {
        await popupPromise;
    }
    if (requiresReload) {
        location.reload();
    }
}

/**
 * Loads extension settings from the app settings.
 * @param {object} settings App Settings
 */
export function applyExtensionSettings(settings) {
    if (settings.extension_settings) {
        Object.assign(extension_settings, settings.extension_settings);
    }

    syncExtensionSettingsUi();
}

export async function activateStartupSystemExtensions({
    parallelism = 1,
    forceRefresh = false,
} = {}) {
    await prepareOfflineExtensionsActivation({
        forceRefresh,
    });

    await activateExtensions({
        parallelism,
        includeExtension: (name) => isSystemExtension(name),
        resetErrors: true,
    });

    if (extension_settings.autoConnect && extension_settings.apiUrl) {
        await connectToApi(extension_settings.apiUrl, {
            parallelism,
            includeExtension: (name) => isSystemExtension(name),
            resetErrors: true,
        });
    }
}

export async function activateOfflineExtensions({ parallelism = 1, forceRefresh = false } = {}) {
    await prepareOfflineExtensionsActivation({
        forceRefresh,
    });

    await activateExtensions({ parallelism, resetErrors: true });
    if (extension_settings.autoConnect && extension_settings.apiUrl) {
        await connectToApi(extension_settings.apiUrl, {
            parallelism,
            resetErrors: true,
        });
    }
}

export async function loadExtensionSettings(settings, options = {}) {
    applyExtensionSettings(settings);
    await activateOfflineExtensions({
        forceRefresh: true,
        parallelism: Number(options?.parallelism) || 1,
    });
}

/**
 * Runs the generate interceptors for all extensions.
 * @param {any[]} chat Chat array
 * @param {number} contextSize Context size
 * @param {string} type Generation type
 * @returns {Promise<boolean>} True if generation should be aborted
 */
export async function runGenerationInterceptors(chat, contextSize, type) {
    let aborted = false;
    let exitImmediately = false;

    const abort = (/** @type {boolean} */ immediately) => {
        aborted = true;
        exitImmediately = immediately;
    };

    for (const manifest of Object.values(manifests).filter(x => x.generate_interceptor).sort((a, b) => sortManifestsByOrder(a, b))) {
        const interceptorKey = manifest.generate_interceptor;
        if (typeof globalThis[interceptorKey] === 'function') {
            try {
                await globalThis[interceptorKey](chat, contextSize, abort, type);
            } catch (e) {
                console.error(`Failed running interceptor for ${manifest.display_name}`, e);
            }
        }

        if (exitImmediately) {
            break;
        }
    }

    return aborted;
}

/**
 * Sentinel value that signals a field should be completely removed (unset)
 * from the character card rather than being set to any value. Pass this as
 * the `value` argument to {@link writeExtensionField} or
 * {@link writeExtensionFieldBulk} to delete the key entirely.
 *
 * Using `null` as a value will set the field to `null` (the key remains).
 * Using this sentinel will delete the key from the character card.
 * @type {string}
 */
export const UNSET_VALUE = '__@@UNSET@@__';

/**
 * Writes a field to the character's data extensions object.
 * @param {number|string} characterId Index in the character array
 * @param {string} key Field name
 * @param {any} value Field value
 * @returns {Promise<void>} When the field is written
 */
export async function writeExtensionField(characterId, key, value) {
    const context = getContext();
    const character = context.characters[characterId];
    if (!character) {
        console.warn('Character not found', characterId);
        return;
    }
    const extensionPath = `data.extensions.${key}`;
    const isUnset = value === UNSET_VALUE;

    if (isUnset) {
        deleteValueByPath(character, extensionPath);
    } else {
        setValueByPath(character, extensionPath, value);
    }

    // Process JSON data
    if (character.json_data) {
        const jsonData = JSON.parse(character.json_data);
        if (isUnset) {
            deleteValueByPath(jsonData, extensionPath);
        } else {
            setValueByPath(jsonData, extensionPath, value);
        }
        character.json_data = JSON.stringify(jsonData);

        // Make sure the data doesn't get lost when saving the current character
        if (Number(characterId) === Number(context.characterId)) {
            $('#character_json_data').val(character.json_data);
        }
    }

    // Save data to the server
    const saveDataRequest = {
        avatar: character.avatar,
        data: {
            extensions: {
                [key]: value,
            },
        },
    };
    const mergeResponse = await fetch('/api/characters/merge-attributes', {
        method: 'POST',
        headers: getRequestHeaders(),
        body: JSON.stringify(saveDataRequest),
    });

    if (!mergeResponse.ok) {
        console.error('Failed to save extension field', mergeResponse.statusText);
    }
}

/**
 * @typedef {object} BulkExtensionFieldResult
 * @property {string[]} updated  Avatar filenames that were successfully updated
 * @property {string[]} skipped  Avatar filenames skipped (filter didn't match or unreadable)
 * @property {string[]} failed   Avatar filenames where the update failed
 */

/**
 * Writes (or deletes) an extension field for multiple characters in a single
 * bulk request. Unlike {@link writeExtensionField}, this sends one API call
 * for all characters, and the server processes them in parallel.
 *
 * When `value` is {@link UNSET_VALUE} the extension key is **deleted** from
 * each matching character card. Passing `null` sets the field to `null`
 * (the key is preserved).
 *
 * @param {string[]|null} avatars Avatar filenames to update. Pass `null` or an
 *   empty array to target **all** characters in the user's character directory.
 * @param {string} key Extension field name (e.g. "greeting_tools")
 * @param {any} value Field value, `null` to set null, or
 *   {@link UNSET_VALUE} to delete the key entirely
 * @param {object} [options={}] Optional settings
 * @param {string} [options.filterPath] Dot-path filter — the server will only
 *   update characters where this path is present and not `undefined`;
 *   `null` still counts as a match. Useful when the frontend has shallow
 *   character data and cannot pre-filter.
 *   Defaults to `data.extensions.<key>` when unsetting, so deletion requests
 *   automatically skip characters where the field is missing/`undefined`.
 * @returns {Promise<BulkExtensionFieldResult>} Summary of the bulk operation
 */
export async function writeExtensionFieldBulk(avatars, key, value, { filterPath } = {}) {
    const context = getContext();
    const extensionPath = `data.extensions.${key}`;
    const isUnset = value === UNSET_VALUE;

    // Build the server request
    const requestBody = {
        avatars: Array.isArray(avatars) && avatars.length > 0 ? avatars : [],
        data: {
            data: {
                extensions: {
                    [key]: value,
                },
            },
        },
    };

    // Default filter: when unsetting, only touch characters that have the field
    const resolvedFilterPath = filterPath ?? (isUnset ? extensionPath : undefined);
    if (resolvedFilterPath) {
        requestBody.filter = { path: resolvedFilterPath };
    }

    const mergeResponse = await fetch('/api/characters/merge-attributes', {
        method: 'POST',
        headers: getRequestHeaders(),
        body: JSON.stringify(requestBody),
    });

    if (!mergeResponse.ok) {
        console.error('Bulk extension field update failed', mergeResponse.statusText);
        return { updated: [], skipped: [], failed: [] };
    }

    /** @type {BulkExtensionFieldResult} */
    const result = await mergeResponse.json();

    // Sync in-memory character objects for successfully updated characters
    const updatedSet = new Set(result.updated);
    for (const character of context.characters) {
        if (!character || !updatedSet.has(character.avatar)) continue;

        if (isUnset) {
            deleteValueByPath(character, extensionPath);
        } else {
            setValueByPath(character, extensionPath, value);
        }

        // Keep json_data in sync
        if (character.json_data) {
            const jsonData = JSON.parse(character.json_data);
            if (isUnset) {
                deleteValueByPath(jsonData, extensionPath);
            } else {
                setValueByPath(jsonData, extensionPath, value);
            }
            character.json_data = JSON.stringify(jsonData);
        }
    }

    // If the currently active character was updated, sync the hidden input
    if (context.characterId !== undefined) {
        const activeChar = context.characters[context.characterId];
        if (activeChar && updatedSet.has(activeChar.avatar) && activeChar.json_data) {
            $('#character_json_data').val(activeChar.json_data);
        }
    }

    return result;
}

export async function initExtensions() {
    eventSource.once(event_types.APP_READY, () => {
        void (async () => {
            await delay(0);
            await ensureExtensionsUiReady();
        })();
    });
}
