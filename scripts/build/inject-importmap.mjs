export const IMPORTMAP_MARKER = '<!-- TAURITAVERN_IMPORTMAP -->';

/**
 * Replaces the `<!-- TAURITAVERN_IMPORTMAP -->` placeholder in an HTML document
 * with a static CSP-hashable `<script type="importmap">` element.
 *
 * @param {string} html
 * @param {string | { imports: Record<string, string> }} importMapJson
 * @returns {string}
 */
export function injectStaticImportMap(html, importMapJson) {
    if (typeof html !== 'string' || !html.includes(IMPORTMAP_MARKER)) {
        throw new Error(`injectStaticImportMap: HTML document is missing ${IMPORTMAP_MARKER} marker`);
    }

    const parsed = typeof importMapJson === 'string'
        ? JSON.parse(importMapJson)
        : importMapJson;

    if (!parsed || typeof parsed !== 'object' || !parsed.imports || typeof parsed.imports !== 'object') {
        throw new Error('injectStaticImportMap: import map JSON must be an object with an "imports" map');
    }

    const serialized = JSON.stringify(parsed).replace(/<\/script/gi, '<\\/script');
    const tag = `<script type="importmap">\n${serialized}\n</script>`;
    return html.replace(IMPORTMAP_MARKER, () => tag);
}
