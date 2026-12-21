/** WorldInfo Studio: opening the studio, selecting the 100k-char entry, typing in title/content, and hybrid search. */
export default async function worldInfo({ page, measure, frame, centerOf }) {
    const typeTenKeys = async key => {
        for (let i = 0; i < 10; i++) {
            await page.keyboard.press(key);
            await frame();
        }
    };
    const nav = page.locator('nav[aria-label="Primary Workspace Navigation"]');
    const worldNav = nav.locator('button[aria-label="WorldInfo Studio"]');
    const chatNav = nav.locator('button[aria-label="Chat Workspace"]');
    const entryList = page.locator('aside[aria-label="WorldInfo Lorebooks and Entries"] ul.tt-ns-list button.tt-ns-list-item-btn');

    const worldPos = await centerOf(worldNav);
    await measure('world-info/open-studio', () => page.mouse.click(worldPos.x, worldPos.y));
    await entryList.first().waitFor();

    // Select entry #1 first so switching to the 100k-char entry #0 is a genuine measured transition.
    await entryList.nth(1).click();
    const heavyEntryPos = await centerOf(entryList.first());
    await measure('world-info/select-heavy-entry', () => page.mouse.click(heavyEntryPos.x, heavyEntryPos.y));

    const commentInput = page.locator('#tt-wi-comment');
    await commentInput.click();
    await page.keyboard.press('End');
    await measure('world-info/type-title-10-keys', () => typeTenKeys('y'));

    const contentInput = page.locator('#tt-wi-content');
    await contentInput.click();
    await page.keyboard.press('End');
    await measure('world-info/type-content-10-keys', () => typeTenKeys('x'));

    const searchInput = page.locator('#tt-wi-hybrid-query');
    await searchInput.scrollIntoViewIfNeeded();
    await searchInput.fill('lighthouse');
    const searchBtn = page.getByRole('button', { name: 'Search', exact: true });
    await searchBtn.scrollIntoViewIfNeeded();
    const searchPos = await centerOf(searchBtn);
    await measure('world-info/hybrid-search', () => page.mouse.click(searchPos.x, searchPos.y));
    await page.locator('[aria-label="WorldInfo Editor and Hybrid Search"] .tt-ns-audit-entry').first().waitFor();

    // Return to Chat Workspace so later scenarios start in the default view.
    await chatNav.click();
    await page.locator('[aria-label="Chat workspace"]').waitFor();
}
