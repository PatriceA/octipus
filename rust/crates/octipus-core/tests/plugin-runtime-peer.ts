/**
 * Node side of tests/plugin_runtime_parity.rs: parses each manifest with
 * src/plugins/packages/manifest.ts and prints one JSON array holding, per
 * manifest, its problems ([] when it is accepted).
 *
 *   plugin-runtime-peer.ts '<json manifests>'
 *
 * Deleted with src/ in phase 6.
 */
import { ManifestError, parseManifest } from '@/plugins/packages/manifest';

const manifests = JSON.parse(process.argv[2]) as unknown[];
console.log(JSON.stringify(manifests.map((m) => {
  try {
    parseManifest(m);
    return [];
  } catch (err) {
    if (err instanceof ManifestError) return err.problems;
    throw err;
  }
})));
