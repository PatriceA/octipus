/**
 * Email, mail, calendar and contacts: record-only contract (item 4f-2,
 * step 1). Every operation of the four groups is called against Node.
 *
 * Nothing here leaves the machine. Google and Microsoft are never connected
 * (Node calls their fixed https hosts, src/core/calendar/*.ts,
 * src/security/oauth.ts), so the OAuth-backed routes answer "no mailbox" /
 * "not connected" before any outbound call. IMAP/SMTP accounts point at a
 * closed loopback port (`127.0.0.1:9`), allowed for the admin only (the
 * local-network allowance, src/core/mail/hosts.ts). The connection-change
 * PATCH clears the stored password, so `test` and `sync` answer 200 with "No
 * password is stored" and `send` answers 502 before any connect: the
 * closed-port connection path itself is not recorded. Calls that would start an in-process background
 * job (triage runs, the label backlog) or ask a model (summaries, reply
 * options, drafted replies) are recorded on unknown ids or without a mailbox.
 *
 * Seeded: one shared space owned by the admin (bob is not a member) and one
 * received IMAP message with an attachment on the admin's account, for the
 * message reads, the attachment download, the to-do and the owner's label.
 *
 * Runs after models-recording on the voice-recording stack (voice admin's
 * token, seeded `conformance_bob`); last, so no earlier recording changes.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { scenarioPsql, seedSql } from './db.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;
type Ok = (status: number, data: Body) => boolean;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const MAIL_SPACE = '4a4a4a4a-4a4a-4a4a-8a4a-4a4a4a4a4a4a';
const RECEIVED = '4b4b4b4b-4b4b-4b4b-8b4b-4b4b4b4b4b4b';
const UNKNOWN = '4c4c4c4c-4c4c-4c4c-8c4c-4c4c4c4c4c4c';
const ADDRESS = 'conf-mail@example.com';
/** A closed loopback port: connection refused at once, no outbound traffic. */
const CLOSED = { host: '127.0.0.1', port: 9, security: 'none' };

/**
 * Wait, unrecorded, until Node's cron mail sweep (one tick a minute while the mail module is on) has claimed the
 * account behind `failures` (its `failures` column, '' while the row is missing). A never-synced account is due for
 * that sweep, which fails it ("No password is stored") and backs it off for 10 minutes. Without this wait the tick
 * lands in whichever later recording it falls in, so their `mail_accounts` snapshot drifted run to run
 * (docs/handoffs/29fc6113.md); with it the claim always lands here, once.
 *
 * The wait lasts at least `minMs`: a per-minute count read later (the audit-based `apiCallsLastMinute` of
 * `/admin/quotas` in admin-recording) then never reaches back past this quiet gap, whatever the tick's phase.
 * Throws after `timeoutMs`.
 */
export async function awaitMailSweep(failures: () => string, { minMs = 60_000, timeoutMs = 90_000 } = {}): Promise<void> {
  const start = Date.now();
  for (;;) {
    const claimed = Number(failures()) > 0;
    if (claimed && Date.now() - start >= minMs) return;
    if (!claimed && Date.now() - start >= timeoutMs) {
      throw new Error(`Node's cron mail sweep did not claim the account within ${timeoutMs} ms (failures: ${failures() || 'no row'})`);
    }
    await new Promise((r) => setTimeout(r, 1000));
  }
}

/** A received message with one text attachment, as an IMAP sync would store it. */
const RAW = [
  'From: Ada <ada@example.com>',
  `To: ${ADDRESS}`,
  'Subject: Quarterly figures',
  'Message-ID: <conf-1@example.com>',
  'Date: Tue, 03 Mar 2026 10:00:00 +0000',
  'MIME-Version: 1.0',
  'Content-Type: multipart/mixed; boundary="b1"',
  '',
  '--b1',
  'Content-Type: text/plain; charset=utf-8',
  '',
  'Please review the attached figures before Friday.',
  '--b1',
  'Content-Type: text/plain; name="figures.txt"',
  'Content-Disposition: attachment; filename="figures.txt"',
  '',
  'Q1 42',
  '--b1--',
  '',
].join('\r\n');

const CAL_EVENT = { provider: 'google', confirm: true, title: 'Review', start: '2026-03-03T10:00:00Z', end: '2026-03-03T11:00:00Z', allDay: false };
const TRIAGE_ITEM = { id: 'msg-1', from: { email: 'ada@example.com' }, subject: 'Hi', snippet: 'Hello' };

/** Every operation of the four groups, for the anonymous refusal (API guard or route check). */
const ALL_OPS: Array<[string, string, unknown?]> = [
  ['GET', '/calendar/calendars'],
  ['GET', '/calendar/events?from=2026-03-01T00:00:00Z&to=2026-03-08T00:00:00Z'],
  ['POST', '/calendar/events', CAL_EVENT],
  ['PATCH', '/calendar/events/evt-1', CAL_EVENT],
  ['DELETE', '/calendar/events/evt-1', { provider: 'google', confirm: true }],
  ['GET', '/calendar/events/evt-1/details?provider=google'],
  ['POST', '/calendar/events/evt-1/respond', { provider: 'google', response: 'accepted' }],
  ['POST', '/calendar/freebusy', { provider: 'google', attendees: [], from: '2026-03-03T00:00:00Z', to: '2026-03-04T00:00:00Z' }],
  ['PUT', '/calendar/preferences', { hideDeclined: true }],
  ['GET', '/contacts'],
  ['POST', '/contacts', { name: 'Anon' }],
  ['GET', `/contacts/${UNKNOWN}`],
  ['PATCH', `/contacts/${UNKNOWN}`, { name: 'x' }],
  ['DELETE', `/contacts/${UNKNOWN}`],
  ['GET', '/email/accounts'],
  ['GET', '/email/categories'],
  ['PUT', '/email/categories', { categories: {} }],
  ['POST', `/email/imap/message/${UNKNOWN}/draft`, {}],
  ['POST', `/email/imap/message/${UNKNOWN}/reply-options`],
  ['POST', `/email/imap/message/${UNKNOWN}/summarize`],
  ['POST', `/email/imap/message/${UNKNOWN}/task`],
  ['PUT', `/email/imap/triage/label/${UNKNOWN}`, { priority: 'low', category: 'x' }],
  ['GET', '/email/inbox'],
  ['GET', '/email/index'],
  ['PUT', '/email/index', { enabled: false }],
  ['GET', '/email/message/msg-1'],
  ['POST', '/email/message/msg-1/archive'],
  ['GET', '/email/message/msg-1/attachment/att-1'],
  ['POST', '/email/message/msg-1/draft', {}],
  ['POST', '/email/message/msg-1/mark-read'],
  ['POST', '/email/message/msg-1/reply-options'],
  ['POST', '/email/message/msg-1/save-draft', { body: 'x' }],
  ['POST', '/email/message/msg-1/summarize'],
  ['POST', '/email/message/msg-1/task'],
  ['POST', '/email/message/msg-1/unarchive'],
  ['GET', '/email/messages'],
  ['POST', '/email/messages/batch', { ids: ['msg-1'], action: 'read' }],
  ['POST', '/email/send', { to: 'a@example.com', subject: 's', body: 'b', confirm: true }],
  ['POST', '/email/snooze', { ids: ['msg-1'], wakeAt: '2026-03-04T08:00:00Z', ...TRIAGE_ITEM }],
  ['GET', '/email/snoozed'],
  ['POST', '/email/snoozed/msg-1/dismiss'],
  ['POST', '/email/snoozed/msg-1/unsnooze'],
  ['GET', '/email/thread/thr-1'],
  ['POST', '/email/triage', {}],
  ['POST', '/email/triage/backlog', { model: 'm', limit: 1 }],
  ['PUT', '/email/triage/label/msg-1', { priority: 'low', category: 'x' }],
  ['POST', '/email/triage/preview', { items: [] }],
  ['GET', '/email/triage/review'],
  ['GET', '/email/triage/run'],
  ['POST', '/email/triage/run', {}],
  ['POST', '/email/triage/run/cancel'],
  ['GET', '/email/triage/settings'],
  ['PUT', '/email/triage/settings', { auto: false }],
  ['POST', '/email/uploads'],
  ['DELETE', '/email/uploads/up-1'],
  ['GET', '/mail/accounts'],
  ['POST', '/mail/accounts', { address: ADDRESS, incoming: CLOSED }],
  ['DELETE', `/mail/accounts/${UNKNOWN}`],
  ['PATCH', `/mail/accounts/${UNKNOWN}`, { label: 'x' }],
  ['POST', `/mail/accounts/${UNKNOWN}/sync`],
  ['POST', `/mail/accounts/${UNKNOWN}/test`],
  ['GET', `/mail/client/messages?account=${UNKNOWN}`],
  ['POST', '/mail/client/messages/batch', { ids: [UNKNOWN], action: 'read' }],
  ['GET', `/mail/client/messages/${UNKNOWN}`],
  ['POST', '/mail/drafts', { accountId: UNKNOWN }],
  ['DELETE', `/mail/drafts/${UNKNOWN}`],
  ['PATCH', `/mail/drafts/${UNKNOWN}`, { subject: 'x' }],
  ['POST', `/mail/drafts/${UNKNOWN}/send`, { confirm: true }],
  ['GET', '/mail/messages'],
  ['GET', `/mail/messages/${UNKNOWN}`],
  ['PATCH', `/mail/messages/${UNKNOWN}`, { unread: false }],
  ['GET', `/mail/messages/${UNKNOWN}/attachments/0`],
];

export async function testMailRecording(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  /** A request with extra headers and raw bodies (`client.request` takes neither). */
  const send = async (method: string, path: string, body?: unknown, headers: Record<string, string> = {}, token: string | null = fixtures.authToken) => {
    const raw = body instanceof FormData;
    const res = await fetch(`${base}${path}`, {
      method,
      headers: {
        Connection: 'close',
        ...(body !== undefined && !raw ? { 'Content-Type': 'application/json' } : {}),
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
        ...headers,
      },
      body: body === undefined ? undefined : raw ? body : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (name: string, method: string, path: string, body?: unknown, ok?: Ok, headers?: Record<string, string>, token?: string | null) =>
    runner.test(name, async () => {
      const { status, data } = await send(method, path, body, headers, token === undefined ? fixtures.authToken : token);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: Ok, headers?: Record<string, string>) =>
    step(`bob: ${name}`, method, path, body, ok, headers, BOB_TOKEN);
  const is = (code: number): Ok => (s) => s === code;
  const below500: Ok = (s) => s < 500;
  const space = { 'X-Octipus-Workspace': MAIL_SPACE };

  await runner.test('seed a shared space owned by the admin', async () => {
    seedSql(`
      INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('${MAIL_SPACE}', 'conf-mail', 'Conf Mail', 'conf-mail', 'shared');
      INSERT INTO workspace_members (workspace_id, user_id, role)
        SELECT '${MAIL_SPACE}', id, 'owner' FROM users WHERE username = 'conformance_voice_admin';
    `);
  });
  // The groups sit behind the business (contacts), inbox (email, calendar) and mail modules, off by default.
  for (const module of ['business', 'inbox', 'mail']) {
    await step(`PUT /modules/${module} on`, 'PUT', `/modules/${module}`, { on: true }, is(200));
  }

  // ── refusals ──
  for (const [method, path, body] of ALL_OPS) {
    await step(`anonymous: ${method} ${path}`, method, path, body, is(401), {}, null);
  }

  // ── contacts (content scope: personal, the space, bob isolated) ──
  let contactId = '';
  let orgId = '';
  await step('POST /contacts without name', 'POST', '/contacts', {}, is(422));
  await step('POST /contacts bad kind', 'POST', '/contacts', { name: 'x', kind: 'robot' }, is(422));
  await step('POST /contacts too many tags', 'POST', '/contacts', { name: 'x', tags: Array.from({ length: 21 }, (_, i) => `t${i}`) }, is(422));
  await runner.test('POST /contacts organisation', async () => {
    const { status, data } = await send('POST', '/contacts', { kind: 'organization', name: 'Acme GmbH', tags: ['Client', 'client'] });
    check(status === 200 && typeof data.id === 'string', `${status} ${JSON.stringify(data)}`);
    orgId = data.id as string;
  });
  await runner.test('POST /contacts person', async () => {
    const { status, data } = await send('POST', '/contacts', {
      name: '  Ada Lovelace ', email: ' ada@example.com ', phone: '', organizationId: orgId, tags: ['vip'],
      address: { street: 'Main St 1', city: 'Frankfurt', country: 'DE' }, notes: 'Met at the fair', attributes: { source: 'fair' },
    });
    check(status === 200 && typeof data.id === 'string', `${status} ${JSON.stringify(data)}`);
    contactId = data.id as string;
  });
  await step('POST /contacts blank name', 'POST', '/contacts', { name: '   ' }, below500);
  await step('GET /contacts', 'GET', '/contacts', undefined, is(200));
  await step('GET /contacts kind=person', 'GET', '/contacts?kind=person', undefined, is(200));
  await step('GET /contacts tag', 'GET', '/contacts?tag=client', undefined, is(200));
  await step('GET /contacts q', 'GET', '/contacts?q=ada&limit=1', undefined, is(200));
  await runner.test('GET /contacts by organisation', async () => {
    const { status } = await send('GET', `/contacts?organizationId=${orgId}&limit=x`);
    check(status === 200, `${status}`);
  });
  await step('GET /contacts bad kind', 'GET', '/contacts?kind=robot', undefined, is(422));
  await runner.test('GET /contacts/:id', async () => check((await send('GET', `/contacts/${contactId}`)).status === 200, 'read'));
  await step('GET /contacts/unknown', 'GET', `/contacts/${UNKNOWN}`, undefined, is(404));
  await step('GET /contacts/not-a-uuid', 'GET', '/contacts/not-a-uuid', undefined, below500);
  await runner.test('PATCH /contacts/:id', async () => {
    const { status } = await send('PATCH', `/contacts/${contactId}`, { phone: '+49 69 1', email: null, address: null, tags: [], notes: null, organizationId: null });
    check(status === 200, `${status}`);
  });
  await runner.test('PATCH /contacts/:id blank name', async () => {
    const { status } = await send('PATCH', `/contacts/${contactId}`, { name: '  ' });
    check(status < 500, `${status}`);
  });
  await runner.test('PATCH /contacts/:id bad body', async () => {
    const { status } = await send('PATCH', `/contacts/${contactId}`, { kind: 'robot' });
    check(status === 422, `${status}`);
  });
  await step('PATCH /contacts/unknown', 'PATCH', `/contacts/${UNKNOWN}`, { name: 'x' }, is(404));
  await runner.test('bob: contacts of another user are hidden', async () => {
    check((await send('GET', `/contacts/${contactId}`, undefined, {}, BOB_TOKEN)).status === 404, 'read');
    check((await send('PATCH', `/contacts/${contactId}`, { name: 'Bob' }, {}, BOB_TOKEN)).status === 404, 'patch');
    check((await send('DELETE', `/contacts/${contactId}`, undefined, {}, BOB_TOKEN)).status === 404, 'delete');
  });
  await bob('GET /contacts', 'GET', '/contacts', undefined, is(200));
  await bob('POST /contacts', 'POST', '/contacts', { name: 'Bob contact' }, is(200));
  await step('POST /contacts in the space', 'POST', '/contacts', { name: 'Space contact' }, is(200), space);
  await step('GET /contacts in the space', 'GET', '/contacts', undefined, is(200), space);
  await bob('GET /contacts in a space he is not in', 'GET', '/contacts', undefined, below500, space);
  await bob('POST /contacts in a space he is not in', 'POST', '/contacts', { name: 'x' }, below500, space);
  await runner.test('DELETE /contacts/:id', async () => check((await send('DELETE', `/contacts/${contactId}`)).status === 200, 'delete'));
  await runner.test('DELETE /contacts/:id again', async () => check((await send('DELETE', `/contacts/${contactId}`)).status === 404, 'again'));

  // ── calendar (nothing connected: every provider call stops before leaving the machine) ──
  await step('GET /calendar/calendars', 'GET', '/calendar/calendars', undefined, is(200));
  await step('GET /calendar/calendars fresh', 'GET', '/calendar/calendars?fresh=true', undefined, is(200));
  await step('GET /calendar/calendars fresh too long', 'GET', '/calendar/calendars?fresh=always', undefined, is(422));
  // Calendar is not a space route (src/api/space-routes.ts): the workspace header is ignored.
  await step('GET /calendar/calendars with a space header', 'GET', '/calendar/calendars', undefined, is(200), space);
  await bob('GET /calendar/calendars', 'GET', '/calendar/calendars', undefined, is(200));
  await step('PUT /calendar/preferences', 'PUT', '/calendar/preferences', { visible: ['google:primary', 'google:primary'], hideDeclined: true }, is(200));
  await step('PUT /calendar/preferences empty', 'PUT', '/calendar/preferences', {}, is(200));
  await step('PUT /calendar/preferences bad key', 'PUT', '/calendar/preferences', { visible: ['no-provider'] }, below500);
  await step('PUT /calendar/preferences bad type', 'PUT', '/calendar/preferences', { hideDeclined: 'yes' }, is(422));
  await bob('PUT /calendar/preferences', 'PUT', '/calendar/preferences', { hideDeclined: false }, is(200));
  await step('GET /calendar/calendars after preferences', 'GET', '/calendar/calendars', undefined, is(200));
  await step('GET /calendar/events', 'GET', '/calendar/events?from=2026-03-01T00:00:00Z&to=2026-03-08T00:00:00Z', undefined, is(200));
  await step('GET /calendar/events range too long', 'GET', '/calendar/events?from=2026-01-01T00:00:00Z&to=2026-06-01T00:00:00Z', undefined, is(400));
  await step('GET /calendar/events reversed', 'GET', '/calendar/events?from=2026-03-08T00:00:00Z&to=2026-03-01T00:00:00Z', undefined, is(400));
  await step('GET /calendar/events not dates', 'GET', '/calendar/events?from=x&to=y', undefined, is(400));
  await step('GET /calendar/events without range', 'GET', '/calendar/events', undefined, is(422));
  await step('POST /calendar/events unconfirmed', 'POST', '/calendar/events', { ...CAL_EVENT, confirm: false }, is(409));
  await step('POST /calendar/events without title', 'POST', '/calendar/events', { ...CAL_EVENT, title: undefined }, is(400));
  await step('POST /calendar/events bad provider', 'POST', '/calendar/events', { ...CAL_EVENT, provider: 'yahoo' }, is(422));
  await step('POST /calendar/events bad account', 'POST', '/calendar/events', { ...CAL_EVENT, account: 'not an address' }, is(400));
  await step('POST /calendar/events unknown account', 'POST', '/calendar/events', { ...CAL_EVENT, account: 'nobody@example.com' }, is(404));
  await step('POST /calendar/events unknown calendar', 'POST', '/calendar/events', { ...CAL_EVENT, calendarId: 'team@group.calendar.google.com' }, is(404));
  await step('POST /calendar/events bad reminder', 'POST', '/calendar/events', { ...CAL_EVENT, reminderMinutes: 40321 }, is(422));
  await step('POST /calendar/events bad recurrence', 'POST', '/calendar/events', { ...CAL_EVENT, recurrence: { freq: 'hourly' } }, is(400));
  await step('POST /calendar/events not connected', 'POST', '/calendar/events', { ...CAL_EVENT, reminderMinutes: null }, below500);
  await step('POST /calendar/events microsoft not connected', 'POST', '/calendar/events', { ...CAL_EVENT, provider: 'microsoft', recurrence: { freq: 'weekly', count: 3 } }, below500);
  await step('POST /calendar/events with a space header', 'POST', '/calendar/events', CAL_EVENT, below500, space);
  await step('PATCH /calendar/events/:id unconfirmed', 'PATCH', '/calendar/events/evt-1', { ...CAL_EVENT, confirm: false }, is(409));
  await step('PATCH /calendar/events/:id not connected', 'PATCH', '/calendar/events/evt-1', CAL_EVENT, below500);
  await step('PATCH /calendar/events/:id told guests, not connected', 'PATCH', '/calendar/events/evt-1', { ...CAL_EVENT, notifyAttendees: true, scope: 'all' }, below500);
  await step('PATCH /calendar/events/:id bad scope', 'PATCH', '/calendar/events/evt-1', { ...CAL_EVENT, scope: 'some' }, is(422));
  await step('DELETE /calendar/events/:id unconfirmed', 'DELETE', '/calendar/events/evt-1', { provider: 'google', confirm: false }, is(409));
  await step('DELETE /calendar/events/:id not connected', 'DELETE', '/calendar/events/evt-1', { provider: 'google', confirm: true }, below500);
  await step('DELETE /calendar/events/:id told guests, not connected', 'DELETE', '/calendar/events/evt-1', { provider: 'microsoft', confirm: true, notifyAttendees: true, scope: 'this' }, below500);
  await step('DELETE /calendar/events/:id without body', 'DELETE', '/calendar/events/evt-1', undefined, is(422));
  await step('GET /calendar/events/:id/details not connected', 'GET', '/calendar/events/evt-1/details?provider=google', undefined, below500);
  await step('GET /calendar/events/:id/details unknown account', 'GET', '/calendar/events/evt-1/details?provider=microsoft&account=nobody@example.com', undefined, is(404));
  await step('GET /calendar/events/:id/details bad provider', 'GET', '/calendar/events/evt-1/details?provider=yahoo', undefined, is(422));
  await step('POST /calendar/events/:id/respond not connected', 'POST', '/calendar/events/evt-1/respond', { provider: 'google', response: 'tentative' }, below500);
  await step('POST /calendar/events/:id/respond bad answer', 'POST', '/calendar/events/evt-1/respond', { provider: 'google', response: 'maybe' }, is(422));
  await step('POST /calendar/freebusy not connected', 'POST', '/calendar/freebusy', { provider: 'google', attendees: ['ada@example.com'], from: '2026-03-03T00:00:00Z', to: '2026-03-04T00:00:00Z' }, below500);
  await step('POST /calendar/freebusy range too long', 'POST', '/calendar/freebusy', { provider: 'google', attendees: [], from: '2026-03-01T00:00:00Z', to: '2026-03-12T00:00:00Z' }, is(400));
  await step('POST /calendar/freebusy too many guests', 'POST', '/calendar/freebusy', { provider: 'google', attendees: Array.from({ length: 21 }, (_, i) => `g${i}@example.com`), from: '2026-03-03T00:00:00Z', to: '2026-03-04T00:00:00Z' }, is(422));
  await bob('POST /calendar/events not connected', 'POST', '/calendar/events', CAL_EVENT, below500);
  // Audit (docs/plans/rust-port-consistency.md §2.2): a warm calendar list, then the account-change routes,
  // then the list again. No account is connected (no fake OAuth provider, see the 4f-2 handoff), so only the
  // refusal paths of the account-change routes run.
  await step('audit: GET /calendar/calendars warm', 'GET', '/calendar/calendars', undefined, is(200));
  await step('audit: POST /auth/oauth/google/accounts/default unknown', 'POST', '/auth/oauth/google/accounts/default', { account: 'nobody@example.com' }, below500);
  await step('audit: POST /auth/oauth/google/disconnect not connected', 'POST', '/auth/oauth/google/disconnect', {}, below500);
  await step('audit: GET /calendar/calendars after account change', 'GET', '/calendar/calendars', undefined, is(200));

  // ── email: categories, index, triage settings (DB only) ──
  await step('GET /email/categories', 'GET', '/email/categories', undefined, is(200));
  await step('PUT /email/categories', 'PUT', '/email/categories', { categories: { work: 'Work mail', news: 'Newsletters' } }, below500);
  await step('PUT /email/categories bad body', 'PUT', '/email/categories', { categories: 'work' }, below500);
  await step('PUT /email/categories empty', 'PUT', '/email/categories', {}, below500);
  await step('GET /email/categories after change', 'GET', '/email/categories', undefined, is(200));
  await bob('GET /email/categories', 'GET', '/email/categories', undefined, is(200));
  await step('GET /email/index', 'GET', '/email/index', undefined, is(200));
  await step('PUT /email/index on', 'PUT', '/email/index', { enabled: true }, is(200));
  await step('PUT /email/index off', 'PUT', '/email/index', { enabled: false }, is(200));
  await step('PUT /email/index bad body', 'PUT', '/email/index', { enabled: 'yes' }, is(422));
  await bob('GET /email/index', 'GET', '/email/index', undefined, is(200));
  await step('GET /email/triage/settings', 'GET', '/email/triage/settings', undefined, is(200));
  await step('PUT /email/triage/settings', 'PUT', '/email/triage/settings', { applyLabels: true, autoArchive: false, archiveCategories: ['news'], instructions: 'Invoices are high.', skipDialog: true, auto: false }, is(200));
  await step('PUT /email/triage/settings bad scope', 'PUT', '/email/triage/settings', { scope: 'everything' }, is(422));
  await step('GET /email/triage/settings after change', 'GET', '/email/triage/settings', undefined, is(200));
  await bob('GET /email/triage/settings', 'GET', '/email/triage/settings', undefined, is(200));
  await step('GET /email/triage/review', 'GET', '/email/triage/review', undefined, is(200));
  await step('GET /email/triage/run', 'GET', '/email/triage/run', undefined, is(200));
  await step('POST /email/triage/run/cancel', 'POST', '/email/triage/run/cancel', undefined, is(200));
  await step('GET /email/accounts', 'GET', '/email/accounts', undefined, is(200));
  await bob('GET /email/accounts', 'GET', '/email/accounts', undefined, is(200));

  // ── email: OAuth mailbox routes without a connected mailbox ──
  const noMailbox: Array<[string, string, unknown?]> = [
    ['GET', '/email/inbox?limit=5'],
    ['GET', '/email/messages'],
    ['GET', '/email/messages?folder=sent&provider=google'],
    ['GET', '/email/message/msg-1'],
    ['POST', '/email/message/msg-1/mark-read'],
    ['POST', '/email/message/msg-1/reply-options'],
    ['POST', '/email/message/msg-1/summarize'],
    ['POST', '/email/message/msg-1/draft', { instruction: 'Say yes' }],
    ['POST', '/email/message/msg-1/task'],
    ['POST', '/email/message/msg-1/archive'],
    ['POST', '/email/message/msg-1/unarchive'],
    ['POST', '/email/message/msg-1/save-draft', { body: 'Thanks' }],
    ['GET', '/email/message/msg-1/attachment/att-1'],
    ['GET', '/email/thread/thr-1'],
    ['POST', '/email/messages/batch', { ids: ['msg-1'], action: 'read' }],
    ['POST', '/email/send', { to: 'a@example.com', subject: 's', body: 'b', confirm: true }],
    ['POST', '/email/snooze', { ids: ['msg-1'], wakeAt: '2026-03-04T08:00:00Z', from: { email: 'ada@example.com' }, subject: 'Hi', snippet: 'Hello' }],
    ['GET', '/email/snoozed'],
    ['GET', '/email/snoozed?provider=microsoft'],
    ['POST', '/email/triage', { items: [TRIAGE_ITEM] }],
    ['POST', '/email/triage/backlog', { model: 'fake-model', limit: 10 }],
    ['POST', '/email/triage/preview', { items: [{ id: 'msg-1', unread: true }] }],
    ['POST', '/email/triage/preview', { items: [{ id: 'msg-1', unread: true, mailbox: `imap:${UNKNOWN}` }] }],
    ['POST', '/email/triage/run', { newest: 5 }],
    ['POST', '/email/triage/run', { items: [{ ...TRIAGE_ITEM, mailbox: `imap:${UNKNOWN}` }] }],
  ];
  for (const [method, path, body] of noMailbox) await step(`no mailbox: ${method} ${path}`, method, path, body, below500);
  await bob('POST /email/send no mailbox', 'POST', '/email/send', { to: 'a@example.com', subject: 's', body: 'b', confirm: true }, below500);
  await step('POST /email/send unconfirmed', 'POST', '/email/send', { to: 'a@example.com', subject: 's', body: 'b' }, is(409));
  await step('POST /email/send confirm not a boolean', 'POST', '/email/send', { to: 'a@example.com', subject: 's', body: 'b', confirm: 'true' }, is(422));
  await step('POST /email/send empty body', 'POST', '/email/send', { to: 'a@example.com', subject: 's', body: '' }, is(422));
  await step('POST /email/messages/batch bad action', 'POST', '/email/messages/batch', { ids: ['msg-1'], action: 'explode' }, is(422));
  await step('GET /email/messages unknown folder', 'GET', '/email/messages?folder=attic', undefined, below500);
  await step('POST /email/snooze no ids', 'POST', '/email/snooze', { ids: [], wakeAt: 'x', from: { email: 'a' }, subject: '', snippet: '' }, is(422));
  await step('POST /email/snoozed/:id/unsnooze unknown', 'POST', '/email/snoozed/msg-1/unsnooze', undefined, below500);
  await step('POST /email/snoozed/:id/dismiss unknown', 'POST', '/email/snoozed/msg-1/dismiss', undefined, below500);
  await step('PUT /email/triage/label/:id unknown category', 'PUT', '/email/triage/label/msg-1', { priority: 'low', category: 'no-such' }, is(400));
  await step('PUT /email/triage/label/:id not seen', 'PUT', '/email/triage/label/msg-1', { priority: 'high', category: 'work' }, below500);
  await step('PUT /email/triage/label/:id bad priority', 'PUT', '/email/triage/label/msg-1', { priority: 'urgent', category: 'work' }, is(422));
  await step('POST /email/triage/backlog limit 0', 'POST', '/email/triage/backlog', { model: 'm', limit: 0 }, is(422));
  await step('POST /email/triage/run newest 0', 'POST', '/email/triage/run', { newest: 0 }, is(422));

  // ── email: held uploads (multipart) ──
  let uploadId = '';
  await runner.test('POST /email/uploads', async () => {
    const form = new FormData();
    form.append('file', new Blob(['hello'], { type: 'text/plain' }), 'hello.txt');
    const { status, data } = await send('POST', '/email/uploads', form);
    check(status === 200 && typeof data.id === 'string', `${status} ${JSON.stringify(data)}`);
    uploadId = data.id as string;
  });
  await runner.test('POST /email/uploads without file field', async () => {
    const form = new FormData();
    form.append('other', 'x');
    check((await send('POST', '/email/uploads', form)).status === 400, 'no file');
  });
  await runner.test('bob: DELETE /email/uploads/:id of another user', async () => {
    check((await send('DELETE', `/email/uploads/${uploadId}`, undefined, {}, BOB_TOKEN)).status < 500, 'bob');
  });
  await runner.test('DELETE /email/uploads/:id', async () => check((await send('DELETE', `/email/uploads/${uploadId}`)).status < 500, 'delete'));
  await step('DELETE /email/uploads/:id unknown', 'DELETE', '/email/uploads/up-unknown', undefined, below500);

  // ── mail: IMAP accounts on a closed loopback port ──
  let accountId = '';
  await step('POST /mail/accounts without incoming', 'POST', '/mail/accounts', { address: ADDRESS }, is(422));
  await step('POST /mail/accounts bad security', 'POST', '/mail/accounts', { address: ADDRESS, incoming: { ...CLOSED, security: 'ssl3' } }, is(422));
  await step('POST /mail/accounts bad address', 'POST', '/mail/accounts', { address: 'not-an-address', incoming: CLOSED }, is(400));
  await step('POST /mail/accounts bad protection level', 'POST', '/mail/accounts', { address: ADDRESS, incoming: CLOSED, defaultProtectionLevel: 5 }, is(422));
  await bob('POST /mail/accounts on the local network', 'POST', '/mail/accounts', { address: 'bob@example.com', incoming: CLOSED }, is(400));
  await runner.test('POST /mail/accounts', async () => {
    const { status, data } = await send('POST', '/mail/accounts', {
      address: ADDRESS, label: 'Conformance', displayName: 'Conf <Mail>', incoming: CLOSED, outgoing: { ...CLOSED, port: 9 },
      passwords: { incoming: 'imap-secret', outgoing: '' }, fileAttachments: false, defaultProtectionLevel: 2,
    });
    check(status === 201 && typeof data.id === 'string', `${status} ${JSON.stringify(data)}`);
    accountId = data.id as string;
  });
  await step('GET /mail/accounts', 'GET', '/mail/accounts', undefined, is(200));
  await bob('GET /mail/accounts', 'GET', '/mail/accounts', undefined, is(200));
  await runner.test('PATCH /mail/accounts/:id label only', async () => {
    const { status } = await send('PATCH', `/mail/accounts/${accountId}`, { label: 'Renamed', enabled: true, passwords: { outgoing: null } });
    check(status === 200, `${status}`);
  });
  await runner.test('PATCH /mail/accounts/:id connection change', async () => {
    const { status } = await send('PATCH', `/mail/accounts/${accountId}`, { incoming: { ...CLOSED, username: 'conf' }, folder: 'INBOX' });
    check(status === 200, `${status}`);
  });
  await runner.test('PATCH /mail/accounts/:id bad body', async () => {
    check((await send('PATCH', `/mail/accounts/${accountId}`, { enabled: 'yes' })).status === 422, 'bad body');
  });
  await step('PATCH /mail/accounts/unknown', 'PATCH', `/mail/accounts/${UNKNOWN}`, { label: 'x' }, is(404));
  await runner.test('bob: another user\'s mail account is hidden', async () => {
    check((await send('PATCH', `/mail/accounts/${accountId}`, { label: 'Bob' }, {}, BOB_TOKEN)).status === 404, 'patch');
    check((await send('POST', `/mail/accounts/${accountId}/test`, undefined, {}, BOB_TOKEN)).status === 404, 'test');
    check((await send('POST', `/mail/accounts/${accountId}/sync`, undefined, {}, BOB_TOKEN)).status === 404, 'sync');
    check((await send('DELETE', `/mail/accounts/${accountId}`, undefined, {}, BOB_TOKEN)).status === 404, 'delete');
    check((await send('GET', `/mail/client/messages?account=${accountId}`, undefined, {}, BOB_TOKEN)).status < 500, 'client list');
  });
  // Test names below say "closed port" but the stored password is already cleared: both answer
  // "No password is stored". Names stay as recorded in baseline/49-mail-recording.json.
  await runner.test('POST /mail/accounts/:id/test closed port', async () => check((await send('POST', `/mail/accounts/${accountId}/test`)).status < 500, 'test'));
  await runner.test('POST /mail/accounts/:id/sync closed port', async () => check((await send('POST', `/mail/accounts/${accountId}/sync`)).status < 500, 'sync'));
  await step('POST /mail/accounts/unknown/test', 'POST', `/mail/accounts/${UNKNOWN}/test`, undefined, is(404));
  await step('POST /mail/accounts/unknown/sync', 'POST', `/mail/accounts/${UNKNOWN}/sync`, undefined, is(404));
  await step('POST /mail/accounts in the space', 'POST', '/mail/accounts', { address: 'team@example.com', incoming: CLOSED }, below500, space);
  await step('GET /mail/accounts in the space', 'GET', '/mail/accounts', undefined, is(200), space);
  await bob('GET /mail/accounts in a space he is not in', 'GET', '/mail/accounts', undefined, below500, space);
  // The team account outlives this scenario: let the cron sweep claim it now (no request, no test entry).
  await awaitMailSweep(() => scenarioPsql(['-At', '-c', "SELECT failures FROM mail_accounts WHERE address = 'team@example.com'"]).trim());
  // One claim per run: the failed sweep backs the account off for 10 minutes only, so a slower run (the Rust front)
  // reached that retry inside 54/55 and recorded `failures: 2` there (e90fc75b). Push the next due time past the run;
  // `last_sync_at` is a normalised `<time>`, so this recording does not change.
  seedSql("UPDATE mail_accounts SET last_sync_at = now() + interval '1 day' WHERE address = 'team@example.com'");

  await runner.test('seed one received message with an attachment', async () => {
    seedSql(`
      INSERT INTO mail_messages (id, account_id, user_id, status, remote_id, message_id_header, from_address, to_addresses,
          subject, snippet, body_text, attachments, unread, date, size, protection_level)
        SELECT '${RECEIVED}', id, user_id, 'received', 'uid-1', '<conf-1@example.com>',
          '{"address":"ada@example.com","name":"Ada"}'::jsonb, '[{"address":"${ADDRESS}"}]'::jsonb,
          'Quarterly figures', 'Please review the attached figures', 'Please review the attached figures before Friday.',
          '[{"filename":"figures.txt","contentType":"text/plain","size":5}]'::jsonb, true, '2026-03-03T10:00:00Z', ${RAW.length}, 2
        FROM mail_accounts WHERE address = '${ADDRESS}';
      INSERT INTO mail_raw (message_id, raw) VALUES ('${RECEIVED}', convert_to(${sqlString(RAW)}, 'UTF8'));
    `);
  });

  // ── mail: stored messages ──
  await step('GET /mail/messages', 'GET', '/mail/messages', undefined, is(200));
  await runner.test('GET /mail/messages by account and status', async () => {
    check((await send('GET', `/mail/messages?account=${accountId}&status=received&unread=true&q=figures&limit=10`)).status === 200, 'list');
  });
  await step('GET /mail/messages paged', 'GET', `/mail/messages?before=2026-03-04T00:00:00Z&beforeId=${UNKNOWN}`, undefined, is(200));
  await step('GET /mail/messages unparsable before', 'GET', '/mail/messages?before=yesterday', undefined, is(200));
  await step('GET /mail/messages bad status', 'GET', '/mail/messages?status=lost', undefined, is(422));
  await bob('GET /mail/messages', 'GET', '/mail/messages', undefined, is(200));
  await step('GET /mail/messages/:id', 'GET', `/mail/messages/${RECEIVED}`, undefined, is(200));
  await step('GET /mail/messages/unknown', 'GET', `/mail/messages/${UNKNOWN}`, undefined, is(404));
  await bob('GET /mail/messages/:id hidden', 'GET', `/mail/messages/${RECEIVED}`, undefined, is(404));
  await step('PATCH /mail/messages/:id read', 'PATCH', `/mail/messages/${RECEIVED}`, { unread: false }, is(200));
  await step('PATCH /mail/messages/:id bad body', 'PATCH', `/mail/messages/${RECEIVED}`, { unread: 'no' }, is(422));
  await step('PATCH /mail/messages/unknown', 'PATCH', `/mail/messages/${UNKNOWN}`, { unread: true }, is(404));
  await bob('PATCH /mail/messages/:id hidden', 'PATCH', `/mail/messages/${RECEIVED}`, { unread: true }, is(404));
  await step('GET /mail/messages/:id/attachments/0', 'GET', `/mail/messages/${RECEIVED}/attachments/0`, undefined, is(200));
  await step('GET /mail/messages/:id/attachments/7 missing', 'GET', `/mail/messages/${RECEIVED}/attachments/7`, undefined, is(404));
  await step('GET /mail/messages/:id/attachments/x bad index', 'GET', `/mail/messages/${RECEIVED}/attachments/x`, undefined, is(422));
  await step('GET /mail/messages/unknown/attachments/0', 'GET', `/mail/messages/${UNKNOWN}/attachments/0`, undefined, is(404));
  await bob('GET /mail/messages/:id/attachments/0 hidden', 'GET', `/mail/messages/${RECEIVED}/attachments/0`, undefined, is(404));

  // ── mail: the IMAP view of the Email page ──
  await runner.test('GET /mail/client/messages', async () => {
    check((await send('GET', `/mail/client/messages?account=${accountId}&folder=inbox&unread=true&limit=5`)).status < 500, 'list');
  });
  await step('GET /mail/client/messages unknown account', 'GET', `/mail/client/messages?account=${UNKNOWN}`, undefined, below500);
  await step('GET /mail/client/messages without account', 'GET', '/mail/client/messages', undefined, is(422));
  await step('GET /mail/client/messages bad folder', 'GET', `/mail/client/messages?account=${UNKNOWN}&folder=attic`, undefined, is(422));
  await step('GET /mail/client/messages/:id', 'GET', `/mail/client/messages/${RECEIVED}`, undefined, is(200));
  await step('GET /mail/client/messages/unknown', 'GET', `/mail/client/messages/${UNKNOWN}`, undefined, is(404));
  await bob('GET /mail/client/messages/:id hidden', 'GET', `/mail/client/messages/${RECEIVED}`, undefined, is(404));
  await step('POST /mail/client/messages/batch unread', 'POST', '/mail/client/messages/batch', { ids: [RECEIVED, UNKNOWN], action: 'unread' }, is(200));
  await step('POST /mail/client/messages/batch empty', 'POST', '/mail/client/messages/batch', { ids: [], action: 'read' }, is(422));
  await bob('POST /mail/client/messages/batch hidden', 'POST', '/mail/client/messages/batch', { ids: [RECEIVED], action: 'read' }, is(200));

  // ── email: AI help on IMAP mail (no model call: unknown or hidden ids), the to-do and the owner's label ──
  for (const op of ['summarize', 'reply-options', 'draft']) {
    await step(`POST /email/imap/message/unknown/${op}`, 'POST', `/email/imap/message/${UNKNOWN}/${op}`, op === 'draft' ? { instruction: 'Say yes' } : undefined, is(404));
    await bob(`POST /email/imap/message/:id/${op} hidden`, 'POST', `/email/imap/message/${RECEIVED}/${op}`, op === 'draft' ? {} : undefined, is(404));
  }
  await step('POST /email/imap/message/:id/draft bad instruction', 'POST', `/email/imap/message/${RECEIVED}/draft`, { instruction: 'x'.repeat(501) }, is(422));
  await step('POST /email/imap/message/:id/task', 'POST', `/email/imap/message/${RECEIVED}/task`, undefined, is(200));
  await step('POST /email/imap/message/unknown/task', 'POST', `/email/imap/message/${UNKNOWN}/task`, undefined, is(404));
  await bob('POST /email/imap/message/:id/task hidden', 'POST', `/email/imap/message/${RECEIVED}/task`, undefined, is(404));
  await step('PUT /email/imap/triage/label/:id', 'PUT', `/email/imap/triage/label/${RECEIVED}`, { priority: 'high', category: 'work' }, is(200));
  await step('PUT /email/imap/triage/label/:id unknown category', 'PUT', `/email/imap/triage/label/${RECEIVED}`, { priority: 'high', category: 'no-such' }, is(400));
  await step('PUT /email/imap/triage/label/unknown', 'PUT', `/email/imap/triage/label/${UNKNOWN}`, { priority: 'low', category: 'work' }, is(404));
  await step('PUT /email/imap/triage/label/:id bad id', 'PUT', `/email/imap/triage/label/${'x'.repeat(65)}`, { priority: 'low', category: 'work' }, is(422));
  await step('GET /email/triage/review after a label', 'GET', '/email/triage/review', undefined, is(200));

  // ── mail: drafts (send answers 502 "No password is stored for the outgoing server", no connect) ──
  let draftId = '';
  let replyId = '';
  await runner.test('POST /mail/drafts', async () => {
    const { status, data } = await send('POST', '/mail/drafts', { accountId, to: 'Ada <ada@example.com>, bob@example.com', cc: ['carol@example.com'], subject: 'Figures\r\nBcc: x', body: 'Attached.' });
    check(status === 201 && typeof data.id === 'string', `${status} ${JSON.stringify(data)}`);
    draftId = data.id as string;
  });
  await runner.test('POST /mail/drafts reply to all', async () => {
    const { status, data } = await send('POST', '/mail/drafts', { replyTo: RECEIVED, all: true, body: 'Thanks, looks good.' });
    check(status === 201 && typeof data.id === 'string', `${status} ${JSON.stringify(data)}`);
    replyId = data.id as string;
  });
  await step('POST /mail/drafts without account', 'POST', '/mail/drafts', { subject: 'x' }, is(404));
  await step('POST /mail/drafts unknown account', 'POST', '/mail/drafts', { accountId: UNKNOWN }, is(404));
  await step('POST /mail/drafts reply to unknown', 'POST', '/mail/drafts', { replyTo: UNKNOWN }, is(404));
  await step('POST /mail/drafts bad recipients', 'POST', '/mail/drafts', { accountId: UNKNOWN, to: 42 }, is(422));
  await bob('POST /mail/drafts reply hidden', 'POST', '/mail/drafts', { replyTo: RECEIVED }, is(404));
  await runner.test('POST /mail/drafts bad address', async () => {
    check((await send('POST', '/mail/drafts', { accountId, to: 'not an address' })).status < 500, 'bad address');
  });
  await runner.test('PATCH /mail/drafts/:id', async () => {
    check((await send('PATCH', `/mail/drafts/${draftId}`, { to: [], cc: 'dave@example.com', subject: 'Figures v2', body: 'Updated.' })).status === 200, 'patch');
  });
  await runner.test('PATCH /mail/drafts/:id bad body', async () => {
    check((await send('PATCH', `/mail/drafts/${draftId}`, { subject: 7 })).status === 422, 'bad');
  });
  await step('PATCH /mail/drafts/unknown', 'PATCH', `/mail/drafts/${UNKNOWN}`, { subject: 'x' }, is(404));
  await step('PATCH /mail/drafts/:id of a received message', 'PATCH', `/mail/drafts/${RECEIVED}`, { subject: 'x' }, is(404));
  await runner.test('bob: another user\'s draft is hidden', async () => {
    check((await send('PATCH', `/mail/drafts/${draftId}`, { subject: 'Bob' }, {}, BOB_TOKEN)).status === 404, 'patch');
    check((await send('POST', `/mail/drafts/${draftId}/send`, { confirm: true }, {}, BOB_TOKEN)).status < 500, 'send');
    check((await send('DELETE', `/mail/drafts/${draftId}`, undefined, {}, BOB_TOKEN)).status === 404, 'delete');
  });
  await runner.test('POST /mail/drafts/:id/send unconfirmed', async () => {
    check((await send('POST', `/mail/drafts/${draftId}/send`, { confirm: false })).status === 400, 'unconfirmed');
  });
  await runner.test('POST /mail/drafts/:id/send stale revision', async () => {
    check((await send('POST', `/mail/drafts/${draftId}/send`, { confirm: true, expectedRevision: '0'.repeat(64) })).status < 500, 'stale');
  });
  await runner.test('POST /mail/drafts/:id/send bad revision', async () => {
    check((await send('POST', `/mail/drafts/${draftId}/send`, { confirm: true, expectedRevision: 'abc' })).status === 422, 'bad revision');
  });
  await runner.test('POST /mail/drafts/:id/send closed port', async () => {
    check((await send('POST', `/mail/drafts/${replyId}/send`, { confirm: true })).status < 600, 'send');
  });
  await step('POST /mail/drafts/unknown/send', 'POST', `/mail/drafts/${UNKNOWN}/send`, { confirm: true }, below500);
  await step('GET /mail/messages after the drafts', 'GET', '/mail/messages?status=draft', undefined, is(200));
  await runner.test('DELETE /mail/drafts/:id', async () => check((await send('DELETE', `/mail/drafts/${draftId}`)).status === 200, 'delete'));
  await runner.test('DELETE /mail/drafts/:id again', async () => check((await send('DELETE', `/mail/drafts/${draftId}`)).status === 404, 'again'));
  await step('DELETE /mail/drafts/:id of a received message', 'DELETE', `/mail/drafts/${RECEIVED}`, undefined, is(404));

  // ── mail: account removal (its messages go with it) ──
  await step('DELETE /mail/accounts/unknown', 'DELETE', `/mail/accounts/${UNKNOWN}`, undefined, is(404));
  await runner.test('DELETE /mail/accounts/:id', async () => check((await send('DELETE', `/mail/accounts/${accountId}`)).status === 200, 'delete'));
  await runner.test('DELETE /mail/accounts/:id again', async () => check((await send('DELETE', `/mail/accounts/${accountId}`)).status === 404, 'again'));
  await step('GET /mail/messages after the account went', 'GET', '/mail/messages', undefined, is(200));
}

/** A SQL string literal (E'' form keeps the CRLFs of the raw message). */
function sqlString(value: string): string {
  return `E'${value.replace(/\\/g, '\\\\').replace(/'/g, "\\'").replace(/\r/g, '\\r').replace(/\n/g, '\\n')}'`;
}
