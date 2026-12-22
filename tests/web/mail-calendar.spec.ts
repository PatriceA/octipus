import { test, expect, STUB_USER } from './fixtures/auth';
import { json, stubAllDefaults } from './fixtures/api-stubs';
import type { MailAccountView, MailMessageView } from '../../src/shared/mail';

const account = (id = 'a1', label = 'Work'): MailAccountView => ({
  id, workspaceId: null, label, address: `${id}@example.com`, displayName: null, protocol: 'imap',
  incoming: { host: 'imap.example.com', port: 993, security: 'tls', username: `${id}@example.com` },
  outgoing: { host: 'smtp.example.com', port: 465, security: 'tls', username: `${id}@example.com` },
  folder: 'INBOX', enabled: true, fileAttachments: false, defaultProtectionLevel: null,
  passwordSet: { incoming: true, outgoing: true }, lastSyncAt: null, lastError: null, createdAt: new Date().toISOString(),
});
const message = (id = 'm1', accountId = 'a1'): MailMessageView => ({ id, accountId, revision: 'a'.repeat(64), status: 'received', from: { address: 'sender@example.com' }, to: [{ address: `${accountId}@example.com` }], cc: [], subject: `Mail for ${accountId}`, snippet: 'Hello', date: new Date().toISOString(), unread: true, hasAttachments: false, protectionLevel: 2, messageIdHeader: null, inReplyTo: null, text: 'Safe plain text <script>malicious()</script>', html: '<script>malicious()</script>', attachments: [], rawKept: false, error: null });

test('mailboxes can be added with SMTP, edited without resending credentials, tested and removed', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  let accounts: MailAccountView[] = [];
  const writes: Array<{ method: string; body: Record<string, unknown> }> = [];
  let removes = 0;
  await page.route('**/api/mail/accounts', route => {
    if (route.request().method() === 'POST') { const body = route.request().postDataJSON(); writes.push({ method: 'POST', body }); accounts = [{ ...account(), ...body, passwordSet: { incoming: true, outgoing: true } }]; return json(route, 201, accounts[0]); }
    return json(route, 200, accounts);
  });
  await page.route('**/api/mail/accounts/a1', route => {
    if (route.request().method() === 'DELETE') { removes++; accounts = []; return json(route, 200, { deleted: true }); }
    const body = route.request().postDataJSON(); writes.push({ method: 'PATCH', body }); accounts = [{ ...accounts[0], ...body }]; return json(route, 200, accounts[0]);
  });
  await page.route('**/api/mail/accounts/a1/test', route => json(route, 200, { incoming: null, outgoing: 'SMTP login refused' }));
  await page.goto('/settings?tab=mailboxes');
  await page.getByRole('button', { name: 'Add mailbox', exact: true }).click();
  const form = page.getByRole('form', { name: 'Add mailbox' });
  await form.getByLabel('Email address', { exact: true }).fill('a1@example.com');
  await form.getByLabel('Mailbox label').fill('Work');
  await form.getByLabel('Incoming host').fill('imap.example.com');
  await form.getByLabel('Incoming password').fill('incoming-secret');
  await form.getByLabel('Enable SMTP sending').check();
  await form.getByLabel('Outgoing host').fill('smtp.example.com');
  await form.getByLabel('Outgoing password').fill('outgoing-secret');
  await form.getByRole('button', { name: 'Save mailbox' }).click();
  await expect(page.getByText('Mailbox saved.', { exact: false })).toBeVisible();
  expect(writes[0].body).toMatchObject({ address: 'a1@example.com', passwords: { incoming: 'incoming-secret', outgoing: 'outgoing-secret' } });
  await page.getByRole('button', { name: 'Edit Work', exact: true }).click();
  const edit = page.getByRole('form', { name: 'Edit mailbox' });
  await expect(edit.getByLabel('Incoming password')).toHaveValue('');
  await edit.getByLabel('Mailbox label').fill('Office');
  await edit.getByRole('button', { name: 'Save mailbox' }).click();
  await expect(page.getByRole('button', { name: 'Edit Office', exact: true })).toBeVisible();
  expect(writes[1].body).toEqual({ label: 'Office', passwords: {} });
  await page.getByRole('button', { name: 'Test login', exact: true }).click();
  await expect(page.getByRole('alert')).toContainText('SMTP login refused');
  await page.getByRole('button', { name: 'Remove Office', exact: true }).click();
  expect(removes).toBe(0);
  await page.getByRole('button', { name: 'Confirm removal' }).click();
  await expect.poll(() => removes).toBe(1);
  await expect(page.getByText('No IMAP or POP3 mailboxes connected yet.')).toBeVisible();
});

/** A stored IMAP message as the Email page's client routes return it. */
const imapRow = (m: MailMessageView) => ({ id: m.id, provider: 'imap', mailbox: `imap:${m.accountId}`, status: m.status, from: { email: m.from?.address ?? '' }, to: m.to.map(a => ({ email: a.address })), subject: m.subject, snippet: m.snippet, receivedAt: m.date, unread: m.unread, hasAttachments: m.hasAttachments });
const imapMessage = (m: MailMessageView) => ({ ...imapRow(m), cc: m.cc.map(a => ({ email: a.address })), body: m.text, attachments: [], revision: m.revision, sendError: m.error });

// The Mailboxes page is the same mail window as Email now: a draft is saved on "Send", and the
// confirmation shows (and sends) exactly the saved content.
test('drafts require saving edits and exact-content confirmation before sending', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  await page.route('**/api/mail/accounts', route => json(route, 200, [account()]));
  await page.route('**/api/mail/client/messages?**', route => json(route, 200, { provider: null, mailbox: 'imap:a1', items: [] }));
  let draft = { ...message('d1'), status: 'draft' as const, text: 'Hello', to: [{ address: 'recipient@example.com' }] };
  let sends = 0; const receipts: unknown[] = []; const writes: Array<{ method: string; body: Record<string, unknown> }> = [];
  await page.route('**/api/mail/drafts', route => { const body = route.request().postDataJSON(); writes.push({ method: 'POST', body }); draft = { ...draft, subject: body.subject, text: body.body, to: [{ address: body.to }] }; return json(route, 201, draft); });
  await page.route('**/api/mail/drafts/d1', route => { const body = route.request().postDataJSON(); writes.push({ method: 'PATCH', body }); draft = { ...draft, subject: body.subject, text: body.body, revision: 'b'.repeat(64) }; return json(route, 200, draft); });
  await page.route('**/api/mail/drafts/d1/send', route => { sends++; receipts.push(route.request().postDataJSON()); return json(route, 200, { ...draft, status: 'sent' }); });
  await page.goto('/mail');
  await page.getByRole('button', { name: 'Compose' }).click();
  const form = page.getByRole('form', { name: 'New message' });
  await form.getByLabel('To', { exact: true }).fill('recipient@example.com');
  await form.getByLabel('Subject', { exact: true }).fill('First subject');
  await form.getByRole('textbox', { name: 'Message' }).fill('Hello');
  await form.getByRole('button', { name: 'Send', exact: true }).click();
  // Saved first; the confirmation shows the saved draft.
  await expect(form.getByRole('alertdialog', { name: 'Confirm send' })).toContainText('First subject');
  expect(writes).toEqual([{ method: 'POST', body: { accountId: 'a1', to: 'recipient@example.com', cc: '', subject: 'First subject', body: 'Hello' } }]);
  // A change after saving takes the confirmation away, and is saved again before it can be sent.
  await form.getByLabel('Subject', { exact: true }).fill('Reviewed subject');
  await expect(form.getByRole('alertdialog')).toHaveCount(0);
  expect(sends).toBe(0);
  await form.getByRole('button', { name: 'Send', exact: true }).click();
  await expect(form.getByRole('alertdialog', { name: 'Confirm send' })).toContainText('Reviewed subject');
  expect(writes[1]).toMatchObject({ method: 'PATCH', body: { subject: 'Reviewed subject' } });
  expect(sends).toBe(0);
  await form.getByRole('button', { name: 'Send now', exact: true }).click();
  await expect.poll(() => sends).toBe(1);
  expect(receipts).toEqual([{ confirm: true, expectedRevision: 'b'.repeat(64) }]);
});

test('read-only shared mailbox users can read but cannot manage or send', async ({ authenticatedPage: page }) => {
  await stubAllDefaults(page);
  const id = '0b9d3c55-5f2c-4c37-9a3e-6d1f00000001';
  await page.addInitScript(value => localStorage.setItem('octipus.activeWorkspace', value), id);
  const space = { id, name: 'Team', slug: 'team', role: 'viewer', archivedAt: null, memberCount: 2, createdBy: 'owner', createdAt: new Date().toISOString(), funding: 'own' };
  await page.route('**/api/spaces', route => json(route, 200, { spaces: [space] }));
  await page.route(`**/api/spaces/${id}`, route => json(route, 200, space));
  await page.route('**/api/mail/accounts', route => json(route, 200, [{ ...account(), workspaceId: id }]));
  await page.route('**/api/mail/client/messages?**', route => json(route, 200, { provider: null, mailbox: 'imap:a1', items: [imapRow(message())] }));
  await page.route('**/api/mail/client/messages/m1', route => json(route, 200, imapMessage(message())));
  let changes = 0;
  await page.route('**/api/mail/client/messages/batch', route => { changes++; return json(route, 200, { done: [], failed: [] }); });
  await page.route('**/api/mail/accounts/a1/sync', route => { changes++; return json(route, 200, { stored: 0 }); });
  await page.goto('/mail');
  await expect(page.getByRole('button', { name: /Mail for a1/ })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Compose' })).toHaveCount(0);
  await page.getByRole('button', { name: /Mail for a1/ }).click();
  const reader = page.getByRole('article', { name: 'Conversation: Mail for a1' });
  await expect(reader.getByText('Safe plain text', { exact: false })).toBeVisible();
  await expect(reader.getByRole('button', { name: 'Reply', exact: true })).toHaveCount(0);
  await expect(reader.getByRole('button', { name: 'Mark unread' })).toHaveCount(0);
  // Reading changes nothing, and Refresh does not sync a mailbox the viewer cannot change.
  await page.getByRole('button', { name: 'Refresh' }).click();
  expect(changes).toBe(0);
  await page.getByRole('link', { name: 'Mailbox settings' }).click();
  await expect(page.getByRole('heading', { name: 'Mailboxes', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Add mailbox', exact: true })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Edit Work', exact: true })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Test login' })).toHaveCount(0);
});

test('shared spaces launch Mail and exclude the personal Email route from panes', async ({ authenticatedPage: page }) => {
  const id = '0b9d3c55-5f2c-4c37-9a3e-6d1f00000001';
  const space = { id, name: 'Team', slug: 'team', role: 'editor', archivedAt: null, memberCount: 2, createdBy: 'owner', createdAt: new Date().toISOString(), funding: 'own' };
  await page.addInitScript(({ id, userId }) => {
    localStorage.setItem('octipus.activeWorkspace', id);
    localStorage.setItem('octipus-desktop-panes', JSON.stringify({
      state: { desks: { [`${userId}/${id}`]: [{ id: 'old-email-pane', href: '/email' }] }, layouts: {} },
      version: 0,
    }));
  }, { id, userId: STUB_USER.id });
  await page.route('**/api/spaces', route => json(route, 200, { spaces: [space] }));
  await page.route(`**/api/spaces/${id}`, route => json(route, 200, space));
  await page.route('**/api/mail/accounts', route => json(route, 200, [{ ...account(), workspaceId: id }]));
  await page.route('**/api/mail/client/messages?**', route => json(route, 200, { provider: null, mailbox: 'imap:a1', items: [] }));
  const personalRequests: string[] = [];
  await page.route('**/api/email/accounts', route => {
    personalRequests.push(route.request().url());
    return json(route, 200, { accounts: [] });
  });

  await page.goto('/settings?tab=appearance');
  await page.getByRole('button', { name: 'Open Octipus launcher' }).click();
  const launcher = page.getByRole('dialog', { name: 'Octipus launcher' });
  await launcher.getByRole('searchbox').fill('mail');
  await expect(launcher.getByRole('link', { name: 'Mail', exact: true })).toHaveAttribute('href', '/mail');
  await expect(page.locator('[data-desktop-pane="side"][aria-label="Mail pane"]')).toHaveCount(0);
  await launcher.getByRole('button', { name: 'Open Mail beside', exact: true }).click();
  await expect(page.getByRole('region', { name: 'Mail pane' }).getByRole('combobox', { name: 'Mailbox' })).toHaveValue('a1');
  await expect(page).toHaveURL(/\/settings\?tab=appearance$/);

  await page.goto('/email');
  await expect(page.getByRole('link', { name: 'Open shared Mail' })).toHaveAttribute('href', '/mail');
  expect(personalRequests).toEqual([]);
});
