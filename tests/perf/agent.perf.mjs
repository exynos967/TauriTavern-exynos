/** Agent & MCP Studio: opening the studio, refreshing profiles/sessions/MCP/LLM state, and toggling an MCP server. */
export default async function agent({ page, measure, centerOf }) {
    const nav = page.locator('nav[aria-label="Primary Workspace Navigation"]');
    const agentNav = nav.locator('button[aria-label="Agent & MCP Studio"]');
    const chatNav = nav.locator('button[aria-label="Chat Workspace"]');
    const studio = page.locator('section[aria-label="Agent, MCP, and LLM Connections Studio"]');

    const agentPos = await centerOf(agentNav);
    await measure('agent/open-studio', () => page.mouse.click(agentPos.x, agentPos.y));
    await studio.getByText('Default Writer').waitFor();
    await studio.getByText('Reef log review').waitFor();
    await studio.getByText('Perf Lore Vault').waitFor();

    const refreshPos = await centerOf(studio.getByRole('button', { name: 'Refresh' }));
    await measure('agent/refresh-studio', () => page.mouse.click(refreshPos.x, refreshPos.y));

    const disableBtn = studio.getByRole('button', { name: 'Disable' });
    await disableBtn.scrollIntoViewIfNeeded();
    const disablePos = await centerOf(disableBtn);
    await measure('agent/toggle-mcp-server', () => page.mouse.click(disablePos.x, disablePos.y));
    await studio.getByRole('button', { name: 'Enable' }).waitFor();

    // Restore MCP server to active and return to Chat Workspace.
    await studio.getByRole('button', { name: 'Enable' }).click();
    await studio.getByRole('button', { name: 'Disable' }).waitFor();
    await chatNav.click();
    await page.locator('[aria-label="Chat workspace"]').waitFor();
}
