/**
 * Node side of tests/rag_parity.rs: runs `EmbeddingService`'s searches
 * (src/core/rag/embeddings.ts) over the seeded corpus and prints their
 * results, one JSON array, in the shape the Rust structs serialise to.
 * The query embedding is the op's `vector` (fake embeddings: no model call);
 * a null vector makes the embedding call fail with the op's `error`.
 *
 *   rag-peer.ts '<json ops>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { closeDb, initializeDb } from '@/db/postgres';
import { EmbeddingService, type PurposeFilter, type SearchResult } from '@/core/rag/embeddings';
import type { KnowledgeScope } from '@/core/rag/knowledge-scope';
import { guestNoteFolders } from '@/security/space-access';

interface Op {
  fn: 'hybrid' | 'fts' | 'vector' | 'anyTerm' | 'guestNoteFolders';
  folders?: string[];
  knowledge: KnowledgeScope;
  query: string;
  vector: number[] | null;
  error?: string;
  limit: number;
  purposes?: string[];
  alpha?: number;
  minSimilarity?: number;
  globalDocsOnly?: boolean;
  perSource?: number;
  excludeProductDocs?: boolean;
}

const iso = (d: Date | null | undefined) => (d ? new Date(d).toISOString() : null);

function result(r: SearchResult) {
  return {
    id: r.id,
    content: r.content,
    abstract: r.abstract ?? null,
    purpose: r.purpose,
    sourceId: r.sourceId,
    similarity: r.similarity,
    metadata: r.metadata,
    sectionPath: r.sectionPath ?? null,
    headingLevel: r.headingLevel ?? null,
    repoId: r.repoId ?? null,
    lastVerifiedAt: iso(r.lastVerifiedAt),
    ageDays: r.ageDays ?? null,
  };
}

await initializeDb();
try {
  const out: unknown[] = [];
  for (const op of JSON.parse(process.argv[2]) as Op[]) {
    if (op.fn === 'guestNoteFolders') {
      out.push(guestNoteFolders(op.folders ?? []));
      continue;
    }
    const svc = new EmbeddingService('fake-embedding');
    svc.generateEmbedding = async () => {
      if (!op.vector) throw new Error(op.error ?? 'no embedding');
      return op.vector;
    };
    const purposes = op.purposes ?? [];
    const purpose = (purposes.length === 0 ? undefined : purposes.length === 1 ? purposes[0] : purposes) as PurposeFilter | undefined;
    const scope = { globalDocsOnly: op.globalDocsOnly ?? false, skipAccess: true };
    switch (op.fn) {
      case 'hybrid':
        out.push((await svc.hybridSearch(op.knowledge, op.query, op.limit, purpose, op.alpha ?? 0.6, op.minSimilarity ?? 0, scope)).map(result));
        break;
      case 'fts':
        out.push((await svc.ftsSearch(op.knowledge, op.query, op.limit, purpose, scope)).map(result));
        break;
      case 'vector':
        out.push((await svc.search(op.knowledge, op.query, op.limit, purpose, op.minSimilarity ?? 0, scope)).map(result));
        break;
      case 'anyTerm': {
        const r = await svc.hybridSearchAnyTerm(op.knowledge, op.query, op.limit, {
          purposes: purposes as never,
          excludeProductDocs: op.excludeProductDocs ?? false,
          perSource: op.perSource,
          alpha: op.alpha ?? 0.6,
          scope: { globalDocsOnly: op.globalDocsOnly ?? false },
        });
        out.push({
          candidates: r.candidates.map((c) => ({ ...result(c), cosine: c.cosine, matchedLexemes: c.matchedLexemes })),
          queryLexemes: r.queryLexemes,
          keywordLexemes: r.keywordLexemes,
          embeddingError: r.embeddingError,
        });
        break;
      }
    }
  }
  console.log(JSON.stringify(out));
} finally {
  await closeDb();
}
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
