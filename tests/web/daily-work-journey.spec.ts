import { readFile } from 'node:fs/promises';
import type { Locator, Page, Request } from '@playwright/test';
import type { ChatSendMessage } from '../../src/shared/gateway-protocol';
import { json, workspaceProject } from './fixtures/api-stubs';
import { expect, STUB_TOKEN, STUB_USER, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';
import { threadList } from './fixtures/threads';

const sessionId = 'monthly-report-session';
const reportTitle = 'September budget review';
const reportWorkspace = { id: '90be7764-dd6b-47b6-ba82-5d1d2c647258', name: 'Finance project' };
const budgetCsv = 'Category,Budget (EUR)\nMarketing,10000\nTravel,5000\n';
const xlsxMime = 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet';
const exportName = 'september-variance.xlsx';
const exportDocument = '/api/documents/21f7091f-d5ed-4e31-bef3-8aee5ba9505c';
const exportUrl = `${exportDocument}/raw?download=1`;
const exportLabel = 'Download September workbook';
const externalUrl = `https://example.com${exportUrl}`;
const summary = 'September spending was €1,500 over budget: Marketing was €2,000 over and Travel was €500 under. The two files do not establish why.';
const report = [
  '## September variance in EUR', '',
  '| Category | Budget | Actual | Actual minus budget | Sources |',
  '| :--- | ---: | ---: | ---: | :--- |',
  '| Marketing | €10,000 | €12,000 | +€2,000 | Sample-Budget.csv row 2, Sample-Actuals.csv row 2 |',
  '| Travel | €5,000 | €4,500 | −€500 | Sample-Budget.csv row 3, Sample-Actuals.csv row 3 |',
  '| Total | €15,000 | €16,500 | +€1,500 | Rows 2–3 of both files |', '',
  '### Management explanation draft', '', summary, '',
  'Would you like an XLSX export?',
].join('\n');

type Attachment = { name: string; mimeType: string; buffer: Buffer };

test.beforeEach(async ({ authenticatedPage: page }) => {
  await page.route('**/api/auth/me', route => json(route, 200, { ...STUB_USER, isAdmin: false, installModels: true }));
  await page.route('**/api/onboarding', route => json(route, 200, {
    isAdmin: false, heartbeat: {}, progress: {}, models: { chatAssigned: true },
  }));
  await page.route('**/api/me/workspaces/*/project', route => json(route, 200, workspaceProject(route.request().url().split('/').at(-2)!)));
});

async function stubReportSession(page: Page, title: string) {
  const gateway = await stubGateway(page);
  const chatSends = () => gateway.sent.filter((message): message is ChatSendMessage => message.type === 'chat.send');
  const outboundRequests: string[] = [];
  page.on('request', request => {
    const path = new URL(request.url()).pathname;
    if (request.method() === 'POST' && /^\/api\/(chat|sessions\/[^/]+\/messages|hooks|e?mail\/send)(\/|$)/.test(path)) {
      outboundRequests.push(path);
    }
  });

  const messages: Array<{ id: string; role: 'user' | 'assistant'; content: string; createdAt: string; metadata?: object }> = [];
  const createdAt = new Date().toISOString();
  const session = () => ({
    id: sessionId, title: messages.length ? title : 'New chat', status: 'active', channelType: 'webchat',
    createdAt, updatedAt: messages.at(-1)?.createdAt ?? createdAt, messageCount: messages.length, tokenCount: 0,
  });
  let created = false;
  await page.route('**/api/sessions', route => {
    if (route.request().method() === 'POST') {
      created = true;
      return json(route, 200, session());
    }
    return json(route, 200, { sessions: created ? [session()] : [] });
  });
  await page.route(`**/api/sessions/${sessionId}`, route => json(route, 200, session()));
  let historyReads = 0;
  await page.route(`**/api/sessions/${sessionId}/messages?**`, route => {
    historyReads++;
    return json(route, 200, { messages });
  });

  const uploads: Array<Attachment & { path: string; size: number }> = [];
  await page.route(`**/api/sessions/${sessionId}/attachments`, async route => {
    const request = route.request();
    const body = request.postDataBuffer();
    const contentType = request.headers()['content-type'];
    if (!created || !body || !contentType) return json(route, 400, { error: 'Expected a session file upload' });
    const form = await new Response(Uint8Array.from(body), { headers: { 'content-type': contentType } }).formData();
    const uploaded = [];
    for (const file of form.getAll('files')) {
      if (typeof file === 'string') return json(route, 400, { error: 'Expected a file part' });
      const entry = { path: `.octipus/attachments/${sessionId}/${file.name}`, name: file.name, size: file.size, mimeType: file.type };
      uploaded.push(entry);
      uploads.push({ ...entry, buffer: Buffer.from(await file.arrayBuffer()) });
    }
    return json(route, 200, { uploaded });
  });

  async function submit(draft: Locator, content: string, result: { answer: string } | { error: string }, files: Attachment[] = []) {
    const turn = chatSends().length + 1;
    const previousUploads = uploads.length;
    await draft.press('Enter');
    await expect.poll(chatSends).toHaveLength(turn);
    const frame = chatSends()[turn - 1];
    expect(frame).toMatchObject({ sessionId, content, turnId: expect.any(String) });
    const attachments = uploads.slice(previousUploads);
    expect(attachments.map(({ name, buffer }) => ({ name, buffer }))).toEqual(files.map(({ name, buffer }) => ({ name, buffer })));
    expect(frame.fileRefs?.map(({ path }) => path) ?? []).toEqual(attachments.map(({ path }) => path));
    expect(outboundRequests).toEqual([]);
    gateway.send({ type: 'chat.delivery', sessionId, turnId: frame.turnId, mode: 'auto', outcome: 'queued', ahead: 0 });
    if ('error' in result) {
      // Turn preparation failures arrive as a failed chat.response before a model or transcript write.
      gateway.event('chat.response', { turnId: frame.turnId, response: {
        response: result.error, outcome: 'failed',
      } }, sessionId, { source: 'rootAgent' });
      return;
    }
    // The live reply and later history use the same submitted turn.
    const user = {
      id: `report-user-${turn}`, role: 'user' as const, content: frame.content,
      createdAt: new Date(Date.parse(createdAt) + 2 * turn).toISOString(),
      metadata: { attachments: attachments.map(({ name, mimeType, path, size }) => ({ type: 'file', source: 'user', filename: name, mimeType, path, size })) },
    };
    const assistant = {
      id: `report-assistant-${turn}`, role: 'assistant' as const, content: result.answer,
      createdAt: new Date(Date.parse(user.createdAt) + 1).toISOString(),
    };
    messages.push(user, assistant);
    gateway.event('chat.response', { turnId: frame.turnId, response: {
      response: assistant.content, messageId: assistant.id, sessionId, agentId: 'root', outcome: 'success',
    } }, sessionId, { source: 'rootAgent' });
  }
  return { gateway, chatSends, outboundRequests, uploads, submit, historyReads: () => historyReads };
}

async function downloadSample(page: Page, name: 'Budget' | 'Actuals', expected: string): Promise<Attachment> {
  const pending = page.waitForEvent('download');
  await page.getByRole('link', { name: `Sample ${name}.csv` }).click();
  const file = await pending;
  expect(file.suggestedFilename()).toBe(`Sample-${name}.csv`);
  const buffer = await readFile(await file.path());
  expect(buffer.toString('utf8').replaceAll('\r\n', '\n')).toBe(expected);
  return { name: file.suggestedFilename(), mimeType: 'text/csv', buffer };
}

async function monthlyComposer(page: Page) {
  await page.getByRole('link', { name: 'Open monthly report draft' }).click();
  await page.getByRole('button', { name: 'Create Session', exact: true }).click();
  const draft = page.getByPlaceholder('Send a message or change direction...');
  await expect(draft).toHaveValue(/Ask only for a missing period.*Stop and flag missing inputs or unreadable sheets.*ask before exporting/);
  return draft;
}

async function attachFiles(page: Page, files: Attachment[]) {
  await page.locator('input[type=file]').setInputFiles(files);
  for (const file of files) await expect(page.getByRole('button', { name: `Remove ${file.name}`, exact: true })).toBeVisible();
  await page.getByLabel('Attachment sensitivity').selectOption('1');
}

async function expectReport(timeline: Locator) {
  await expect(timeline.getByRole('heading', { name: 'September variance in EUR' })).toBeVisible();
  const table = timeline.getByRole('table');
  await expect(table.getByRole('row')).toHaveCount(4);
  await expect(table.getByRole('columnheader')).toHaveText(['Category', 'Budget', 'Actual', 'Actual minus budget', 'Sources']);
  await expect(table.getByRole('row', { name: /^Marketing/ }).getByRole('cell')).toHaveText([
    'Marketing', '€10,000', '€12,000', '+€2,000', 'Sample-Budget.csv row 2, Sample-Actuals.csv row 2',
  ]);
  await expect(table.getByRole('row', { name: /^Travel/ }).getByRole('cell')).toHaveText([
    'Travel', '€5,000', '€4,500', '−€500', 'Sample-Budget.csv row 3, Sample-Actuals.csv row 3',
  ]);
  await expect(table.getByRole('row', { name: /^Total/ }).getByRole('cell')).toHaveText([
    'Total', '€15,000', '€16,500', '+€1,500', 'Rows 2–3 of both files',
  ]);
  await expect(timeline.getByRole('heading', { name: 'Management explanation draft' })).toBeVisible();
  await expect(timeline.getByText(summary, { exact: true })).toBeVisible();
}

test('a member can practice a report from Help and reopen the same report from session search', async ({ authenticatedPage: page }) => {
  const workspace = { userId: STUB_USER.id, createdAt: new Date().toISOString(), updatedAt: new Date().toISOString() };
  await page.route('**/api/me/workspaces', route => json(route, 200, { workspaces: [
    { ...workspace, id: 'ea22cf91-8ccf-4c54-a09a-f75391786a05', name: 'Default', slug: 'default', isDefault: true },
    { ...workspace, ...reportWorkspace, slug: 'finance-project', isDefault: false },
  ] }));
  await page.addInitScript(id => localStorage.setItem('octipus.activeWorkspace', id), reportWorkspace.id);
  await page.route('**/api/companion/threads?*', route => json(route, 200, threadList([])));
  const scenario = await stubReportSession(page, reportTitle);
  await page.goto('/');
  await expect(page.getByRole('button', { name: /Switch workspace/ })).toContainText(reportWorkspace.name);
  await page.getByRole('textbox', { name: 'Search workspace content' }).fill('compare budget and actuals');
  await page.getByRole('button', { name: 'Help Compare budget and actuals' }).click();
  await page.getByRole('link', { name: 'Practice with sample figures' }).click();
  await page.getByText('Check the expected result').click();
  await expect(page.getByText(/net overspend is €1,500/)).toBeVisible();
  const budget = await downloadSample(page, 'Budget', budgetCsv);
  const actuals = await downloadSample(page, 'Actuals', 'Category,Actuals (EUR)\nMarketing,12000\nTravel,4500\n');
  const draft = await monthlyComposer(page);
  await attachFiles(page, [budget, actuals]);
  const request = `${await draft.inputValue()}\n\nSeptember, EUR. Call this September budget review. Leave the explanation here for review.`;
  await draft.fill(request);
  await expect(draft).toHaveValue(request);
  await expect.poll(() => scenario.gateway.subscribed()).toBeGreaterThan(0);
  expect(scenario.chatSends()).toEqual([]);
  expect(scenario.outboundRequests).toEqual([]);
  expect(scenario.uploads).toEqual([]);

  await scenario.submit(draft, request, { answer: report }, [budget, actuals]);
  expect(scenario.chatSends()[0].workspaceId).toBe(reportWorkspace.id);
  const timeline = page.getByTestId('chat-timeline');
  await expectReport(timeline);
  await expect(timeline.getByText('Would you like an XLSX export?', { exact: true })).toBeVisible();
  const workbookButton = timeline.getByRole('button', { name: exportLabel, exact: true });
  await expect(workbookButton).toHaveCount(0);

  // The download fixture contains the same figures in a single September variance sheet.
  const workbook = await readFile(new URL(`./fixtures/daily-work/${exportName}`, import.meta.url));
  const expectExportScope = (request: Request) => {
    const headers = request.headers();
    expect(headers['x-octipus-workspace']).toBe(reportWorkspace.id);
    expect(headers.authorization === `Bearer ${process.env.MASTER_KEY || STUB_TOKEN}`, 'document requests carry the session bearer token').toBe(true);
  };
  let downloadAttempts = 0;
  let metadataReads = 0;
  await page.route(`**${exportUrl}`, route => {
    expectExportScope(route.request());
    if (++downloadAttempts === 1) return json(route, 503, { error: 'Download temporarily unavailable' });
    return route.fulfill({
      status: 200, body: workbook, contentType: xlsxMime,
      // The final download simulates a cross-origin response whose filename header is not exposed.
      headers: downloadAttempts === 2 ? { 'Content-Disposition': `attachment; filename*=UTF-8''..%2F${exportName}` } : {},
    });
  });
  await page.route(`**${exportDocument}`, route => {
    expectExportScope(route.request());
    metadataReads++;
    return json(route, 200, { originalName: exportName });
  });
  const exportRequest = 'Export the September variance as an XLSX and leave it here for review.';
  await draft.fill(exportRequest);
  await scenario.submit(draft, exportRequest, { answer: `[${exportLabel}](${exportUrl}) · [External workbook](${externalUrl})` });
  await expect(timeline.getByRole('link', { name: 'External workbook' })).toHaveAttribute('href', externalUrl);
  await workbookButton.focus();
  await workbookButton.press('Enter');
  await expect(timeline.getByRole('alert')).toHaveText('Could not download this file. Try again.');
  await expect(workbookButton).toBeFocused();
  const pending = page.waitForEvent('download');
  await workbookButton.press('Enter');
  const download = await pending;
  expect(download.suggestedFilename()).toBe(exportName);
  expect(await readFile(await download.path())).toEqual(workbook);
  await expect(timeline.getByRole('alert')).toHaveCount(0);
  await expect(workbookButton).toBeFocused();

  await page.goto('/');
  await page.getByRole('navigation', { name: 'Workspace dock' }).getByRole('link', { name: 'Sessions', exact: true }).click();
  await page.getByRole('searchbox', { name: 'Search sessions' }).fill('September');
  const readsBeforeReopen = scenario.historyReads();
  await page.getByRole('button', { name: `Open conversation ${reportTitle}` }).click();
  const reopened = page.getByRole('region', { name: `${reportTitle} pane` }).getByTestId('chat-timeline');
  await expectReport(reopened);
  await expect(reopened.getByRole('button', { name: 'Open Sample-Budget.csv' })).toBeVisible();
  await expect(reopened.getByRole('button', { name: 'Open Sample-Actuals.csv' })).toBeVisible();
  const reopenedDownload = page.waitForEvent('download');
  await reopened.getByRole('button', { name: exportLabel, exact: true }).click();
  expect((await reopenedDownload).suggestedFilename()).toBe(exportName);
  expect(downloadAttempts).toBe(3);
  expect(metadataReads).toBe(1);
  expect(scenario.historyReads()).toBeGreaterThan(readsBeforeReopen);
  expect(scenario.chatSends()).toHaveLength(2);
  expect(scenario.outboundRequests).toEqual([]);
});

test('an incomplete workbook stops the report and shows how to repair the source', async ({ authenticatedPage: page }) => {
  const scenario = await stubReportSession(page, 'Incomplete September report');
  await page.goto('/onboarding?view=examples&task=finance');
  const budget = await downloadSample(page, 'Budget', budgetCsv);
  // Actuals!B2 contains a formula and has no saved value in this workbook.
  const actuals = {
    name: 'uncalculated-actuals.xlsx', mimeType: xlsxMime,
    buffer: await readFile(new URL('./fixtures/daily-work/uncalculated-actuals.xlsx', import.meta.url)),
  };
  const draft = await monthlyComposer(page);
  await attachFiles(page, [budget, actuals]);
  const request = `${await draft.inputValue()}\n\nSeptember, EUR.`;
  await draft.fill(request);
  await scenario.submit(draft, request, { error: [
    'I encountered an error processing your message: Could not use workbook "uncalculated-actuals.xlsx".',
    'Spreadsheet "uncalculated-actuals.xlsx" is incomplete.',
    'Unreadable sheets: "Actuals" (Formula at B2 has no cached result. Recalculate and save the workbook).',
    'Repair or replace the workbook and resend your message.',
  ].join(' ') }, [budget, actuals]);
  const timeline = page.getByTestId('chat-timeline');
  const failure = timeline.getByTestId('assistant-message-body');
  await expect(failure).toContainText('Could not use workbook "uncalculated-actuals.xlsx".');
  await expect(failure).toContainText('"Actuals" (Formula at B2 has no cached result. Recalculate and save the workbook).');
  await expect(failure).toContainText('Repair or replace the workbook and resend your message.');
  await expect(timeline.getByRole('table')).toHaveCount(0);
  await expect(timeline.getByRole('button', { name: exportLabel, exact: true })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Stop', exact: true })).toHaveCount(0);
  await draft.fill(request);
  await expect(page.getByRole('button', { name: 'Send message', exact: true })).toBeEnabled();
  expect(scenario.chatSends()).toHaveLength(1);
});
