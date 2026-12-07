/**
 * Node side of tests/repos_parity.rs: scans the tree in argv[2] with the
 * repo registry's own scanner (src/core/repos) and prints one JSON object:
 * the discovered roots, every scan result and every repo's symbol index
 * (`indexedAt` dropped).
 *
 *   repos-peer.ts <root>
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { findRepoRoots, scanRoots } from '@/core/repos/scanner';
import { indexRepoSymbols } from '@/core/repos/symbols';

const root = process.argv[2];
const roots = findRepoRoots([root]);
const scans = scanRoots([root]);
const symbols: Record<string, unknown> = {};
for (const scan of scans) {
  const { indexedAt: _ignored, ...index } = await indexRepoSymbols(scan.rootPath);
  symbols[scan.rootPath] = index;
}
process.stdout.write(`${JSON.stringify({ roots, scans, symbols })}\n`);
