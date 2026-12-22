/**
 * Node side of tests/documents_parity.rs: runs the ops in DOCS_OPS through
 * DocumentsTool's own handlers (src/tools/documents/index.ts) and writes one
 * JSON array of answers to DOCS_OUT.
 *
 *   DOCS_OPS=<file> DOCS_SEED=<file> DOCS_OUT=<file> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/documents.vitest.config.ts
 *
 * What is not native in Rust yet is replaced identically on both sides from
 * DOCS_SEED: the document repository (an in-memory store with the scoped
 * repository's owner filter, newest-first order, limit and uuid check;
 * `u-throw` makes it fail), `hybridSearch` (the seeded hits of a query, cut
 * to the limit), `readLevel` / `readKnowledge` (each call is recorded), the
 * renderers (`markdownToDocx`, `markdownToSheets`, `sheetsToXlsx`: the
 * content is `docx:<title>:<markdown>` or `xlsx:<markdown>`; `#refuse` in
 * the markdown is a DocumentExportError, `#crash` a plain error) and
 * `saveExportedDocument` (a counter id, the row kept for `#state`). The
 * knowledge scope (`agentKnowledgeScope`) is Node's own. Each answer is
 * `{ action, result | notExecuted | error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

type Doc = Record<string, unknown> & { id: string; userId: string; category: string | null; createdAt: string };
type Context = { userId: string; sessionId?: string };

const seed = JSON.parse(readFileSync(process.env.DOCS_SEED as string, 'utf8')) as {
  documents: Doc[];
  searches: Record<string, unknown[]>;
};
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const levels: unknown[] = [];
const knowledge: unknown[] = [];
const exports: unknown[] = [];
let counter = 0;

const guard = (ctx: Context) => {
  if (ctx.userId === 'u-throw') throw new Error('database unavailable');
};
const row = (d: Doc) => ({ ...structuredClone(d), createdAt: new Date(d.createdAt), processedAt: d.processedAt ? new Date(d.processedAt as string) : null });
// Drizzle's `.limit()`: only a number from 0 up limits; anything else returns every row.
const newest = (ctx: Context, limit: unknown, category?: string) =>
  seed.documents
    .filter((d) => d.userId === ctx.userId && (category === undefined || d.category === category))
    .sort((a, b) => b.createdAt.localeCompare(a.createdAt) || (a.id < b.id ? 1 : -1))
    .slice(0, typeof limit === 'number' && limit >= 0 ? limit : undefined)
    .map(row);

vi.mock('../../../../src/db/repositories/content', async (original) => ({
  ...(await original<object>()),
  reposFor: (ctx: Context) => ({
    documents: {
      listOwn: async (limit: unknown = 50) => { guard(ctx); return newest(ctx, limit); },
      listOwnByCategory: async (category: string, limit: unknown = 50) => { guard(ctx); return newest(ctx, limit, category); },
      findById: async (id: string) => {
        guard(ctx);
        if (!UUID.test(id)) return null;
        const d = seed.documents.find((x) => x.id === id && x.userId === ctx.userId);
        return d ? row(d) : null;
      },
    },
  }),
}));
vi.mock('../../../../src/core/rag/embeddings', () => ({
  getEmbeddingService: () => ({
    hybridSearch: async (scope: { kind: string; userId?: string }, query: string, limit: number, type: string) => {
      if (scope.userId === '00000000-0000-4000-8000-0000000000ff') throw new Error('search backend down');
      if (type !== 'document') throw new Error(`unexpected type ${type}`);
      return structuredClone(seed.searches[query] ?? []).slice(0, limit);
    },
  }),
}));
vi.mock('../../../../src/core/protection/content-read', () => ({
  readLevel: (ctx: { sessionId?: string }, level: number | null | undefined) => {
    levels.push([ctx.sessionId ?? null, level ?? null]);
    return typeof level === 'number' && level >= 1 && level <= 4 ? level : 4;
  },
  readKnowledge: async (sessionId: string | undefined, hits: readonly { sourceId?: string | null }[]) => {
    knowledge.push([sessionId ?? null, hits.map((h) => h.sourceId ?? null)]);
  },
}));
vi.mock('../../../../src/core/documents/export', async (original) => {
  const real = await original<typeof import('../../../../src/core/documents/export')>();
  const check = (markdown: string) => {
    if (markdown.includes('#refuse')) throw new real.DocumentExportError('Nothing to export — no tables in the markdown');
    if (markdown.includes('#crash')) throw new Error('renderer crashed');
  };
  return {
    ...real,
    markdownToDocx: async (markdown: string, opts: { title: string }) => { check(markdown); return Buffer.from(`docx:${opts.title}:${markdown}`); },
    markdownToSheets: (markdown: string) => markdown,
    sheetsToXlsx: async (markdown: string) => { check(markdown); return Buffer.from(`xlsx:${markdown}`); },
  };
});
vi.mock('../../../../src/core/documents/export-store', () => ({
  saveExportedDocument: async (input: { userId: string; workspaceId?: string | null; title: string; extension: string; mimeType: string; content: Buffer; summary?: string; store?: unknown }) => {
    if (input.userId === 'u-throw') throw new Error('database unavailable');
    counter += 1;
    const id = `00000000-0000-4000-9000-${String(counter).padStart(12, '0')}`;
    exports.push({ id, userId: input.userId, workspaceId: input.workspaceId ?? null, title: input.title, extension: input.extension, mimeType: input.mimeType, content: input.content.toString('utf8'), summary: input.summary ?? null, space: input.store !== undefined });
    return { documentId: id, filename: `${input.title}.${input.extension}`, mimeType: input.mimeType, size: input.content.byteLength, downloadUrl: `/api/documents/${id}/raw?download=1` };
  },
}));

test('documents peer', async () => {
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { ToolNotExecutedError } = await import('../../../../src/core/tool-execution-error');
  const { DocumentsTool } = await import('../../../../src/tools/documents');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  type Options = { permissionAction?: string; untrustedSource?: string; requires?: string[] };
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: Options }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: Options) {
    handlers.set(name, { description, parameters, execute, options });
  };
  await new DocumentsTool().initialize();

  const answers: unknown[] = [];
  const ops = JSON.parse(readFileSync(process.env.DOCS_OPS as string, 'utf8')) as Array<{ tool: string; args: Record<string, unknown>; user?: string; session?: string }>;
  for (const op of ops) {
    if (op.tool === '#manifest') {
      answers.push({
        permissions: new DocumentsTool().getManifest().permissions,
        handlers: [...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction, untrustedSource: h.options?.untrustedSource ?? null, requires: h.options?.requires ?? [] })),
      });
      continue;
    }
    if (op.tool === '#state') {
      answers.push(JSON.parse(JSON.stringify({ levels, knowledge, exports })));
      continue;
    }
    const h = handlers.get(op.tool);
    if (!h) { answers.push({ result: { error: `Tool 'documents__${op.tool}' not found` } }); continue; }
    const required = (h.parameters.required as string[]).filter((n) => op.args[n] == null);
    if (required.length) {
      answers.push({ action: h.options?.permissionAction, result: { error: `Missing required parameter${required.length > 1 ? 's' : ''}: ${required.join(', ')}` } });
      continue;
    }
    const context = { id: 'agent-1', userId: op.user ?? '00000000-0000-4000-8000-0000000000a1', sessionId: op.session ?? 's1', role: 'general', metadata: {} };
    const answer: Record<string, unknown> = { action: h.options?.permissionAction };
    try {
      answer.result = await h.execute(op.args, context);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      if (err instanceof ToolNotExecutedError) answer.notExecuted = message; else answer.error = message;
    }
    answers.push(JSON.parse(JSON.stringify(answer)));
  }
  // A lone surrogate (a slice through a pair) becomes U+FFFD, as the pg
  // driver stores it; JSON.stringify would emit an escape serde_json rejects.
  writeFileSync(process.env.DOCS_OUT as string, JSON.stringify(answers, (_k, v: unknown) => (typeof v === 'string' ? Buffer.from(v).toString() : v)));
}, 120_000);
