/**
 * Skills scenario: the whole `skills` route group (plan item 2-g5), 26
 * contract operations across src/api/routes/skills.ts, skill-proposals.ts and
 * skill-topic-assignments.ts. The e2e suite calls five of them. Covers
 * anonymous refusals (the API guard), every route schema (usage query and
 * body, export query, exchange bodies, topic bodies, proposal bodies), the
 * admin-only routes refused for the seeded non-admin `conformance_bob`,
 * visibility of personal, org-shared and system skills in the exports, the
 * skill CRUD with its owner rules, topic assignments (list filters, create,
 * duplicate, toggle, bulk toggle, delete), the skill-exchange preview and
 * install from a SKILL.md, and the proposal routes on missing ids (approve,
 * merge and consolidate run learning code that stays with Node).
 *
 * Runs after tasks-native; last, so its writes change no earlier recording.
 * Until its last section nothing is mounted from the filesystem (HOME is the
 * run's own, the repo has no skill folders). The last section mounts skills
 * in the backend's HOME (a directory skill found twice, so one skill with two
 * source ids, and a flat one), reloads, exercises every registry route with
 * them (aliases, pins, topics, personal removal), then unmounts and reloads
 * again, so later scenarios see no mounted skill.
 */
import './work-root.ts';
import { existsSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB, BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

const ORG = '5a5a5a5a-5a5a-4a5a-8a5a-5a5a5a5a5a5a';
const ADMIN_SKILL = 'conf-skill-admin';
const BOB_SKILL = 'conf-skill-bob';
const ORG_SKILL = 'conf-skill-org';
const BARE_SKILL = 'conf-skill-bare';
const SYSTEM_SKILL = 'data-structures';
/** A system skill the e2e `skills` scenario hid for the admin (personal removal). */
const HIDDEN_SKILL = 'software-architecture';
const TOPIC_A = '5b5b5b5b-5b5b-4b5b-8b5b-5b5b5b5b5b5b';
const TOPIC_B = '5c5c5c5c-5c5c-4c5c-8c5c-5c5c5c5c5c5c';
const TOPIC_BOB = '5d5d5d5d-5d5d-4d5d-8d5d-5d5d5d5d5d5d';
const TOPIC_SYSTEM = '5e5e5e5e-5e5e-4e5e-8e5e-5e5e5e5e5e5e';
const TOPIC_MOUNTED = '5f5f5f5f-5f5f-4f5f-8f5f-5f5f5f5f5f5f';
const MISSING = '6a6a6a6a-6a6a-4a6a-8a6a-6a6a6a6a6a6a';
const MISSING_2 = '6b6b6b6b-6b6b-4b6b-8b6b-6b6b6b6b6b6b';

/** The backend's HOME (src/run.ts `startStack`, label `conformance`). */
const BACKEND_HOME = join(tmpdir(), `octipus-conformance-${process.env.CONFORMANCE_TARGET ?? 'node'}`, 'home');
const MOUNTED = 'external:agents-user:conf-mounted:SKILL';
const MOUNTED_ALIAS = 'external:codex-user:.system:conf-mounted:SKILL';
const FLAT = 'external:claude-user:conf-flat';
const MOUNTED_MD = '---\nname: Conformance mounted\ndescription: Mounted from the backend HOME\n---\n\n# Mounted\n\nUse it in conformance only.\n';
const FLAT_MD = '---\nname: Conformance flat\ndescription: A flat mounted skill\ncategory: ops\n---\n## Principles\n- one\n- two\n## Frameworks\na, b\n';

const SKILL_MD = '---\nname: Conformance imported skill\ndescription: Imported through the skill exchange\n---\n\n# Imported\n\nUse it in conformance only.\n';

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

export async function testSkillsNative(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (method: string, path: string, body?: unknown, token: string | null = fixtures.authToken) => {
    const res = await fetch(`${base}${path}`, {
      method,
      headers: {
        Connection: 'close',
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean, token?: string | null) =>
    runner.test(name, async () => {
      const { status, data } = await send(method, path, body, token);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const take = async (name: string, method: string, path: string, body: unknown, want: number): Promise<Body> => {
    let out: Body = {};
    await runner.test(name, async () => {
      const { status, data } = await send(method, path, body);
      check(status === want, `${method} ${path}: ${status} ${JSON.stringify(data)}`);
      out = data;
    });
    return out;
  };
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean) =>
    step(`bob: ${name}`, method, path, body, ok, BOB_TOKEN);
  const anon = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean) =>
    step(`anonymous: ${name}`, method, path, body, ok, null);
  const is = (want: number) => (s: number) => s === want;

  // ── seed: an org bob belongs to, personal, org and bare skills, topic assignments (one of a mounted id) ──
  await runner.test('seed skills outside the API', async () => {
    const admin = "(SELECT id FROM users WHERE username = 'conformance_user')";
    seedSql(`
      INSERT INTO organizations (id, slug, name, created_by) VALUES ('${ORG}', 'conf-org', 'Conformance org', ${admin});
      INSERT INTO org_members (org_id, user_id) VALUES ('${ORG}', '${BOB}');
      INSERT INTO skills (id, name, category, description, content, principles, best_practices, anti_patterns, frameworks, user_id, created_at, updated_at)
        SELECT '${ADMIN_SKILL}', 'Admin skill', 'engineering', 'The admin''s own skill', '# Admin\n\nBody.', '["one","two"]', '["bp"]', '["ap"]', '["fw"]', id,
               '2026-11-01T08:00:00Z', '2026-11-01T08:00:00Z' FROM users WHERE username = 'conformance_user';
      INSERT INTO skills (id, name, category, description, content, principles, user_id, created_at, updated_at)
        VALUES ('${BOB_SKILL}', 'Bob skill', 'general', 'Bob''s own skill', '', '["bob"]', '${BOB}', '2026-11-02T08:00:00Z', '2026-11-02T08:00:00Z');
      INSERT INTO skills (id, name, category, description, content, org_id, created_at, updated_at)
        VALUES ('${ORG_SKILL}', 'Org skill', 'general', 'Shared with the org', '   ', '${ORG}', '2026-11-03T08:00:00Z', '2026-11-03T08:00:00Z');
      INSERT INTO skills (id, name, description, content, created_at, updated_at)
        VALUES ('${BARE_SKILL}', 'Bare skill/with: odd*name', 'No owner, no content', NULL, '2026-11-04T08:00:00Z', '2026-11-04T08:00:00Z');
      INSERT INTO skill_topic_assignments (id, skill_id, topic, is_active, created_at, updated_at) VALUES
        ('${TOPIC_A}', '${ADMIN_SKILL}', 'coding', true, '2026-11-05T08:00:00Z', '2026-11-05T08:00:00Z'),
        ('${TOPIC_B}', '${ADMIN_SKILL}', 'writing', true, '2026-11-05T09:00:00Z', '2026-11-05T09:00:00Z'),
        ('${TOPIC_BOB}', '${BOB_SKILL}', 'coding', true, '2026-11-05T10:00:00Z', '2026-11-05T10:00:00Z'),
        ('${TOPIC_SYSTEM}', '${SYSTEM_SKILL}', 'conf-system', false, '2026-11-05T11:00:00Z', '2026-11-05T11:00:00Z'),
        ('${TOPIC_MOUNTED}', 'external:claude-user:gone/SKILL.md', 'coding', true, '2026-11-05T12:00:00Z', '2026-11-05T12:00:00Z');
    `);
  });

  // ── anonymous: the API guard answers before any route ──
  await anon('list', 'GET', '/skills');
  await anon('export', 'GET', `/skills/export?ids=${SYSTEM_SKILL}`);
  await anon('one export', 'GET', `/skills/${SYSTEM_SKILL}/export`);
  await anon('topic toggle', 'PATCH', `/skills/topics/${TOPIC_A}`, { isActive: false }, is(401));
  await anon('topic bulk', 'PATCH', `/skills/topics/bulk/${ADMIN_SKILL}`, { isActive: false }, is(401));
  await anon('topic delete', 'DELETE', `/skills/topics/${TOPIC_A}`, undefined, is(401));
  await anon('reload mounted', 'POST', '/skills/reload-mounted', undefined, is(401));
  await anon('consolidate', 'POST', '/skills/proposals/consolidate');

  // ── reload mounted skills: admin only ──
  await bob('reload mounted refused', 'POST', '/skills/reload-mounted', undefined, is(403));
  await step('reload mounted', 'POST', '/skills/reload-mounted', undefined, is(200));

  // ── list and one skill ──
  await step('list', 'GET', '/skills', undefined, is(200));
  await bob('list', 'GET', '/skills', undefined, is(200));
  await step('one: own', 'GET', `/skills/${ADMIN_SKILL}`, undefined, is(200));
  await step('one: system', 'GET', `/skills/${SYSTEM_SKILL}`, undefined, is(200));
  await step('one: hidden for the admin', 'GET', `/skills/${HIDDEN_SKILL}`, undefined, is(404));
  await step('one: missing', 'GET', `/skills/${MISSING}`, undefined, is(404));
  await bob('one: admin skill invisible', 'GET', `/skills/${ADMIN_SKILL}`, undefined, is(404));
  await bob('one: org skill', 'GET', `/skills/${ORG_SKILL}`, undefined, is(200));

  // ── usage: query and body schemas, session lookups, modes ──
  await step('usage', 'GET', '/skills/usage', undefined, is(200));
  await step('usage: bad session id', 'GET', '/skills/usage?sessionId=nope', undefined, is(422));
  await step('usage: missing session', 'GET', `/skills/usage?sessionId=${MISSING}`, undefined, is(404));
  // A decoded NUL (`%00`, `\u0000`) is rejected by PostgreSQL; Node answers these (item 38).
  await step('usage: NUL session id', 'GET', '/skills/usage?sessionId=%00');
  await step('one: NUL id', 'GET', '/skills/%00');
  await step('usage set: NUL mode', 'PATCH', '/skills/usage', { skillId: ADMIN_SKILL, mode: '\u0000' });
  await step('usage set: bad mode', 'PATCH', '/skills/usage', { skillId: ADMIN_SKILL, mode: 'never' }, is(422));
  await step('usage set: empty skill id', 'PATCH', '/skills/usage', { skillId: '', mode: 'always' }, is(422));
  await step('usage set: session mode without session', 'PATCH', '/skills/usage', { skillId: ADMIN_SKILL, mode: 'session' }, is(400));
  await step('usage set: missing session', 'PATCH', '/skills/usage', { skillId: ADMIN_SKILL, mode: 'always', sessionId: MISSING }, is(404));
  await step('usage set: unknown skill', 'PATCH', '/skills/usage', { skillId: MISSING, mode: 'always' }, is(404));
  await step('usage set: always', 'PATCH', '/skills/usage', { skillId: ADMIN_SKILL, mode: 'always' }, is(200));
  await step('usage set: deleted pin', 'PATCH', '/skills/usage', { skillId: 'conf-gone', mode: 'automatic' }, is(200));
  await step('usage after pin', 'GET', '/skills/usage', undefined, is(200));
  await bob('usage', 'GET', '/skills/usage', undefined, is(200));

  // ── plain exports: visibility, id lists, markdown ──
  await step('export: own', 'GET', '/skills/export', undefined, is(200));
  await step('export: json format', 'GET', '/skills/export?format=json', undefined, is(200));
  await step('export: other format reads as json', 'GET', '/skills/export?format=yaml', undefined, is(200));
  await step('export: markdown', 'GET', '/skills/export?format=markdown', undefined, is(200));
  await step('export: ids (admin reaches any)', 'GET', `/skills/export?ids=${BOB_SKILL},${ADMIN_SKILL},${MISSING},${SYSTEM_SKILL}`, undefined, is(200));
  await step('export: ids with blanks', 'GET', `/skills/export?ids=%20${ORG_SKILL}%20,,${BARE_SKILL}`, undefined, is(200));
  await step('export: empty ids', 'GET', '/skills/export?ids=', undefined, is(200));
  await step('export: only commas', 'GET', '/skills/export?ids=,,', undefined, is(200));
  await step('export: ids as markdown', 'GET', `/skills/export?ids=${ADMIN_SKILL},${BARE_SKILL}&format=markdown`, undefined, is(200));
  await bob('export: own', 'GET', '/skills/export', undefined, is(200));
  await bob('export: ids (visible only)', 'GET', `/skills/export?ids=${ADMIN_SKILL},${BOB_SKILL},${ORG_SKILL},${SYSTEM_SKILL},${BARE_SKILL}`, undefined, is(200));

  // ── one-skill exports ──
  await step('one export: own', 'GET', `/skills/${ADMIN_SKILL}/export`, undefined, is(200));
  await step('one export: bob\'s (admin)', 'GET', `/skills/${BOB_SKILL}/export`, undefined, is(200));
  await step('one export: blank content', 'GET', `/skills/${ORG_SKILL}/export?format=json`, undefined, is(200));
  await step('one export: null content', 'GET', `/skills/${BARE_SKILL}/export`, undefined, is(200));
  await step('one export: markdown', 'GET', `/skills/${BARE_SKILL}/export?format=markdown`, undefined, is(200));
  await step('one export: hidden for the admin (export ignores hiding)', 'GET', `/skills/${HIDDEN_SKILL}/export`, undefined, is(200));
  await step('one export: missing', 'GET', `/skills/${MISSING}/export`, undefined, is(404));
  await bob('one export: admin skill invisible', 'GET', `/skills/${ADMIN_SKILL}/export`, undefined, is(404));
  await bob('one export: org skill', 'GET', `/skills/${ORG_SKILL}/export`, undefined, is(200));
  await bob('one export: system', 'GET', `/skills/${SYSTEM_SKILL}/export?format=other`, undefined, is(200));

  // ── exchange bundles ──
  await step('bundle export: ids required', 'GET', '/skills/exchange/export', undefined, is(422));
  await step('bundle export: no ids', 'GET', '/skills/exchange/export?ids=,', undefined, is(400));
  await step('bundle export: mounted', 'GET', '/skills/exchange/export?ids=external:x:y', undefined, is(400));
  await step('bundle export: missing', 'GET', `/skills/exchange/export?ids=${ADMIN_SKILL},${MISSING}`, undefined, is(404));
  await step('bundle export', 'GET', `/skills/exchange/export?ids=${ADMIN_SKILL},${BARE_SKILL},${ADMIN_SKILL}`, undefined, is(200));
  await bob('bundle export: admin skill invisible', 'GET', `/skills/exchange/export?ids=${ADMIN_SKILL}`, undefined, is(404));
  await step('registry listings (none configured)', 'GET', '/skills/exchange/registry?q=x', undefined, is(200));
  await step('registry: query too long', 'GET', `/skills/exchange/registry?tag=${'t'.repeat(40)}`, undefined, is(422));
  await step('preview: bad url', 'POST', '/skills/exchange/preview', { url: 'http://example.com/x' }, is(422));
  await step('preview: not a bundle', 'POST', '/skills/exchange/preview', { bundle: '{"nope":1}' });
  const preview = await take('preview: SKILL.md', 'POST', '/skills/exchange/preview', { skillMd: SKILL_MD }, 200);
  await step('install: bad hash', 'POST', '/skills/exchange/install', { skillMd: SKILL_MD, contentHash: 'sha256:nope' }, is(422));
  await step('install: other hash', 'POST', '/skills/exchange/install', { skillMd: SKILL_MD, contentHash: `sha256:${'0'.repeat(64)}` });
  await step('install: SKILL.md', 'POST', '/skills/exchange/install', { skillMd: SKILL_MD, contentHash: preview.contentHash }, is(200));

  // ── skill CRUD ──
  await step('create: schema', 'POST', '/skills', { description: 'no name' }, is(422));
  await step('create: array schema', 'POST', '/skills', { name: 'X', description: 'Y', principles: [1] }, is(422));
  await step('create', 'POST', '/skills', { id: 'conf-skill-created', name: 'Created skill', description: 'Created through the API', principles: ['p'] }, is(200));
  await bob('create', 'POST', '/skills', { id: 'conf-skill-bob-created', name: 'Bob created', description: 'Bob\'s', category: 'ops', content: 'Body' }, is(200));
  await step('update: schema', 'PATCH', `/skills/${ADMIN_SKILL}`, { name: 3 }, is(422));
  await step('update: no fields', 'PATCH', `/skills/${ADMIN_SKILL}`, {}, is(400));
  await step('update: blank name', 'PATCH', `/skills/${ADMIN_SKILL}`, { name: '  ' }, is(400));
  await step('update: mounted', 'PATCH', '/skills/external:x:y', { name: 'X' }, is(400));
  await step('update: missing', 'PATCH', `/skills/${MISSING}`, { name: 'X' }, is(404));
  await step('update: own', 'PATCH', '/skills/conf-skill-created', { description: 'Edited', frameworks: ['f'] }, is(200));
  await step('update: bob\'s (admin)', 'PATCH', '/skills/conf-skill-bob-created', { content: '' }, is(200));
  await bob('update: system refused', 'PATCH', `/skills/${SYSTEM_SKILL}`, { name: 'Mine' }, is(403));
  await bob('update: own', 'PATCH', '/skills/conf-skill-bob-created', { name: 'Bob renamed' }, is(200));
  await bob('delete: admin skill invisible', 'DELETE', `/skills/${ADMIN_SKILL}`, undefined, is(404));
  await bob('delete: org skill (personal removal)', 'DELETE', `/skills/${ORG_SKILL}`, undefined, is(200));
  await bob('delete: system (personal removal)', 'DELETE', `/skills/${SYSTEM_SKILL}`, undefined, is(200));
  await bob('list after removals', 'GET', '/skills', undefined, is(200));
  await step('delete: missing', 'DELETE', `/skills/${MISSING}`, undefined, is(404));
  await step('delete: own', 'DELETE', '/skills/conf-skill-created', undefined, is(200));
  await step('delete: bob\'s (invisible to the admin too)', 'DELETE', '/skills/conf-skill-bob-created', undefined, is(404));
  await bob('delete: own', 'DELETE', '/skills/conf-skill-bob-created', undefined, is(200));

  // ── topic assignments ──
  await step('topics', 'GET', '/skills/topics', undefined, is(200));
  await step('topics: by topic', 'GET', '/skills/topics?topic=coding', undefined, is(200));
  await step('topics: by skill', 'GET', `/skills/topics?skillId=${ADMIN_SKILL}`, undefined, is(200));
  await bob('topics (visible skills only)', 'GET', '/skills/topics', undefined, is(200));
  await bob('topic assign refused', 'POST', '/skills/topics', { skillId: BOB_SKILL, topic: 'ops' }, is(403));
  await step('topic assign: schema', 'POST', '/skills/topics', { skillId: ADMIN_SKILL }, is(422));
  await step('topic assign: unknown skill', 'POST', '/skills/topics', { skillId: MISSING, topic: 'ops' }, is(200));
  await step('topic assign: duplicate', 'POST', '/skills/topics', { skillId: ADMIN_SKILL, topic: 'coding' }, is(200));
  await step('topic assign', 'POST', '/skills/topics', { skillId: BARE_SKILL, topic: 'ops', isActive: false }, is(200));
  await bob('topic toggle refused', 'PATCH', `/skills/topics/${TOPIC_A}`, { isActive: false }, is(403));
  await step('topic toggle: schema', 'PATCH', `/skills/topics/${TOPIC_A}`, { isActive: 'no' }, is(422));
  await step('topic toggle: not an object', 'PATCH', `/skills/topics/${TOPIC_A}`, [true], is(422));
  await step('topic toggle', 'PATCH', `/skills/topics/${TOPIC_A}`, { isActive: false, extra: 1 }, is(200));
  await step('topic toggle: touch only', 'PATCH', `/skills/topics/${TOPIC_B}`, {}, is(200));
  await step('topic toggle: missing', 'PATCH', `/skills/topics/${MISSING}`, { isActive: true }, is(200));
  await step('topic toggle: not a uuid', 'PATCH', '/skills/topics/not-a-uuid', { isActive: true });
  await bob('topic bulk refused', 'PATCH', `/skills/topics/bulk/${ADMIN_SKILL}`, { isActive: false }, is(403));
  await step('topic bulk: schema', 'PATCH', `/skills/topics/bulk/${ADMIN_SKILL}`, {}, is(422));
  await step('topic bulk: number', 'PATCH', `/skills/topics/bulk/${ADMIN_SKILL}`, { isActive: 1 }, is(422));
  await step('topic bulk', 'PATCH', `/skills/topics/bulk/${ADMIN_SKILL}`, { isActive: true }, is(200));
  await step('topic bulk: none', 'PATCH', `/skills/topics/bulk/${MISSING}`, { isActive: false }, is(200));
  await step('topic bulk: mounted id', 'PATCH', '/skills/topics/bulk/external:claude-user:gone/SKILL.md', { isActive: false });
  await step('topics after toggles', 'GET', '/skills/topics', undefined, is(200));
  await bob('topic delete refused', 'DELETE', `/skills/topics/${TOPIC_B}`, undefined, is(403));
  await step('topic delete', 'DELETE', `/skills/topics/${TOPIC_B}`, undefined, is(200));
  await step('topic delete: again', 'DELETE', `/skills/topics/${TOPIC_B}`, undefined, is(200));
  await step('topic delete: not a uuid', 'DELETE', '/skills/topics/not-a-uuid');
  await step('topics at the end', 'GET', '/skills/topics', undefined, is(200));

  // ── proposals (none exist; the learning routes on missing ids) ──
  await step('proposals', 'GET', '/skills/proposals', undefined, is(200));
  await step('proposals: candidates', 'GET', '/skills/proposals?include=candidates', undefined, is(200));
  await step('proposals: bad include', 'GET', '/skills/proposals?include=all', undefined, is(422));
  await bob('proposals', 'GET', '/skills/proposals', undefined, is(200));
  await step('bulk reject: schema', 'POST', '/skills/proposals/bulk-reject', { ids: [] }, is(422));
  await step('bulk reject: unknown', 'POST', '/skills/proposals/bulk-reject', { ids: [MISSING, 'nope', MISSING] }, is(200));
  await step('approve: missing', 'POST', `/skills/proposals/${MISSING}/approve`, {}, is(404));
  await step('reject: missing', 'POST', `/skills/proposals/${MISSING}/reject`, undefined, is(404));
  await step('merge: schema', 'POST', `/skills/proposals/${MISSING}/merge`, {}, is(422));
  await step('merge: into itself', 'POST', `/skills/proposals/${MISSING}/merge`, { intoId: MISSING }, is(400));
  await step('merge: missing', 'POST', `/skills/proposals/${MISSING}/merge`, { intoId: MISSING_2 }, is(404));
  await step('surface: missing', 'POST', `/skills/proposals/${MISSING}/surface`, undefined, is(404));
  await bob('consolidate (nothing to merge)', 'POST', '/skills/proposals/consolidate');

  // ── mounted skills: written into the backend's HOME, then reloaded ──
  const roots = ['.agents', '.codex', '.claude'].map((d) => join(BACKEND_HOME, d));
  const created = roots.filter((r) => !existsSync(r));
  const files: Array<[string, string]> = [
    ['.agents/skills/conf-mounted/SKILL.md', MOUNTED_MD],
    ['.codex/skills/.system/conf-mounted/SKILL.md', MOUNTED_MD],
    ['.claude/skills/conf-flat.md', FLAT_MD],
  ];
  await runner.test('mount skills in the backend HOME', async () => {
    check(existsSync(BACKEND_HOME), `backend HOME ${BACKEND_HOME} missing`);
    for (const [rel, text] of files) {
      mkdirSync(dirname(join(BACKEND_HOME, rel)), { recursive: true });
      writeFileSync(join(BACKEND_HOME, rel), text);
    }
  });
  await step('mounted: not before a reload (snapshot)', 'GET', `/skills/${MOUNTED}`, undefined, is(404));
  await step('mounted: reload', 'POST', '/skills/reload-mounted', undefined, is(200));
  await step('mounted: list', 'GET', '/skills', undefined, is(200));
  await bob('mounted: list', 'GET', '/skills', undefined, is(200));
  await step('mounted: one', 'GET', `/skills/${MOUNTED}`, undefined, is(200));
  await step('mounted: one by its other source id', 'GET', `/skills/${MOUNTED_ALIAS}`, undefined, is(200));
  await step('mounted: flat with sections', 'GET', `/skills/${FLAT}`, undefined, is(200));
  await step('mounted: pin by the other source id', 'PATCH', '/skills/usage', { skillId: MOUNTED_ALIAS, mode: 'always' }, is(200));
  await step('mounted: usage', 'GET', '/skills/usage', undefined, is(200));
  const assigned = await take('mounted: topic assign by the other source id', 'POST', '/skills/topics', { skillId: MOUNTED_ALIAS, topic: 'conf-mounted' }, 200);
  await step('mounted: topic duplicate by canonical id', 'POST', '/skills/topics', { skillId: MOUNTED, topic: 'conf-mounted' }, is(200));
  const flatTopic = await take('mounted: topic assign flat', 'POST', '/skills/topics', { skillId: FLAT, topic: 'conf-mounted', isActive: false }, 200);
  await step('mounted: topics by the other source id', 'GET', `/skills/topics?skillId=${MOUNTED_ALIAS}`, undefined, is(200));
  await bob('mounted: topics', 'GET', '/skills/topics?topic=conf-mounted', undefined, is(200));
  await step('mounted: topic bulk by the other source id', 'PATCH', `/skills/topics/bulk/${MOUNTED_ALIAS}`, { isActive: false }, is(200));
  await bob('mounted: removal', 'DELETE', `/skills/${MOUNTED_ALIAS}`, undefined, is(200));
  await bob('mounted: list after removal', 'GET', '/skills', undefined, is(200));
  await bob('mounted: one after removal', 'GET', `/skills/${MOUNTED}`, undefined, is(404));
  await bob('mounted: topics after removal', 'GET', '/skills/topics?topic=conf-mounted', undefined, is(200));

  // ── unmount: the pin stays removable, topic names fall back to the id ──
  await runner.test('unmount skills from the backend HOME', async () => {
    for (const [rel] of files) rmSync(join(BACKEND_HOME, rel), { force: true });
    for (const r of created) rmSync(r, { recursive: true, force: true });
  });
  await step('mounted: reload after unmount', 'POST', '/skills/reload-mounted', undefined, is(200));
  await step('mounted: usage after unmount', 'GET', '/skills/usage', undefined, is(200));
  await step('mounted: topics after unmount', 'GET', '/skills/topics?topic=conf-mounted', undefined, is(200));
  await step('mounted: one after unmount', 'GET', `/skills/${MOUNTED_ALIAS}`, undefined, is(404));
  await step('mounted: unpin', 'PATCH', '/skills/usage', { skillId: MOUNTED, mode: 'automatic' }, is(200));
  for (const row of [assigned, flatTopic]) {
    await step('mounted: topic delete', 'DELETE', `/skills/topics/${String(row.id)}`, undefined, is(200));
  }
  await step('mounted: list at the end', 'GET', '/skills', undefined, is(200));
}
