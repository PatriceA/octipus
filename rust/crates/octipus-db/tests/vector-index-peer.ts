/**
 * Node side of tests/vector_indexes_pg.rs: runs Node's ensureVectorIndexes
 * (src/db/vector-indexes.ts) once against DATABASE_URL and prints its result
 * as one JSON line.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { initializeDb, closeDb } from '@/db/postgres';
import { initializeStorage, closeStorage } from '@/db/storage';
import { ensureVectorIndexes } from '@/db/vector-indexes';

initializeStorage({ mode: 'external' });
await initializeDb();
try {
  console.log(JSON.stringify(await ensureVectorIndexes()));
} finally {
  await closeStorage();
  await closeDb();
}
