/** Presets & EJS Workbench: opening the workbench, selecting a preset, typing in the EJS template, and previewing. */
export default async function promptManager({ page, measure, frame, centerOf }) {
    const nav = page.locator('nav[aria-label="Primary Workspace Navigation"]');
    const presetsNav = nav.locator('button[aria-label="Presets & EJS Workbench"]');
    const chatNav = nav.locator('button[aria-label="Chat Workspace"]');
    const presetList = page.locator('aside[aria-label="SQLite v8 Preset List"]');
    const presetBtn = name => presetList.locator('button.tt-ns-list-item-btn', {
        has: page.locator('.tt-ns-item-title', { hasText: new RegExp(`^${name}$`) }),
    });

    const presetsPos = await centerOf(presetsNav);
    await measure('prompt-manager/open-workbench', () => page.mouse.click(presetsPos.x, presetsPos.y));
    await presetList.waitFor();

    const agentPresetPos = await centerOf(presetBtn('Agent'));
    await measure('prompt-manager/select-preset', () => page.mouse.click(agentPresetPos.x, agentPresetPos.y));

    const ejsEditor = page.locator('#tt-ejs-source');
    await ejsEditor.click();
    await page.keyboard.press('End');
    await measure('prompt-manager/edit-template-10-keys', async () => {
        for (let i = 0; i < 10; i++) {
            await page.keyboard.press('x');
            await frame();
        }
    });
    const editedValue = await ejsEditor.inputValue();
    if (!editedValue.includes('xxxxxxxxxx')) {
        throw new Error(`Expected EJS source to include typed keys, got: ${editedValue}`);
    }

    const previewBtn = page.getByRole('button', { name: 'Preview EJS' });
    await previewBtn.scrollIntoViewIfNeeded();
    const previewPos = await centerOf(previewBtn);
    await measure('prompt-manager/preview-ejs', () => page.mouse.click(previewPos.x, previewPos.y));
    await page.getByText('EJS Dry-Run Output').waitFor();

    // Restore Default preset and return to Chat Workspace.
    await presetBtn('Default').click();
    await chatNav.click();
    await page.locator('[aria-label="Chat workspace"]').waitFor();
}
