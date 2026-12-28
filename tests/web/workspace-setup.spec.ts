import AxeBuilder from '@axe-core/playwright';
import type { Page, Route } from '@playwright/test';
import type { WorkspaceModel, WorkspaceProject } from '../../src/shared/workspace-project';
import { json, workspaceProject, workspaceRepo } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';
import { openProject, threadList } from './fixtures/threads';

const app = workspaceRepo('/srv/app', { isDefault: true, baseBranch: 'main' });
const docs = workspaceRepo('/srv/docs');
const gone = workspaceRepo('/srv/old', { available: false, reason: 'The folder does not exist' });
const RULES = 'Use tabs.\nRun the tests before you finish.';

const MODEL_OPTIONS = {
  topics: [
    { topic: 'build', label: 'Build', primary: 'house-coder', backup: 'house-spare', executor: null, slots: ['primary', 'backup', 'executor'] },
    { topic: 'everyday', label: 'Everyday', primary: 'house-chat', backup: null, executor: null, slots: ['primary', 'backup', 'executor'] },
    { topic: 'background', label: 'Background', primary: null, backup: null, executor: null, slots: ['primary'] },
  ],
  roles: [{ role: 'general', topic: 'everyday' }, { role: 'coding', topic: 'build' }, { role: 'writing', topic: 'everyday' }],
  models: ['house-chat', 'house-coder', 'big-model', 'small-model'].map(name => ({ name, modelId: name, provider: 'openai' })),
};
const setModel = (more: Partial<WorkspaceModel>): WorkspaceModel => ({ scope: 'topic', name: 'build', slot: 'primary', modelName: 'big-model', available: true, reason: null, ...more });
const field = (page: Page, name: string) => page.getByRole('combobox', { name, exact: true });

interface Put { path: string; body: { expectedRevision: number; instructions?: string; repos?: { rootPath: string; baseBranch: string | null; isDefault: boolean }[]; models?: { scope: 'topic' | 'role'; name: string; slot: 'primary' | 'backup' | 'executor'; modelName: string }[] } }
type Before = (put: Put, route: Route) => Promise<'handled' | void> | 'handled' | void;

/** The setups the server has. A PUT replaces the given parts, or is refused on another revision, as the real one does. */
async function serve(page: Page, start: Partial<WorkspaceProject> = {}, before?: Before) {
  await stubGateway(page);
  await openProject(page);
  const state = new Map(['ws-1', 'ws-solar', 'ws-garden'].map(id => [id, workspaceProject(id)]));
  const saved = { ...workspaceProject('ws-solar'), ...(Object.keys(start).length ? { revision: 1, updatedAt: '2026-12-20T10:00:00.000Z' } : {}), ...start };
  state.set('ws-solar', saved);
  const puts: Put[] = [];
  await page.route('**/api/me/workspaces/*/project', async route => {
    const path = new URL(route.request().url()).pathname;
    const id = path.split('/').at(-2)!;
    if (route.request().method() === 'PUT') {
      const put: Put = { path, body: route.request().postDataJSON() };
      puts.push(put);
      if (await before?.(put, route) === 'handled') return;
      const now = state.get(id)!;
      if (put.body.expectedRevision !== now.revision) return json(route, 409, { error: 'These settings were changed since you opened them. Reload them and make your change again.', code: 'revision_conflict' });
      state.set(id, {
        ...now, revision: now.revision + 1, updatedAt: new Date().toISOString(), instructions: put.body.instructions ?? now.instructions,
        repos: put.body.repos?.map(repo => ({ ...workspaceRepo(repo.rootPath), ...now.repos.find(old => old.rootPath === repo.rootPath), ...repo })) ?? now.repos,
        models: put.body.models?.map(model => ({ available: true, reason: null, ...now.models.find(old => old.name === model.name && old.slot === model.slot && old.modelName === model.modelName), ...model })) ?? now.models,
      });
    }
    return json(route, 200, state.get(id));
  });
  await page.route('**/api/me/workspaces/*/model-options', route => json(route, 200, MODEL_OPTIONS));
  await page.route('**/api/workspace/repos', route => json(route, 200, {
    repos: [{ id: 'r1', name: 'app', kind: 'node', languages: [], path: '/srv/app', hasAgentsMd: false, dependents: 0, dependencies: 0, lastScannedAt: null },
      { id: 'r2', name: 'docs', kind: 'node', languages: [], path: '/srv/docs', hasAgentsMd: false, dependents: 0, dependencies: 0, lastScannedAt: null }],
    ambiguousPackages: [], edges: [],
  }));
  await page.route('**/api/workspace/repositories', route => json(route, 200, { repositories: [
    { name: 'docs', path: '/srv/docs', isGit: true }, { name: 'new', path: '/srv/home/new', isGit: true }, { name: 'pictures', path: '/srv/home/pictures', isGit: false },
  ] }));
  return { state, puts, elsewhere: (part: Partial<WorkspaceProject>) => {
    const now = state.get('ws-solar')!;
    state.set('ws-solar', { ...now, ...part, revision: now.revision + 1 });
  } };
}
async function openSetup(page: Page, ...args: [Partial<WorkspaceProject>?, Before?]) {
  const server = await serve(page, ...args);
  await page.goto('/workspace-setup');
  await expect(text(page)).toBeVisible();
  return server;
}
function held() {
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  return { gate, release };
}
const text = (page: Page) => page.getByRole('textbox', { name: 'Instructions' });
const save = (page: Page) => page.getByRole('button', { name: 'Save', exact: true });
const repos = (page: Page) => page.getByRole('list', { name: 'Repositories' }).getByRole('listitem');
const main = (page: Page) => page.getByRole('combobox', { name: 'Default repository' });
const conflict = (page: Page) => page.getByRole('alert').filter({ hasText: 'This setup was changed elsewhere' });
const go = async (page: Page, name: string) => {
  await page.getByRole('button', { name: /Switch workspace/ }).click();
  await page.getByRole('dialog', { name: 'Workspaces' }).getByText(name, { exact: true }).click();
};

test('the setup is one click from the project home, and saved instructions are there again', async ({ authenticatedPage: page }) => {
  const { puts } = await serve(page);
  await page.goto('/');
  await page.getByRole('link', { name: 'Workspace setup' }).click();
  await expect(page).toHaveURL('/workspace-setup');
  await expect(page.getByText('For Solar map. Instructions and repositories apply to new conversations')).toBeVisible();
  await expect(save(page)).toBeDisabled();
  await expect(page.getByText('0 of 16,000 characters')).toBeVisible();
  await text(page).fill(RULES);
  await expect(page.getByText('Unsaved changes.')).toBeVisible();
  await page.keyboard.press('Tab');
  await save(page).press('Enter');
  const saved = page.getByText('Saved. New conversations use it.');
  await expect(saved).toBeFocused();
  await expect(save(page)).toBeDisabled();
  // Only what was changed is sent.
  expect(puts).toEqual([{ path: '/api/me/workspaces/ws-solar/project', body: { expectedRevision: 0, instructions: RULES } }]);
  await page.reload();
  await expect(text(page)).toHaveValue(RULES);
  await expect(page.getByText('Unsaved changes.')).toHaveCount(0);
  await page.getByRole('link', { name: 'Project home' }).last().click();
  await expect(page.getByRole('heading', { name: 'Solar map', level: 1 })).toBeVisible();
});

test('the workspace menu opens the setup too, for an own workspace only', async ({ authenticatedPage: page }) => {
  await serve(page, { instructions: RULES });
  await page.route('**/api/spaces', route => json(route, 200, { spaces: [{ id: 'sp-1', name: 'Team', slug: 'team', role: 'owner', memberCount: 2, archivedAt: null, createdBy: 'e2e-user-id', createdAt: '2026-12-01T00:00:00Z', funding: 'own', sponsorUserId: null, sponsorModels: [] }] }));
  await page.goto('/notifications');
  await page.getByRole('button', { name: /Switch workspace/ }).click();
  await page.getByRole('button', { name: 'set up Solar map…' }).click();
  await expect(text(page)).toHaveValue(RULES);
  await go(page, 'Team');
  await expect(page.getByText('Only your own workspaces have a setup. Team is shared.')).toBeVisible();
  await expect(text(page)).toHaveCount(0);
  await page.getByRole('button', { name: /Switch workspace/ }).click();
  await expect(page.getByRole('button', { name: /^set up / })).toHaveCount(0);
});

test('a setup that cannot be loaded says why and can be tried again', async ({ authenticatedPage: page }) => {
  await serve(page, { instructions: RULES });
  let broken = true;
  await page.route('**/api/me/workspaces/ws-solar/project', route => broken ? json(route, 500, { error: 'Database is away' }) : route.fallback());
  await page.goto('/workspace-setup');
  await expect(page.getByRole('alert')).toContainText('Database is away');
  await expect(text(page)).toHaveCount(0);
  broken = false;
  await page.getByRole('button', { name: 'Retry' }).click();
  await expect(text(page)).toHaveValue(RULES);
});

test('too long a text is counted, not cut, and cannot be saved', async ({ authenticatedPage: page }) => {
  await openSetup(page);
  await text(page).fill('a'.repeat(15_998) + '🌱');
  await expect(page.getByText('16,000 of 16,000 characters')).toBeVisible();
  await expect(save(page)).toBeEnabled();
  await text(page).fill('a'.repeat(16_012));
  await expect(page.getByRole('alert')).toHaveText('Too long by 12 characters. Shorten it to save.');
  await expect(text(page)).toHaveAttribute('aria-invalid', 'true');
  await expect(save(page)).toBeDisabled();
  expect(await text(page).inputValue()).toHaveLength(16_012);
});

test('what the server refuses is shown, and the text stays', async ({ authenticatedPage: page }) => {
  let refuse = true;
  await openSetup(page, { repos: [app] }, (_put, route) => refuse ? json(route, 400, { error: 'main..dev is not a valid branch name', code: 'invalid_branch' }).then(() => 'handled' as const) : undefined);
  await repos(page).getByRole('textbox', { name: 'Base branch of app (optional)' }).fill('main..dev');
  await save(page).click();
  await expect(page.getByRole('alert')).toHaveText('main..dev is not a valid branch name');
  await expect(save(page)).toBeFocused();
  await expect(repos(page).getByRole('textbox')).toHaveValue('main..dev');
  refuse = false;
  await repos(page).getByRole('textbox').fill('dev');
  await expect(page.getByRole('alert')).toHaveCount(0);
  await save(page).click();
  await expect(page.getByText('Saved. New conversations use it.')).toBeVisible();
});

test('repositories are added from the known ones or by path, and the default is chosen', async ({ authenticatedPage: page }) => {
  const { puts } = await openSetup(page);
  const add = page.getByRole('button', { name: 'Add repository' });
  await add.press('Enter');
  const known = page.getByRole('combobox', { name: 'Repository', exact: true });
  await expect(known).toBeFocused();
  await expect(known.getByRole('option')).toHaveText(['Choose a repository', 'app · /srv/app', 'docs · /srv/docs', 'new · /srv/home/new', 'Another folder…']);
  await known.selectOption('/srv/app');
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(add).toBeFocused();
  await expect(page.getByText('app is added as the default. Save to keep it.')).toBeVisible();

  await add.click();
  await expect(known.getByRole('option', { name: /^app/ })).toHaveCount(0);
  await known.selectOption('Another folder…');
  const path = page.getByRole('textbox', { name: 'Folder on the server' });
  await expect(path).toBeFocused();
  await path.fill('/srv/app/');
  await path.press('Enter');
  await expect(page.getByRole('alert')).toHaveText('This repository is already in the list.');
  await path.fill(' /data/site ');
  await path.press('Enter');
  await expect(repos(page)).toHaveCount(2);
  await add.click();
  await page.keyboard.press('Escape');
  await expect(add).toBeFocused();

  await repos(page).nth(1).getByRole('textbox', { name: 'Base branch of site (optional)' }).fill('dev');
  await main(page).selectOption('site');
  await expect(repos(page).nth(1)).toContainText('Default');
  await save(page).click();
  await expect(page.getByText('Saved. New conversations use it.')).toBeVisible();
  expect(puts.map(put => put.body)).toEqual([{ expectedRevision: 0, repos: [
    { rootPath: '/srv/app', baseBranch: null, isDefault: false }, { rootPath: '/data/site', baseBranch: 'dev', isDefault: true },
  ] }]);
});

test('removing keeps the keyboard in the list and says when the default is gone', async ({ authenticatedPage: page }) => {
  const { puts } = await openSetup(page, { instructions: RULES, repos: [app, docs, gone] });
  await page.getByRole('button', { name: 'Remove app' }).press('Enter');
  await expect(page.getByRole('button', { name: 'Remove docs' })).toBeFocused();
  await expect(page.getByText('app is removed. There is no default repository now. Save to keep it that way.')).toBeVisible();
  await expect(main(page)).toHaveValue('');
  await expect(page.getByText('New threads and sessions start without a project folder.')).toBeVisible();
  await page.getByRole('button', { name: 'Remove old' }).click();
  await expect(page.getByRole('button', { name: 'Remove docs' })).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page.getByRole('button', { name: 'Add repository' })).toBeFocused();
  await expect(page.getByText('No repositories yet.')).toBeVisible();
  await save(page).click();
  await expect.poll(() => puts.map(put => put.body)).toEqual([{ expectedRevision: 1, repos: [] }]);
});

test('a repository that is not available shows the reason and may stay', async ({ authenticatedPage: page }) => {
  const { puts } = await openSetup(page, { repos: [{ ...gone, isDefault: true }, docs] });
  await expect(repos(page).first()).toContainText('Not available');
  await expect(repos(page).first()).toContainText('The folder does not exist');
  await expect(page.getByText('This one is not available, so new threads cannot start there.')).toBeVisible();
  await main(page).selectOption('docs');
  await save(page).click();
  await expect.poll(() => puts[0]?.body.repos?.map(repo => [repo.rootPath, repo.isDefault])).toEqual([['/srv/old', false], ['/srv/docs', true]]);
});

test('each topic shows the general setting, and can have models of its own', async ({ authenticatedPage: page }) => {
  const { puts } = await openSetup(page);
  const primary = field(page, 'Build: Primary');
  await expect(primary.locator('option:checked')).toHaveText('General setting (house-coder)');
  await expect(field(page, 'Build: Backup').locator('option:checked')).toHaveText('General setting (house-spare)');
  await expect(field(page, 'Build: Executor').locator('option:checked')).toHaveText('General setting (none)');
  await primary.selectOption('big-model');
  await field(page, 'Build: Executor').selectOption('small-model');
  await save(page).press('Enter');
  await expect(page.getByText('Saved. The models apply from the next message.')).toBeFocused();
  // Only what was changed is sent.
  expect(puts.map(put => put.body)).toEqual([{ expectedRevision: 0, models: [
    { scope: 'topic', name: 'build', slot: 'primary', modelName: 'big-model' }, { scope: 'topic', name: 'build', slot: 'executor', modelName: 'small-model' },
  ] }]);
  await page.reload();
  await expect(primary).toHaveValue('big-model');
  // Back to the general setting: no entry is left for it.
  await primary.selectOption('');
  await save(page).click();
  await expect.poll(() => puts.at(-1)!.body.models).toEqual([{ scope: 'topic', name: 'build', slot: 'executor', modelName: 'small-model' }]);
});

test('background jobs have a primary only', async ({ authenticatedPage: page }) => {
  const { puts } = await openSetup(page);
  const row = page.getByRole('list', { name: 'Models by topic' }).getByRole('listitem').filter({ has: page.getByRole('heading', { name: 'Background' }) });
  await expect(row).toContainText('no backup and no executor');
  await expect(row).toContainText('a model here turns them on in this workspace, and they use tokens');
  await expect(row.getByRole('combobox')).toHaveCount(1);
  await expect(page.getByText('The backup steps in for agents and pipeline steps when their model fails, not for the chat\'s own answer.')).toBeVisible();
  await field(page, 'Background: Primary').selectOption('small-model');
  await save(page).click();
  await expect.poll(() => puts.at(-1)?.body.models).toEqual([{ scope: 'topic', name: 'background', slot: 'primary', modelName: 'small-model' }]);
});

test('a role gets a model by keyboard, and loses it again', async ({ authenticatedPage: page }) => {
  const { puts } = await openSetup(page);
  const add = page.getByRole('button', { name: 'Set a model for a role' });
  await add.press('Enter');
  const form = page.getByRole('form', { name: 'Set a model for a role' });
  await expect(form.getByRole('combobox', { name: 'Role' })).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(add).toBeFocused();
  await add.press('Enter');
  await form.getByRole('combobox', { name: 'Role' }).selectOption('writing');
  await expect(form.getByRole('button', { name: 'Add' })).toBeDisabled();
  await form.getByRole('combobox', { name: 'Model' }).selectOption('big-model');
  await form.getByRole('button', { name: 'Add' }).press('Enter');
  await expect(add).toBeFocused();
  await expect(field(page, 'Model of the role writing')).toHaveValue('big-model');
  await save(page).click();
  await expect.poll(() => puts.at(-1)?.body.models).toEqual([{ scope: 'role', name: 'writing', slot: 'primary', modelName: 'big-model' }]);
  // It is not offered twice.
  await add.click();
  await expect(form.getByRole('combobox', { name: 'Role' }).locator('option')).toHaveText(['Choose a role', 'general (the chat itself)', 'coding']);
  await form.getByRole('button', { name: 'Cancel' }).click();
  await page.getByRole('button', { name: 'Remove the model of the role writing' }).press('Enter');
  await expect(add).toBeFocused();
  await expect(page.getByText('The role writing uses the model of its topic.')).toBeVisible();
  await save(page).click();
  await expect.poll(() => puts.at(-1)?.body.models).toEqual([]);
});

test('a model that cannot be used any more is named with the reason', async ({ authenticatedPage: page }) => {
  await openSetup(page, { models: [setModel({ modelName: 'old-model', available: false, reason: "The model 'old-model' is turned off." })] });
  const primary = field(page, 'Build: Primary');
  await expect(primary.locator('option:checked')).toHaveText('old-model (not available)');
  await expect(primary).toHaveAccessibleDescription(/The model 'old-model' is turned off\. Agents that need it fail/);
  await expect(primary).toHaveAttribute('aria-invalid', 'true');
  await primary.selectOption('big-model');
  await expect(page.getByText('is turned off')).toHaveCount(0);
});

test('an unusable background model says that its jobs do not run', async ({ authenticatedPage: page }) => {
  await openSetup(page, { models: [setModel({ name: 'background', modelName: 'old-model', available: false, reason: "The model 'old-model' is turned off." })] });
  await expect(field(page, 'Background: Primary')).toHaveAccessibleDescription(/is turned off\. These jobs do not run until you choose another one\.$/);
});

test('models changed elsewhere are shown before they are replaced', async ({ authenticatedPage: page }) => {
  const { elsewhere } = await openSetup(page);
  await field(page, 'Build: Primary').selectOption('big-model');
  elsewhere({ models: [setModel({ slot: 'backup', modelName: 'small-model' })] });
  await save(page).click();
  await conflict(page).getByText('Show the other version').click();
  await expect(conflict(page).getByRole('listitem')).toHaveText(['build, backup: small-model']);
  await conflict(page).getByRole('button', { name: 'Drop mine and load the other' }).click();
  await expect(field(page, 'Build: Primary')).toHaveValue('');
  await expect(field(page, 'Build: Backup')).toHaveValue('small-model');
});

test('without the choice of models the rest of the setup still works', async ({ authenticatedPage: page }) => {
  await serve(page);
  let broken = true;
  await page.route('**/api/me/workspaces/ws-solar/model-options', route => broken ? json(route, 500, { error: 'Database is away' }) : route.fallback());
  await page.goto('/workspace-setup');
  await expect(page.getByRole('alert')).toContainText('The models could not be loaded. Database is away');
  await text(page).fill(RULES);
  await save(page).click();
  await expect(page.getByText('Saved. New conversations use it.')).toBeVisible();
  broken = false;
  await page.getByRole('button', { name: 'Retry' }).click();
  await expect(field(page, 'Build: Primary')).toBeVisible();
});

test('the models fit a phone', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 360, height: 740 });
  await openSetup(page, { models: [setModel({}), setModel({ scope: 'role', name: 'writing', modelName: 'a-model-with-a-very-long-name-that-does-not-fit-on-a-phone-at-all', available: false, reason: 'It was removed.' })] });
  await field(page, 'Model of the role writing').scrollIntoViewIfNeeded();
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(360);
  for (const select of await page.getByRole('region', { name: 'Models', exact: true }).getByRole('combobox').all()) {
    const box = (await select.boundingBox())!;
    expect(box.x >= 0 && box.x + box.width <= 360).toBe(true);
  }
  const { violations } = await new AxeBuilder({ page }).include('.workspace-setup').analyze();
  expect(violations).toEqual([]);
});

test('a change made elsewhere is never overwritten without asking', async ({ authenticatedPage: page }) => {
  const { state, puts, elsewhere } = await openSetup(page, { instructions: RULES, repos: [app] });
  elsewhere({ instructions: 'From the phone.', repos: [app, docs] });
  await text(page).fill('From the desk.');
  await save(page).click();
  await expect(conflict(page)).toBeVisible();
  await expect(page.getByRole('heading', { name: 'This setup was changed elsewhere' })).toBeFocused();
  await expect(text(page)).toHaveValue('From the desk.');
  await expect(save(page)).toBeDisabled();
  await conflict(page).getByText('Show the other version').click();
  await expect(conflict(page).getByLabel('Instructions saved elsewhere')).toHaveText('From the phone.');
  expect(state.get('ws-solar')!.instructions).toBe('From the phone.');

  await page.getByRole('button', { name: 'Keep mine' }).click();
  await expect(conflict(page)).toHaveCount(0);
  await expect(save(page)).toBeFocused();
  await save(page).click();
  await expect(page.getByText('Saved. New conversations use it.')).toBeVisible();
  // What was not edited here stays as it was saved elsewhere.
  expect(puts.at(-1)!.body).toEqual({ expectedRevision: 2, instructions: 'From the desk.' });
  await expect(repos(page)).toHaveCount(2);

  elsewhere({ instructions: 'From the phone again.' });
  await text(page).fill('From the desk again.');
  await save(page).click();
  await page.getByRole('button', { name: 'Drop mine and load the other' }).click();
  await expect(text(page)).toHaveValue('From the phone again.');
  await expect(text(page)).toBeFocused();
  await expect(save(page)).toBeDisabled();
  expect(state.get('ws-solar')!.instructions).toBe('From the phone again.');
});

test('a save whose first answer was lost is no conflict', async ({ authenticatedPage: page }) => {
  let lose = true;
  const { state, puts } = await openSetup(page, {}, async (put, route) => {
    if (!lose) return;
    lose = false;
    // Saved, but the answer does not arrive: the request goes out again by itself.
    state.set('ws-solar', { ...state.get('ws-solar')!, instructions: put.body.instructions ?? '', revision: 1 });
    await route.abort('connectionreset');
    return 'handled';
  });
  await text(page).fill(RULES);
  await save(page).click();
  await expect(page.getByText('Saved. New conversations use it.')).toBeVisible();
  await expect(conflict(page)).toHaveCount(0);
  await expect(text(page)).toHaveValue(RULES);
  expect(puts).toHaveLength(2);
});

test('unsaved text survives leaving, a reload and a change elsewhere, and can be discarded', async ({ authenticatedPage: page }) => {
  const { elsewhere } = await openSetup(page, { instructions: RULES });
  await text(page).fill('Half a thought');
  await page.getByRole('link', { name: 'Project home' }).last().click();
  await page.getByRole('link', { name: 'Workspace setup' }).click();
  await expect(text(page)).toHaveValue('Half a thought');
  await page.reload();
  await expect(text(page)).toHaveValue('Half a thought');
  await page.getByRole('button', { name: 'Discard changes' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Keep editing' }).click();
  await expect(text(page)).toHaveValue('Half a thought');
  await page.getByRole('button', { name: 'Discard changes' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Discard changes' }).click();
  await expect(text(page)).toHaveValue(RULES);
  await expect(text(page)).toBeFocused();

  await text(page).fill('Another half');
  elsewhere({ instructions: 'From the phone.' });
  await page.reload();
  await expect(conflict(page)).toBeVisible();
  await expect(text(page)).toHaveValue('Another half');
});

test('typing goes on while a save is under way', async ({ authenticatedPage: page }) => {
  const { gate, release } = held();
  const { state, puts } = await openSetup(page, {}, () => gate);
  await text(page).fill('One');
  await save(page).click();
  await expect(page.getByRole('button', { name: 'Saving…' })).toBeDisabled();
  await text(page).press('End');
  await page.keyboard.type(' two');
  release();
  await expect(save(page)).toBeEnabled();
  await expect(text(page)).toHaveValue('One two');
  await expect(text(page)).toBeFocused();
  expect(state.get('ws-solar')!.instructions).toBe('One');
  await save(page).click();
  await expect.poll(() => puts.at(-1)!.body).toEqual({ expectedRevision: 1, instructions: 'One two' });
});

test('a save and unsaved text stay with the workspace they were made in', async ({ authenticatedPage: page }) => {
  let { gate, release } = held();
  let refuse = false;
  const { state, puts } = await openSetup(page, {}, async (_put, route) => {
    await gate;
    if (refuse) { await json(route, 500, { error: 'Disk is full' }); return 'handled'; }
  });
  await text(page).fill('Only for the solar map');
  await save(page).click();
  await expect.poll(() => puts.length).toBe(1);
  await go(page, 'Garden');
  await expect(page.getByText('For Garden.')).toBeVisible();
  await expect(text(page)).toHaveValue('');
  await expect(save(page)).toBeDisabled();
  let answered = page.waitForResponse(response => response.request().method() === 'PUT');
  release();
  await answered;
  await text(page).fill('Only for the garden');
  await expect(page.getByText('Saved.')).toHaveCount(0);
  await go(page, 'Solar map');
  await expect(text(page)).toHaveValue('Only for the solar map');
  await expect(save(page)).toBeDisabled();
  await expect(conflict(page)).toHaveCount(0);

  // One that fails meanwhile: the text and the reason wait where they belong.
  ({ gate, release } = held());
  refuse = true;
  await text(page).fill('A second rule');
  await save(page).click();
  await expect.poll(() => puts.length).toBe(2);
  await go(page, 'Garden');
  await expect(text(page)).toHaveValue('Only for the garden');
  answered = page.waitForResponse(response => response.request().method() === 'PUT');
  release();
  await answered;
  await expect(page.getByRole('alert')).toHaveCount(0);
  await go(page, 'Solar map');
  await expect(text(page)).toHaveValue('A second rule');
  await expect(page.getByRole('alert')).toHaveText('Disk is full');
  expect(puts.map(put => put.path)).toEqual(Array(2).fill('/api/me/workspaces/ws-solar/project'));
  expect(state.get('ws-garden')).toEqual(workspaceProject('ws-garden'));
});

// ── where a thread and a session start ──────────────────────────────────

const request = (page: Page) => page.getByRole('textbox', { name: 'What should be done?' });
const folder = (page: Page) => page.getByRole('combobox', { name: 'Project folder' });
const startThread = (page: Page) => page.getByRole('button', { name: 'Start thread' });
/** The project home with the form for a new thread open. */
async function openForm(page: Page, start: Partial<WorkspaceProject>, lost: () => boolean = () => false) {
  const server = await serve(page, start);
  const posts: { title: string; request: string; projectPath?: string | null; requestKey: string }[] = [];
  await page.route('**/api/companion/threads?*', route => json(route, 200, threadList([])));
  await page.route('**/api/companion/threads', route => {
    const body = route.request().postDataJSON();
    posts.push(body);
    return lost() ? route.abort('connectionreset') : json(route, 200, { id: 'new', sessionId: 'session-new', actionId: 'a', title: body.title, state: 'active', revision: 1 });
  });
  await page.goto('/');
  await page.getByRole('button', { name: 'New thread' }).click();
  return { ...server, posts };
}

test('a thread starts in the default repository, another one, or none', async ({ authenticatedPage: page }) => {
  const { posts } = await openForm(page, { repos: [docs, app, gone] });
  await expect(folder(page)).toHaveValue('/srv/app');
  await expect(folder(page).getByRole('option')).toHaveText(['docs', 'app · default', 'old · not available', 'No project folder']);
  await expect(folder(page).getByRole('option', { name: /^old/ })).toBeDisabled();
  for (const choice of [null, '/srv/docs', '']) {
    if (choice !== null) {
      await page.getByRole('button', { name: 'New thread' }).click();
      // The choice was for one thread.
      await expect(folder(page)).toHaveValue('/srv/app');
      await folder(page).selectOption(choice);
    }
    await request(page).fill('Paint the fence');
    await startThread(page).click();
    await expect(request(page)).toHaveCount(0);
  }
  expect(posts.map(post => post.projectPath)).toEqual(['/srv/app', '/srv/docs', null]);
});

test('without repositories a thread has no folder, and a retry stays the same request when some are added', async ({ authenticatedPage: page }) => {
  let lost = true;
  const { posts, elsewhere } = await openForm(page, {}, () => lost);
  await request(page).fill('Paint the fence');
  await startThread(page).click();
  await expect(page.getByRole('alert')).toContainText('does not start it twice');
  await expect(folder(page)).toHaveCount(0);
  elsewhere({ repos: [app] });
  await page.getByRole('link', { name: 'To-dos', exact: true }).last().click();
  await expect(page.getByRole('heading', { name: 'My Day' })).toBeVisible();
  await page.goBack();
  await expect(folder(page)).toHaveValue('');
  lost = false;
  await startThread(page).click();
  await expect(request(page)).toHaveCount(0);
  expect(posts.map(post => post.projectPath)).toEqual([null, null]);
  expect(posts[1]!.requestKey).toBe(posts[0]!.requestKey);
});

test('the folder is part of the request, so another one gets another key', async ({ authenticatedPage: page }) => {
  let lost = true;
  const { posts, elsewhere } = await openForm(page, { repos: [app, docs] }, () => lost);
  const send = async () => {
    const before = posts.length;
    await startThread(page).click();
    await expect.poll(() => posts.length).toBe(before + 1);
    if (lost) await expect(page.getByRole('alert')).toContainText('does not start it twice');
  };
  await request(page).fill('Paint the fence');
  await send();
  await folder(page).selectOption('docs');
  await send();
  await folder(page).selectOption('No project folder');
  await send();
  // Another default from elsewhere does not turn the retry into another thread.
  await folder(page).selectOption('/srv/app');
  elsewhere({ repos: [{ ...docs, isDefault: true }] });
  await page.getByRole('link', { name: 'To-dos', exact: true }).last().click();
  await expect(page.getByRole('heading', { name: 'My Day' })).toBeVisible();
  await page.goBack();
  await expect(folder(page).getByRole('option', { name: 'app · not in the workspace setup' })).toBeAttached();
  await expect(folder(page)).toHaveValue('/srv/app');
  lost = false;
  await send();
  expect(posts.map(post => post.projectPath)).toEqual(['/srv/app', '/srv/docs', null, '/srv/app']);
  const keys = posts.map(post => post.requestKey);
  expect(new Set(keys.slice(0, 3)).size).toBe(3);
  expect(keys[3]).toBe(keys[0]);
});

test('a default folder that is not available is not left out quietly', async ({ authenticatedPage: page }) => {
  await openForm(page, { repos: [{ ...gone, isDefault: true }, docs] });
  await expect(folder(page)).toHaveValue('/srv/old');
  await expect(folder(page)).toHaveAccessibleDescription('This folder is not available: The folder does not exist. Choose another one.');
});

test('a thread does not start before the project folders are known', async ({ authenticatedPage: page }) => {
  let broken = true;
  await serve(page, { repos: [app] });
  await page.route('**/api/companion/threads?*', route => json(route, 200, threadList([])));
  await page.route('**/api/me/workspaces/ws-solar/project', route => broken ? json(route, 500, { error: 'Database is away' }) : route.fallback());
  await page.goto('/');
  await page.getByRole('button', { name: 'New thread' }).click();
  await request(page).fill('Paint the fence');
  await expect(page.getByRole('alert')).toContainText('The project folders could not be loaded. Database is away');
  await expect(startThread(page)).toBeDisabled();
  broken = false;
  await page.getByRole('alert').getByRole('button', { name: 'Retry' }).click();
  await expect(folder(page)).toHaveValue('/srv/app');
  await expect(startThread(page)).toBeEnabled();
});

/** The dialog for a new session; what it creates lands in `created`. */
async function openDialog(page: Page, start: Partial<WorkspaceProject>) {
  const server = await serve(page, start);
  const created: unknown[] = [];
  await page.route('**/api/workspace', route => json(route, 200, { rootPath: '/srv/home', additionalPaths: [] }));
  await page.route('**/api/tools/filesystem/tools/list_directory/execute', route => json(route, 200, { result: { entries: [{ name: 'new', isDirectory: true }] } }));
  await page.route('**/api/sessions', route => {
    if (route.request().method() !== 'POST') return route.fallback();
    created.push(route.request().postDataJSON().context);
    return json(route, 200, { id: 'sess-new', title: 'New chat', updatedAt: new Date().toISOString(), messageCount: 0, status: 'active' });
  });
  await page.goto('/chat?new=1');
  return { ...server, created };
}
const create = (page: Page) => page.getByRole('button', { name: 'Create Session', exact: true });
const pinned = (page: Page) => page.getByRole('textbox', { name: 'Project folder' });

test('a new session starts with the default repository', async ({ authenticatedPage: page }) => {
  const { created } = await openDialog(page, { repos: [app, docs] });
  await expect(pinned(page)).toHaveValue('/srv/app');
  await create(page).click();
  await expect.poll(() => created).toEqual([{ devMode: true, projectPath: '/srv/app', projectName: 'app' }]);
});

test('the preselected repository can be changed', async ({ authenticatedPage: page }) => {
  const { created } = await openDialog(page, { repos: [app, docs] });
  await page.getByRole('button', { name: 'Remove project folder' }).click();
  await expect(pinned(page)).toHaveValue('');
  await expect(pinned(page)).toBeFocused();
  await expect(create(page)).toBeDisabled();
  await page.getByRole('button', { name: /^docs/ }).click();
  await create(page).click();
  await expect.poll(() => created).toEqual([{ devMode: true, projectPath: '/srv/docs', projectName: 'docs' }]);
});

test('a normal session has no folder, and one that is not available cannot be used', async ({ authenticatedPage: page }) => {
  const { created } = await openDialog(page, { repos: [{ ...gone, isDefault: true }] });
  await expect(page.getByText('This folder is not available: The folder does not exist.')).toBeVisible();
  await expect(create(page)).toBeDisabled();
  await page.getByRole('button', { name: /^Normal/ }).click();
  await create(page).click();
  await expect.poll(() => created).toEqual([{}]);
});

for (const [size, viewport] of [['desktop', { width: 1440, height: 1000 }], ['phone', { width: 390, height: 844 }], ['small phone', { width: 320, height: 640 }]] as const) {
  for (const colorScheme of ['dark', 'light'] as const) {
    test(`the setup fits a ${size} in ${colorScheme}`, async ({ authenticatedPage: page }) => {
      await page.setViewportSize(viewport);
      await page.emulateMedia({ reducedMotion: 'reduce' });
      await page.addInitScript(theme => localStorage.setItem('octipus-theme', theme), colorScheme);
      const long = workspaceRepo(`/srv/${'a-long-folder-name/'.repeat(6)}site`, { name: 'site' });
      const { elsewhere } = await openSetup(page, { instructions: RULES, repos: [app, long, gone] });
      const check = async () => {
        expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
        expect(await page.getByRole('main').evaluate(node => node.scrollWidth <= node.clientWidth + 1)).toBe(true);
        const audit = await new AxeBuilder({ page }).include('.workspace-setup').analyze();
        expect(audit.violations, JSON.stringify(audit.violations.map(v => [v.id, v.nodes.map(n => n.html)]))).toEqual([]);
      };
      await page.getByRole('button', { name: 'Add repository' }).click();
      await page.getByRole('combobox', { name: 'Repository', exact: true }).selectOption('Another folder…');
      await check();
      elsewhere({ instructions: 'From the phone. '.repeat(40) });
      await text(page).fill('b'.repeat(200));
      await save(page).click();
      await conflict(page).getByText('Show the other version').click();
      await check();
    });
  }
}
