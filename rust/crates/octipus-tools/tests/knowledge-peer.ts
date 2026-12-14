/**
 * Node side of tests/knowledge_parity.rs: runs the ops in argv[2] through the
 * knowledge tool's own handlers (src/tools/knowledge/index.ts) against
 * DATABASE_URL and prints one JSON array of answers.
 *
 *   knowledge-peer.ts '<json ops>' <on|off> <docs root> [fake]
 *
 * argv[3] sets the `embedding` capability; argv[4] is the product-docs root
 * (the singleton's server/test seam). With argv[5] `fake` the embedding
 * service's `generateEmbedding` is the fake model of knowledge_parity.rs
 * (`fake_embedding`); without it the call fails, as no model is bound. Each op is `{ tool, args, ctx: {
 * userId, workspaceId? } }`. Handlers are captured at registration and run
 * behind BaseTool's capability and required-parameter checks (copied: they
 * are module-private), without the middleware (tests/executor_parity.rs).
 * Answers: `{ result }` or `{ error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { capabilityOffMessage, setCapabilitiesForTest } from '@/core/capabilities/gates';
import { productDocs } from '@/core/product-docs';
import { getEmbeddingService } from '@/core/rag/embeddings';
import { closeDb, initializeDb } from '@/db/postgres';
import type { AgentContext } from '@/core/types';
import { KnowledgeTool } from '@/tools/knowledge';

type Handler = { parameters: Record<string, unknown>; execute: (args: Record<string, unknown>, context: AgentContext) => Promise<unknown>; requires?: readonly string[] };

class Probe extends KnowledgeTool {
  readonly handlers = new Map<string, Handler>();
  protected override registerTool(name: string, _description: string, parameters: Record<string, unknown>, execute: Handler['execute'], options?: { requires?: readonly string[] }): void {
    this.handlers.set(name, { parameters, execute, requires: options?.requires });
  }
}

/** base-tool.ts `missingRequiredParams` (module-private there). */
function missingRequiredParams(parameters: Record<string, unknown>, args: Record<string, unknown>): string[] {
  const required = (parameters as { required?: unknown }).required;
  if (!Array.isArray(required)) return [];
  return required.filter((name): name is string => typeof name === 'string' && args?.[name] == null);
}

const embedding = process.argv[3] === 'on';
setCapabilitiesForTest({ embedding });
(productDocs as unknown as { root: string }).root = process.argv[4];

/** knowledge_parity.rs `fake_embedding`: a 4-dimension vector from keywords. */
function fakeEmbedding(text: string): number[] {
  const t = text.toLowerCase();
  return [t.includes('invoice') ? 1 : 0, t.includes('remind') ? 1 : 0, t.includes('contract') ? 1 : 0, 0.25];
}
if (process.argv[5] === 'fake') {
  (getEmbeddingService() as unknown as { generateEmbedding: (text: string) => Promise<number[]> }).generateEmbedding = async (text) => fakeEmbedding(text);
}

await initializeDb();
const probe = new Probe();
await probe.initialize();

const answers: unknown[] = [];
try {
  for (const op of JSON.parse(process.argv[2]) as Array<{ tool: string; args: Record<string, unknown>; ctx: { userId: string; workspaceId?: string } }>) {
    const handler = probe.handlers.get(op.tool);
    if (!handler) {
      answers.push({ result: { error: `Tool 'knowledge__${op.tool}' not found` } });
      continue;
    }
    if (handler.requires?.includes('embedding') && !embedding) {
      answers.push({ result: { error: capabilityOffMessage('embedding') } });
      continue;
    }
    const missing = missingRequiredParams(handler.parameters, op.args);
    if (missing.length > 0) {
      answers.push({ result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
      continue;
    }
    const context = { id: 'agent-1', userId: op.ctx.userId, sessionId: '', role: 'general', workspaceId: op.ctx.workspaceId ?? null, metadata: {} } as unknown as AgentContext;
    try {
      answers.push({ result: JSON.parse(JSON.stringify(await handler.execute(op.args, context))) });
    } catch (err) {
      answers.push({ error: err instanceof Error ? err.message : String(err) });
    }
  }
} finally {
  await closeDb();
}
process.stdout.write(`${JSON.stringify(answers)}\n`, () => process.exit(0));
