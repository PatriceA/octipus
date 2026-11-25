import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import type { HttpPair } from '../src/recorder.ts';

interface Row { id: string; user_id: string; title: string; read: boolean }
interface TenancyRecording {
  crash: unknown;
  http: HttpPair[];
  tests: { passed: boolean; error: unknown }[];
  db: {
    notifications: { count: number; rows: Row[] };
    users: { rows: { id: string; username: string; is_admin: boolean }[] };
    workspaces: { rows: { id: string; slug: string; kind: string }[] };
    workspace_members: { rows: { user_id: string; workspace_id: string }[] };
  };
}

const recording = JSON.parse(readFileSync(new URL('../baseline/31-notifications-tenancy.json', import.meta.url), 'utf8')) as TenancyRecording;

function assertTenancyEvidence(value: TenancyRecording): void {
  assert.equal(value.crash, null);
  assert.equal(value.tests.length, 5);
  assert.ok(value.tests.every((test) => test.passed && test.error === null));
  const bob = value.db.users.rows.find((user) => user.username === 'conformance_bob');
  const admin = value.db.users.rows.find((user) => user.username === 'conformance_user');
  assert.ok(bob && admin);
  assert.equal(bob.is_admin, false);
  assert.equal(admin.is_admin, true);
  assert.notEqual(bob.id, admin.id);
  const space = value.db.workspaces.rows.find((row) => row.slug === 'conf-team');
  assert.ok(space);
  assert.equal(space.kind, 'shared');
  assert.ok(!value.db.workspace_members.rows.some((row) => row.workspace_id === space.id && row.user_id === bob.id));

  assert.equal(value.http.length, 11);
  const [own, crossTenant, target] = value.http;
  assert.equal(own.status, 200);
  assert.equal(crossTenant.method, 'POST');
  assert.equal(crossTenant.status, 200);
  assert.deepEqual(crossTenant.response, { success: false });
  assert.equal(target.status, 200);
  // Both workspace selectors must refuse all three operations, including the
  // current user's own row: a mere row-ownership check is insufficient.
  const ownBody = own.response as { notifications: { id: string; title: string; read: boolean }[]; unreadCount: number };
  const targetBody = target.response as typeof ownBody;
  assert.equal(ownBody.unreadCount, 1);
  assert.equal(targetBody.unreadCount, 1);
  assert.deepEqual(ownBody.notifications.map(({ title, read }) => ({ title, read })), [{ title: 'Bob own', read: false }]);
  assert.deepEqual(targetBody.notifications.map(({ title, read }) => ({ title, read })), [{ title: 'Tenant target', read: false }]);
  assert.notEqual(ownBody.notifications[0].id, targetBody.notifications[0].id);
  assert.equal(crossTenant.path, `/api/notifications/${targetBody.notifications[0].id}/read`);
  for (let selector = 0; selector < 2; selector++) {
    const refusals = value.http.slice(3 + selector * 3, 6 + selector * 3);
    assert.deepEqual(refusals.map(({ method, path }) => [method, path]), [
      ['GET', '/api/notifications'],
      ['POST', '/api/notifications/read-all'],
      ['POST', `/api/notifications/${ownBody.notifications[0].id}/read`],
    ]);
    for (const refusal of refusals) {
      assert.equal(refusal.status, 404);
      assert.deepEqual(refusal.response, { code: 'workspace_denied', error: 'Space not found' });
    }
  }
  assert.deepEqual(value.http[9].response, own.response);
  assert.deepEqual(value.http[10].response, target.response);
  assert.equal(value.db.notifications.count, value.db.notifications.rows.length);
  for (const [title, owner] of [['Bob own', bob.id], ['Tenant target', admin.id]]) {
    const rows = value.db.notifications.rows.filter((row) => row.title === title);
    assert.equal(rows.length, 1);
    assert.equal(rows[0].user_id, owner);
    assert.equal(rows[0].read, false);
  }
}

describe('notifications tenancy differential evidence', () => {
  it('retains non-admin isolation, six workspace refusals and unchanged API/DB state', () => {
    assertTenancyEvidence(recording);
  });

  it('rejects an admin fixture that would bypass the tenancy boundary', () => {
    const changed = structuredClone(recording);
    const bob = changed.db.users.rows.find((user) => user.username === 'conformance_bob');
    assert.ok(bob);
    bob.is_admin = true;
    assert.throws(() => assertTenancyEvidence(changed), assert.AssertionError);
  });

  it('rejects a missing refusal or success from any denied operation', () => {
    const missing = structuredClone(recording);
    missing.http.splice(4, 1);
    assert.throws(() => assertTenancyEvidence(missing), assert.AssertionError);
    for (let index = 3; index < 9; index++) {
      const changed = structuredClone(recording);
      changed.http[index].status = 200;
      assert.throws(() => assertTenancyEvidence(changed), assert.AssertionError);
    }
  });

  it('rejects cross-tenant success and mutations to either unread row', () => {
    const succeeded = structuredClone(recording);
    succeeded.http[1].response = { success: true };
    assert.throws(() => assertTenancyEvidence(succeeded), assert.AssertionError);
    for (const title of ['Bob own', 'Tenant target']) {
      const changed = structuredClone(recording);
      const row = changed.db.notifications.rows.find((entry) => entry.title === title);
      assert.ok(row);
      row.read = true;
      assert.throws(() => assertTenancyEvidence(changed), assert.AssertionError);
    }
  });

  it('rejects membership that would make the shared workspace accessible', () => {
    const changed = structuredClone(recording);
    const bob = changed.db.users.rows.find((user) => user.username === 'conformance_bob');
    const space = changed.db.workspaces.rows.find((row) => row.slug === 'conf-team');
    assert.ok(bob && space);
    changed.db.workspace_members.rows.push({ user_id: bob.id, workspace_id: space.id });
    assert.throws(() => assertTenancyEvidence(changed), assert.AssertionError);
  });

  it('rejects changed final API state even when the database snapshot stays unread', () => {
    for (const index of [9, 10]) {
      const changed = structuredClone(recording);
      changed.http[index].response = { notifications: [], unreadCount: 0 };
      assert.throws(() => assertTenancyEvidence(changed), assert.AssertionError);
    }
  });
});
