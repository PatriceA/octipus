import AxeBuilder from '@axe-core/playwright';
import { json, openChatTool, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

test('chat skill modes persist on reopen and default controls omit session-only selection', async ({ authenticatedPage: page }) => {
  const modes = new Map<string, string>();
  const updates: any[] = [];
  await page.route('**/api/skills/usage**', async route => {
    const url = new URL(route.request().url());
    const scope = url.searchParams.get('sessionId') ?? '';
    if (route.request().method() === 'PATCH') {
      const body = route.request().postDataJSON(); updates.push(body);
      modes.set(body.sessionId ?? '', body.mode);
      return json(route, 200, { saved: true });
    }
    return json(route, 200, { skills: [{ id: 'writing', name: 'Writing', description: 'Write clearly.', workspaceId: null, alwaysEverywhere: modes.get(scope) === 'always', alwaysWorkspaceIds: [],
      mode: modes.get(scope) ?? 'automatic', available: true }] });
  });
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await openChatTool(page, 'Skills');
  await page.getByLabel('Writing', { exact: true }).selectOption('session');
  expect(updates).toEqual([]);
  await page.getByRole('button', { name: 'Save Writing' }).click();
  await expect(page.getByRole('button', { name: 'Saved Writing' })).toBeVisible();
  await expect(page.getByLabel('Writing', { exact: true })).toHaveValue('session');
  expect(updates.at(-1)).toEqual({ skillId: 'writing', mode: 'session', sessionId: 'sess-1' });
  await page.reload();
  await openChatTool(page, 'Skills');
  await expect(page.getByLabel('Writing', { exact: true })).toHaveValue('session');
  await selectChatSession(page, 'sess-2');
  await openChatTool(page, 'Skills');
  await expect(page.getByLabel('Writing', { exact: true })).toHaveValue('automatic');
  await page.goto('/skills');
  await page.getByRole('main').getByRole('button', { name: /Skills/ }).click();
  const choice = page.getByLabel('Writing', { exact: true });
  await expect(choice.locator('option')).toHaveCount(3);
  await choice.selectOption('always');
  await page.getByRole('button', { name: 'Save Writing' }).click();
  await expect(page.getByRole('button', { name: 'Saved Writing' })).toBeVisible();
  await expect(choice).toHaveValue('always');
  expect(updates.at(-1)).toEqual({ skillId: 'writing', mode: 'always' });
});

for (const [name, size] of [['desktop', { width: 1280, height: 900 }], ['phone', { width: 360, height: 780 }]] as const) {
  test(`with the keyboard a skill is switched only by Save, on a ${name}`, async ({ authenticatedPage: page }) => {
    await page.setViewportSize(size);
    let mode = 'automatic';
    let refuse = true;
    const sent: unknown[] = [];
    await page.route('**/api/skills/usage**', route => {
      if (route.request().method() === 'GET') return json(route, 200, { workspaceId: null, skills: [{ id: 'writing', name: 'Writing', description: 'Write clearly.',
        workspaceId: null, alwaysEverywhere: mode === 'always', alwaysWorkspaceIds: [], mode, available: true }] });
      const body = route.request().postDataJSON() as { mode: string };
      sent.push(body);
      if (refuse) return json(route, 500, { error: 'Not now' });
      mode = body.mode;
      return json(route, 200, { saved: true });
    });
    await page.goto('/chat');
    await selectChatSession(page, 'sess-1');
    await openChatTool(page, 'Skills');
    const list = page.getByLabel('Writing', { exact: true });
    const save = page.getByRole('button', { name: 'Save Writing' });
    await expect(save).toHaveCount(0);
    await list.focus();
    // Through Always to This session.
    await page.keyboard.press('ArrowDown');
    await expect(list).toHaveValue('always');
    await page.keyboard.press('ArrowDown');
    await expect(list).toHaveValue('session');
    await expect(list).toBeFocused();
    expect(sent).toEqual([]);
    await page.screenshot({ path: test.info().outputPath(`usage-${name}.png`) });
    await page.keyboard.press('Tab');
    await expect(save).toBeFocused();
    await page.keyboard.press('Enter');
    // What was refused is still there to try again.
    await expect(page.getByText('Not now')).toBeVisible();
    await expect(list).toHaveValue('session');
    await expect(save).toBeFocused();
    refuse = false;
    await page.keyboard.press('Enter');
    const saved = page.getByRole('button', { name: 'Saved Writing' });
    await expect(saved).toBeFocused();
    expect(sent).toEqual(Array(2).fill({ skillId: 'writing', mode: 'session', sessionId: 'sess-1' }));
    // Nothing is left to save.
    await page.keyboard.press('Enter');
    expect(sent).toHaveLength(2);
    // Away and back is no change.
    await list.focus();
    await expect(saved).toHaveCount(0);
    await page.keyboard.press('ArrowUp');
    await expect(save).toBeVisible();
    await page.keyboard.press('ArrowDown');
    await expect(save).toHaveCount(0);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    expect((await new AxeBuilder({ page }).withRules(['label', 'select-name', 'button-name']).analyze()).violations).toEqual([]);
  });
}
