import type { Locator, Page } from '@playwright/test';
import { attachmentOf, attachmentsText, fileSize, shownText, userMessageView } from '../../src/shared/user-attachments';
import { json, selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

/**
 * The files a person attaches to a message show with it, as thumbnails and
 * file cards, and open in the chat's file view.
 */

const FOLDER = '.octipus/attachments/3f1c';
const PHOTO = `${FOLDER}/photo.png`;
const REPORT = `${FOLDER}/report.pdf`;
const SHEET = `${FOLDER}/budget.xlsx`;
// 1×1 transparent PNG.
const PNG = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=';
const PDF = `data:application/pdf;base64,${Buffer.from('%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF').toString('base64')}`;

const stored = (type: string, path: string, size: number) => ({ type, path, filename: path.split('/').pop(), size, source: 'user' });

/** The session files API; answers the requests as `<view>:<path>`. */
async function stubFiles(page: Page): Promise<string[]> {
  const requested: string[] = [];
  await page.route('**/api/sessions/sess-1/files?*', route => {
    const query = new URL(route.request().url()).searchParams;
    const [path, view] = [query.get('path')!, query.get('view')];
    requested.push(`${view ?? 'full'}:${path}`);
    const file = { path: `/workspace/${path}`, version: 'v1', size: 4096, modifiedAt: '2026-11-01T10:00:00Z' };
    if (view === 'download') return json(route, 200, { ...file, type: 'download', mimeType: 'application/octet-stream', dataUrl: 'data:application/octet-stream;base64,UEs=' });
    if (path === PHOTO) return json(route, 200, { ...file, type: 'image', mimeType: 'image/png', dataUrl: PNG });
    if (path === REPORT) return json(route, 200, { ...file, type: 'pdf', mimeType: 'application/pdf', dataUrl: PDF });
    return json(route, 200, { ...file, type: 'binary' });
  });
  return requested;
}

async function openChat(page: Page, messages: unknown[] = []) {
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, { messages }));
  const requested = await stubFiles(page);
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  return { gateway, requested, input: page.getByPlaceholder(/send a message/i).first() };
}

const userRow = (content: string, attachments?: unknown[]) => ({
  id: 'row-1', role: 'user', content, createdAt: '2026-11-01T10:00:00Z', ...(attachments && { metadata: { attachments } }),
});

test.describe('attachment mapping', () => {
  test('a stored row gives its own files only, and its text as typed', () => {
    expect(userMessageView('Look', [
      { ...stored('image', PHOTO, 10), mimeType: 'image/png' },
      { type: 'image', path: '/w/made.png', source: 'assistant' },
      { type: 'file', source: 'user' },
      null,
    ])).toEqual({ content: 'Look', attachments: [{ kind: 'image', path: PHOTO, filename: 'photo.png', mimeType: 'image/png', size: 10 }] });
    expect(userMessageView('Look', undefined)).toEqual({ content: 'Look' });
  });

  test('older messages name their files in the text; other text stays', () => {
    expect(userMessageView(`Look\n\nAttached file: ${PHOTO}\n\nAttached file: ${REPORT}`, undefined)).toEqual({
      content: 'Look', attachments: [attachmentOf(PHOTO), attachmentOf(REPORT)],
    });
    // The row's own list wins; the lines still go.
    expect(userMessageView(`Attached file: ${PHOTO}`, [stored('image', PHOTO, 3)])).toEqual({
      content: '', attachments: [attachmentOf(PHOTO, { size: 3 })],
    });
    const typed = 'Attached file: is a phrase I typed';
    expect(userMessageView(typed, undefined)).toEqual({ content: typed });
  });

  test('a message made only of files has no text to show', () => {
    const files = [attachmentOf(PHOTO), attachmentOf(SHEET)];
    expect(attachmentsText(files)).toBe('Attached: photo.png, budget.xlsx');
    expect(shownText(attachmentsText(files), files)).toBe('');
    expect(shownText('Attached: photo.png, budget.xlsx', undefined)).toBe('Attached: photo.png, budget.xlsx');
    expect([fileSize(12), fileSize(4096), fileSize(2.5 * 1024 * 1024)]).toEqual(['12 B', '4 KB', '2.5 MB']);
  });
});

test('attached files show with the message and open in the file view', async ({ authenticatedPage: page }) => {
  const { requested } = await openChat(page, [userRow('Compare these', [
    stored('image', PHOTO, 4096), stored('file', REPORT, 4096), stored('file', SHEET, 4096),
  ])]);
  const files = page.getByTestId('user-attachments');
  await expect(files.getByRole('img', { name: 'photo.png' })).toBeVisible();
  await expect(files.getByRole('button', { name: 'Open budget.xlsx' })).toContainText('XLSX · 4 KB');
  // Thumbnails load the small copy, and nothing is read for a file card.
  expect(new Set(requested)).toEqual(new Set([`preview:${PHOTO}`]));

  await files.getByRole('button', { name: 'Open photo.png' }).click();
  await expect(page.locator('.workspace-file-view').getByRole('img', { name: 'photo.png' })).toBeVisible();
  expect(requested).toContain(`full:${PHOTO}`);

  await files.getByRole('button', { name: 'Open report.pdf' }).click();
  await expect(page.getByTestId('file-view-pdf')).toHaveAttribute('src', /^blob:/);

  await files.getByRole('button', { name: 'Open budget.xlsx' }).click();
  await expect(page.getByText(/No preview for this kind of file/)).toBeVisible();
  const download = page.waitForEvent('download');
  await page.getByRole('button', { name: 'Download file' }).click();
  expect((await download).suggestedFilename()).toBe('budget.xlsx');
});

test('a message from before attachments were stored shows its files, not their paths', async ({ authenticatedPage: page }) => {
  await openChat(page, [userRow(`What is this?\n\nAttached file: ${PHOTO}`)]);
  await expect(page.getByText('What is this?', { exact: true })).toBeVisible();
  await expect(page.getByRole('img', { name: 'photo.png' })).toBeVisible();
  await expect(page.getByText(/Attached file:/)).toHaveCount(0);
});

test('files alone can be sent, and show without a text bubble', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await openChat(page);
  await page.route('**/api/sessions/sess-1/attachments', route => json(route, 200, { uploaded: [{ path: SHEET, name: 'budget.xlsx', size: 2 }] }));
  await page.locator('input[type=file]').first().setInputFiles({ name: 'budget.xlsx', mimeType: '', buffer: Buffer.from('PK') });
  await page.getByLabel('Attachment sensitivity').selectOption('1');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.send')?.content).toBe('Attached: budget.xlsx');
  await expect(page.getByTestId('user-attachments').getByRole('button', { name: 'Open budget.xlsx' })).toBeVisible();
  await expect(page.locator('.chat-user-bubble')).toHaveCount(0);
});

test('a failed upload gives the message and its files back', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await openChat(page);
  await page.route('**/api/sessions/sess-1/attachments', route => json(route, 500, { error: 'disk full' }));
  await input.fill('Keep me');
  await page.locator('input[type=file]').first().setInputFiles({ name: 'notes.txt', mimeType: 'text/plain', buffer: Buffer.from('hi') });
  await page.getByLabel('Attachment sensitivity').selectOption('1');
  await input.press('Enter');
  await expect(page.getByText(/Attachment upload failed: .*back in the composer/)).toBeVisible();
  await expect(input).toHaveValue('Keep me');
  await expect(page.getByRole('button', { name: 'Remove notes.txt' })).toBeVisible();
  expect(gateway.sent.some(m => m.type === 'chat.send')).toBe(false);
});

test('files the server would refuse are left out with the reason', async ({ authenticatedPage: page }) => {
  await openChat(page);
  const picker = page.locator('input[type=file]').first();
  await picker.setInputFiles([
    { name: 'empty.txt', mimeType: 'text/plain', buffer: Buffer.alloc(0) },
    { name: 'big.bin', mimeType: 'application/pdf', buffer: Buffer.alloc(10 * 1024 * 1024 + 1) },
    { name: 'fine.txt', mimeType: 'text/plain', buffer: Buffer.from('ok') },
  ]);
  await expect(page.getByText('Not attached: empty.txt is empty. big.bin is larger than 10 MB.')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Remove fine.txt' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Remove big.bin' })).toHaveCount(0);
  await picker.setInputFiles(Array.from({ length: 10 }, (_, i) => ({ name: `n${i}.txt`, mimeType: 'text/plain', buffer: Buffer.from('x') })));
  await expect(page.getByText('Not attached: A message takes at most 10 files.')).toBeVisible();
  await expect(page.getByRole('button', { name: /^Remove (fine|n\d)/ })).toHaveCount(10);
});

const PROTECTION = { localModel: 'qwen-local', localModels: ['qwen-local'], preferred: null, externalConfidential: false, missing: null };

async function protection(page: Page, on: boolean, status: object): Promise<void> {
  await page.route('**/api/modules', route => json(route, 200, { modules: [], enabled: on ? ['protection'] : [], capabilities: [], protection: status }));
}

const attachNotes = (page: Page) => page.locator('input[type=file]').first().setInputFiles({ name: 'notes.txt', mimeType: 'text/plain', buffer: Buffer.from('hi') });

test('with protection off, files are sent without asking for a sensitivity', async ({ authenticatedPage: page }) => {
  await protection(page, false, PROTECTION);
  const { gateway, input } = await openChat(page);
  await page.route('**/api/sessions/sess-1/attachments', route => json(route, 200, { uploaded: [{ path: `${FOLDER}/notes.txt`, name: 'notes.txt', size: 2 }] }));
  await attachNotes(page);
  await input.fill('Read it');
  await expect(page.getByRole('button', { name: 'Remove notes.txt' })).toBeVisible();
  await expect(page.getByLabel('Attachment sensitivity')).toHaveCount(0);
  await input.press('Enter');
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.send')?.fileRefs).toEqual([{ path: `${FOLDER}/notes.txt` }]);
});

test('the sensitivity says which model reads the files', async ({ authenticatedPage: page }) => {
  await protection(page, true, { ...PROTECTION, externalConfidential: true });
  await openChat(page);
  await attachNotes(page);
  const picker = page.getByLabel('Attachment sensitivity');
  await picker.selectOption('3');
  await expect(page.getByText(/qwen-local first replaces names/)).toBeVisible();
  await picker.selectOption('4');
  await expect(page.getByText(/^qwen-local answers instead of an external model/)).toBeVisible();
});

test('without a local model, confidential levels cannot be picked and the reason is there', async ({ authenticatedPage: page }) => {
  await protection(page, true, { ...PROTECTION, localModel: null, localModels: [], missing: 'Protection needs a local model, and no local model is set up.' });
  await openChat(page);
  await attachNotes(page);
  const picker = page.getByLabel('Attachment sensitivity');
  await expect(picker.locator('option[value="2"]')).toBeEnabled();
  await expect(picker.locator('option[value="3"]')).toBeDisabled();
  await expect(picker.locator('option[value="4"]')).toBeDisabled();
  await expect(page.getByText(/no local model is set up/)).toBeVisible();
  await expect(page.getByRole('link', { name: 'Open Models' })).toHaveAttribute('href', '/models');
});

/** Pastes `text`; true when the composer took the paste over. */
const paste = (input: Locator, text: string) => input.evaluate((element, value) => {
  const transfer = new DataTransfer();
  transfer.setData('text/plain', value);
  const event = new ClipboardEvent('paste', { clipboardData: transfer, bubbles: true, cancelable: true });
  element.dispatchEvent(event);
  return event.defaultPrevented;
}, text);

test('a paste of 32 KiB or more is attached as a file, except while a turn runs', async ({ authenticatedPage: page }) => {
  const { gateway, input } = await openChat(page);
  // Shorter text is pasted as usual; the size is counted in bytes.
  expect(await paste(input, 'a short note')).toBe(false);
  expect(await paste(input, 'x'.repeat(32 * 1024 - 1))).toBe(false);
  const removes = page.getByRole('button', { name: /^Remove pasted-text/ });
  await expect(removes).toHaveCount(0);
  expect(await paste(input, 'é'.repeat(16 * 1024))).toBe(true);
  await expect(page.getByText('pasted-text.txt', { exact: true })).toBeVisible();
  expect(await paste(input, 'x'.repeat(40 * 1024))).toBe(true);
  await expect(page.getByText('pasted-text-2.txt', { exact: true })).toBeVisible();

  // A running turn is steered by text alone.
  await page.getByRole('button', { name: 'Remove pasted-text-2.txt' }).click();
  await page.getByRole('button', { name: 'Remove pasted-text.txt' }).click();
  await expect(removes).toHaveCount(0);
  await input.fill('Start on it');
  await input.press('Enter');
  await expect.poll(() => gateway.sent.filter(m => m.type === 'chat.send').length).toBe(1);
  expect(await paste(input, 'x'.repeat(40 * 1024))).toBe(false);
});
