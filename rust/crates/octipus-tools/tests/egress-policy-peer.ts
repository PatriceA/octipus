/**
 * Node side of tests/egress_policy_parity.rs.
 *
 *   egress-policy-peer.ts eval '<json corpus>'
 *     Corpus `{ cases, hosts, addresses }`: each case `{ policy, subject,
 *     target, resolved? }` is judged by `evaluateEgress` (the policy parsed
 *     by `egressPolicySchema`, as configuration holds it); `hosts` through
 *     `canonicalHost`, `addresses` through `canonicalAddress`. Prints
 *     `{ decisions, hosts, addresses }`.
 *
 *   egress-policy-peer.ts audit '<json refusals>'
 *     Each `{ policy, subject, url, resolved? }` runs `enforceGitRemotes`
 *     (DNS stubbed: `resolved`, or a lookup failure) against the database in
 *     DATABASE_URL, then waits for the audit rows the refusals write. Prints
 *     the error messages.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { getConfig } from '@/config';
import { closeDb, initializeDb, queryRaw } from '@/db/postgres';
import { canonicalAddress, evaluateEgress } from '@/security/egress-policy';
import { enforceGitRemotes } from '@/security/git-egress';
import { canonicalHost, egressPolicySchema } from '@/shared/egress-policy';

const [mode, input] = process.argv.slice(2);

if (mode === 'eval') {
  const corpus = JSON.parse(input) as { cases: Array<{ policy: unknown; subject: never; target: never; resolved?: string[] }>; hosts: string[]; addresses: string[] };
  console.log(JSON.stringify({
    decisions: corpus.cases.map((c) => evaluateEgress(egressPolicySchema.parse(c.policy), c.subject, c.target, c.resolved)),
    hosts: corpus.hosts.map((h) => canonicalHost(h)),
    addresses: corpus.addresses.map((a) => canonicalAddress(a)),
  }));
  // Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
  await new Promise<void>((done) => process.stdout.write('', () => done()));
  process.exit(0);
}

await initializeDb();
const security = getConfig().security as { egressPolicy: unknown };
const messages: string[] = [];
for (const r of JSON.parse(input) as Array<{ policy: unknown; subject: never; url: string; resolved?: string[] }>) {
  security.egressPolicy = egressPolicySchema.parse(r.policy);
  try {
    await enforceGitRemotes([r.url], r.subject, async () => {
      if (r.resolved) return r.resolved;
      throw new Error('ENOTFOUND');
    });
    messages.push('allowed');
  } catch (err) {
    messages.push((err as Error).message);
  }
}
const want = messages.filter((m) => m !== 'allowed').length;
for (let i = 0; i < 100; i++) {
  const { rows } = await queryRaw("SELECT count(*)::int AS n FROM audit_log WHERE resource_type = 'egress'");
  if (rows[0]?.n >= want) break;
  await new Promise((resolve) => setTimeout(resolve, 50));
}
console.log(JSON.stringify(messages));
await closeDb();
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
