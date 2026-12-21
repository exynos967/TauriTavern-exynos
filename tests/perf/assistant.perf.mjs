/** Right Inspector: switching to Assistant, executing a typed command, compiling Provenance, and toggling the drawer. */
export default async function assistant({ page, measure, centerOf }) {
    const inspector = page.locator('aside[aria-label="Contextual inspector"]');
    const assistantTab = page.locator('#tt-ns-tab-assistant');
    const provenanceTab = page.locator('#tt-ns-tab-provenance');
    const stateTab = page.locator('#tt-ns-tab-state');
    const toggleBtn = page.locator('nav[aria-label="Primary Workspace Navigation"] button[aria-label="Toggle Right Inspector"]');

    const assistantPos = await centerOf(assistantTab);
    await measure('assistant/open-tab', () => page.mouse.click(assistantPos.x, assistantPos.y));
    await inspector.getByText('Direct Command Bus').waitFor();

    const snapshotBtn = await centerOf(inspector.getByRole('button', { name: 'Get Snapshot' }));
    await measure('assistant/run-typed-command', () => page.mouse.click(snapshotBtn.x, snapshotBtn.y));
    await inspector.getByText('Last OK').waitFor();

    const connSelect = page.locator('select[aria-label="Active LLM connection"]');
    const modelInput = page.locator('input[aria-label="Active model ID"]');
    await connSelect.selectOption('perf-replay');
    await modelInput.fill('replay');

    const provenancePos = await centerOf(provenanceTab);
    await page.mouse.click(provenancePos.x, provenancePos.y);
    const compileBtn = await centerOf(inspector.getByRole('button', { name: 'Compile Prompt Preview' }));
    await measure('assistant/compile-provenance', () => page.mouse.click(compileBtn.x, compileBtn.y));
    await inspector.getByText('3-Segment Token Breakdown').waitFor();

    await connSelect.selectOption('');
    await modelInput.fill('');

    const togglePos = await centerOf(toggleBtn);
    await measure('assistant/toggle-inspector',
        () => page.mouse.click(togglePos.x, togglePos.y),
        () => page.mouse.click(togglePos.x, togglePos.y),
    );
    await inspector.waitFor();

    // Restore State & Vars tab so later scenarios start in the initial layout.
    await stateTab.click();
    await page.locator('#tt-ns-tabpanel-state').waitFor();
}
