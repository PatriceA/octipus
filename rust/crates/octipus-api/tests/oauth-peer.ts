/**
 * Node side of tests/oauth_parity.rs: runs `getOAuthManager().getValidToken`
 * for each case in argv[2] against DATABASE_URL, with the providers' token
 * endpoints rewritten to the test's fake (FAKE_TOKEN_ROOT), and prints one
 * JSON array of answers: `{ token }` (null when Node answers null or
 * undefined) or `{ error }`.
 *
 *   oauth-peer.ts '<json cases>'      case: { user, provider, account? }
 *
 * Deleted with src/ in phase 6.
 */
import { closeDb, initializeDb } from '@/db/postgres';
import { closeStorage, initializeStorage } from '@/db/storage';
import { getOAuthManager } from '@/security/oauth';
import { initializeVault } from '@/security/vault';

type Case = { user: string; provider: string; account?: string };

const fake = process.env.FAKE_TOKEN_ROOT ?? '';
const real = globalThis.fetch;
const routes: Array<[string, string]> = [
  ['https://oauth2.googleapis.com', `${fake}/google`],
  ['https://login.microsoftonline.com', `${fake}/microsoft`],
];
globalThis.fetch = ((input: string | URL | Request, init?: RequestInit) => {
  const url = String(input instanceof Request ? input.url : input);
  const hit = routes.find(([from]) => url.startsWith(from));
  if (!hit) return Promise.reject(new Error(`unexpected request in the OAuth peer: ${url}`));
  return real(hit[1] + url.slice(hit[0].length), init);
}) as typeof fetch;

await initializeDb();
initializeStorage({ mode: 'external' });
await initializeVault();

const answers: unknown[] = [];
try {
  for (const c of JSON.parse(process.argv[2]) as Case[]) {
    try {
      answers.push({ token: (await getOAuthManager().getValidToken(c.user, c.provider, c.account)) ?? null });
    } catch (err) {
      answers.push({ error: err instanceof Error ? err.message : String(err) });
    }
  }
} finally {
  await closeStorage();
  await closeDb();
}
console.log(JSON.stringify(answers));
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
