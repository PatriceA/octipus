/**
 * Node side of tests/local_engine_parity.rs: runs the cases of <fixture>
 * through src/capabilities/local-engine (manifest, paths, engineEnv,
 * probeEngine, extractArchive, downloadVerified against the Rust test's fake
 * server) and prints one JSON object on the last stdout line.
 *
 *   local-engine-peer.ts <fixture.json>
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readdirSync, readFileSync, statSync, writeFileSync, mkdirSync } from 'node:fs';
import { join, relative } from 'node:path';

const fx = JSON.parse(readFileSync(process.argv[2], 'utf8'));
const attempt = async <T>(f: () => Promise<T> | T) => {
  try {
    return { ok: (await f()) ?? null };
  } catch (err) {
    return { error: (err as Error).message };
  }
};
const tree = (dir: string): string[] => {
  const out: string[] = [];
  const walk = (d: string) => {
    for (const name of readdirSync(d).sort()) {
      const p = join(d, name);
      if (statSync(p).isDirectory()) walk(p);
      else out.push(relative(dir, p).split('\\').join('/'));
    }
  };
  walk(dir);
  return out.sort();
};

process.env.OCTIPUS_MODELS_DIR = fx.modelsDir;
const manifest = await import('../../../../src/capabilities/local-engine/manifest');
const paths = await import('../../../../src/capabilities/local-engine/paths');
const proc = await import('../../../../src/capabilities/local-engine/engine-process');
const install = await import('../../../../src/capabilities/local-engine/install');
const download = await import('../../../../src/capabilities/local-engine/download');
const M = manifest.LOCAL_ENGINE_MANIFEST;

const out: Record<string, unknown> = {};
out.platformKey = fx.platforms.map(([p, a]: [string, string]) => manifest.platformKey(p as NodeJS.Platform, a as NodeJS.Architecture));
out.problems = fx.manifests.map((m: unknown) => manifest.manifestProblems((m ?? M) as typeof M));
out.modelUrl = M.models.map((m) => manifest.modelUrl(m));
out.rowName = M.models.map((m) => install.rowName(m));
out.engineDir = [paths.engineDir('linux-x64', 'b1', 'cpu'), paths.engineDir('win32-x64', 'b2', 'vulkan')];
out.modelFile = M.models.map((m) => paths.modelFilePath(m));
out.active = fx.active.map((raw: string | null) => {
  mkdirSync(paths.enginesRoot(), { recursive: true });
  if (raw === null) writeFileSync(join(paths.enginesRoot(), 'active.json'), '', { flag: 'w' });
  else writeFileSync(join(paths.enginesRoot(), 'active.json'), raw);
  return paths.activeEngine();
});
const savedEnv = process.env;
out.env = fx.envs.map((env: Record<string, string>) => {
  process.env = { ...env };
  const e = proc.engineEnv(fx.bin, { LLAMA_API_KEY: 'k' });
  return Object.entries(e).sort(([a], [b]) => (a < b ? -1 : 1));
});
process.env = savedEnv;
out.probe = [];
for (const bin of fx.probes) (out.probe as boolean[]).push(await install.probeEngine(bin));
out.extract = [];
for (const [archive, into] of fx.archives) {
  (out.extract as unknown[]).push(await attempt(async () => { await install.extractArchive(archive, into); return tree(into); }));
}
out.download = [];
for (const c of fx.downloads) {
  (out.download as unknown[]).push(await attempt(async () => {
    await download.downloadVerified(c.url, c.target, c.sha256, c.size ? { size: c.size } : {});
    return readFileSync(c.target, 'utf8');
  }));
}
console.log(JSON.stringify(out));
