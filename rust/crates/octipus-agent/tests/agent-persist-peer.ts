/**
 * Node side of tests/agent_persist_pg.rs, against DATABASE_URL (seeded by
 * the Rust test). The result is one JSON object on the last stdout line.
 *
 *   agent-persist-peer.ts boot <olderThanMs>
 *       Node's boot pass over agents (src/index.ts, gateway.start()):
 *       releaseOrphanedRequests, agentRepository.cleanupStale,
 *       agentEventRepository.deleteOlderThan(1 day), the orphan reaper's
 *       first pass (no worker in this process, no worktree sweep) and the
 *       swarm ledger's reconcileAllIncomplete.
 *   agent-persist-peer.ts permissions <userId> <otherUserId> <sessionId>
 *       a request/approve, request/deny (a foreign answer first),
 *       request/cancelWaits round trip through the PermissionManager,
 *       recording every onRequest, onResolved and wait-state event and
 *       each wait's answer.
 *
 * Deleted with src/ in phase 6.
 */
const [, , mode, ...args] = process.argv;

async function boot() {
  const { initializeDb, closeDb } = await import('@/db/postgres');
  await initializeDb();
  const { getPermissionManager } = await import('@/security/permissions');
  const { agentRepository } = await import('@/db/repositories/agent-repository');
  const { agentEventRepository } = await import('@/db/repositories/agent-event-repository');
  const { reapOrphanedSwarmNodes } = await import('@/core/swarm/orphan-reaper');
  const { getSwarmLedger } = await import('@/core/swarm/ledger');
  const released = await getPermissionManager().releaseOrphanedRequests();
  const stale = await agentRepository.cleanupStale();
  const deleted = await agentEventRepository.deleteOlderThan(new Date(Date.now() - 24 * 60 * 60 * 1000));
  const stopped: string[] = [];
  const reap = await reapOrphanedSwarmNodes({
    olderThanMs: Number(args[0]),
    getActivity: () => null,
    stopWorker: (id) => stopped.push(id),
    worktrees: false,
    laneLeftovers: false,
  });
  const resumed = await getSwarmLedger().reconcileAllIncomplete();
  await closeDb();
  return { released, stale, deleted, reaped: reap.reaped, uncollectedDetached: reap.uncollectedDetached, stopped: stopped.sort(), resumed };
}

async function permissions() {
  const { initializeDb, closeDb } = await import('@/db/postgres');
  await initializeDb();
  const { getPermissionManager } = await import('@/security/permissions');
  const [userId, otherId, sessionId] = args;
  const pm = getPermissionManager();
  const events: unknown[] = [];
  pm.onRequest((r) => events.push({ on: 'request', ...r }));
  pm.onResolved((r) => events.push({ on: 'resolved', ...r }));
  pm.onWaitStateChange((agentId, waiting, requestId) => events.push({ on: 'wait', agentId, waiting, requestId }));
  const answers: unknown[] = [];

  const r1 = await pm.requestApproval(userId, 'agent-a', 'shell', 'execute', { command: 'ls' }, sessionId, 'run_command');
  const w1 = pm.waitForApproval(r1, { agentId: 'agent-a' });
  answers.push({ step: 'approve', recorded: await pm.approve(r1, userId, 'fine'), approved: await w1 });
  answers.push({ step: 'approve-again', recorded: await pm.approve(r1, userId) });

  const r2 = await pm.requestApproval(userId, 'agent-a', 'files', 'write', { path: '/x' }, sessionId);
  const w2 = pm.waitForApproval(r2, { agentId: 'agent-a' });
  answers.push({ step: 'deny-foreign', recorded: await pm.deny(r2, otherId, 'nope') });
  answers.push({ step: 'deny', recorded: await pm.deny(r2, userId, 'too risky'), approved: await w2 });

  const r3 = await pm.requestApproval(userId, 'agent-b', 'shell', 'execute', { command: 'rm' }, sessionId, 'run_command');
  const w3 = pm.waitForApproval(r3, { agentId: 'agent-b' });
  answers.push({ step: 'cancel', released: pm.cancelWaits('agent-b'), approved: await w3 });
  // The row expiry of cancelWaits is fire-and-forget: wait for its event.
  for (let i = 0; i < 200 && !events.some((e) => (e as { on: string; requestId?: string; status?: string }).status === 'expired'); i++) {
    await new Promise((r) => setTimeout(r, 10));
  }
  answers.push({ step: 'pending', pending: (await pm.getPendingRequests(userId)).length });
  await closeDb();
  return { requests: [r1, r2, r3], events, answers };
}

const run = mode === 'boot' ? boot : mode === 'permissions' ? permissions : null;
if (!run) throw new Error(`unknown mode ${mode}`);
const out = await run();
// Exit only once the answer is flushed: a piped stdout drops what is still
// queued past the first pipe-full when process.exit runs.
process.stdout.write(`${JSON.stringify(out)}\n`, () => process.exit(0));
