import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import type { Page } from '@playwright/test';

async function openCode(page: Page) {
  await page.route('**/api/sessions/*/messages**', route => json(route, 200, { messages: [{ id: 'code', role: 'assistant',
    content: 'Run this:\n\n```bash\nnpm ci\nnpm test\n```', createdAt: '2026-09-22T10:00:00Z' }] }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
}

test('a code block is copied over plain http, where the browser has no clipboard API', async ({ authenticatedPage: page }) => {
  await page.addInitScript(() => Object.defineProperty(navigator, 'clipboard', { value: undefined }));
  await openCode(page);
  const copy = page.getByRole('button', { name: 'Copy code' });
  await copy.click();
  await expect(copy).toHaveText('Copied');
  const composer = page.locator('.session-prompt-input textarea');
  await composer.focus();
  await page.keyboard.press('ControlOrMeta+v');
  await expect(composer).toHaveValue(/npm ci\nnpm test/);
});

test('a copy the browser refuses says so', async ({ authenticatedPage: page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', { value: undefined });
    document.execCommand = () => false;
  });
  await openCode(page);
  const copy = page.getByRole('button', { name: 'Copy code' });
  await copy.click();
  await expect(copy).toHaveText('Could not copy');
});

test('a whole answer is copied as Markdown', async ({ authenticatedPage: page }) => {
  await page.addInitScript(() => Object.defineProperty(navigator, 'clipboard', { value: undefined }));
  await openCode(page);
  const copy = page.getByRole('button', { name: 'Copy answer' });
  await copy.click();
  await expect(copy).toHaveText('Copied');
  const composer = page.locator('.session-prompt-input textarea');
  await composer.focus();
  await page.keyboard.press('ControlOrMeta+v');
  await expect(composer).toHaveValue('Run this:\n\n```bash\nnpm ci\nnpm test\n```');
});
