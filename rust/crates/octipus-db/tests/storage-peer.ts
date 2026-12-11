/**
 * Node side of tests/storage_interop.rs: Node's PostgresStorageProvider
 * (src/db/storage/postgres-provider.ts) driven by a JSON op list.
 *
 *   storage-peer.ts '<json ops>'           runs the ops, prints one JSON array of results
 *   storage-peer.ts subscribe <channel> <n> prints `ready`, then n received messages as JSON lines
 *
 * Deleted with src/ in phase 6 (the interop it checks ends there).
 */
import { initializeDb, closeDb } from '@/db/postgres';
import { PostgresStorageProvider } from '@/db/storage/postgres-provider';

type Op =
  | ['get' | 'take' | 'ttl', string]
  | ['set', string, string, number]
  | ['incr', string, string, number]
  | ['push', string, unknown, number, number | null]
  | ['pop', string, number | null]
  | ['publish', string, unknown];

await initializeDb();
const provider = new PostgresStorageProvider();
try {
  if (process.argv[2] === 'subscribe') {
    const [, , , channel, count] = process.argv;
    let left = Number(count);
    const done = new Promise<void>((resolve) => {
      void provider.createPubSub().subscribe(channel, (m) => {
        console.log(JSON.stringify(m));
        if (--left === 0) resolve();
      }).then(() => console.log('ready'));
    });
    await done;
  } else {
    const out: unknown[] = [];
    for (const op of JSON.parse(process.argv[2]) as Op[]) {
      switch (op[0]) {
        case 'get': out.push(await provider.getRaw(op[1])); break;
        case 'take': out.push(await provider.takeRaw(op[1])); break;
        case 'ttl': out.push(await provider.createCache('').ttl(op[1])); break;
        case 'set': out.push(await provider.setRaw(op[1], op[2], op[3]) ?? null); break;
        case 'incr': out.push(await provider.createCache(op[1]).increment(op[2], op[3])); break;
        case 'push': out.push(await provider.createQueue(op[1]).push(op[2], op[3], op[4] ?? undefined) ?? null); break;
        case 'pop': out.push(await provider.createQueue(op[1]).pop(op[2] ?? undefined)); break;
        case 'publish': out.push(await provider.createPubSub().publish(op[1], op[2]) ?? null); break;
      }
    }
    console.log(JSON.stringify(out));
  }
} finally {
  await provider.close();
  await closeDb();
}
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
