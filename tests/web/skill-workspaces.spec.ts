import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import type { SkillProposalView } from '../../src/shared/skill-proposals';
import { json, openChatTool } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';
import { openProject, threadList } from './fixtures/threads';

/** Where a skill applies: everywhere, or in one workspace. Solar map is selected. */

const skill = (id: string, name: string, workspaceId: string | null, more: object = {}) => ({
  id, name, category: 'general', description: `How to ${name.toLowerCase()}`, content: `# ${name}`, principles: [], bestPractices: [],
  antiPatterns: [], frameworks: [], isSystem: false, workspaceId, canMove: true, mounted: false, canEdit: true, canDelete: true, removeOnly: false, ...more,
});
const phone = { width: 360, height: 780 };
const fits = (page: Page) => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth);

async function open(page: Page) {
  await openProject(page);
  const skills = [skill('s-merge', 'Merge requests', 'ws-solar'), skill('s-water', 'Water the plants', 'ws-garden'), skill('s-write', 'Write plainly', null),
    skill('s-shared', 'Refactor code', null, { isSystem: true, canMove: false, canEdit: false, removeOnly: true })];
  const sent: { method: string; path: string; body: unknown }[] = [];
  const asked: string[] = [];
  await page.route(/\/api\/skills(\?.*)?$/, route => {
    if (route.request().method() === 'POST') {
      sent.push({ method: 'POST', path: '/api/skills', body: route.request().postDataJSON() });
      return json(route, 201, { id: 'new' });
    }
    asked.push(new URL(route.request().url()).search);
    return json(route, 200, { skills });
  });
  await page.route(/\/api\/skills\/s-/, route => {
    const body = route.request().postDataJSON() as { workspaceId: string | null };
    const url = new URL(route.request().url());
    sent.push({ method: route.request().method(), path: url.pathname + url.search, body });
    skills.find(s => url.pathname.endsWith(s.id))!.workspaceId = body.workspaceId;
    return json(route, 200, {});
  });
  await page.route('**/api/skills/usage?allWorkspaces=true', route => json(route, 200, { skills: [] }));
  return { sent, asked };
}
const names = (page: Page) => page.getByRole('main').getByRole('heading', { level: 3 });

for (const [name, size] of [['desktop', { width: 1280, height: 900 }], ['phone', phone]] as const) {
  test(`the skills page shows where a skill applies and changes it on a ${name}`, async ({ authenticatedPage: page }) => {
    await page.setViewportSize(size);
    const { sent, asked } = await open(page);
    await page.goto('/skills');
    await expect(names(page)).toHaveText(['Merge requests', 'Water the plants', 'Write plainly', 'Refactor code']);
    expect(asked[0]).toBe('?allWorkspaces=true');
    const main = page.getByRole('main');
    await expect(main.getByTitle('Used only in this one workspace')).toHaveText(['This workspace', 'Only in Garden']);
    await expect(main.getByTitle('Used in every workspace')).toHaveCount(2);

    // A shared skill has no place to choose.
    await page.getByRole('button', { name: /^Refactor code/ }).click();
    await expect(page.getByLabel('Applies to')).toHaveCount(0);
    await page.getByRole('button', { name: /^Refactor code/ }).click();

    await page.getByRole('button', { name: /^Merge requests/ }).click();
    const place = page.getByLabel('Applies to');
    await expect(place).toHaveValue('ws-solar');
    await expect(place.locator('option')).toHaveText(['All workspaces', 'Only in Default', 'This workspace', 'Only in Garden']);
    await expect(page.getByText('Chats and agents of other workspaces do not see it.')).toBeVisible();
    await page.screenshot({ path: test.info().outputPath(`skills-${name}.png`), fullPage: true });
    await place.selectOption({ label: 'All workspaces' });
    await expect(page.getByText('After the move, every chat and agent of yours can use it.')).toBeVisible();
    expect(sent).toEqual([]);
    await page.getByRole('button', { name: 'Move', exact: true }).click();
    await expect(page.getByText('Every chat and agent of yours can use it.', { exact: true })).toBeVisible();
    await expect(main.getByTitle('Used in every workspace')).toHaveCount(3);
    expect(sent).toEqual([{ method: 'PATCH', path: '/api/skills/s-merge?allWorkspaces=true', body: { workspaceId: null } }]);
    expect(await fits(page)).toBe(true);
    expect((await new AxeBuilder({ page }).include('main').withRules(['label', 'select-name', 'button-name']).analyze()).violations).toEqual([]);
  });

  test(`a suggested skill is for the workspace it was learned in, unless the user says otherwise, on a ${name}`, async ({ authenticatedPage: page }) => {
    await page.setViewportSize(size);
    await open(page);
    const now = '2026-12-28T10:00:00Z';
    const proposal = (id: string, workspaceId: string | null, kind: SkillProposalView['kind'] = 'skill'): SkillProposalView => ({
      id, name: id, userId: 'e2e-user-id', workspaceId, fingerprint: id, description: `About ${id}`, draftPromptTemplate: `# ${id}`, exemplarCount: 1, lastExemplarAt: now,
      kind, sourceRef: null, status: 'pending', createdAt: now, targetSkillId: null, patchOldText: null, patchNewText: null, baseContentHash: null,
      promotedSkillId: null, sourceRefs: [], sessionCount: 1, signal: 'procedure', previousDraft: null, surfacedAt: now, mergedIntoId: null, similarSkill: null,
    });
    await page.route(/\/api\/skills\/proposals(\?.*)?$/, route => json(route, 200, {
      proposals: [proposal('release-steps', 'ws-solar'), proposal('panel-check', 'ws-solar'), proposal('watering', 'ws-garden'), proposal('typo-fix', null, 'patch')], candidateCount: 0 }));
    const approved: unknown[] = [];
    await page.route('**/api/skills/proposals/*/approve', route => {
      approved.push(route.request().postDataJSON());
      return json(route, 200, { ok: true });
    });
    await page.goto('/skills/proposals');
    const card = (id: string) => page.getByRole('article', { name: id, exact: true });
    await expect(card('release-steps').getByTitle('Used only in this one workspace')).toHaveText('This workspace');
    await expect(card('watering').getByTitle('Used only in this one workspace')).toHaveText('Only in Garden');
    // Only those of one place are merged.
    await expect(card('release-steps').getByLabel('Merge release-steps into').locator('option')).toHaveText(['Merge into…', 'panel-check']);
    await expect(card('watering').getByLabel('Merge watering into')).toHaveCount(0);
    await expect(card('typo-fix').getByLabel('Where typo-fix applies')).toHaveCount(0);
    await page.screenshot({ path: test.info().outputPath(`suggestions-${name}.png`), fullPage: true });
    await card('release-steps').getByRole('button', { name: 'Approve' }).click();
    await expect.poll(() => approved).toEqual([{}]);
    await card('watering').getByLabel('Where watering applies').selectOption({ label: 'All workspaces' });
    await card('watering').getByRole('button', { name: 'Approve' }).click();
    await expect.poll(() => approved).toEqual([{}, { workspaceId: null }]);
    expect(await fits(page)).toBe(true);
  });
}

test('a refused move is said and the skill stays where it was', async ({ authenticatedPage: page }) => {
  await open(page);
  await page.route(/\/api\/skills\/s-write/, route => json(route, 409, { error: 'It is being deleted' }));
  await page.goto('/skills');
  await page.getByRole('button', { name: /^Write plainly/ }).click();
  await page.getByLabel('Applies to').selectOption('ws-solar');
  await page.getByRole('button', { name: 'Move', exact: true }).click();
  await expect(page.getByRole('main').getByRole('alert')).toContainText('It is being deleted');
  await expect(page.getByRole('main').getByTitle('Used in every workspace')).toHaveCount(2);
  // The choice is still there to try again, or to take back.
  await expect(page.getByLabel('Applies to')).toHaveValue('ws-solar');
  await page.getByLabel('Applies to').selectOption('');
  await expect(page.getByRole('main').getByRole('alert')).toHaveCount(0);
});

for (const [name, size] of [['desktop', { width: 1280, height: 900 }], ['phone', phone]] as const) {
  test(`with the keyboard a skill moves only by Move, which says what is lost, on a ${name}`, async ({ authenticatedPage: page }) => {
    await page.setViewportSize(size);
    const { sent } = await open(page);
    const usage = { id: 's-write', alwaysEverywhere: false, alwaysWorkspaceIds: ['ws-solar', 'ws-garden'] };
    await page.route('**/api/skills/usage?allWorkspaces=true', route => json(route, 200, { skills: [usage] }));
    await page.goto('/skills');
    await page.getByRole('button', { name: /^Write plainly/ }).click();
    const place = page.getByLabel('Applies to');
    const move = page.getByRole('button', { name: 'Move', exact: true });
    await expect(move).toHaveAttribute('aria-disabled', 'true');
    await place.focus();
    // Through the list: Only in Default, This workspace.
    await page.keyboard.press('ArrowDown');
    await expect(place).toHaveValue('ws-1');
    await page.keyboard.press('ArrowDown');
    await expect(place).toHaveValue('ws-solar');
    await expect(place).toBeFocused();
    await expect(page.getByText('It is set to Always in Garden. That choice is removed.')).toBeVisible();
    await expect(page.getByText('Choices made for it in chats of other workspaces are removed too.')).toBeVisible();
    expect(sent).toEqual([]);
    expect(await fits(page)).toBe(true);
    await page.screenshot({ path: test.info().outputPath(`move-${name}.png`), fullPage: true });
    await page.keyboard.press('Tab');
    await expect(move).toBeFocused();
    await page.keyboard.press('Enter');
    await expect(page.getByText('Chats and agents of other workspaces do not see it.', { exact: true })).toBeVisible();
    expect(sent).toEqual([{ method: 'PATCH', path: '/api/skills/s-write?allWorkspaces=true', body: { workspaceId: 'ws-solar' } }]);
    await expect(move).toBeFocused();
    // Nothing is left to move.
    await page.keyboard.press('Enter');
    expect(sent).toHaveLength(1);
    expect((await new AxeBuilder({ page }).include('main').withRules(['label', 'select-name', 'button-name']).analyze()).violations).toEqual([]);
  });
}

test('a skill that is Always on everywhere says where that still counts', async ({ authenticatedPage: page }) => {
  await open(page);
  await page.route('**/api/skills/usage?allWorkspaces=true', route => json(route, 200, { skills: [{ id: 's-write', alwaysEverywhere: true, alwaysWorkspaceIds: [] }] }));
  await page.goto('/skills');
  await page.getByRole('button', { name: /^Write plainly/ }).click();
  await page.getByLabel('Applies to').selectOption('ws-garden');
  await expect(page.getByText('It is set to Always for every chat. That then counts only in: Garden.')).toBeVisible();
});

test('Move waits for the choices it removes, or says that they could not be loaded', async ({ authenticatedPage: page }) => {
  const { sent } = await open(page);
  let answer = () => {};
  const held = new Promise<void>(resolve => { answer = resolve; });
  let broken = true;
  await page.route('**/api/skills/usage?allWorkspaces=true', async route => {
    await held;
    return broken ? json(route, 500, { error: 'Not now' })
      : json(route, 200, { skills: [{ id: 's-write', alwaysEverywhere: false, alwaysWorkspaceIds: ['ws-garden'] }] });
  });
  await page.goto('/skills');
  await page.getByRole('button', { name: /^Write plainly/ }).click();
  await page.getByLabel('Applies to').selectOption('ws-solar');
  const move = page.getByRole('button', { name: 'Move', exact: true });
  await expect(page.getByText('Looking for the choices the move removes…')).toBeVisible();
  await expect(move).toHaveAttribute('aria-disabled', 'true');
  await move.focus();
  await page.keyboard.press('Enter');
  expect(sent).toEqual([]);
  answer();
  const failed = page.getByRole('main').getByRole('alert');
  await expect(failed).toContainText('Could not load where this skill is set to Always', { timeout: 20_000 });
  await expect(move).toHaveAttribute('aria-disabled', 'false');
  broken = false;
  await failed.getByRole('button', { name: 'Retry' }).click();
  await expect(page.getByText('It is set to Always in Garden. That choice is removed.')).toBeVisible();
  await expect(failed).toHaveCount(0);
  await move.click();
  await expect.poll(() => sent).toHaveLength(1);
});

test('a new skill can be made for one workspace', async ({ authenticatedPage: page }) => {
  const { sent } = await open(page);
  await page.goto('/skills');
  await page.getByRole('button', { name: 'Create Skill' }).click();
  await page.getByPlaceholder('Skill name').fill('Panel check');
  await page.getByLabel('Applies to').selectOption('ws-garden');
  await page.getByPlaceholder(/# My Skill/).fill('# Panel check');
  await page.locator('form').getByRole('button', { name: 'Create Skill' }).click();
  await expect.poll(() => sent).toHaveLength(1);
  expect(sent[0].body).toMatchObject({ name: 'Panel check', workspaceId: 'ws-garden' });
});

test('the project home leads to the skills used in this workspace', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await open(page);
  await page.route('**/api/companion/settings', route => json(route, 200, { enabled: true, supervisorSessionId: 'controller', modelName: 'Steady', autonomy: 'coordinate', revision: 1 }));
  await page.route('**/api/sessions/controller/messages?*', route => json(route, 200, { messages: [] }));
  await page.route('**/api/companion/threads?*', route => json(route, 200, threadList([])));
  await page.goto('/');
  await page.getByRole('navigation', { name: 'More in this workspace' }).getByRole('link', { name: 'Skills' }).click();
  await expect(names(page)).toHaveText(['Merge requests', 'Write plainly', 'Refactor code']);
  await page.getByLabel('Filter by workspace').selectOption('only');
  await expect(names(page)).toHaveText(['Merge requests']);
  await page.getByLabel('Filter by workspace').selectOption('all');
  await expect(names(page)).toHaveCount(4);
});

test('a chat offers Always in this workspace only when it belongs to it', async ({ authenticatedPage: page }) => {
  await open(page);
  let of: string | null = null;
  await page.route('**/api/skills/usage**', route => json(route, 200, { workspaceId: of, skills: [
    { id: 's-shared', name: 'Refactor code', description: '', mode: 'always', available: true, workspaceId: null, alwaysEverywhere: true, alwaysWorkspaceIds: [] }] }));
  await page.goto('/chat?session=sess-1');
  await openChatTool(page, 'Skills');
  const options = page.getByLabel('Refactor code', { exact: true }).locator('option');
  await expect(options).toHaveText(['Automatic', 'Always', 'This session']);
  of = 'ws-solar';
  await page.reload();
  await openChatTool(page, 'Skills');
  await expect(options).toHaveText(['Automatic', 'Always', 'Always in this workspace only (replaces Always)', 'This session']);
});

test('a chat says when it goes on without a selected skill, and the notification leads to the skills', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  const history = page.waitForResponse(/\/api\/sessions\/sess-1\/messages/);
  await page.goto('/chat?session=sess-1');
  await (await history).finished();
  await expect.poll(() => gateway.subscribed()).toBeGreaterThan(0);
  const message = 'The skill "x" is switched on for this chat but is not available.';
  gateway.event('rootAgent.status', { messageId: 'm-missing', message, createdAt: '2026-12-30T10:00:00.000Z', role: 'system' }, 'sess-1');
  await expect(page.getByText(message)).toBeVisible();
  await page.route('**/api/notifications**', route => json(route, 200, { unread: 1, total: 1, notifications: [{
    id: 'n1', type: 'skill_unavailable', title: 'The skill "X" is no longer available to you', body: 'You had switched it on under Skills.', read: false,
    createdAt: new Date().toISOString(), metadata: { skillId: 'x', skillName: 'X' } }] }));
  await page.goto('/notifications');
  await expect(page.getByText('skill gone', { exact: true })).toBeVisible();
  await expect(page.getByRole('link', { name: /open skills/ })).toHaveAttribute('href', /^\/skills/);
});

test('Always can be set for one workspace', async ({ authenticatedPage: page }) => {
  await open(page);
  const entry = (id: string, name: string, more: object = {}) => ({ id, name, description: '', mode: 'automatic', available: true, workspaceId: null,
    alwaysEverywhere: false, alwaysWorkspaceIds: [] as string[], ...more });
  const skills = [entry('s-shared', 'Refactor code', { alwaysWorkspaceIds: ['ws-garden'] }), entry('s-merge', 'Merge requests', { workspaceId: 'ws-solar' })];
  const sent: unknown[] = [];
  await page.route('**/api/skills/usage**', route => {
    if (route.request().method() === 'GET') return json(route, 200, { skills });
    sent.push(route.request().postDataJSON());
    Object.assign(skills[0], { mode: 'always', alwaysWorkspaceIds: ['ws-garden', 'ws-solar'] });
    return json(route, 200, { saved: true });
  });
  await page.goto('/skills');
  await page.getByRole('main').getByRole('button', { name: /^▸ Skills/ }).click();
  const shared = page.getByLabel('Refactor code', { exact: true });
  await expect(page.getByText('Always on in Garden')).toBeVisible();
  await expect(shared).toHaveValue('automatic');
  await shared.selectOption({ label: 'Always in this workspace' });
  expect(sent).toEqual([]);
  await page.getByRole('button', { name: 'Save Refactor code' }).click();
  await expect(page.getByRole('button', { name: 'Saved Refactor code' })).toBeVisible();
  await expect(shared).toHaveValue('workspace');
  expect(sent).toEqual([{ skillId: 's-shared', mode: 'always', workspaceId: 'ws-solar' }]);
  // A skill of one workspace cannot be on in all of them.
  await expect(page.getByLabel('Merge requests', { exact: true }).locator('option')).toHaveText(['Automatic', 'Always in this workspace']);
  await page.screenshot({ path: test.info().outputPath('always.png') });
});
