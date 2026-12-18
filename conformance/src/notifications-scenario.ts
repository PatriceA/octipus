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
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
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

  for (const query of ['unread=1', 'unread=true', 'type=agent', 'type=pipeline_summary', 'limit=1&offset=1', 'limit=abc&offset=-3', 'limit=0', 'limit=500', 'offset=2', 'type=Bad', 'type=', 'type=%00', 'type=a%00b', `type=${'a'.repeat(33)}`]) {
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
  // refusal is the `notifications-tenancy` scenario below.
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

export const BOB = '0e0e0e0e-0e0e-4e0e-8e0e-0e0e0e0e0e0e';
export const BOB_WS = '0f0f0f0f-0f0f-4f0f-8f0f-0f0f0f0f0f0f';
export const SPACE = '1a1a1a1a-1a1a-4a1a-8a1a-1a1a1a1a1a1a';
const BOB_ROW = '1b1b1b1b-1b1b-4b1b-8b1b-1b1b1b1b1b1b';
const ADMIN_ROW = '1c1c1c1c-1c1c-4c1c-8c1c-1c1c1c1c1c1c';
export const BOB_TOKEN = 'conformance-bob-session';

/**
 * Notifications tenancy scenario: the refusals a non-admin gets (plan item
 * #31). The suite's user is an admin, so a second, non-admin user `bob` is
 * seeded with a login session (the `session:<sha256(token)>` cache row Node's
 * SessionManager reads) and a shared space he is not a member of. Covers
 * markRead of someone else's row (silent `false`, row unchanged) and every
 * notifications route under a denied shared-space header (refused before any
 * update). Its own scenario, so the `notifications-native` recording stays
 * as recorded.
 */
export async function testNotificationsTenancy(runner: TestRunner, client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const asBob = async (method: string, path: string, headers: Record<string, string> = {}) => {
    const res = await fetch(`${base}${path}`, {
      method, headers: { Connection: 'close', Authorization: `Bearer ${BOB_TOKEN}`, ...headers },
    });
    return { status: res.status, data: (await res.json()) as Record<string, unknown> };
  };
  const adminUnread = async () => (await client.request<Inbox>('GET', '/notifications?unread=1')).data;

  await runner.test('seed a non-admin user, his session, a shared space and one row each', async () => {
    const iso = (sql: string) => `to_char((${sql}) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')`;
    seedSql(`
      INSERT INTO users (id, username, is_admin) VALUES ('${BOB}', 'conformance_bob', false);
      INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
        VALUES ('${BOB_WS}', '${BOB}', 'default', 'Default', 'default', true, 'personal');
      INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('${SPACE}', 'conf-team', 'Conf Team', 'conf-team', 'shared');
      INSERT INTO workspace_members (workspace_id, user_id, role)
        SELECT '${SPACE}', id, 'owner' FROM users WHERE username = 'conformance_user';
      INSERT INTO kv_store (key, value, expires_at)
        SELECT 'session:' || encode(sha256('${BOB_TOKEN}'::bytea), 'hex'),
          json_build_object('userId', '${BOB}', 'username', 'conformance_bob', 'isAdmin', false,
            'createdAt', ${iso('now()')}, 'expiresAt', ${iso("now() + interval '1 hour'")},
            'lastActivityAt', ${iso('now()')})::text,
          now() + interval '1 hour';
      INSERT INTO notifications (id, user_id, type, title) VALUES ('${BOB_ROW}', '${BOB}', 'agent_done', 'Bob own');
      INSERT INTO notifications (id, user_id, type, title)
        SELECT '${ADMIN_ROW}', id, 'agent_done', 'Tenant target' FROM users WHERE username = 'conformance_user';
    `);
  });

  await runner.test('non-admin GET /notifications lists only his own row', async () => {
    const { status, data } = await asBob('GET', '/notifications');
    check(status === 200, `status ${status}`);
    const titles = (data.notifications as Notification[]).map((n) => n.title).join();
    check(titles === 'Bob own' && data.unreadCount === 1, JSON.stringify(data));
  });

  await runner.test("non-admin POST /notifications/:id/read on another user's row is a silent false", async () => {
    const { status, data } = await asBob('POST', `/notifications/${ADMIN_ROW}/read`);
    check(status === 200 && data.success === false, `${status} ${JSON.stringify(data)}`);
    const inbox = await adminUnread();
    check(inbox.notifications.some((n) => n.id === ADMIN_ROW && !n.read) && inbox.unreadCount === 1, JSON.stringify(inbox));
  });

  await runner.test('non-admin with a denied shared-space header is refused on every route', async () => {
    for (const ws of [SPACE, 'conf-team']) {
      for (const [method, path] of [
        ['GET', '/notifications'],
        ['POST', '/notifications/read-all'],
        ['POST', `/notifications/${BOB_ROW}/read`],
      ] as const) {
        const { status, data } = await asBob(method, path, { 'X-Octipus-Workspace': ws });
        check(status === 404 && data.code === 'workspace_denied', `${ws} ${method} ${path}: ${status} ${JSON.stringify(data)}`);
      }
    }
  });

  await runner.test('rows are unchanged after the refusals', async () => {
    const { data } = await asBob('GET', '/notifications');
    check(data.unreadCount === 1 && (data.notifications as Notification[])[0]?.read === false, JSON.stringify(data));
    const inbox = await adminUnread();
    check(inbox.unreadCount === 1, JSON.stringify(inbox));
  });
}
