/**
 * Node side of tests/maintenance_parity.rs: every vault row of DATABASE_URL
 * decrypted under MASTER_KEY with Node's `decryptRow`, printed as one JSON
 * object `{ id: plaintext | null }` on the last stdout line.
 *
 * Deleted with src/ in phase 6.
 */
const { initializeDb, closeDb, getDb } = await import('@/db/postgres');
const { vault } = await import('@/db/schema/vault');
const { initializeVault, decryptRow } = await import('@/security/vault');
await initializeDb();
await initializeVault();
const out: Record<string, string | null> = {};
for (const row of await getDb().select().from(vault)) {
  try {
    out[row.id] = decryptRow(row).plaintext;
  } catch {
    out[row.id] = null;
  }
}
console.log(JSON.stringify(out));
await closeDb();
// A piped stdout write is async: wait for it before process.exit truncates it.
await new Promise((resolve) => process.stdout.write('', resolve));
process.exit(0);
