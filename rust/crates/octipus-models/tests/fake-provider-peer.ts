/**
 * Node side of tests/fake_provider.rs: runs the conformance fake provider
 * (conformance/src/fake-provider.ts) with the script in argv[2], prints its
 * URL, and when stdin closes prints `{ log, unmatched }` as JSON and exits.
 */
import { startFakeProvider, type ProviderScript } from '../../../../conformance/src/fake-provider.ts';

const fake = await startFakeProvider(JSON.parse(process.argv[2]) as ProviderScript);
console.log(fake.url);
process.stdin.resume();
process.stdin.on('end', () => {
  console.log(JSON.stringify({ log: fake.log, unmatched: fake.unmatched }));
  void fake.close().then(() => process.stdout.write('', () => process.exit(0)));
});
