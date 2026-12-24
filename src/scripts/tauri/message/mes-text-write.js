// @ts-check

import { syncElementAttributes } from './mes-text-content.js';
import {
    dedupeMessageStylesInContent,
    dedupeStylesWithinContent,
    releaseMessageStyles,
    syncConnectedMessageStyles,
} from './style-dedup.js';
import { getInstalledChatSurfaceController } from '../../../tauri/main/services/chat-surface/runtime.js';
import { morphdom } from '../../../lib.js';
import { segmentExistingTextInElement } from '../../util/stream-fadein.js';

/** @param {HTMLElement} messageElement @param {{ content: HTMLElement; commit: () => unknown }} transaction @param {boolean} transient */
function commitTransaction(messageElement, transaction, transient) {
    const controller = getInstalledChatSurfaceController();
    if (messageElement.isConnected && controller?.ownsMessageElement(messageElement)) {
        return controller.updateContent(messageElement, transaction, { transient });
    }
    return transaction.commit();
}

/**
 * Replaces `.mes_text` HTML through the ChatSurface parse-once content transaction.
 *
 * @param {HTMLElement} messageElement `.mes` element.
 * @param {string} html New HTML for `.mes_text`.
 */
export function replaceMesTextHtmlWithRuntimePolicy(messageElement, html) {
    if (messageElement instanceof HTMLElement && !messageElement.isConnected) {
        const mesText = messageElement.querySelector('.mes_text');
        if (!(mesText instanceof HTMLElement)) {
            throw new Error('replaceMesTextHtmlWithRuntimePolicy: .mes_text not found');
        }
        const htmlText = String(html ?? '');
        releaseMessageStyles(mesText);
        mesText.innerHTML = htmlText;
        if (htmlText.length > 0 && /<style\b/i.test(htmlText)) {
            dedupeStylesWithinContent(mesText);
        }
        return mesText;
    }
    const transaction = prepareMesTextHtmlWithRuntimePolicy(messageElement, html);
    return commitTransaction(messageElement, transaction, false);
}

/**
 * Commits a transient content version after releasing the previous content
 * lease, but deliberately defers decorators and runtimes until final content.
 *
 * @param {HTMLElement} messageElement
 * @param {string} html
 * @param {{ fadeIn?: boolean }} [options]
 */
export function replaceTransientMesTextHtmlWithRuntimePolicy(messageElement, html, { fadeIn = false } = {}) {
    const transaction = prepareMesTextHtmlWithRuntimePolicy(messageElement, html);
    if (!fadeIn) {
        return commitTransaction(messageElement, transaction, true);
    }

    const mesText = messageElement.querySelector('.mes_text');
    if (!(mesText instanceof HTMLElement)) {
        throw new Error('replaceTransientMesTextHtmlWithRuntimePolicy: .mes_text not found');
    }
    segmentExistingTextInElement(transaction.content);
    let committed = false;
    return commitTransaction(messageElement, {
        content: transaction.content,
        commit() {
            if (committed) {
                throw new Error('Chat message content transaction was already committed');
            }
            committed = true;
            morphdom(mesText, transaction.content);
            return mesText;
        },
    }, true);
}

/**
 * Writes a streaming version of `.mes_text` as transient content.
 *
 * @param {HTMLElement} messageElement `.mes` element.
 * @param {ReturnType<typeof import('./block-content.js').createBlockContent>} content
 * @param {string[]} blocks Formatted blocks; joined by line breaks, they are the HTML.
 * @param {{ fadeIn?: boolean }} [options]
 */
export function writeStreamingMesText(messageElement, content, blocks, { fadeIn = false } = {}) {
    const mesText = messageElement.querySelector('.mes_text');
    if (!(mesText instanceof HTMLElement)) {
        throw new Error('writeStreamingMesText: .mes_text not found');
    }
    const transaction = content.prepare(mesText, blocks, { fadeIn });
    if (transaction) {
        commitTransaction(messageElement, transaction, true);
    }
}

/**
 * Writes a structured streaming block plan (supporting incremental updates inside an unclosed
 * outer flow container and pre-sanitized DOM fragments) into `.mes_text` as transient content.
 *
 * @param {HTMLElement} messageElement `.mes` element.
 * @param {ReturnType<typeof import('./block-content.js').createBlockContent>} content
 * @param {import('./block-content.js').StreamingBlockPlan} plan
 * @param {{ fadeIn?: boolean }} [options]
 */
export function writeStreamingMesTextPlan(messageElement, content, plan, { fadeIn = false } = {}) {
    const mesText = messageElement.querySelector('.mes_text');
    if (!(mesText instanceof HTMLElement)) {
        throw new Error('writeStreamingMesTextPlan: .mes_text not found');
    }
    const transaction = content.preparePlan(mesText, plan, { fadeIn });
    if (transaction) {
        commitTransaction(messageElement, transaction, true);
    }
}

/**
 * Creates a parse-once detached content transaction for ChatSurface.
 *
 * @param {HTMLElement} messageElement `.mes` element.
 * @param {string} html New HTML for `.mes_text`.
 */
export function prepareMesTextHtmlWithRuntimePolicy(messageElement, html) {
    if (!(messageElement instanceof HTMLElement)) {
        throw new Error('replaceMesTextHtmlWithRuntimePolicy: messageElement must be an HTMLElement');
    }

    const mesText = messageElement.querySelector('.mes_text');
    if (!(mesText instanceof HTMLElement)) {
        throw new Error('replaceMesTextHtmlWithRuntimePolicy: .mes_text not found');
    }

    const content = /** @type {HTMLElement} */ (mesText.cloneNode(false));
    content.innerHTML = String(html ?? '');
    let committed = false;
    return Object.freeze({
        content,
        commit() {
            if (committed) {
                throw new Error('Chat message content transaction was already committed');
            }
            committed = true;
            dedupeMessageStylesInContent(mesText, content);
            syncElementAttributes(mesText, content);
            mesText.replaceChildren(...content.childNodes);
            if (mesText.isConnected) {
                syncConnectedMessageStyles(mesText);
            }
            return mesText;
        },
    });
}
