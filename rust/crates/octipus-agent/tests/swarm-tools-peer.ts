/**
 * Records `src/service/swarm_tools.json`: what Node gives a swarm child of
 * each built-in role (`SwarmSpawner.resolveChildModel` + `singleSpawnAndRun`):
 * the system prompt (role template, untrusted-content guidance, critical
 * rules; full and lite), the delegation guidance a depth-1 child appends, the
 * role's default topic, and the meta-tool definitions a depth-1 child adds
 * (`spawn_child` for that parent role, `escalate_to_other_lane`,
 * `collect_children`, `steer_child`). The Rust swarm executor
 * (`octipus-api/src/swarm_host.rs`) builds children from these.
 *
 * Same environment as `root-tools-peer.ts` (see its header); run from the
 * repository root with `rust/crates/octipus-agent/tests/swarm-tools-peer.ts`
 * as the script. Re-record only when Node's side changes. Deleted with src/
 * in phase 6 (the catalog stays).
 */
import { writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const HERE = import.meta.dirname;
const REPO = resolve(HERE, '../../../..');
const src = (p: string) => import(join(REPO, 'src', p));

const { registerBuiltinTools } = await src('tools/index.ts');
await registerBuiltinTools();
const { getRoleConfig, formatCriticalRules } = await src('core/agent/roles.ts');
const { withUntrustedGuidance } = await src('security/untrusted-envelope.ts');
const { createSpawnChildTool, createLateBoundSpawnChildHooks, buildDelegationGuidance, childRoles } = await src('core/swarm/swarm-tool.ts');
const { createEscalateTool } = await src('core/swarm/escalate-tool.ts');
const { createCollectChildrenTool } = await src('core/swarm/collect-tool.ts');
const { createSteerChildTool } = await src('core/swarm/steer-tool.ts');

interface Handler { name: string; description: string; parameters: unknown }
const entry = (h: Handler) => ({ name: h.name, description: h.description, parameters: h.parameters });

const roles: Record<string, unknown> = {};
for (const role of childRoles() as string[]) {
  const config = getRoleConfig(role);
  const prompt = (template: string) =>
    withUntrustedGuidance(template) + formatCriticalRules(config.criticalRules ?? []);
  const node = { id: '__pending__', role, budget: { fanOut: { cap: 4 } }, allowedToolIds: new Set<string>() };
  const ref = { current: null };
  roles[role] = {
    defaultTopic: config.defaultTopic,
    systemPrompt: prompt(config.systemPromptTemplate),
    liteSystemPrompt: prompt(config.liteSystemPromptTemplate || config.systemPromptTemplate),
    delegationGuidance: buildDelegationGuidance(role),
    meta: [
      createSpawnChildTool(node as never, undefined, createLateBoundSpawnChildHooks(ref as never, () => 3)),
      createEscalateTool(node as never, undefined as never),
      createCollectChildrenTool(node as never, ref as never),
      createSteerChildTool(ref as never),
    ].map((h) => entry(h as Handler)),
  };
}
writeFileSync(join(HERE, '../src/service/swarm_tools.json'), `${JSON.stringify({ note: 'Recorded from Node by tests/swarm-tools-peer.ts; see its header.', roles }, null, 1)}\n`);
process.stdout.write(`${Object.keys(roles).length} roles\n`, () => process.exit(0));
