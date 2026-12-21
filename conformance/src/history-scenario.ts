/**
 * History scenario (plan item 3k, narrowed): the read-mostly groups `memory`,
 * `runs` and `trajectories` (src/api/routes/memory.ts, runs.ts,
 * trajectories.ts), every operation of each.
 *
 * Nothing the API offers writes these rows on request, so they are seeded
 * straight into the database: a supersession chain of memories, a run log
 * that exercises every branch of the trace fold (`src/core/run-trace.ts`:
 * revisits, a crashed node, an open span, a close without an open, non-object
 * payloads, tool spans, cost rows before, between and inside spans, a float4
 * cost below 1e-4), and trajectory runs across owners and workspaces.
 *
 * Covered guards: anonymous (the API guard), a member (`BOB`) against an
 * admin (admin by-id reads of sessions and trajectories cross owners,
 * memories never do), a personal workspace header, a shared space header
 * (none of the three is a space route: the header is ignored),
 * non-uuid and unknown ids, and the query shapes Node answers itself (date
 * filters, database errors, repeated keys, bad escapes).
 *
 * Seeded timestamps lie in 2099 and seeded `seq` values far above anything the
 * run appends, so no recording depends on earlier scenarios. Runs last.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB, BOB_TOKEN, BOB_WS, SPACE } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

const RUN = '2b2b2b2b-2b2b-4b2b-8b2b-2b2b2b2b2b2b';
const EMPTY_RUN = '2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c';
const BOB_RUN = '2d2d2d2d-2d2d-4d2d-8d2d-2d2d2d2d2d2d';
const ROOM = '2e2e2e2e-2e2e-4e2e-8e2e-2e2e2e2e2e2e';
const SPACE_RUN = '2f2f2f2f-2f2f-4f2f-8f2f-2f2f2f2f2f2f';
const UNKNOWN = '3a3a3a3a-3a3a-4a3a-8a3a-3a3a3a3a3a3a';

const M1 = '3b3b3b3b-3b3b-4b3b-8b3b-3b3b3b3b3b01';
const M2 = '3b3b3b3b-3b3b-4b3b-8b3b-3b3b3b3b3b02';
const M3 = '3b3b3b3b-3b3b-4b3b-8b3b-3b3b3b3b3b03';
const M4 = '3b3b3b3b-3b3b-4b3b-8b3b-3b3b3b3b3b04';
const M5 = '3b3b3b3b-3b3b-4b3b-8b3b-3b3b3b3b3b05';
const M_BOB = '3b3b3b3b-3b3b-4b3b-8b3b-3b3b3b3b3b06';

const T_OWN = '3c3c3c3c-3c3c-4c3c-8c3c-3c3c3c3c3c01';
const T_SPACE = '3c3c3c3c-3c3c-4c3c-8c3c-3c3c3c3c3c02';
const T_BOB = '3c3c3c3c-3c3c-4c3c-8c3c-3c3c3c3c3c03';
const T_BOB_WS = '3c3c3c3c-3c3c-4c3c-8c3c-3c3c3c3c3c04';

const USER = `(SELECT id FROM users WHERE username = 'conformance_user')`;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

export async function testHistoryNative(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (method: string, path: string, token: string | null, headers: Record<string, string>) => {
    const res = await fetch(`${base}${path}`, {
      method,
      headers: { Connection: 'close', ...(token ? { Authorization: `Bearer ${token}` } : {}), ...headers },
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (
    name: string,
    path: string,
    ok?: (status: number, data: Body) => boolean,
    opts: { method?: string; token?: string | null; headers?: Record<string, string> } = {},
  ) =>
    runner.test(name, async () => {
      const { status, data } = await send(opts.method ?? 'GET', path, opts.token === undefined ? fixtures.authToken : opts.token, opts.headers ?? {});
      if (ok) check(ok(status, data), `${opts.method ?? 'GET'} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const is = (want: number) => (s: number) => s === want;
  const count = (key: string, n: number) => (s: number, d: Body) => s === 200 && Array.isArray(d[key]) && (d[key] as unknown[]).length === n;
  const bob = { token: BOB_TOKEN };
  const inSpace = { headers: { 'X-Octipus-Workspace': SPACE } };

  await runner.test('seed memories, sessions, a run log, cost rows and trajectory runs', async () => {
    const t = (offset: string) => `timestamptz '2099-01-01T00:00:00Z' + interval '${offset}'`;
    seedSql(`
      INSERT INTO memories (id, user_id, workspace_id, agent_scope, fact_type, content, embedding, embedding_version,
          source_quote, kind, status, expires_at, archive_reason, confidence, valid_until, superseded_by, access_count,
          last_accessed_at, created_at, updated_at) VALUES
        ('${M3}', ${USER}, NULL, 'coder', 'preference', 'Likes tea, green', '[0.1,1e-05,-2.5,3]', 'v1',
          'I like green tea', 'fact', 'stated', '2099-06-01T00:00:00Z', NULL, 0.8, NULL, NULL, 3,
          '2099-01-03T12:00:00.123456Z', '2099-01-03T00:00:00Z', '2099-01-03T00:00:00Z'),
        ('${M2}', ${USER}, NULL, NULL, 'preference', 'Likes tea', '[0.5]', 'v1',
          NULL, NULL, NULL, NULL, NULL, 0.65, NULL, '${M3}', 0, NULL, '2099-01-02T00:00:00Z', '2099-01-02T00:00:00Z'),
        ('${M1}', ${USER}, NULL, NULL, 'preference', 'Likes coffee', '[0.25,0.75]', 'v0',
          NULL, NULL, 'observed', NULL, 'superseded', 1, '2099-01-02T00:00:00Z', '${M2}', 0, NULL,
          '2099-01-01T00:00:00Z', '2099-01-01T00:00:00Z'),
        ('${M4}', ${USER}, '${SPACE}', NULL, 'identity', 'In the space', '[1]', 'v1',
          NULL, NULL, NULL, NULL, NULL, 1, NULL, NULL, 0, NULL, '2099-01-04T00:00:00Z', '2099-01-04T00:00:00Z'),
        ('${M5}', ${USER}, NULL, NULL, 'identity', 'Name is Conf', '[2]', 'v1',
          NULL, NULL, NULL, NULL, NULL, 0.9, NULL, NULL, 1, NULL, '2099-01-05T00:00:00Z', '2099-01-05T00:00:00Z'),
        ('${M_BOB}', '${BOB}', NULL, NULL, 'preference', 'Bob likes jazz', '[3]', 'v1',
          NULL, NULL, NULL, NULL, NULL, 1, NULL, NULL, 0, NULL, '2099-01-06T00:00:00Z', '2099-01-06T00:00:00Z');

      INSERT INTO sessions (id, user_id, channel_type, channel_id, workspace_id) VALUES
        ('${RUN}', ${USER}, 'web', 'conf-history-run', NULL),
        ('${EMPTY_RUN}', ${USER}, 'web', 'conf-history-empty', NULL),
        ('${BOB_RUN}', '${BOB}', 'web', 'conf-history-bob', NULL),
        ('${SPACE_RUN}', ${USER}, 'web', 'conf-history-space', '${SPACE}');
      INSERT INTO sessions (id, user_id, channel_type, channel_id, kind, room_visibility, workspace_id)
        VALUES ('${ROOM}', ${USER}, 'room', 'conf-history-room', 'room', 'space', '${SPACE}');

      INSERT INTO run_events (seq, run_id, subject, subject_id, parent_subject_id, event, payload, created_at) VALUES
        (900000001, '${RUN}', 'pipeline_node', 'n1', NULL, 'node_entered', '{"name": "Plan", "10": "x", "a": 1}', ${t('0 s')}),
        (900000002, '${RUN}', 'tool', 'fs.read', NULL, 'tool_call', '{"durationMs": 250, "status": "success"}', ${t('1.2345 s')}),
        (900000003, '${RUN}', 'pipeline_node', 'n1', NULL, 'node_completed', '{"out": "ok", "a": 2}', ${t('2 s')}),
        (900000004, '${RUN}', 'pipeline_node', 'n1', NULL, 'node_entered', '{"title": "Again", "name": ""}', ${t('3 s')}),
        (900000005, '${RUN}', 'pipeline_node', 'n1', NULL, 'node_entered', NULL, ${t('4 s')}),
        (900000006, '${RUN}', 'swarm_node', 'c1', 'n1', 'spawn', '{"role": "coder"}', ${t('4.5 s')}),
        (900000007, '${RUN}', 'swarm_node', 'c1', 'n1', 'cancel', '[1, 2]', ${t('5 s')}),
        (900000008, '${RUN}', 'plan_item', 'p1', NULL, 'item_started', '"text"', ${t('5.5 s')}),
        (900000009, '${RUN}', 'plan_item', 'p1', NULL, 'item_finished', '{"status": "done"}', ${t('6 s')}),
        (900000010, '${RUN}', 'tool', 'shell.exec', NULL, 'tool_call', '{"durationMs": 12.345, "status": "error"}', ${t('6.5 s')}),
        (900000011, '${RUN}', 'tool', 'web.fetch', NULL, 'tool_call', NULL, ${t('6.6 s')}),
        (900000012, '${RUN}', 'pipeline_node', 'n2', NULL, 'node_failed', '{"error": "never opened"}', ${t('7 s')}),
        (900000013, '${RUN}', 'pipeline', 'p', NULL, 'edge_traversed', '{"from": "n1", "to": "n2"}', ${t('7.1 s')}),
        (900000014, '${RUN}', 'swarm_node', 'c2', 'n1', 'result', '{}', ${t('7.2 s')}),
        (900000015, '${BOB_RUN}', 'tool', 'fs.list', NULL, 'tool_call', '{"durationMs": 1, "status": "success"}', ${t('0 s')});

      INSERT INTO cost_log (user_id, session_id, model_name, input_tokens, output_tokens, total_cost, created_at) VALUES
        (${USER}, '${RUN}', 'conf-model', 100, 100, 9, ${t('-1 s')}),
        (${USER}, '${RUN}', 'conf-model', 10, 5, 0.25, ${t('0.5 s')}),
        (${USER}, '${RUN}', 'conf-model', 1, 2, 0.000015, ${t('1 s')}),
        (${USER}, '${RUN}', 'conf-model', 3, 4, 0.1, ${t('2.5 s')}),
        (${USER}, '${RUN}', 'conf-model', 7, 0, 0.2, ${t('4.7 s')}),
        (${USER}, '${RUN}', 'conf-model', 0, 9, 0.3, ${t('100 s')}),
        (${USER}, '${EMPTY_RUN}', 'conf-model', 2, 2, 0.5, ${t('0 s')}),
        (${USER}, '${BOB_RUN}', 'conf-model', 1, 1, 0.01, ${t('0 s')});

      INSERT INTO trajectory_runs (id, user_id, workspace_id, root_session_id, outcome, started_at, ended_at, total_tokens, jsonl_path, jsonl_line, created_at) VALUES
        ('${T_OWN}', ${USER}, NULL, '${RUN}', 'success', '2099-03-04T00:00:00Z', '2099-03-04T00:01:00.5Z', 1234, 'trajectories/2099-03.jsonl', 7, '2099-03-04T00:01:01Z'),
        ('${T_SPACE}', ${USER}, '${SPACE}', '${RUN}', 'partial', '2099-03-03T00:00:00Z', '2099-03-03T00:01:00Z', 0, 'trajectories/2099-03.jsonl', 8, '2099-03-03T00:01:01Z'),
        ('${T_BOB}', '${BOB}', NULL, '${BOB_RUN}', 'failure', '2099-03-02T00:00:00Z', '2099-03-02T00:01:00Z', 5, 'trajectories/2099-03.jsonl', 9, '2099-03-02T00:01:01Z'),
        ('${T_BOB_WS}', '${BOB}', '${BOB_WS}', '${BOB_RUN}', 'cancelled', '2099-03-01T00:00:00Z', '2099-03-01T00:01:00Z', 6, 'trajectories/2099-03.jsonl', 10, '2099-03-01T00:01:01Z');
    `);
  });

  // ── memory ──
  await step('memory: anonymous', '/memory', is(401), { token: null });
  await step('memory: list', '/memory', (s) => s === 200);
  await step('memory: with history', '/memory?includeHistory=true', (s) => s === 200);
  await step('memory: history not "true"', '/memory?includeHistory=1', (s) => s === 200);
  await step('memory: fact type', '/memory?factType=identity', (s) => s === 200);
  await step('memory: empty fact type', '/memory?factType=&limit=2', count('memories', 2));
  await step('memory: limit', '/memory?limit=2', count('memories', 2));
  await step('memory: zero limit', '/memory?limit=0', count('memories', 1));
  await step('memory: negative limit', '/memory?limit=-5', count('memories', 1));
  await step('memory: fraction', '/memory?limit=2.9&includeHistory=true', count('memories', 2));
  await step('memory: over the cap', '/memory?limit=9999&factType=preference&includeHistory=true', (s) => s === 200);
  await step('memory: in a space', '/memory?limit=3', count('memories', 2), inSpace);
  await step('memory: bob', '/memory', count('memories', 1), bob);
  await step('memory: not a number (Node)', '/memory?limit=abc');
  await step('memory: empty limit (Node)', '/memory?limit=');
  await step('memory: repeated key (Node)', '/memory?limit=1&limit=2');
  await step('memory: bad escape (Node)', '/memory?factType=%zz');
  await step('memory: read', `/memory/${M3}`, is(200));
  await step('memory: read superseded', `/memory/${M1}`, is(200));
  await step('memory: read upper-case id', `/memory/${M3.toUpperCase()}`, is(200));
  await step('memory: read in the space', `/memory/${M4}`, is(404));
  await step("memory: admin reads bob's", `/memory/${M_BOB}`, is(404));
  await step('memory: bob reads his', `/memory/${M_BOB}`, is(200), bob);
  await step('memory: unknown', `/memory/${UNKNOWN}`, is(404));
  await step('memory: not a uuid (Node)', '/memory/not-a-uuid');
  await step('memory: chain from the head', `/memory/${M3}/chain`, count('chain', 3));
  await step('memory: chain from the middle', `/memory/${M2}/chain`, count('chain', 2));
  await step('memory: chain from the tail', `/memory/${M1}/chain`, count('chain', 1));
  await step("memory: chain of bob's", `/memory/${M_BOB}/chain`, count('chain', 0));
  await step('memory: chain, unknown', `/memory/${UNKNOWN}/chain`, count('chain', 0));
  await step('memory: chain, not a uuid (Node)', '/memory/nope/chain');
  await step('memory: delete', `/memory/${M5}`, is(200), { method: 'DELETE' });
  await step('memory: delete again', `/memory/${M5}`, is(200), { method: 'DELETE' });
  await step('memory: read the deleted', `/memory/${M5}`, is(200));
  await step("memory: delete bob's", `/memory/${M_BOB}`, is(404), { method: 'DELETE' });
  await step('bob: delete the admin row', `/memory/${M3}`, is(404), { method: 'DELETE', ...bob });
  await step('memory: delete in the space', `/memory/${M4}`, is(404), { method: 'DELETE' });
  await step('memory: delete unknown', `/memory/${UNKNOWN}`, is(404), { method: 'DELETE' });
  await step('memory: delete not a uuid (Node)', '/memory/nope', undefined, { method: 'DELETE' });

  // ── runs ──
  await step('runs: anonymous', `/runs/${RUN}/events`, is(401), { token: null });
  await step('runs: events', `/runs/${RUN}/events`, count('events', 14));
  await step('runs: events of a subject', `/runs/${RUN}/events?subject=tool`, count('events', 3));
  await step('runs: events, limit', `/runs/${RUN}/events?limit=2`, count('events', 2));
  await step('runs: events, limit and subject', `/runs/${RUN}/events?limit=1&subject=pipeline_node`, count('events', 1));
  await step('runs: events, zero limit', `/runs/${RUN}/events?limit=0`, count('events', 14));
  await step('runs: events, negative limit', `/runs/${RUN}/events?limit=-3`, count('events', 14));
  await step('runs: events, unknown subject', `/runs/${RUN}/events?subject=bogus`, is(422));
  await step('runs: events, empty run', `/runs/${EMPTY_RUN}/events`, count('events', 0));
  await step('runs: events, upper-case id', `/runs/${RUN.toUpperCase()}/events?limit=1`, count('events', 1));
  await step("runs: admin reads bob's run", `/runs/${BOB_RUN}/events`, count('events', 1));
  await step("bob: the admin's run", `/runs/${RUN}/events`, is(404), bob);
  await step('bob: his run', `/runs/${BOB_RUN}/trace`, is(200), bob);
  await step('bob: his run in his workspace', `/runs/${BOB_RUN}/events`, is(200), { ...bob, headers: { 'X-Octipus-Workspace': BOB_WS } });
  await step('runs: a room', `/runs/${ROOM}/events`, is(404));
  await step('runs: a session in a space', `/runs/${SPACE_RUN}/events`, is(404));
  await step('runs: unknown', `/runs/${UNKNOWN}/events`, is(404));
  await step('runs: not a uuid', '/runs/nope/events', is(404));
  await step('runs: in a space', `/runs/${RUN}/events`, count('events', 14), inSpace);
  await step('runs: not a number (Node)', `/runs/${RUN}/events?limit=abc`);
  await step('runs: fraction (Node)', `/runs/${RUN}/events?limit=1.5`);
  await step('runs: repeated key (Node)', `/runs/${RUN}/events?subject=tool&subject=tool`);
  // The normaliser masks every `*Ms` value, so the supplied fractional tool duration is checked here: recomputed
  // from epoch milliseconds it would come back as 12.34521484375.
  await step('runs: trace', `/runs/${RUN}/trace`, (s, d) => {
    const spans = d.spans as Body[];
    return s === 200 && spans.length === 8 && spans.find((x) => x.name === 'shell.exec')?.durationMs === 12.345;
  });
  await step('runs: trace of an empty run', `/runs/${EMPTY_RUN}/trace`, (s, d) => s === 200 && d.startMs === null);
  await step('runs: trace, anonymous', `/runs/${RUN}/trace`, is(401), { token: null });
  await step('runs: trace, not a uuid', '/runs/nope/trace', is(404));
  await step('runs: trace in a space', `/runs/${RUN}/trace`, is(200), inSpace);

  // ── trajectories ──
  await step('trajectories: anonymous', '/trajectories', is(401), { token: null });
  await step('trajectories: admin sees every owner', '/trajectories?limit=3', (s) => s === 200);
  await step('trajectories: outcome', '/trajectories?outcome=failure&limit=1', count('trajectories', 1));
  await step('trajectories: empty outcome', '/trajectories?outcome=&limit=1', count('trajectories', 1));
  await step('trajectories: zero limit', '/trajectories?limit=0&outcome=cancelled', (s) => s === 200);
  await step('trajectories: not a number', '/trajectories?limit=abc&outcome=success', (s) => s === 200);
  await step('trajectories: fraction', '/trajectories?limit=2.9', count('trajectories', 2));
  await step('trajectories: over the cap', '/trajectories?limit=5000&outcome=partial', (s) => s === 200);
  await step('trajectories: bob', '/trajectories', count('trajectories', 2), bob);
  await step('trajectories: bob in his workspace', '/trajectories', count('trajectories', 2), { ...bob, headers: { 'X-Octipus-Workspace': BOB_WS } });
  await step('trajectories: in a space', '/trajectories', is(200), inSpace);
  await step('trajectories: unknown outcome (Node)', '/trajectories?outcome=bogus');
  await step('trajectories: negative limit (Node)', '/trajectories?limit=-1');
  await step('trajectories: from (Node)', '/trajectories?from=2099-03-02&limit=5');
  await step('trajectories: to (Node)', '/trajectories?to=2099-03-02T12:00:00Z&limit=5');
  await step('trajectories: bad date (Node)', '/trajectories?from=garbage');
  await step('trajectories: repeated key (Node)', '/trajectories?limit=1&limit=2');
  await step('trajectories: read', `/trajectories/${T_OWN}`, is(200));
  await step("trajectories: admin reads bob's", `/trajectories/${T_BOB}`, is(200));
  await step('trajectories: in the space', `/trajectories/${T_SPACE}`, is(404));
  await step("bob: the admin's", `/trajectories/${T_OWN}`, is(404), bob);
  await step('bob: his own', `/trajectories/${T_BOB_WS}`, is(200), bob);
  await step('trajectories: unknown', `/trajectories/${UNKNOWN}`, is(404));
  await step('trajectories: not a uuid', '/trajectories/nope', is(404));
  await step('trajectories: read in a space', `/trajectories/${T_OWN}`, is(200), inSpace);
  await step('trajectories: read, anonymous', `/trajectories/${T_OWN}`, is(401), { token: null });
}
