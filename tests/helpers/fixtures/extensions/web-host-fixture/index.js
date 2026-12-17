// Test-owned evidence that deferred third-party module activation actually ran,
// and that standard drawer DOM was already hydrated when module code evaluated.
globalThis.webHostFixtureActivated = true;
globalThis.webHostFixtureDomSnapshot = {
    remainingLazyDrawers: document.querySelectorAll('[data-tt-lazy-drawer]').length,
    hasOpenAiSettings: Boolean(document.getElementById('openai_settings')),
    hasWorldEditorSelect: Boolean(document.getElementById('world_editor_select')),
    hasCustomCss: Boolean(document.getElementById('customCSS')),
};
