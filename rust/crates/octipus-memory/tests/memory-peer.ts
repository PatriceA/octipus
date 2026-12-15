/**
 * Node side of tests/memory_parity.rs: runs src/core/memory's retrieval,
 * repository, quote-basis, owner-message and extractor functions over the
 * seeded corpus and prints their results, one JSON array, in the shape the
 * Rust test serialises to. Query embeddings are the op's `vector` (fake
 * embeddings: no model call); a null vector makes the embedding call fail.
 *
 *   memory-peer.ts '<json ops>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { closeDb, initializeDb, queryRaw } from '@/db/postgres';
import { setCapabilitiesForTest } from '@/core/capabilities/gates';
import { getEmbeddingService } from '@/core/rag/embeddings';
import { buildExtractorPayload, looksWorthExtracting, parseExtractorResponse } from '@/core/memory/extractor';
import { isTypedOwnerRow, loadOwnerMessages, loadRecentOwnerMessages, verifyOwnerQuotes } from '@/core/memory/owner-messages';
import {
  checkQuoteBasis, factKey, normalizeQuoteText, quoteLooksSecret, quoteRejection, quoteSupportsFact, storedQuote, wordsOf,
} from '@/core/memory/quote-basis';
import { getMemoryRepository } from '@/core/memory/repository';
import { renderMemoriesBlock, retrieveForContext } from '@/core/memory/retrieval';
import type { MemoryRecord } from '@/db/schema/memories';

// biome-ignore lint/suspicious/noExplicitAny: the ops are free-form JSON from the Rust test
type Op = Record<string, any>;

const iso = (d: Date | null | undefined) => (d ? new Date(d).toISOString() : null);

function record(m: MemoryRecord & { similarity?: number }) {
  return {
    id: m.id, userId: m.userId, workspaceId: m.workspaceId, agentScope: m.agentScope, factType: m.factType,
    content: m.content, embeddingVersion: m.embeddingVersion, sourceMessageId: m.sourceMessageId, sourceQuote: m.sourceQuote,
    kind: m.kind, status: m.status, expiresAt: iso(m.expiresAt), archiveReason: m.archiveReason, confidence: m.confidence,
    validUntil: iso(m.validUntil), supersededBy: m.supersededBy, accessCount: m.accessCount,
    lastAccessedAt: iso(m.lastAccessedAt), createdAt: iso(m.createdAt), updatedAt: iso(m.updatedAt),
    ...(m.similarity === undefined ? {} : { similarity: m.similarity }),
  };
}

const scope = (op: Op) => ({ userId: op.userId, agentScope: op.agentScope ?? null, workspaceId: op.workspaceId ?? null });

/** Rows whose access counter moved during `run`, sorted; counters restored after. */
async function accessed<T>(run: () => Promise<T>): Promise<{ out: T; accessed: string[] }> {
  const before = (await queryRaw('SELECT id::text AS id, access_count, last_accessed_at::text AS at FROM memories')).rows as Array<{ id: string; access_count: number; at: string | null }>;
  const out = await run();
  // recordAccess is fire-and-forget, one UPDATE for all ids: poll until it
  // lands. A fixed 300 ms wait read [] under a loaded gate. Calls that touch
  // nothing pay the full 3 s.
  let moved: string[] = [];
  for (const deadline = Date.now() + 3000; moved.length === 0 && Date.now() < deadline; ) {
    await new Promise((r) => setTimeout(r, 50));
    const after = new Map(((await queryRaw('SELECT id::text AS id, access_count FROM memories')).rows as Array<{ id: string; access_count: number }>).map((r) => [r.id, r.access_count]));
    moved = before.filter((b) => after.get(b.id) !== b.access_count).map((b) => b.id).sort();
  }
  for (const b of before) {
    await queryRaw('UPDATE memories SET access_count = $2, last_accessed_at = $3::timestamptz WHERE id = $1::uuid', [b.id, b.access_count, b.at]);
  }
  return { out, accessed: moved };
}

await initializeDb();
try {
  const repo = getMemoryRepository();
  const svc = getEmbeddingService();
  const out: unknown[] = [];
  for (const op of JSON.parse(process.argv[2]) as Op[]) {
    switch (op.fn) {
      case 'top':
        out.push((await repo.retrieveTop({ ...scope(op), limit: op.limit })).map(record));
        break;
      case 'relevant':
        out.push((await repo.retrieveRelevant(op.vector, { ...scope(op), limit: op.limit })).map(record));
        break;
      case 'similar':
        out.push((await repo.searchSimilar(op.vector, { ...scope(op), factType: op.factType, limit: op.limit })).map(record));
        break;
      case 'forContext': {
        setCapabilitiesForTest({ embedding: op.embedding !== false });
        svc.generateEmbedding = async () => {
          if (!op.vector) throw new Error('provider down');
          return op.vector;
        };
        const { out: rows, accessed: moved } = await accessed(() =>
          retrieveForContext({ ...scope(op), limit: op.limit, query: op.query, tokenBudget: op.tokenBudget }));
        out.push({ rows: rows.map((r) => r.id), block: renderMemoriesBlock(rows, op.tokenBudget), accessed: moved });
        break;
      }
      case 'quote':
        out.push(op.cases.map((c: Op) => checkQuoteBasis(c.quote, c.content, c.cited, c.owner)));
        break;
      case 'text':
        out.push(op.texts.map((t: string) => ({
          normal: normalizeQuoteText(t), words: wordsOf(t), secret: quoteLooksSecret(t), stored: storedQuote(t),
          key: factKey(t), rejection: quoteRejection(t), supports: quoteSupportsFact(t, op.fact),
        })));
        break;
      case 'owner':
        out.push((await loadOwnerMessages(op.userId, op.ids)).map((m) => m.id).sort());
        break;
      case 'recentOwner':
        out.push((await loadRecentOwnerMessages(op.userId, op.sessionId, op.limit)).map((m) => m.id));
        break;
      case 'verifyOwner': {
        const r = await verifyOwnerQuotes(op.userId, op.candidates);
        out.push({
          accepted: r.accepted.map((a) => ({ content: a.content, basis: a.basis, status: a.status })),
          rejected: r.rejected.map((x) => ({ content: x.candidate.content, reason: x.reason })),
        });
        break;
      }
      case 'typedRow':
        out.push(op.rows.map((r: Op) => isTypedOwnerRow(r)));
        break;
      case 'extractor':
        out.push({
          worth: op.messages.map((m: string) => looksWorthExtracting(m)),
          parsed: op.responses.map((r: string) => parseExtractorResponse(r, op.ids, new Date(op.now), 'UTC')
            .map((f) => ({ ...f, ...(f.expiresAt ? { expiresAt: f.expiresAt.getTime() } : {}) }))),
          payload: buildExtractorPayload({ ownerMessages: op.owner, context: op.context }, new Date(op.now), 'UTC'),
        });
        break;
    }
  }
  // A piped stdout write is async: wait for it before process.exit truncates it.
  await new Promise((resolve) => process.stdout.write(`${JSON.stringify(out)}\n`, resolve));
} finally {
  await closeDb();
}
await new Promise((resolve) => process.stdout.write('', resolve));
process.exit(0);
