/**
 * Node side of tests/rag_index_parity.rs: runs the chunkers
 * (src/core/rag/markdown-chunker.ts, `EmbeddingService.chunkText`,
 * code-detection.ts) and `EmbeddingService`'s writes (`indexText` with its
 * abstracts, `getAncestorHeadings`, `hasReadableRows`) and prints one JSON
 * array of results. Ops come on stdin (documents exceed argv's limit).
 *
 * No model is called: chunk i of an `index` op embeds to [1, i + 1, 0.5,
 * 0.25] (or fails with "fake failure" when i is in `failChunks`); the
 * `background` model summarises x as `S<x.length>:` + x + x.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there); the
 * recorded chunk fixture stays.
 */
import { closeDb, initializeDb } from '@/db/postgres';
import { setCapabilitiesForTest } from '@/core/capabilities/gates';
import { isCodeFile } from '@/core/rag/code-detection';
import { EmbeddingService, type EmbeddingPurpose } from '@/core/rag/embeddings';
import type { KnowledgeOwner, KnowledgeScope } from '@/core/rag/knowledge-scope';
import { chunkMarkdown, looksLikeMarkdown } from '@/core/rag/markdown-chunker';
import { getLiteLLMClient } from '@/models/litellm-client';
import { getModelRegistry } from '@/models/model-registry';

type Op =
  | { fn: 'chunks'; content: string; filePath?: string }
  | {
      fn: 'index';
      owner: KnowledgeOwner;
      purpose: EmbeddingPurpose;
      sourceId: string;
      content: string;
      metadata?: Record<string, unknown>;
      documentId?: string;
      repoId?: string;
      failChunks?: number[];
      prefixes?: { document?: string; query?: string };
    }
  | { fn: 'ancestors'; knowledge: KnowledgeScope; chunkId: string }
  | { fn: 'hasReadable'; knowledge: KnowledgeScope; purposes: EmbeddingPurpose[]; excludeProductDocs: boolean };

const registry = getModelRegistry() as unknown as { getModelForTopic: (t: string) => Promise<unknown> };
registry.getModelForTopic = async (topic: string) =>
  topic === 'background' ? { name: 'fake-sum', modelId: 'fake-sum', provider: 'ollama', topics: ['background'], metadata: {} } : null;
const client = getLiteLLMClient() as unknown as { complete: (req: { messages: Array<{ content: string }> }) => Promise<{ content: string }> };
client.complete = async (req) => {
  const x = req.messages[1].content;
  return { content: `S${x.length}:${x}${x}` };
};
setCapabilitiesForTest({ embedding: true });

// A cut inside a surrogate pair leaves a lone surrogate, which Postgres
// stores as U+FFFD (and serde_json cannot read): print what is stored.
const wellFormed = (_key: string, v: unknown) => (typeof v === 'string' ? v.toWellFormed() : v);

const input: Buffer[] = [];
for await (const chunk of process.stdin) input.push(chunk as Buffer);
const ops = JSON.parse(Buffer.concat(input).toString('utf8')) as Op[];
await initializeDb();
try {
  const out: unknown[] = [];
  for (const op of ops) {
    const svc = new EmbeddingService();
    switch (op.fn) {
      case 'chunks':
        out.push({
          looksLikeMarkdown: looksLikeMarkdown(op.content, op.filePath),
          structural: chunkMarkdown(op.content),
          flat: svc.chunkText(op.content),
          isCode: op.filePath === undefined ? null : isCodeFile(op.filePath),
        });
        break;
      case 'index': {
        const s = svc as unknown as Record<string, unknown>;
        s.resolveModel = async () => ({ modelId: 'fake-embedding', prefixes: op.prefixes ?? {} });
        s.embedBatch = async (texts: string[]) =>
          texts.map((_, i) => (op.failChunks?.includes(i) ? new Error('fake failure') : [1, i + 1, 0.5, 0.25]));
        // Abstracts are fire-and-forget in Node: keep the promise and wait for it.
        let abstracts: Promise<void> = Promise.resolve();
        const generate = (s.generateAbstracts as (ids: string[], texts: string[]) => Promise<void>).bind(svc);
        s.generateAbstracts = (ids: string[], texts: string[]) => {
          abstracts = generate(ids, texts);
          return abstracts;
        };
        try {
          const stored = await svc.indexText(op.owner, op.purpose, op.sourceId, op.content, op.metadata, op.documentId, op.repoId);
          await abstracts;
          out.push({ stored });
        } catch (err) {
          out.push({ error: err instanceof Error ? err.message : String(err) });
        }
        break;
      }
      case 'ancestors':
        out.push(await svc.getAncestorHeadings(op.knowledge, op.chunkId));
        break;
      case 'hasReadable':
        out.push(await svc.hasReadableRows(op.knowledge, { purposes: op.purposes, excludeProductDocs: op.excludeProductDocs }));
        break;
    }
  }
  // A pipe takes stdout asynchronously: exit only once all of it is written.
  await new Promise<void>((resolve) => process.stdout.write(`${JSON.stringify(out, wellFormed)}\n`, () => resolve()));
} finally {
  await closeDb();
}
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
