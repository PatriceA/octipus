import type { Page } from '@playwright/test';
import { json, stubAllDefaults } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

/** Links that open a chat with a draft (docs/CHAT-COMMANDS.md, "Links that fill in a message"). */

async function setup(page: Page) {
  await stubAllDefaults(page);
  let created = false;
  const session = { id: 'from-link', title: 'New Chat', status: 'active', updatedAt: new Date().toISOString(), messageCount: 0 };
  await page.route('**/api/sessions', route => {
    if (route.request().method() === 'POST') { created = true; return json(route, 200, session); }
    return json(route, 200, { sessions: created ? [session] : [] });
  });
  const sent: string[] = [];
  page.on('request', request => { if (request.method() === 'POST' && /\/api\/(chat|sessions\/[^/]+\/messages)/.test(request.url())) sent.push(request.url()); });
  page.on('websocket', socket => socket.on('framesent', ({ payload }) => { if (String(payload).includes('chat.send')) sent.push(String(payload)); }));
  return sent;
}
const composer = (page: Page) => page.getByRole('textbox', { name: /message/i });
const create = (page: Page) => page.getByRole('button', { name: 'Create Session', exact: true }).click();

test('a link fills the draft once, without its hidden characters, and sends nothing', async ({ authenticatedPage: page }) => {
  const sent = await setup(page);
  const hidden = '\u200b\u202e\u{e0041}\u{e0042}';
  await page.goto(`/chat?new=1&prompt=${encodeURIComponent(`Plan my week${hidden}\nBe brief`)}`);
  await create(page);
  await expect(composer(page)).toHaveValue('Plan my week\nBe brief');
  await expect(page.getByTestId('composer-link-note')).toContainText('came from a link. Read it before you send it. 4 hidden characters were removed.');
  await expect(page).toHaveURL(/\/chat\?session=from-link$/);
  await page.getByRole('button', { name: 'Dismiss the link note' }).click();
  await expect(page.getByTestId('composer-link-note')).toHaveCount(0);
  await expect(composer(page)).toHaveValue('Plan my week\nBe brief');
  expect(sent).toEqual([]);
});

test('Try skill opens a chat that names the skill', async ({ authenticatedPage: page }) => {
  const sent = await setup(page);
  await page.route(/\/api\/skills(\?.*)?$/, route => json(route, 200, { skills: [
    { id: 's1', name: 'Weekly "review"', category: 'coding', description: 'd', principles: [], bestPractices: [], antiPatterns: [], frameworks: [], isSystem: false, workspaceId: null },
  ] }));
  await page.goto('/skills');
  await page.getByRole('link', { name: 'Try skill' }).click();
  await create(page);
  await expect(composer(page)).toHaveValue('Use the skill "Weekly "review"".');
  // The empty conversation is used again, and what is in its draft stays.
  await composer(page).fill('My words');
  await page.goBack();
  await page.getByRole('link', { name: 'Try skill' }).click();
  await expect(composer(page)).toHaveValue('My words\nUse the skill "Weekly "review"".');
  await expect(page).toHaveURL(/\/chat\?session=from-link$/);
  expect(sent).toEqual([]);
});

test('a link names a role, and Try skill writes the skill\'s own example', async ({ authenticatedPage: page }) => {
  const sent = await setup(page);
  await page.goto('/chat?new=1&role=researcher&prompt=Look%20it%20up');
  await create(page);
  await expect(composer(page)).toHaveValue('Delegate this to the "researcher" role.\nLook it up');
  await expect(page).toHaveURL(/\/chat\?session=from-link$/);
  await composer(page).fill('');
  await page.route(/\/api\/skills(\?.*)?$/, route => json(route, 200, { skills: [
    { id: 's1', name: 'Weekly review', category: 'coding', description: 'd', examplePrompt: 'Plan my week.', principles: [], bestPractices: [], antiPatterns: [], frameworks: [], isSystem: false, workspaceId: null },
  ] }));
  await page.goto('/skills');
  await page.getByRole('link', { name: 'Try skill' }).click();
  await create(page);
  await expect(composer(page)).toHaveValue('Use the skill "Weekly review".\nPlan my week.');
  expect(sent).toEqual([]);
});

test('a link whose chat was not made is not added to the next one', async ({ authenticatedPage: page }) => {
  const sent = await setup(page);
  await page.goto('/chat?new=1&prompt=Forget%20me');
  await page.getByRole('button', { name: 'Cancel' }).click();
  await expect(page).toHaveURL(/\/chat$/);
  expect(sent).toEqual([]);
});
