// @ts-check

/** @param {MutationRecord} record */
function changesTheme(record) {
    const { target, addedNodes, removedNodes } = record;
    if (target instanceof HTMLStyleElement) {
        // Some plugins refresh a style tag on a timer even when the CSS is unchanged.
        return !(addedNodes.length === 1 && removedNodes.length === 1
            && addedNodes[0] instanceof Text && removedNodes[0] instanceof Text
            && addedNodes[0].data === removedNodes[0].data);
    }
    return [...addedNodes, ...removedNodes].some(node => node instanceof HTMLStyleElement);
}

/** @param {HTMLElement} root @param {() => boolean} following @param {() => void} align @param {() => void} refresh */
export function observeThemeLayout(root, following, align, refresh) {
    const head = root.ownerDocument.head;
    // TanStack tracks the border box. Padding can change only the content box.
    const resize = typeof ResizeObserver === 'function' ? new ResizeObserver(() => {
        if (following() && root.scrollHeight - root.clientHeight - root.scrollTop > 1) align();
    }) : null;
    resize?.observe(root);
    // A CSS gap can change without resizing the viewport or any row.
    const observer = new MutationObserver(records => {
        if (following() && records.some(changesTheme)) refresh();
    });
    /** @param {Event} event */
    const onLoad = event => {
        if (event.target instanceof HTMLLinkElement && event.target.relList.contains('stylesheet') && following()) refresh();
    };
    observer.observe(head, { childList: true, subtree: true });
    head.addEventListener('load', onLoad, true);
    return () => {
        resize?.disconnect();
        observer.disconnect();
        head.removeEventListener('load', onLoad, true);
    };
}
