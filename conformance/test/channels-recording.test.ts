import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { diff } from '../src/compare.ts';

type Row = Record<string, unknown>;
interface Http {
  method: string;
  path: string;
  request: Row | null;
  response: Row | string;
  status: number;
}
interface Recording {
  crash: unknown;
  scenario: string;
  tests: { name: string; passed: boolean; error: unknown }[];
  http: Http[];
  db: Record<string, { count: number; rows?: Row[] }>;
}

// These checks protect the Node recording, not live endpoint behavior. Each test
// loads a private copy so mutation probes cannot change another test's input.
function recording(): Recording {
  return JSON.parse(readFileSync(new URL('../baseline/44-channels-native.json', import.meta.url), 'utf8')) as Recording;
}

function object(value: unknown): Row {
  assert.ok(value && typeof value === 'object' && !Array.isArray(value));
  return value as Row;
}

function operation(http: Http): string {
  return `${http.method} ${http.path.split('?')[0].replace(/\/group-channels\/[^/]+/, '/group-channels/{id}')}`;
}

function find(http: Http[], predicate: (entry: Http) => boolean): Http {
  const entry = http.find(predicate);
  assert.ok(entry, 'required channel exchange missing');
  return entry;
}

describe('QA: Node channels recording contract', () => {
  it('records all eight contract operations with no failed scenario assertions', () => {
    const baseline = recording();
    const contract = JSON.parse(readFileSync(new URL('../../contract/openapi.json', import.meta.url), 'utf8')) as {
      paths: Record<string, Record<string, { tags?: string[] }>>;
    };
    const expected = Object.entries(contract.paths).flatMap(([path, methods]) =>
      Object.entries(methods).filter(([, spec]) => spec.tags?.includes('channels')).map(([method]) => `${method.toUpperCase()} ${path}`));
    const actual = [...new Set(baseline.http.filter((h) => h.path.startsWith('/api/channels/') || h.path.startsWith('/api/me/group-channels')).map(operation))];
    assert.equal(expected.length, 8);
    assert.deepEqual(actual.sort(), expected.sort());
    assert.equal(baseline.scenario, 'channels-native');
    assert.equal(baseline.crash, null);
    assert.equal(baseline.tests.length, 56);
    assert.deepEqual(baseline.tests.filter((t) => !t.passed || t.error !== null), []);
  });

  it('pins schema boundaries separately from domain refusals', () => {
    const patches = recording().http.filter((h) => h.method === 'PATCH');
    for (const [field, value] of [['mode', 'loud'], ['quietHoursStart', 24], ['maxUnpromptedPerDay', 49], ['minMinutesBetween', 9], ['timezone', ''], ['label', 'x']] as const) {
      const exchange = find(patches, (h) => h.request?.[field] === value);
      assert.equal(exchange.status, 422);
      assert.deepEqual(exchange.response, { error: 'Invalid request data' });
    }
    for (const [predicate, error] of [
      [(h: Http) => h.request?.quietHoursStart === 22 && !('quietHoursEnd' in (h.request ?? {})), 'Set both quiet-hour bounds, or clear both'],
      [(h: Http) => h.request?.timezone === 'Mars/Olympus', 'Unknown time zone'],
      [(h: Http) => h.request !== null && Object.keys(h.request).length === 0, 'Nothing to change'],
    ] as const) {
      const exchange = find(patches, predicate);
      assert.equal(exchange.status, 400);
      assert.deepEqual(exchange.response, { error });
    }
    const binds = recording().http.filter((h) => h.method === 'POST' && h.path.endsWith('/bind'));
    assert.equal(find(binds, (h) => h.request?.acknowledged === false).status, 400);
    assert.equal(find(binds, (h) => object(h.response).error === 'This space is archived').status, 409);
    assert.equal(find(binds, (h) => object(h.response).error === 'Space not found').status, 404);
  });

  it('keeps owner lists disjoint and hides missing and foreign enrolments alike', () => {
    const http = recording().http;
    const lists = http.filter((h) => h.method === 'GET' && h.path === '/api/me/group-channels' && h.status === 200);
    const admin = object(lists[0].response).groupChannels as Row[];
    const bob = object(lists[1].response).groupChannels as Row[];
    assert.equal(admin.length, 2);
    assert.equal(bob.length, 1);
    assert.ok(admin.every((row) => row.ownerUserId !== bob[0].ownerUserId && row.id !== bob[0].id));
    assert.deepEqual(admin[0].feedback, { down: 1, up: 2 });
    const hidden = http.filter((h) => h.method === 'PATCH' && h.status === 404);
    assert.equal(hidden.length, 2);
    assert.deepEqual(hidden.map((h) => h.response), [{ error: 'Group channel not found' }, { error: 'Group channel not found' }]);
  });

  it('records settings persistence, binding teardown and member-session completion', () => {
    const baseline = recording();
    const patches = baseline.http.filter((h) => h.method === 'PATCH' && h.status === 200);
    assert.equal(patches.length, 2);
    for (const patch of patches) {
      const group = object(object(patch.response).groupChannel);
      for (const [key, value] of Object.entries(patch.request ?? {})) assert.deepEqual(group[key], value);
    }
    const groups = baseline.db.group_channels.rows;
    assert.equal(groups?.length, 1);
    assert.equal(groups[0].mode, 'proactive');
    assert.equal(groups[0].workspace_id, null);
    assert.equal(groups[0].quiet_hours_start, null);
    assert.equal(groups[0].quiet_hours_end, null);
    assert.equal(baseline.db.group_channel_rooms.count, 0);
    const sessions = baseline.db.sessions.rows?.filter((s) => s.group_channel_id === groups[0].id);
    assert.equal(sessions?.length, 1);
    assert.equal(sessions[0].status, 'completed');
    const unbinds = baseline.http.filter((h) => h.method === 'DELETE' && h.path.endsWith('/bind'));
    assert.equal(unbinds.filter((h) => h.status === 200).length, 1);
    assert.equal(unbinds.at(-1)?.status, 404);
    assert.equal(object(object(find(unbinds, (h) => h.status === 200).response).groupChannel).workspaceId, null);
  });

  it('preserves unauthenticated Teams refusal and adapter-absent webhook responses', () => {
    const webhooks = recording().http.filter((h) => h.path.startsWith('/api/channels/'));
    assert.deepEqual(webhooks.map((h) => [h.method, h.status, h.response]), [
      ['POST', 401, { error: 'Authentication required' }],
      ['POST', 503, 'Service unavailable'],
      ['GET', 404, 'Channel not configured'],
      ['POST', 200, 'OK'],
    ]);
  });

  it('restores enabled modules after the scenario', () => {
    const modules = recording().http.filter((h) => h.method === 'GET' && h.path === '/api/modules');
    assert.ok(modules.length >= 2);
    assert.deepEqual(object(modules.at(-1)?.response).enabled, object(modules[0].response).enabled);
  });

  it('detects HTTP and DB regressions and benchmarks isolated channel comparisons', (t) => {
    const baseline = recording();
    const original = JSON.stringify(baseline);
    const expected = { http: baseline.http, groups: baseline.db.group_channels, rooms: baseline.db.group_channel_rooms };
    const start = performance.now();
    for (let i = 0; i < 100; i++) {
      const actual = structuredClone(expected);
      assert.deepEqual(diff(expected, actual), []);
      find(actual.http, (h) => h.path === '/api/channels/teams/webhook').status = 200;
      actual.rooms.count = 1;
      const paths = diff(expected, actual).map((d) => d.path);
      assert.ok(paths.some((path) => path.startsWith('$.http[') && path.endsWith('.status')));
      assert.ok(paths.includes('$.rooms.count'));
    }
    assert.equal(JSON.stringify(baseline), original);
    t.diagnostic(`100 isolated channel HTTP/DB comparisons: ${(performance.now() - start).toFixed(2)} ms (observational; no timing threshold)`);
  });
});
