import AxeBuilder from '@axe-core/playwright';
import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import type { WorkspaceDesk, DeskSession } from '../../src/shared/workspace-desk';

test('workspace banner follows the saved companion appearance after a change', async ({ authenticatedPage: page }) => {
  let appearance = { form: 'ink', color: 'lavender' };
  await page.route('**/api/persona', route => json(route, 200, {
    id: 'octipus', presetId: 'octipus', name: 'Sparkle', pronouns: 'they/them', tone: 'playful',
    narration: 'minimal', signaturePhrases: [], userFacts: [], appearance,
  }));
  await page.route('**/api/persona/appearance', route => {
    appearance = route.request().postDataJSON();
    return json(route, 200, { appearance });
  });
  await page.goto('/?view=project');
  const portrait = page.locator('.desk-companion-strip img');
  await expect(portrait).toHaveAttribute('src', '/companions/ink-lavender.webp');
  expect(await portrait.evaluate(el => (el as HTMLImageElement).decode().then(() => (el as HTMLImageElement).naturalWidth))).toBe(512);
  await page.goto('/persona');
  await page.getByRole('radio', { name: 'Reef', exact: true }).check();
  await page.getByRole('radio', { name: 'Ocean blue', exact: true }).check();
  await page.getByRole('button', { name: 'Save appearance', exact: true }).click();
  await expect(page.getByText('Appearance saved.', { exact: true })).toBeVisible();
  await page.goto('/?view=project');
  await expect(portrait).toHaveAttribute('src', '/companions/ribbon-blue.webp');
  await page.setViewportSize({ width: 390, height: 844 });
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});
const at = '2026-11-09T14:32:00Z';
const row = (id: string, title: string, state: DeskSession['state']): DeskSession => ({ id, title, state, activity: state === 'working' ? 'Running release checks' : 'A request needs your answer', outcome: 'Recorded in plan: Run tests', next: 'Check the connected phone', updatedAt: at, pipelineId: null,
  events: [{ at, text: 'Review finished' }], plan: { title: 'Release plan', revision: 3, updatedAt: at, changes: [{ at, summary: 'Phone acceptance added after review' }] } });
const snapshot: WorkspaceDesk = { observedAt: new Date().toISOString(), total: 3, warnings: [], sessions: [row('sess-1', 'Life2', 'working'), row('sess-2', 'Solar Map', 'needs_you'), row('old', 'Earlier work', 'paused')] };
test.beforeEach(async ({ authenticatedPage: page }) => {
  await page.route('**/api/sessions/desk', route => json(route, 200, snapshot));
  await page.route('**/api/settings/execution-environments', route => json(route, 200, { environments: [], credentials: [], userId: 'test', machine: 'workstation', account: 'owner', legacy: { sandbox: 'required' } }));
  await page.route('**/api/companion/settings', route => json(route, 200, { enabled: true, supervisorSessionId: 'companion-saved', modelName: 'configured' }));
});
test('desk shows state, evidence and plan changes without percentages; drafts survive selection/filtering', async ({ authenticatedPage: page }) => {
  await page.goto('/?view=project');
  await expect(page.getByRole('heading', { name: 'Workspace', exact: true })).toBeVisible();
  await expect(page.getByRole('progressbar')).toHaveCount(0);
  await expect(page.getByRole('complementary', { name: 'Selected session' }).getByText('Phone acceptance added after review')).toBeVisible();
  await page.screenshot({ path: '/tmp/octipus-project-desk-desktop.png', fullPage: true });
  await page.getByRole('main').getByRole('textbox', { name: 'Idea for later', exact: true }).fill('Keep this thought');
  await page.getByRole('button', { name: 'Inspect Solar Map' }).click();
  await expect(page.getByRole('complementary', { name: 'Selected session' }).getByRole('heading', { name: 'Solar Map', exact: true })).toBeVisible();
  await page.getByRole('button', { name: /^Needs you/ }).click();
  await expect(page.getByRole('button', { name: 'Inspect Life2' })).toHaveCount(0);
  await expect(page.getByRole('main').getByRole('textbox', { name: 'Idea for later', exact: true })).toHaveValue('Keep this thought');
  await expect(page.getByRole('button', { name: /^Needs you/ })).toBeFocused();
});
test('Project Desk leaves Companion chat in the floating control', async ({ authenticatedPage: page }) => {
  await page.goto('/?view=project');
  await expect(page.getByRole('main').getByRole('region', { name: 'Companion' })).toBeVisible();
  await expect(page.getByRole('main').getByRole('link', { name: 'Open Companion' })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Open Octipus companion' })).toBeVisible();
});
test('idea save failure preserves draft and reports the error', async ({ authenticatedPage: page }) => {
  await page.route('**/api/tasks', route => route.request().method() === 'POST' ? json(route, 500, { error: 'Could not save idea' }) : json(route, 200, { tasks: [] }));
  await page.goto('/?view=project');
  await page.getByRole('main').getByRole('textbox', { name: 'Idea for later', exact: true }).fill('Remember this');
  await page.getByRole('button', { name: 'Save idea', exact: true }).click();
  await expect(page.getByRole('alert')).toContainText('Could not save idea');
  await expect(page.getByRole('main').getByRole('textbox', { name: 'Idea for later', exact: true })).toHaveValue('Remember this');
});
test('mobile session inspector traps focus and closes back to the selected session', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/?view=project');
  await page.getByRole('button', { name: 'Inspect Life2' }).click();
  const dialog = page.getByRole('dialog', { name: 'Life2 details' });
  await expect(dialog).toBeVisible();
  await expect(dialog.getByText('Phone acceptance added after review')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog).not.toBeVisible();
  await expect(page.getByRole('button', { name: 'Inspect Life2' })).toBeFocused();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: '/tmp/octipus-project-desk-mobile.png', fullPage: true });
  await page.getByRole('button', { name: 'Inspect Life2' }).click();
  await dialog.getByRole('link', { name: 'View the current plan' }).click();
  await expect(dialog).toBeHidden();
  await expect(page.getByRole('dialog', { name: 'Session tools' }).getByRole('button', { name: 'Plan', exact: true }))
    .toHaveAttribute('aria-pressed', 'true');
});
test('settings search finds the canonical CLI destination and back navigation restores overview', async ({ authenticatedPage: page }) => {
  await page.goto('/settings');
  await page.getByRole('searchbox', { name: 'Find a setting' }).fill('gh');
  await page.getByRole('link', { name: /Environments/ }).filter({ hasNotText: 'CLI tools' }).click();
  await expect(page).toHaveURL(/tab=environments/);
  await page.goBack();
  await page.getByRole('searchbox', { name: 'Find a setting' }).fill('');
  await page.getByRole('link', { name: /^Access / }).click();
  await page.getByRole('link', { name: /^Environments/ }).click();
  await page.getByRole('link', { name: 'Access', exact: true }).click();
  await page.getByRole('link', { name: 'All settings', exact: true }).click();
  await expect(page.getByRole('searchbox', { name: 'Find a setting' })).toHaveValue('');
});
test('slow idea saving protects the submitted draft from edits', async ({ authenticatedPage: page }) => {
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  await page.route('**/api/tasks', async route => { if (route.request().method() === 'POST') { await gate; return json(route, 200, { id: 'idea' }); } return json(route, 200, { tasks: [] }); });
  await page.goto('/?view=project');
  const input = page.getByRole('main').getByRole('textbox', { name: 'Idea for later', exact: true });
  await input.fill('Keep my idea');
  await page.getByRole('button', { name: 'Save idea', exact: true }).click();
  await expect(input).toBeDisabled();
  release();
  await expect(page).toHaveURL(/\/tasks$/);
});
test('mobile Settings selection closes the menu overlay', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/?view=project');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await launcher.getByRole('searchbox').fill('all settings');
  await launcher.getByRole('link', { name: 'All settings', exact: true }).click();
  await expect(page).toHaveURL(/\/settings$/);
  await expect(launcher).toBeHidden();
  await expect(page.getByRole('searchbox', { name: 'Find a setting' })).toBeVisible();
});
test('View all sessions opens the launcher without leaving Project Desk', async ({ authenticatedPage: page }) => {
  await page.goto('/?view=project');
  await page.getByRole('button', { name: /^View all sessions/ }).click();
  await expect(page.getByRole('dialog', { name: 'Octipus launcher' })).toBeVisible();
  await expect(page).toHaveURL(/view=project/);
});

test('long evolving plans keep the inspector compact and retain the full-plan link', async ({ authenticatedPage: page }) => {
  const data = structuredClone(snapshot);
  data.sessions[0].plan!.changes = [{ at, summary: 'New findings. '.repeat(100) }, { at, summary: 'An older revision' }];
  await page.route('**/api/sessions/desk', route => json(route, 200, data));
  await page.goto('/?view=project');
  const inspector = page.getByRole('complementary', { name: 'Selected session' });
  await expect(inspector.locator('.desk-plan-change')).toHaveCount(1);
  expect(await inspector.locator('.desk-plan-change').evaluate(element => element.getBoundingClientRect().height)).toBeLessThan(80);
  await expect(inspector.getByRole('link', { name: 'View the current plan' })).toHaveAttribute('href', '/chat?session=sess-1&tool=plan');
});
test('dark desk keeps session states and plan information readable', async ({ authenticatedPage: page }) => {
  await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' });
  await page.goto('/?view=project');
  await expect(page.getByRole('heading', { name: 'Workspace', exact: true })).toBeVisible();
  await expect(page.getByRole('progressbar')).toHaveCount(0);
  await expect(page.getByRole('complementary', { name: 'Selected session' }).getByText('Phone acceptance added after review')).toBeVisible();
  await page.screenshot({ path: '/tmp/octipus-project-desk-dark.png', fullPage: true });
  const audit = await new AxeBuilder({ page }).include('main').withRules(['color-contrast']).analyze();
  expect(audit.violations, JSON.stringify(audit.violations.map(v => v.nodes))).toEqual([]);
  await page.getByRole('main').getByRole('textbox', { name: 'Idea for later', exact: true }).fill('Keep this thought');
  await page.getByRole('button', { name: 'Inspect Solar Map' }).click();
  await expect(page.getByRole('complementary', { name: 'Selected session' }).getByRole('heading', { name: 'Solar Map', exact: true })).toBeVisible();
  await page.getByRole('button', { name: /^Needs you/ }).click();
  await expect(page.getByRole('button', { name: 'Inspect Life2' })).toHaveCount(0);
  await expect(page.getByRole('main').getByRole('textbox', { name: 'Idea for later', exact: true })).toHaveValue('Keep this thought');
  await expect(page.getByRole('button', { name: /^Needs you/ })).toBeFocused();
});
