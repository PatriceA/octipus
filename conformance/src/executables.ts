/**
 * The executables a backend under test can find by name: a fixed set, the same on every run.
 *
 * `GET /settings/cli-tools` lists every executable in every PATH directory (`discoverCliRuntimes`), and both
 * backends build their PATH from a login shell (`$SHELL -lc`, src/core/cli-executable.ts). With `/usr/bin` on
 * PATH and `/etc/profile` adding more directories, the recording listed ~3400 host programs and changed whenever
 * a package was installed. Here the backend PATH holds only:
 *
 * - `<work>/bin`: one wrapper script per name in HOST_TOOLS that the host has (plus `node`, always). A wrapper,
 *   not a symlink, so `resolvedPath` is `<work>/bin/<name>` and does not move with package upgrades.
 * - `<work>/cli-fixture`: fixed discovery boundary cases (refused entries, links, ordering, a name shadowed by
 *   `<work>/bin`), so Node and Rust are compared on the edges, not only on the happy path.
 * - PATH entries discovery must skip: a relative one and an absolute directory that does not exist.
 *
 * `SHELL` points at `<work>/login-shell`, which reports the PATH it was given: a real login shell would read
 * `/etc/profile` and append the host directories again.
 */
import { accessSync, chmodSync, constants, mkdirSync, statSync, symlinkSync, writeFileSync } from 'node:fs';
import { delimiter, isAbsolute, join } from 'node:path';

/**
 * Commands the Node and Rust stacks run by name: an exec probe of a full Rust-target recording (every PATH
 * program wrapped to log its name, 9 Dec 2026) plus the names src/ spawns on paths the scenarios may reach and
 * the start scripts use. A name missing here fails as "command not found" in the backend, not silently.
 */
export const HOST_TOOLS = [
  'bash', 'cat', 'cp', 'docker', 'echo', 'env', 'ffmpeg', 'find', 'gh', 'git', 'grep', 'kill', 'ls', 'mkdir', 'mkfifo',
  'openssl', 'pdftoppm', 'pdftotext', 'printenv', 'printf', 'pwd', 'python3', 'rg', 'rm', 'seq', 'sh', 'sleep', 'tar',
  'test', 'touch', 'tr', 'true', 'xargs',
] as const;

/**
 * Where wrapped tools are looked up: the system directories the backend PATH held before. Not the harness's
 * PATH, which may start with wrappers that need its own environment (rust/scripts/gate-run.sh's docker shim
 * reads OCTIPUS_GATE_*; the backend gets none of that, so `docker info` failed and Docker read as missing).
 */
export const SYSTEM_PATH = '/usr/local/bin:/usr/bin:/bin';

const NAME = /^[a-zA-Z0-9][a-zA-Z0-9._+-]*$/;
const RELATIVE_ENTRY = 'conformance-relative';

/** First executable file called `name` on `searchPath`, as process lookup would pick it; undefined if none. */
export function findExecutable(name: string, searchPath: string): string | undefined {
  if (!NAME.test(name)) throw new Error(`not a plain command name: ${JSON.stringify(name)}`);
  for (const dir of searchPath.split(delimiter).filter(isAbsolute)) {
    const file = join(dir, name);
    try {
      if (statSync(file).isFile()) {
        accessSync(file, constants.X_OK);
        return file;
      }
    } catch {
      // Not here; the next directory may have it.
    }
  }
  return undefined;
}

/** `#!/bin/sh` script running `target` with the caller's arguments. */
export function wrapperScript(target: string): string {
  if (!isAbsolute(target) || /[\x00-\x1f]/.test(target)) throw new Error(`wrapper target must be an absolute path: ${JSON.stringify(target)}`);
  return `#!/bin/sh\nexec '${target.replaceAll("'", `'\\''`)}' "$@"\n`;
}

function script(file: string, body: string, mode = 0o755): void {
  writeFileSync(file, body);
  chmodSync(file, mode);
}

/** Valid names discovery lists from `<work>/cli-fixture`, in fixture order (the response sorts them). */
export const FIXTURE_TOOLS = ['Conformance-Upper', 'conformance+plus', 'conformance-1', 'conformance-10', 'conformance-2', 'conformance-link', 'conformance-tool', 'conformance.dot', 'conformance_under'];

function writeFixture(dir: string): void {
  mkdirSync(dir, { recursive: true });
  for (const name of FIXTURE_TOOLS.filter((n) => n !== 'conformance-link')) script(join(dir, name), '#!/bin/sh\nexit 0\n');
  symlinkSync('conformance-tool', join(dir, 'conformance-link')); // listed with resolvedPath …/conformance-tool
  // Refused: shadowed by <work>/bin/node, not executable, a directory, links to nothing / a directory / itself,
  // names inspectCliRuntime rejects.
  script(join(dir, 'node'), '#!/bin/sh\nexit 0\n');
  script(join(dir, 'conformance-noexec'), '#!/bin/sh\nexit 0\n', 0o644);
  mkdirSync(join(dir, 'conformance-dir'), { mode: 0o755 });
  symlinkSync('conformance-missing', join(dir, 'conformance-dangling'));
  symlinkSync('conformance-dir', join(dir, 'conformance-dirlink'));
  symlinkSync('conformance-loop', join(dir, 'conformance-loop'));
  for (const name of ['.conformance-hidden', '-conformance-dash', 'conformance bad', 'conformance-é']) script(join(dir, name), '#!/bin/sh\nexit 0\n');
}

/**
 * Fill `<work>/bin`, `<work>/cli-fixture` and `<work>/login-shell`; return the backend's `PATH` and `SHELL`.
 * `hostPath` is where the wrapped tools are looked up (SYSTEM_PATH).
 */
export function pinExecutables(work: string, hostPath: string, nodePath: string): { PATH: string; SHELL: string } {
  const bin = join(work, 'bin');
  const fixture = join(work, 'cli-fixture');
  mkdirSync(bin, { recursive: true });
  script(join(bin, 'node'), wrapperScript(nodePath));
  for (const name of HOST_TOOLS) {
    const found = findExecutable(name, hostPath);
    if (found) script(join(bin, name), wrapperScript(found));
  }
  writeFixture(fixture);
  const shell = join(work, 'login-shell');
  // Called as `$SHELL -lc '<print PATH>'`; answers with the PATH it inherited, so the login PATH is this one.
  script(shell, `#!/bin/sh\nprintf '\\nOCTIPUS_LOGIN_PATH=%s\\n' "$PATH"\n`);
  // fixture twice: discovery dedups directories. No empty entry: that would make the cwd searchable.
  const PATH = [bin, fixture, RELATIVE_ENTRY, join(work, 'missing'), fixture].join(delimiter);
  return { PATH, SHELL: shell };
}
