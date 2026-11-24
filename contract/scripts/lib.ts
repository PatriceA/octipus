/**
 * Shared helpers for the contract capture scripts.
 *
 * Every artifact is written through `writeStable`: keys sorted recursively,
 * two-space indent, trailing newline. Arrays keep their order, so callers sort
 * anything whose order is not itself part of the contract.
 */
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

export const CONTRACT_DIR = join(dirname(fileURLToPath(import.meta.url)), '..');
export const REPO_ROOT = join(CONTRACT_DIR, '..');

/**
 * Fixed values for the configuration the backend refuses to boot without.
 * Test-only: these secrets protect nothing and are part of the fixtures.
 */
export const CONTRACT_ENV: Record<string, string> = {
  MASTER_KEY: 'contract-master-key-0123456789abcdef',
  JWT_SECRET: 'contract-jwt-secret-0123456789abcdef',
  SESSION_SECRET: 'contract-session-secret-0123456789abcdef',
  LOG_LEVEL: 'fatal',
  NODE_ENV: 'test',
  TZ: 'UTC',
};

/** Ambient variables the capture keeps: process plumbing only, no backend config. */
const AMBIENT_KEEP = new Set(['PATH', 'HOME', 'TMPDIR', 'TMP', 'TEMP', 'DOCKER_HOST', 'DOCKER_CONFIG', 'DOCKER_CONTEXT', 'XDG_RUNTIME_DIR']);

/**
 * Make `process.env` exactly the plumbing allowlist plus CONTRACT_ENV. The
 * backend reads hundreds of variables (config, modules, gateway limits), so
 * an ambient one must not change or break the generated contract.
 */
export function applyContractEnv(): void {
  for (const key of Object.keys(process.env)) if (!AMBIENT_KEEP.has(key)) delete process.env[key];
  Object.assign(process.env, CONTRACT_ENV);
}

export function sortKeys(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sortKeys);
  if (value && typeof value === 'object') {
    // JSON object keys may include __proto__; retain it as data, not a setter.
    const out: Record<string, unknown> = Object.create(null);
    for (const key of Object.keys(value).sort()) {
      const v = (value as Record<string, unknown>)[key];
      if (v !== undefined) out[key] = sortKeys(v);
    }
    return out;
  }
  return value;
}

export function stableJson(value: unknown): string {
  return `${JSON.stringify(sortKeys(value), null, 2)}\n`;
}

/** Write `value` as stable JSON at a path relative to `contract/`. */
export function writeStable(relPath: string, value: unknown): void {
  writeText(relPath, stableJson(value));
}

export function writeText(relPath: string, text: string): void {
  const file = join(CONTRACT_DIR, relPath);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, text);
}

/** Print one machine-readable summary line the orchestrator collects. */
export function report(step: string, counts: Record<string, number | string>): void {
  console.log(`CONTRACT ${JSON.stringify({ step, counts })}`);
}
