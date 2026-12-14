/**
 * Node side of tests/pipeline_lanes.rs `touches_overlap_matches_node_vectors`:
 * reads `{ entries: string[] }` on stdin and prints, through the real
 * `touchesOverlap` / `touchesAlwaysSerial` of src/shared/pipeline-lanes.ts,
 * the overlap of every ordered pair and the always-serial answer per entry.
 * A pair whose glob JavaScript refuses records `"throws"`.
 *
 *   touches-overlap-peer.ts < entries.json
 *
 * Deleted with src/ in phase 6; fixtures/touches-overlap.json keeps the check.
 */
import { readFileSync } from 'node:fs';
import { touchesAlwaysSerial, touchesOverlap } from '@/shared/pipeline-lanes';

const { entries } = JSON.parse(readFileSync(0, 'utf8')) as { entries: string[] };
const attempt = (fn: () => boolean): boolean | 'throws' => {
  try { return fn(); } catch { return 'throws'; }
};
const overlap = entries.flatMap(a => entries.map(b => ({ a, b, overlap: attempt(() => touchesOverlap(a, b)) })));
const alwaysSerial = entries.map(entry => ({ entry, serial: attempt(() => touchesAlwaysSerial([entry])) }));
process.stdout.write(`${JSON.stringify({ entries, overlap, alwaysSerial })}\n`);
