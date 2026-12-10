/**
 * Node side of tests/repo_graph_parity.rs: runs `loadRepoGraph`
 * (src/core/repos/registry-service.ts) for each owner in argv[2] against
 * DATABASE_URL, with the workspace paths of WORKSPACE_PATH and
 * WORKSPACE_ADDITIONAL_PATHS, and prints one JSON array of answers.
 *
 *   repo-graph-peer.ts '<json owners>'
 *
 * Each owner is `{ userId, workspaceId }`. The workspace rows are noted as
 * the workspace manager notes them at boot (`noteWorkspaceRows`). Answers:
 * `{ repos: [{ id, name }], edges, ambiguousPackages }` or `{ error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { sql } from 'drizzle-orm';
import { closeDb, getDb, initializeDb } from '@/db/postgres';
import { loadRepoGraph } from '@/core/repos/registry-service';
import { noteWorkspaceRows } from '@/security/workspace-fs';

await initializeDb();
const rows = await getDb().execute(sql`SELECT id::text AS id, user_id::text AS "userId", files_dir AS "filesDir" FROM workspaces`);
noteWorkspaceRows(rows as unknown as Array<{ id: string; userId: string | null; filesDir: string }>);

const answers: unknown[] = [];
try {
  for (const owner of JSON.parse(process.argv[2]) as Array<{ userId: string; workspaceId: string | null }>) {
    try {
      const { repos, edges, ambiguousPackages } = await loadRepoGraph(owner);
      answers.push({ repos: repos.map(repo => ({ id: repo.id, name: repo.name })), edges, ambiguousPackages });
    } catch (err) {
      answers.push({ error: err instanceof Error ? err.message : String(err) });
    }
  }
} finally {
  await closeDb();
}
console.log(JSON.stringify(answers));
