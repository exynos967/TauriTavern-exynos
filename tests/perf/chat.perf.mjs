/** Chat: sending a message and streaming a short reply, then streaming a long reply with reasoning. */
export default async function chat({ page, measure }) {
    const composer = page.locator('textarea[aria-label="Chat message composer"]');
    const stream = page.locator('[aria-label="Chat message stream"]');
    const waitForIdle = () => page.waitForFunction(() => {
        if (globalThis.__perfReply !== null) return false;
        const status = document.querySelector('.tt-ns-composer-dock [role="status"]')?.textContent ?? '';
        return !status.startsWith('Streaming');
    });
    const send = async text => {
        await composer.focus();
        await page.keyboard.insertText(text);
        await page.keyboard.press('Enter');
        await page.waitForFunction(() => Boolean(globalThis.__perfReply));
    };
    const push = token => () => page.evaluate(text => globalThis.__perfReply.push(text), token);
    const think = token => () => page.evaluate(text => globalThis.__perfReply.think(text), token);
    const end = async () => {
        await page.evaluate(() => globalThis.__perfReply.end());
        await waitForIdle();
    };

    await measure('chat/send-and-stream',
        () => send('Tell me about the reef.'),
        ...'The keeper lifts the lantern and counts the ships.'.split(' ').map(word => push(`${word} `)),
        end,
    );

    const line = i => `The keeper turns to page ${i} of the log and reads out the ships that passed the reef. `;
    const reasoning = Array.from({ length: 6 }, (_, i) => line(i).repeat(3)).join('\n\n');
    const paragraphs = Array.from({ length: 20 }, (_, i) => (i % 2 ? `"${line(i).repeat(2)}"` : `*He nods.* ${line(i).repeat(2)}`));
    const reply = [
        'Day 3 · Northern reef · Fog',
        ...paragraphs.slice(0, 6),
        '## The ships',
        '1. The *Heron*, three masts.\n2. The *Gull*, low in the water.\n3. A barge with no name.',
        `> ${line(40)}`,
        '```text\nlog: 03:10 fog bell\nlog: 03:40 lantern relit\n```',
        ...paragraphs.slice(6),
        `Notes: ${line(41).repeat(2)}`,
    ].join('\n\n');
    const chunks = text => text.match(/[\s\S]{1,320}/g);

    await send('Go on.');
    await measure('chat/stream-long-reply', ...chunks(reasoning).map(think), ...chunks(reply).map(push));
    await measure('chat/finish-long-reply', end);

    const lastCard = stream.locator('article.tt-ns-msg-card').last();
    const hasReasoning = await lastCard.locator('details.tt-ns-msg-reasoning').count();
    const lastText = await lastCard.locator('.tt-ns-msg-content').textContent();
    if (hasReasoning === 0 || !lastText?.includes('page 19 of the log')) {
        throw new Error(`Expected committed long reply with reasoning, got reasoning=${hasReasoning}`);
    }
}
