/**
 * Node side of tests/gateway_protocol_parity.rs: runs every raw frame on
 * stdin (a JSON array of strings) through `parseClientMessage`
 * (src/core/gateway/protocol.ts) and prints one JSON array of answers. An
 * accepted message is its JSON, or its SHA-256 when over 2000 bytes.
 *
 *   gateway_protocol_peer.ts < frames.json
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { parseClientMessage } from '@/core/gateway/protocol';

const frames = JSON.parse(readFileSync(0, 'utf8')) as string[];
const out = frames.map((raw) => {
  const r = parseClientMessage(raw);
  if (!r.ok) return { ok: false, error: r.error };
  const text = JSON.stringify(r.message);
  return { ok: true, message: Buffer.byteLength(text) <= 2000 ? text : `sha256:${createHash('sha256').update(text).digest('hex')}` };
});
process.stdout.write(`${JSON.stringify(out)}\n`);
