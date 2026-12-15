if (!('structuredClone' in globalThis)) {
    console.debug('Monkey-patching structuredClone');
    const { default: structuredClone } = await import('./index.js');
    globalThis.structuredClone = structuredClone;
}
