/**
 * Cross-group scenario template (docs/plans/rust-port-consistency.md).
 *
 * While route groups move native one by one, a write served by Rust must still
 * reach the Node process that keeps serving its dependants: through the rows,
 * the shared `kv_store` keys and the Postgres NOTIFY channels Node listens on.
 * A cross-group case writes through the group going native and reads through
 * a dependant that is still proxied to Node. Against the Node baseline both
 * sides are Node; against `CONFORMANCE_TARGET=rust` the write is Rust and the
 * read is Node, so a side effect Rust forgot shows up as a diff or a failure.
 *
 * Node reacts to a NOTIFY asynchronously, so the read is polled with
 * recording paused and then recorded exactly once: the recording stays
 * identical however many polls a run needed.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { unrecorded } from './recorder.ts';
import type { Suite } from './scenarios.ts';

export interface CrossGroupRequest {
  method: string;
  /** Path below the API base, as `APIClient.request` takes it. */
  path: string;
  body?: unknown;
}

export interface CrossGroupCase {
  name: string;
  /** Write through the route group that goes native. */
  write: CrossGroupRequest & { expectStatus: number };
  /** Read through a dependant that stays proxied to Node. */
  read: CrossGroupRequest;
  /** True once the dependant's answer shows the write. */
  observed: (status: number, data: unknown) => boolean;
  /** How long Node may take to react; default 5 s. */
  timeoutMs?: number;
  /** Delay between polls; default 100 ms. */
  intervalMs?: number;
}

const sleep = (ms: number) => new Promise<void>((done) => setTimeout(done, ms));

/** A scenario suite for one cross-group case; add it to a scenario's `load` in scenarios.ts. */
export function crossGroupSuite(c: CrossGroupCase): Suite {
  return async (runner: TestRunner, client: APIClient) => {
    await runner.test(`cross-group: ${c.name}`, async () => {
      for (const [name, value] of Object.entries({ timeoutMs: c.timeoutMs ?? 5000, intervalMs: c.intervalMs ?? 100 })) {
        if (!Number.isFinite(value) || value < 0 || value > 2 ** 31 - 1) {
          throw new Error(`${name} must be finite and between 0 and 2147483647 ms`);
        }
      }
      const written = await client.request(c.write.method, c.write.path, c.write.body);
      if (written.status !== c.write.expectStatus) {
        throw new Error(`write ${c.write.method} ${c.write.path}: expected ${c.write.expectStatus}, got ${written.status} ${JSON.stringify(written.data)}`);
      }
      const deadline = Date.now() + (c.timeoutMs ?? 5000);
      await unrecorded(async () => {
        for (;;) {
          const { status, data } = await client.request(c.read.method, c.read.path, c.read.body);
          if (c.observed(status, data) || Date.now() >= deadline) return;
          await sleep(c.intervalMs ?? 100);
        }
      });
      const final = await client.request(c.read.method, c.read.path, c.read.body);
      if (!c.observed(final.status, final.data)) {
        throw new Error(`read ${c.read.method} ${c.read.path} did not observe the write within ${c.timeoutMs ?? 5000} ms: ${final.status} ${JSON.stringify(final.data)}`);
      }
    });
  };
}
