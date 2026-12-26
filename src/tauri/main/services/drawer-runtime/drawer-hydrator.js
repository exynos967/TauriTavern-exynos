// @ts-check

import { applyLocaleToContainer } from '../../../../scripts/i18n.js';
import {
    ensureColorPickerLoaded,
    ensureJQueryUiLoaded,
    ensureSelect2Loaded,
} from '../asset-loader/lazy-assets.js';

const PARTIAL_BASE_PATH = '/partials/drawers';
// Bind fetch at module load so static partial asset loads bypass later /api/* fetch stubs in tests or extensions.
const assetFetch = globalThis.fetch.bind(globalThis);

/**
 * Per-drawer heavy third-party UI assets loaded in parallel with the HTML partial.
 * @param {string} panelId
 * @returns {Promise<void>}
 */
async function preloadDrawerAssets(panelId) {
    switch (panelId) {
        case 'WorldInfo':
            await ensureSelect2Loaded();
            return;
        case 'rm_api_block':
            await Promise.all([ensureSelect2Loaded(), ensureJQueryUiLoaded()]);
            return;
        case 'completion_prompt_manager_popup':
            await ensureSelect2Loaded();
            return;
        case 'left-nav-panel':
            await ensureJQueryUiLoaded();
            return;
        case 'user-settings-block':
            await Promise.all([ensureColorPickerLoaded(), ensureJQueryUiLoaded()]);
            return;
        default:
            return;
    }
}

/** @typedef {(panel: HTMLElement) => void} DrawerHydrateListener */

/** @type {Map<string, Set<DrawerHydrateListener>>} */
const hydrateListeners = new Map();

/** @type {Map<string, Promise<HTMLElement>>} */
const inflightHydrations = new Map();

/** @type {Set<string>} */
const hydratedPanels = new Set();

/** @type {Map<string, unknown>} */
const failedHydrations = new Map();

/** @type {Map<string, string>} */
const fetchedHtmlCache = new Map();
/** @type {Map<string, Promise<string | undefined>>} */
const warmingPartials = new Map();

document.addEventListener('tt-drawer-need-hydrate', (event) => {
    const target = event.target;
    if (target instanceof HTMLElement && target.id) {
        void ensureDrawerHydrated(target.id);
    }
});

/**
 * Returns whether a drawer container is already mounted and hydrated.
 * Non-lazy panels present in the DOM are treated as hydrated.
 * @param {string} panelId
 * @returns {boolean}
 */
export function isDrawerHydrated(panelId) {
    if (failedHydrations.has(panelId)) {
        return false;
    }
    if (hydratedPanels.has(panelId)) {
        return true;
    }

    const panel = document.getElementById(panelId);
    return panel instanceof HTMLElement && !panel.hasAttribute('data-tt-lazy-drawer');
}

/**
 * Registers a callback to run once a drawer panel has its DOM mounted.
 * Runs synchronously and immediately if the panel is already hydrated.
 * @param {string} panelId
 * @param {DrawerHydrateListener} listener
 * @returns {() => void}
 */
export function onDrawerHydrated(panelId, listener) {
    if (isDrawerHydrated(panelId)) {
        const panel = document.getElementById(panelId);
        if (panel instanceof HTMLElement) {
            listener(panel);
        }
        return () => {};
    }

    let listeners = hydrateListeners.get(panelId);
    if (!listeners) {
        listeners = new Set();
        hydrateListeners.set(panelId, listeners);
    }
    listeners.add(listener);

    return () => {
        listeners.delete(listener);
    };
}

/**
 * Fetches and caches the raw HTML partial for a lazy drawer.
 * @param {string} partialName
 * @returns {Promise<string>}
 */
async function loadDrawerPartialHtml(partialName) {
    const url = `${PARTIAL_BASE_PATH}/${encodeURIComponent(partialName)}.html`;
    const response = await assetFetch(url);
    if (!response.ok) {
        throw new Error(`DrawerHydrator: failed to load ${url} (${response.status})`);
    }

    const html = await response.text();
    fetchedHtmlCache.set(partialName, html);
    return html;
}

/** Fetch static markup only. Hydration still owns imports, localization, events and retries. */
export function prefetchDrawerPartials() {
    for (const panel of document.querySelectorAll('[data-tt-lazy-drawer]')) {
        if (!(panel instanceof HTMLElement) || !panel.id || isDrawerHydrated(panel.id) || inflightHydrations.has(panel.id)) continue;
        const name = panel.dataset.ttLazyDrawer?.trim();
        if (!name || fetchedHtmlCache.has(name) || warmingPartials.has(name)) continue;
        const pending = loadDrawerPartialHtml(name).catch(() => undefined).finally(() => warmingPartials.delete(name));
        warmingPartials.set(name, pending);
    }
}

/** @param {string} name */
async function fetchDrawerPartialHtml(name) {
    return fetchedHtmlCache.get(name) ?? await warmingPartials.get(name) ?? loadDrawerPartialHtml(name);
}

/**
 * Mounts and hydrates a lazy drawer panel on demand. Safe to call concurrently;
 * repeated calls after hydration resolve immediately with the mounted element.
 * @param {string} panelId
 * @returns {Promise<HTMLElement>}
 */
export function ensureDrawerHydrated(panelId) {
    if (failedHydrations.has(panelId)) {
        return Promise.reject(failedHydrations.get(panelId));
    }

    const existingPanel = document.getElementById(panelId);
    if (!(existingPanel instanceof HTMLElement)) {
        return Promise.reject(new Error(`DrawerHydrator: container #${panelId} not found`));
    }

    if (isDrawerHydrated(panelId)) {
        return Promise.resolve(existingPanel);
    }

    const inflight = inflightHydrations.get(panelId);
    if (inflight) {
        return inflight;
    }

    const partialName = existingPanel.dataset.ttLazyDrawer?.trim();
    if (!partialName) {
        hydratedPanels.add(panelId);
        return Promise.resolve(existingPanel);
    }

    const promise = (async () => {
        const [html, , apiFormsMod] = await Promise.all([
            fetchDrawerPartialHtml(partialName),
            preloadDrawerAssets(panelId),
            panelId === 'rm_api_block'
                ? import('../../../../scripts/api-forms-renderer.js')
                : Promise.resolve(null),
        ]);

        // Re-check element presence in case document changed during fetch.
        const panel = document.getElementById(panelId);
        if (!(panel instanceof HTMLElement)) {
            throw new Error(`DrawerHydrator: container #${panelId} disappeared during hydration`);
        }

        const template = document.createElement('template');
        template.innerHTML = html;
        const fragment = document.importNode(template.content, true);
        apiFormsMod?.renderApiFormsInFragment(fragment);
        applyLocaleToContainer(fragment);

        // Walk bottom-up so nested `preserve` placeholders transplant into `fragment`
        // before their preserved ancestor adopts the remaining partial children.
        for (const placeholder of Array.from(panel.querySelectorAll('[data-tt-lazy-placeholder]')).reverse()) {
            if (
                placeholder instanceof HTMLElement
                && placeholder.dataset.ttLazyPlaceholder === 'preserve'
                && placeholder.id
            ) {
                const replacement = fragment.getElementById(placeholder.id);
                if (replacement && replacement.tagName === placeholder.tagName) {
                    placeholder.removeAttribute('data-tt-lazy-placeholder');
                    placeholder.removeAttribute('hidden');
                    for (const attr of Array.from(replacement.attributes)) {
                        placeholder.setAttribute(attr.name, attr.value);
                    }
                    // Append rather than replaceChildren so nodes inserted before hydration stay intact.
                    placeholder.append(...Array.from(replacement.childNodes));
                    replacement.replaceWith(placeholder);
                    continue;
                }
            }
            placeholder.remove();
        }

        panel.append(fragment);
        delete panel.dataset.ttLazyDrawer;
        hydratedPanels.add(panelId);

        const listeners = hydrateListeners.get(panelId);
        /** @type {unknown[]} */
        const listenerErrors = [];
        if (listeners) {
            hydrateListeners.delete(panelId);
            for (const listener of listeners) {
                try {
                    listener(panel);
                } catch (error) {
                    listenerErrors.push(error);
                }
            }
        }

        panel.dispatchEvent(new CustomEvent('tt-drawer-hydrated', {
            bubbles: true,
            detail: { panelId },
        }));

        if (listenerErrors.length > 0) {
            const failure = listenerErrors.length === 1
                ? listenerErrors[0]
                : new AggregateError(listenerErrors, `DrawerHydrator: ${listenerErrors.length} hydration listeners failed for #${panelId}`);
            hydratedPanels.delete(panelId);
            failedHydrations.set(panelId, failure);
            throw failure;
        }

        return panel;
    })().finally(() => {
        inflightHydrations.delete(panelId);
    });

    inflightHydrations.set(panelId, promise);
    return promise;
}

/**
 * Hydrates every remaining lazy drawer container in the document.
 * @returns {Promise<void>}
 */
export async function ensureAllDrawersHydrated() {
    const panelIds = new Set(
        Array.from(document.querySelectorAll('[data-tt-lazy-drawer]'))
            .filter((el) => el instanceof HTMLElement && Boolean(el.id))
            .map((el) => el.id),
    );
    for (const failedId of failedHydrations.keys()) {
        panelIds.add(failedId);
    }
    await Promise.all(Array.from(panelIds, (panelId) => ensureDrawerHydrated(panelId)));
}
