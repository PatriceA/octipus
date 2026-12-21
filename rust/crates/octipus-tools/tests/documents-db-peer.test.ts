/**
 * Node side of tests/documents_db_parity.rs: runs the ops in DOCS_OPS through
 * DocumentsTool's own handlers (src/tools/documents/index.ts) against
 * DATABASE_URL and writes one JSON array of answers to DOCS_OUT.
 *
 *   DATABASE_URL=… DOCUMENTS_PATH=<dir> DOCS_OPS=<file> DOCS_SEARCHES=<file> \
 *     DOCS_OUT=<file> DOCS_PROTECTION=on|off \
 *     npx vitest run -c rust/crates/octipus-tools/tests/documents-db.vitest.config.ts
 *
 * Real: the scoped document repository, `readLevel` / `readKnowledge` with
 * the session level written through to `sessions.protection_level`, and
 * `saveExportedDocument` (file under DOCUMENTS_PATH, row in `documents`).
 * Replaced identically on both sides, because Rust has no native
 * counterpart yet (item 4c): `hybridSearch` (the seeded hits of a query, cut
 * to the limit; `#fail` throws) and the renderers (`docx:<title>:<markdown>`
 * or `xlsx:<markdown>`; `#refuse` is a DocumentExportError, `#crash` a plain
 * error). `isModuleOn('protection')` follows DOCS_PROTECTION.
 * Each answer is `{ action, result | error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

const searches = JSON.parse(readFileSync(process.env.DOCS_SEARCHES as string, 'utf8')) as Record<string, unknown[]>;

vi.mock('../../../../src/core/modules/registry', async (original) => ({
  ...(await original<object>()),
  isModuleOn: (id: string) => id === 'protection' && process.env.DOCS_PROTECTION === 'on',
}));
vi.mock('../../../../src/core/rag/embeddings', () => ({
  getEmbeddingService: () => ({
    hybridSearch: async (_scope: unknown, query: string, limit: number, type: string) => {
      if (query === '#fail') throw new Error('search backend down');
      if (type !== 'document') throw new Error(`unexpected type ${type}`);
      return structuredClone(searches[query] ?? []).slice(0, limit);
    },
  }),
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

test('documents db peer', async () => {
  const { initializeDb, closeDb } = await import('../../../../src/db/postgres');
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { DocumentsTool } = await import('../../../../src/tools/documents');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  const handlers = new Map<string, { parameters: Record<string, unknown>; execute: Execute; action?: string }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, _d: string, parameters: Record<string, unknown>, execute: Execute, options?: { permissionAction?: string }) {
    handlers.set(name, { parameters, execute, action: options?.permissionAction });
  };
  await initializeDb();
  await new DocumentsTool().initialize();

  const answers: unknown[] = [];
  const ops = JSON.parse(readFileSync(process.env.DOCS_OPS as string, 'utf8')) as Array<{ tool: string; args: Record<string, unknown>; user: string; session: string; workspace: string | null }>;
  try {
    for (const op of ops) {
      const h = handlers.get(op.tool);
      if (!h) throw new Error(`no handler ${op.tool}`);
      const missing = (h.parameters.required as string[]).filter((n) => op.args[n] == null);
      if (missing.length) {
        answers.push({ action: h.action, result: { error: `Missing required parameter${missing.length > 1 ? 's' : ''}: ${missing.join(', ')}` } });
        continue;
      }
      const context = { id: 'agent-1', userId: op.user, sessionId: op.session, workspaceId: op.workspace, role: 'general', metadata: {} };
      const answer: Record<string, unknown> = { action: h.action };
      try {
        answer.result = await h.execute(op.args, context);
      } catch (err) {
        answer.error = err instanceof Error ? err.message : String(err);
      }
      answers.push(JSON.parse(JSON.stringify(answer)));
    }
    // ponytail: session-level write-through is fire-and-forget with no handle to await; a pause lets it land.
    await new Promise((resolve) => setTimeout(resolve, 1_000));
  } finally {
    await closeDb();
  }
  writeFileSync(process.env.DOCS_OUT as string, JSON.stringify(answers));
}, 120_000);
