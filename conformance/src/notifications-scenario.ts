/**
 * Notifications scenario: the whole `notifications` route group (plan item
 * 2a-3), including what the scripts/e2e suite leaves out — filled inboxes,
 * filters and paging, marking one row read, someone else's row, the request
 * guards (anonymous, invalid token, non-canonical path, validation) and the
 * workspace header.
 *
 * No route files a notification on request, so the rows are seeded straight
 * into the scenario database (`seedSql`): three for the suite's user and one
 * for a second user.
 * Runs last: the agent flows before it never file notifications.
 */
import type { APIClient } from '../../scripts/e2e/client.ts';
import { fixtures } from '../../scripts/e2e/fixtures.ts';
import type { TestRunner } from '../../scripts/e2e/runner.ts';
import { seedSql } from './db.ts';

const OTHER_USER = '0c0c0c0c-0c0c-4c0c-8c0c-0c0c0c0c0c0c';
const OTHER_ROW = '0d0d0d0d-0d0d-4d0d-8d0d-0d0d0d0d0d0d';

interface Notification { id: string; title: string; read: boolean }
interface Inbox { notifications: Notification[]; unreadCount: number }

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

export async function testNotificationsNative(runner: TestRunner, client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const raw = (method: string, path: string, headers: Record<string, string> = {}) =>
    fetch(`${base}${path}`, { method, headers: { Connection: 'close', ...headers } });
  const authed = { Authorization: `Bearer ${fixtures.authToken}` };

  await runner.test('seed notifications', async () => {
    seedSql(`
      INSERT INTO users (id, username) VALUES ('${OTHER_USER}', 'conformance_other');
      INSERT INTO notifications (user_id, type, title, body, metadata, delivered_channels, created_at)
        SELECT id, 'agent_done', 'First', 'body one', '{"k": [1, "x"], "nested": {"b": true}}', '{web}', now() - interval '3 minutes'
        FROM users WHERE username = 'conformance_user';
      INSERT INTO notifications (user_id, type, title, read, created_at)
        SELECT id, 'pipeline_summary', 'Second', true, now() - interval '2 minutes' FROM users WHERE username = 'conformance_user';
      INSERT INTO notifications (user_id, type, title, created_at)
        SELECT id, 'approval_request', 'Third', now() - interval '1 minute' FROM users WHERE username = 'conformance_user';
      INSERT INTO notifications (id, user_id, type, title) VALUES ('${OTHER_ROW}', '${OTHER_USER}', 'agent_done', 'Not yours');
    `);
  });

  let inbox: Inbox = { notifications: [], unreadCount: 0 };
  await runner.test('GET /notifications lists own rows newest first', async () => {
    const { status, data } = await client.request<Inbox>('GET', '/notifications');
    check(status === 200, `status ${status}`);
    inbox = data;
    check(data.notifications.map((n) => n.title).join() === 'Third,Second,First', JSON.stringify(data));
    check(data.unreadCount === 2, `unreadCount ${data.unreadCount}`);
  });

  for (const query of ['unread=1', 'unread=true', 'type=agent', 'type=pipeline_summary', 'limit=1&offset=1', 'limit=abc&offset=-3', 'limit=0', 'limit=500', 'offset=2', 'type=Bad', 'type=', `type=${'a'.repeat(33)}`]) {
    await runner.test(`GET /notifications?${query}`, async () => {
      await client.request('GET', `/notifications?${query}`);
    });
  }

  await runner.test('POST /notifications/:id/read marks an own row', async () => {
    const third = inbox.notifications.find((n) => n.title === 'Third');
    check(third !== undefined, 'seeded row missing');
    const { data } = await client.request<{ success: boolean }>('POST', `/notifications/${third?.id}/read`);
    check(data.success === true, JSON.stringify(data));
  });

  // The suite's user is the install's first user, an admin: by id, an admin
  // reaches any personal row (`scope.own(…, { byId: true })`). The non-admin
  // refusal is covered by the Rust integration test (tests/pipeline_pg.rs).
  await runner.test("POST /notifications/:id/read by an admin reaches another user's row", async () => {
    const { data } = await client.request<{ success: boolean }>('POST', `/notifications/${OTHER_ROW}/read`);
    check(data.success === true, JSON.stringify(data));
  });

  await runner.test('POST /notifications/:id/read with a non-uuid id', async () => {
    const { data } = await client.request<{ success: boolean }>('POST', '/notifications/not-a-uuid/read');
    check(data.success === false, JSON.stringify(data));
  });

  await runner.test('workspace header: default, unknown slug', async () => {
    for (const ws of ['default', 'no-such-workspace']) {
      const res = await raw('GET', '/notifications', { ...authed, 'X-Octipus-Workspace': ws });
      check(res.status === 200, `${ws}: ${res.status}`);
      await res.text();
    }
  });

  await runner.test('anonymous and invalid-token requests are refused', async () => {
    for (const [method, path, headers] of [
      ['GET', '/notifications', {}],
      ['POST', '/notifications/read-all', {}],
      ['GET', '/notifications', { Authorization: 'Bearer not-a-session' }],
      ['POST', `/notifications/${OTHER_ROW}/read`, { Cookie: 'session_token=not-a-session' }],
    ] as const) {
      const res = await raw(method, path, headers);
      check(res.status === 401, `${method} ${path}: ${res.status}`);
      await res.text();
    }
  });

  await runner.test('non-canonical path is refused', async () => {
    const res = await raw('POST', '/notifications/%61bc/read', authed);
    check(res.status === 400, `status ${res.status}`);
    await res.text();
  });

  await runner.test('POST /notifications/read-all then the inbox is read', async () => {
    const { data } = await client.request<{ success: boolean }>('POST', '/notifications/read-all');
    check(data.success === true, JSON.stringify(data));
    const after = await client.request<Inbox>('GET', '/notifications');
    check(after.data.unreadCount === 0, JSON.stringify(after.data));
  });
}
