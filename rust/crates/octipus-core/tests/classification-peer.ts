/**
 * Node side of tests/classification.rs: classifies each vector with
 * src/core/errors/classification.ts and prints one JSON array of results.
 *
 *   classification-peer.ts '<json vectors>'
 *
 * Deleted with src/ in phase 6.
 */
import { classifyError } from '@/core/errors/classification';

interface Vector { message: string; code?: string; status?: number; retryAfter?: string }

const vectors = JSON.parse(process.argv[2]) as Vector[];
console.log(JSON.stringify(vectors.map((v) => {
  const raw: Record<string, unknown> = { message: v.message };
  if (v.code) raw.code = v.code;
  if (v.status !== undefined) raw.status = v.status;
  if (v.retryAfter !== undefined) raw.headers = { 'retry-after': v.retryAfter };
  const c = classifyError(raw);
  return { reason: c.reason, recovery: c.recovery, message: c.message, retryAfterMs: c.retryAfterMs ?? null };
})));
