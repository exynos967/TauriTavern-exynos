/** Characters: switching to a heavy card (Ledger) from the Native Shell sidebar, then returning to Review. */
export default async function character({ page, measure, centerOf }) {
    const sidebar = page.locator('aside[aria-label="Character and Chat Library"]');
    const charButton = name => sidebar.locator('button.tt-ns-list-item-btn', {
        has: page.locator('.tt-ns-item-title', { hasText: new RegExp(`^${name}$`) }),
    });

    const ledgerPos = await centerOf(charButton('Ledger'));
    await measure('character/open-heavy-card', () => page.mouse.click(ledgerPos.x, ledgerPos.y));
    const heading = await page.locator('.tt-ns-topbar-title').textContent();
    if (heading?.trim() !== 'Ledger') {
        throw new Error(`Expected active character Ledger, got "${heading}"`);
    }

    const reviewPos = await centerOf(charButton('Review'));
    await measure('character/open-back', () => page.mouse.click(reviewPos.x, reviewPos.y));
    const restoredHeading = await page.locator('.tt-ns-topbar-title').textContent();
    if (restoredHeading?.trim() !== 'Review') {
        throw new Error(`Expected active character Review, got "${restoredHeading}"`);
    }
}
