/**
 * Node side of the swarm parity in tests/agents_dark.rs: runs the requests in
 * argv[2] through Node's own `swarmRoutes` (src/api/routes/swarm.ts) against
 * DATABASE_URL and prints one JSON array of `{ status, body }` answers.
 *
 *   swarm-peer.ts '<json ops>'
 *
 * Each op is `{ method, path, user: { id, username, isAdmin } }`. The user and
 * principal are what the auth middleware derives for a signed-in session, so
 * only the route's own logic runs (the 401 before it is the middleware's and
 * stays a Rust-only check). After the last op the fire-and-forget zombie-row
 * writes of `AgentManager.stop` are given time to land.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { Elysia } from '@/api/http';
import { swarmRoutes } from '@/api/routes/swarm';
import { closeDb, initializeDb } from '@/db/postgres';
import { principalFromUser } from '@/security/principal';

type Op = { method: string; path: string; user: { id: string; username: string; isAdmin: boolean } };

await initializeDb();
const answers: unknown[] = [];
try {
  for (const op of JSON.parse(process.argv[2]) as Op[]) {
    const app = new Elysia()
      .derive({ as: 'global' }, () => ({ user: op.user, principal: principalFromUser(op.user, 'tok') }))
      .use(swarmRoutes);
    const res = await app.handle(new Request(`http://peer${op.path}`, { method: op.method }));
    const text = await res.text();
    answers.push({ status: res.status, body: text ? JSON.parse(text) : null });
  }
  await new Promise((r) => setTimeout(r, 300));
} finally {
  await closeDb();
}
console.log(JSON.stringify(answers));
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
