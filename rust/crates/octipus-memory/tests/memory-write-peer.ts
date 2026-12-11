/**
 * Node side of tests/memory_write_parity.rs: runs src/core/memory's judge
 * (judgeAndApply), repair sweep (repairMemories) and extractor (extractFacts)
 * over a seeded database and prints, one JSON array, what each op returned
 * and every model call it made. Models are fakes: embeddings come from the
 * op's `embeddings` map (a missing text fails), the decision model answers
 * from the op's `decisions` map (a missing text fails: fallback), and each
 * LiteLLM completion takes the next of the op's `replies` (null fails).
 * SECURITY_PREAMBLE is printed as `<<SECURITY_PREAMBLE>>` (the Rust side
 * passes that text; tests/prompt_sources.rs in octipus-agent checks the real
 * constant).
 *
 *   memory-write-peer.ts '<json ops>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { closeDb, initializeDb } from '@/db/postgres';
import { SECURITY_PREAMBLE } from '@/core/agent/roles';
import { extractFacts } from '@/core/memory/extractor';
import { judgeAndApply, type JudgeContext } from '@/core/memory/judge';
import type { VerifiedFact } from '@/core/memory/quote-basis';
import { repairMemories } from '@/core/memory/repair';
import { EmbeddingService } from '@/core/rag/embeddings';
import { getLiteLLMClient } from '@/models/litellm-client';
import { getProviderRouter } from '@/models/providers';

// biome-ignore lint/suspicious/noExplicitAny: the ops are free-form JSON from the Rust test
type Op = Record<string, any>;

let embeddings: Record<string, number[]> = {};
let decisions: Record<string, { choice: string; confidence: number }> = {};
let replies: Array<string | null> = [];
let calls: unknown[] = [];

EmbeddingService.prototype.generateEmbedding = async (text: string) => {
  const v = embeddings[text];
  if (!v) throw new Error('provider down');
  return v;
};

const router = getProviderRouter();
const byName = router.getProviderByName.bind(router);
// biome-ignore lint/suspicious/noExplicitAny: a fake provider with only decide()
router.getProviderByName = (name: string): any => name === 'fakedecide'
  ? {
    // biome-ignore lint/suspicious/noExplicitAny: DecisionRequest
    decide: async (req: any) => {
      const d = decisions[req.state.candidate.content];
      if (!d) throw new Error('decision endpoint down');
      return { action: { type: 'choice', choice: d.choice, probabilities: {}, confidence: d.confidence } };
    },
  }
  : byName(name);

// biome-ignore lint/suspicious/noExplicitAny: CompletionOptions
getLiteLLMClient().complete = (async (o: any) => {
  calls.push({
    model: o.model, modelConfigName: o.modelConfigName, requestType: o.requestType,
    messages: o.messages.map((m: { role: string; content: string }) => ({
      role: m.role, content: m.content.replace(SECURITY_PREAMBLE, '<<SECURITY_PREAMBLE>>'),
    })),
    temperature: o.temperature, maxTokens: o.maxTokens, responseFormat: o.responseFormat, userId: o.userId,
  });
  if (replies.length === 0) throw new Error('no scripted reply');
  const reply = replies.shift();
  if (reply === null || reply === undefined) throw new Error('model down');
  return { content: reply };
  // biome-ignore lint/suspicious/noExplicitAny: only content is read
}) as any;

function candidate(c: Op): VerifiedFact {
  return {
    factType: c.factType, content: c.content, confidence: c.confidence,
    ...(c.kind ? { kind: c.kind } : {}),
    ...(c.expiresAt ? { expiresAt: new Date(c.expiresAt) } : {}),
    basis: c.basis, status: c.status,
  };
}

await initializeDb();
try {
  const out: unknown[] = [];
  for (const op of JSON.parse(process.argv[2]) as Op[]) {
    embeddings = op.embeddings ?? {};
    decisions = op.decisions ?? {};
    replies = [...(op.replies ?? [])];
    calls = [];
    switch (op.fn) {
      case 'judge': {
        let outcomes: Op[] = [];
        let error: string | null = null;
        try {
          outcomes = await judgeAndApply(op.candidates.map(candidate), op.ctx as JudgeContext);
        } catch (err) {
          error = err instanceof Error ? err.message : String(err);
        }
        out.push({
          outcomes: outcomes.map((o) => ({
            action: o.action, content: o.candidate.content, confidence: o.candidate.confidence,
            memoryId: o.memoryId ?? null, matchedAgainst: o.matchedAgainst ?? null,
          })),
          error, calls,
        });
        break;
      }
      case 'repair':
        out.push(await repairMemories(new Date(op.now)));
        break;
      case 'extract': {
        const facts = await extractFacts({
          ownerMessages: op.owner, context: op.context, userId: op.userId, now: new Date(op.now),
          ...(op.timezone === undefined ? {} : { timezone: op.timezone }),
        });
        out.push({
          facts: facts.map((f) => ({ ...f, ...(f.expiresAt ? { expiresAt: f.expiresAt.getTime() } : {}) })),
          calls,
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
