// @ts-check

/**
 * @param {string} themeName
 */
export async function assertSillyTavernThemeAvailable(themeName) {
    const targetTheme = String(themeName || '').trim();
    if (!targetTheme) {
        throw new Error('Dynamic appearance theme target is empty');
    }

    const { themes } = await import('../../../../scripts/power-user.js');
    const exists = Array.isArray(themes) && themes.some((theme) => theme?.name === targetTheme);
    if (!exists) {
        throw new Error(`Dynamic appearance theme target not found: ${targetTheme}`);
    }

    return targetTheme;
}

/**
 * @param {string} themeName
 */
export async function applySillyTavernTheme(themeName) {
    const targetTheme = await assertSillyTavernThemeAvailable(themeName);
    const { applyGlobalTheme } = await import('../../../../scripts/power-user.js');
    applyGlobalTheme(targetTheme);
}

/**
 * @param {string} filename
 */
export async function assertSillyTavernGlobalBackgroundAvailable(filename) {
    const { assertSystemBackgroundExists } = await import('../../../../scripts/backgrounds.js');
    return assertSystemBackgroundExists(filename).filename;
}

/**
 * @param {string} filename
 */
export async function applySillyTavernGlobalBackground(filename) {
    const { applyGlobalBackground } = await import('../../../../scripts/backgrounds.js');
    await applyGlobalBackground(filename);
}
