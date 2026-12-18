/**
 * Scenario index. A scenario is an ordered step of one recorded run: it runs
 * suite code against the backend under test and gets its own record file and
 * DB snapshot. Besides one conformance-owned setup step, the 27 black-box suites from scripts/e2e/tests are reused
 * unchanged (decision D4), plus `mcp-tools` (src/mcp-scenario.ts), in the order scripts/e2e/index.ts runs them — they
 * share state through scripts/e2e/fixtures.ts (auth token, session ids), so
 * order matters.
 *
 * `script` names a provider script in conformance/scenarios/<script>.json
 * (default: `default`). `covers` lists contract operations the scenario
 * exercises beyond what its recorded traffic shows (used by `npm run coverage`).
 * `concurrent` marks scenarios whose agents run in parallel (order-free WS comparison).
 *
 * Modules are imported lazily: scripts/e2e/fixtures.ts reads API_URL at load.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';

export type Suite = (runner: TestRunner, client: APIClient) => Promise<void>;

export interface Scenario {
  name: string;
  load: () => Promise<Suite[]>;
  script?: string;
  covers?: string[];
  /** Runs agents in parallel: ids are unnumbered and WS frames compared order-free (see run.ts). */
  concurrent?: boolean;
  /** Start a clean backend/database before this self-contained scenario. */
  freshStack?: boolean;
}

/**
 * Conformance-owned setup: give the bootstrap model row the custom-provider
 * metadata it needs to be callable (same PATCH as scripts/e2e/acceptance.ts).
 * Runs right after `auth`, which creates the first (admin) user.
 */
const modelSetup: Suite = async (runner, client) => {
  await runner.test('PATCH bootstrap model with custom-provider metadata', async () => {
    const { status, data } = await client.request('PATCH', `/models/${encodeURIComponent('custom-openai fake-model')}`, {
      supportsTools: true, supportsStreaming: true, contextWindow: 128000,
      metadata: { customProvider: { auth: { type: 'bearer' }, pathOverride: '/chat/completions' } },
    });
    if (status !== 200) throw new Error(`PATCH model: ${status} ${JSON.stringify(data)}`);
  });
};

const e2e = (file: string, ...fns: string[]) => async (): Promise<Suite[]> => {
  const mod = (await import(`../node-reference/scripts/e2e/tests/${file}.ts`)) as Record<string, Suite>;
  return fns.map((fn) => {
    if (typeof mod[fn] !== 'function') throw new Error(`scripts/e2e/tests/${file}.ts has no export ${fn}`);
    return mod[fn];
  });
};

export const SCENARIOS: Scenario[] = [
  { name: 'health', load: e2e('health', 'testHealth') },
  { name: 'auth', load: e2e('auth', 'testAuth') },
  { name: 'model-setup', load: async () => [modelSetup] },
  { name: 'models', load: e2e('models', 'testModels') },
  { name: 'vault', load: e2e('vault', 'testVault') },
  { name: 'sessions', load: e2e('sessions', 'testSessions') },
  { name: 'agents', load: e2e('agents', 'testAgents') },
  { name: 'tools', load: e2e('tools', 'testTools', 'testToolExecution') },
  { name: 'mcp', load: e2e('mcp', 'testMCP') },
  { name: 'pipelines', load: e2e('pipelines', 'testPipelines') },
  { name: 'notifications', load: e2e('notifications', 'testNotifications') },
  { name: 'hooks', load: e2e('hooks', 'testHooks') },
  { name: 'settings', load: e2e('settings', 'testSettings') },
  { name: 'audit', load: e2e('audit', 'testAudit') },
  { name: 'experts', load: e2e('experts', 'testExperts') },
  { name: 'skills', load: e2e('skills', 'testSkills') },
  { name: 'recurring-tasks', load: e2e('recurring-tasks', 'testRecurringTasks') },
  { name: 'chat', load: e2e('chat', 'testChat') },
  { name: 'documents', load: e2e('documents', 'testDocuments') },
  { name: 'browser-ext', load: e2e('browser-ext', 'testBrowserExt') },
  { name: 'messaging', load: e2e('messaging', 'testMessaging') },
  { name: 'knowledge', load: e2e('knowledge', 'testKnowledge') },
  { name: 'channels', load: e2e('channels', 'testChannels') },
  { name: 'gateway', load: e2e('gateway', 'testGateway') },
  { name: 'gateway-ws', load: e2e('gateway-ws', 'testGatewayWS') },
  // Conformance-owned: the MCP server's read tools against the backend (src/mcp-scenario.ts). Before the agent flows:
  // their children are created concurrently, tie on created_at and so have no defined order in the lists read here.
  { name: 'mcp-tools', load: async () => [(await import('./mcp-scenario.ts')).testMcpTools] },
  { name: 'expert-routing-flow', load: e2e('expert-routing-flow', 'testExpertRoutingFlow') },
  { name: 'expert-registry-parity', load: e2e('expert-registry-parity', 'testExpertRegistryParity') },
  { name: 'swarm-flow', load: e2e('swarm-flow', 'testSwarmFlow'), script: 'swarm-flow', concurrent: true },
  // Conformance-owned: the full notifications group with seeded rows (src/notifications-scenario.ts). Last, so the
  // seeded rows and its audit rows change no earlier recording.
  { name: 'notifications-native', load: async () => [(await import('./notifications-scenario.ts')).testNotificationsNative] },
  // Conformance-owned: non-admin refusals of the notifications group (second, seeded user). Own recording, after
  // notifications-native, so that recording stays as it is.
  { name: 'notifications-tenancy', load: async () => [(await import('./notifications-scenario.ts')).testNotificationsTenancy] },
  // Conformance-owned: the full settings group incl. host-bound routes, non-admin refusals and two cross-group cases
  // (src/settings-scenario.ts). After notifications-tenancy (its non-admin user); last, so no earlier recording changes.
  { name: 'settings-native', load: async () => [(await import('./settings-scenario.ts')).testSettingsNative] },
  // Conformance-owned: the full persona group incl. refusals and the non-admin's own profile (src/persona-scenario.ts).
  // After settings-native; last, so no earlier recording changes.
  { name: 'persona-native', load: async () => [(await import('./persona-scenario.ts')).testPersonaNative] },
  // Conformance-owned: the full notes group incl. the space scope and the non-admin's isolation (src/notes-scenario.ts).
  // After persona-native; last, so no earlier recording changes.
  { name: 'notes-native', load: async () => [(await import('./notes-scenario.ts')).testNotesNative] },
  // Conformance-owned: the full tasks and recurring-tasks groups incl. the space scope and the non-admin's isolation
  // (src/tasks-scenario.ts). After notes-native; last, so no earlier recording changes.
  { name: 'tasks-native', load: async () => [(await import('./tasks-scenario.ts')).testTasksNative] },
  // Conformance-owned: the full skills group incl. org visibility, topic assignments and non-admin refusals
  // (src/skills-scenario.ts). After tasks-native; last, so no earlier recording changes.
  { name: 'skills-native', load: async () => [(await import('./skills-scenario.ts')).testSkillsNative] },
  // Conformance-owned: the full knowledge group incl. the knowledge scopes, the capability gate and the non-admin's
  // isolation (src/knowledge-scenario.ts). After skills-native; last, so no earlier recording changes.
  { name: 'knowledge-native', load: async () => [(await import('./knowledge-scenario.ts')).testKnowledgeNative] },
  // Conformance-owned: GET /api/admin/audit, the audit sub-group of the admin tag, with seeded rows after every row the
  // run writes (src/audit-scenario.ts). After knowledge-native; last, so no earlier recording changes.
  { name: 'audit-native', load: async () => [(await import('./audit-scenario.ts')).testAuditNative] },
  // Conformance-owned: every vault operation, with Node's own hand-overs (logins, API connections, telephony names)
  // and a rotated system secret read back through Node (src/vault-scenario.ts). After audit-native; last.
  { name: 'vault-native', load: async () => [(await import('./vault-scenario.ts')).testVaultNative] },
  // Conformance-owned: every WS message type the e2e suites leave out — agent frames on an idle session, replay, a seeded
  // space's live document, file leases and a room, the federation refusal (src/gateway-scenario.ts). After vault-native;
  // last, so no earlier recording changes.
  {
    name: 'gateway-native',
    load: async () => [(await import('./gateway-scenario.ts')).testGatewayNative],
    // ping/pong are dropped from the comparison (RULES.dropWsTypes) but asserted by the suite; events_dropped is
    // declared by the contract and never sent by Node: the suite asserts its absence over every frame it received.
    covers: ['ws:ping', 'ws:pong', 'ws:events_dropped'],
  },
  // Conformance-owned: `remote.link` from a federation link to a second (Node) install that hosts a space, closed by
  // stopping that host (src/remote-link-scenario.ts). After gateway-native; last, so no earlier recording changes.
  { name: 'remote-link', load: async () => [(await import('./remote-link-scenario.ts')).testRemoteLink] },
  // The shell group of the tools execute route served natively (src/shell-scenario.ts). After remote-link; last,
  // so no earlier recording changes.
  { name: 'shell-native', load: async () => [(await import('./shell-scenario.ts')).testShellNative] },
  // Conformance-owned: the memory, runs and trajectories groups with seeded rows (src/history-scenario.ts). After
  // shell-native; last, so no earlier recording changes.
  { name: 'history-native', load: async () => [(await import('./history-scenario.ts')).testHistoryNative] },
  // Conformance-owned: every channels operation — group-channel enrolments incl. bind/unbind refusals and the
  // webhook receivers with the module on (src/channels-scenario.ts). After history-native; last, so no earlier
  // recording changes.
  { name: 'channels-native', load: async () => [(await import('./channels-scenario.ts')).testChannelsNative] },
  // Conformance-owned: every mcp operation — the external MCP client bridge's admin routes with a real stdio fixture
  // server (src/mcp-native-scenario.ts). After channels-native; last, so no earlier recording changes.
  { name: 'mcp-native', load: async () => [(await import('./mcp-native-scenario.ts')).testMcpNative] },
  // Conformance-owned: every documents, scan-folders, code-index and media operation — an upload processed by the
  // queue, a scan folder filing a settled file, install/embedding refusals, describe/draw (src/documents-scenario.ts).
  // After mcp-native; last, so no earlier recording changes.
  { name: 'documents-native', load: async () => [(await import('./documents-scenario.ts')).testDocumentsNative] },
  // Record-only: voice stays proxied until 4d-2 owns calls and voice/gateway state.
  { name: 'voice-recording', freshStack: true, load: async () => [(await import('./voice-scenario.ts')).testVoiceRecording] },
  // Record-only (4f-1 step 1): every models, capabilities, local-engine, modules and onboarding operation; the flips
  // stay parked (docs/handoffs/1d8b8145.md). On voice-recording's fresh stack; last, so no earlier recording changes.
  { name: 'models-recording', load: async () => [(await import('./models-scenario.ts')).testModelsRecording] },
  // Record-only (4f-2 step 1): every email, mail, calendar and contacts operation; the flips stay parked
  // (docs/handoffs/99d04d04.md). On voice-recording's fresh stack after models-recording; last.
  { name: 'mail-recording', load: async () => [(await import('./mail-scenario.ts')).testMailRecording] },
  // Record-only (4f-3 step 1): every spaces, rooms, workspace, workspaces, orgs and companion operation; the flips
  // stay parked (docs/handoffs/8e0fd770.md). On voice-recording's fresh stack after mail-recording; last.
  { name: 'spaces-recording', load: async () => [(await import('./spaces-scenario.ts')).testSpacesRecording] },
  // Record-only (4f-4 step 1): every admin, scim, saml, auth, devices, backups, logs, metrics, protection,
  // spend-budgets, verification and permissions operation (docs/handoffs/90cc9997.md). On voice-recording's fresh
  // stack after spaces-recording; last, so no earlier recording changes.
  { name: 'admin-recording', load: async () => [(await import('./admin-scenario.ts')).testAdminRecording] },
  // Record-only and native (4f-5 step 1): every records, cases, evaluations, eval, graph, digest, notifications,
  // heartbeat, webhooks, openai-compat, search, context-hooks, hooks and artifact-SDK operation plus the /federation
  // refusal (docs/handoffs/f8c2c666.md). On voice-recording's fresh stack after admin-recording; last.
  { name: 'remaining-recording', load: async () => [(await import('./remaining-scenario.ts')).testRemainingRecording] },
  // Record-only (3j-3b-5): every chat, sessions, agents, swarm, gateway, roles, tools and topics operation; served by
  // the dark Rust routes when OCTIPUS_RUST_DARK_GROUPS names them (docs/handoffs/7da3a509.md). On voice-recording's
  // fresh stack after remaining-recording; last.
  { name: 'agents-recording', load: async () => [(await import('./agents-scenario.ts')).testAgentsRecording] },
  // Record-only (3j-3b-6): every artifacts, a, __artifacts__ and pipelines operation, with a seeded shared space and
  // seeded pipeline rows; served by the dark Rust routes when OCTIPUS_RUST_DARK_GROUPS names them
  // (docs/handoffs/e261bee9.md). On voice-recording's fresh stack after agents-recording; last.
  { name: 'artifacts-recording', load: async () => [(await import('./artifacts-scenario.ts')).testArtifactsRecording] },
  // Conformance-owned (item C4, d9d25684): the boot schemas, artifacts.host and workspace.rootPath writes Node kept,
  // and the readiness and maintenance probes of enabled runtimes (src/settings-scenario.ts). Last, so no earlier
  // recording changes.
  { name: 'settings-leftovers', load: async () => [(await import('./settings-scenario.ts')).testSettingsLeftovers] },
  // Item 3j-3b-6d-r (docs/handoffs/5d1366fd.md): the artifact engines (bundling, toolbox transforms, widgets and
  // exports, toolbox/tool/mcp refreshes under the egress policy), served by the dark Rust routes when
  // OCTIPUS_RUST_DARK_GROUPS names artifacts, a and __artifacts__. Last, so no earlier recording changes.
  { name: 'artifact-engines', load: async () => [(await import('./artifact-engines-scenario.ts')).testArtifactEngines] },
  // Item P3r (docs/handoffs/2318598d.md): every plugin-host, plugin-packages and plugins operation, with the bundled
  // Reader installed disabled and removed again (src/plugins-scenario.ts). Last, so no earlier recording changes.
  { name: 'plugins-recording', load: async () => [(await import('./plugins-scenario.ts')).testPluginsRecording] },
  // Item N1 (docs/handoffs/67921d0e.md): every health operation for the anonymous caller, a member and the admin
  // (src/health-scenario.ts). Writes nothing; last, so no earlier recording changes.
  { name: 'health-native', load: async () => [(await import('./health-scenario.ts')).testHealthNative] },
];
