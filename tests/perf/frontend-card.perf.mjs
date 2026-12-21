import { dataset } from './dataset.mjs';

/**
 * Front-end card (Atlas): opening its chat with sandboxed HTML status bars, streaming a reply with
 * reasoning and an HTML status bar widget, and verifying the TavernHelper sandbox mounts cleanly.
 */
export default async function frontendCard({ page, measure, centerOf }) {
    const { reasoning, content, user } = dataset().atlasReply;
    const sidebar = page.locator('aside[aria-label="Character and Chat Library"]');
    const charButton = name => sidebar.locator('button.tt-ns-list-item-btn', {
        has: page.locator('.tt-ns-item-title', { hasText: new RegExp(`^${name}$`) }),
    });
    const composer = page.locator('textarea[aria-label="Chat message composer"]');
    const stream = page.locator('[aria-label="Chat message stream"]');
    const sandboxIframes = stream.locator('iframe[title="TavernHelper sandboxed card"]');
    const waitForIdle = () => page.waitForFunction(() => {
        if (globalThis.__perfReply !== null) return false;
        const status = document.querySelector('.tt-ns-composer-dock [role="status"]')?.textContent ?? '';
        return !status.startsWith('Streaming');
    });

    const atlasPos = await centerOf(charButton('Atlas'));
    await measure('frontend-card/open-chat', () => page.mouse.click(atlasPos.x, atlasPos.y));
    await sandboxIframes.first().waitFor();

    await composer.focus();
    await measure('frontend-card/send', async () => {
        await page.keyboard.insertText(user);
        await page.keyboard.press('Enter');
        await page.waitForFunction(() => Boolean(globalThis.__perfReply));
    });

    const chunks = text => text.match(/[\s\S]{1,320}/g);
    await measure('frontend-card/stream-reply',
        ...chunks(reasoning).map(token => () => page.evaluate(text => globalThis.__perfReply.think(text), token)),
        ...chunks(content).map(token => () => page.evaluate(text => globalThis.__perfReply.push(text), token)),
    );
    await measure('frontend-card/finish-reply', async () => {
        await page.evaluate(() => globalThis.__perfReply.end());
        await waitForIdle();
    });

    const latestCard = stream.locator('article.tt-ns-msg-card').last();
    const latestIframe = latestCard.locator('iframe[title="TavernHelper sandboxed card"]');
    await latestIframe.waitFor();
    const reasoned = await latestCard.locator('details.tt-ns-msg-reasoning').count();
    const tabs = await latestCard.frameLocator('iframe[title="TavernHelper sandboxed card"]').locator('.sb-tab').count();
    if (reasoned === 0 || tabs === 0) {
        throw new Error(`Expected Atlas reply with reasoning and status bar tabs, got reasoning=${reasoned}, tabs=${tabs}`);
    }

    // Restore Review so later scenarios start on the default startup card.
    await charButton('Review').click();
    await page.waitForFunction(() => document.querySelector('.tt-ns-topbar-title')?.textContent?.trim() === 'Review');
    await sandboxIframes.first().waitFor({ state: 'detached' });
}
