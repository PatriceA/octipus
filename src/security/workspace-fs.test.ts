/**
 * WorkspaceFS — path resolution + cross-tenant isolation.
 *
 * These tests exercise the safety properties of the resolver:
 *   - traversal (`..`) escapes are rejected
 *   - absolute paths outside the root are rejected
 *   - symlink escapes are rejected
 *   - alice's and bob's resolved paths live in disjoint trees
 *
 * The fixture seeds two principals and an ephemeral data root in
 * `tmpdir`. No DB, no Docker.
 */
import { afterAll, beforeAll, describe, expect, test } from 'vitest';
import { existsSync, mkdtempSync, mkdirSync, readdirSync, readFileSync, realpathSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import pathMod, { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { ANONYMOUS_PRINCIPAL, principalFromUser } from './principal';
import type { AgentContext } from '@/core/types';
import { isInside, moveWorkspaceFiles, noteSharedWorkspace, noteWorkspaceRows, removeWorkspaceFiles, WorkspaceFS, WorkspaceFsError } from './workspace-fs';

let dataRoot: string;
let aliceFs: WorkspaceFS;
let bobFs: WorkspaceFS;

const ALICE = 'aaaaaaaa-0000-4000-8000-00000000a11c';
const BOB = 'bbbbbbbb-0000-4000-8000-0000000000b0';
const aliceP = principalFromUser({ id: ALICE, username: 'alice', isAdmin: false });
const bobP = principalFromUser({ id: BOB, username: 'bob', isAdmin: false });
const ALICE_DEFAULT_WS = '11111111-0000-4000-8000-000000000001';
const ALICE_OTHER_WS = '11111111-0000-4000-8000-000000000002';

function agentCtx(userId: string, workspaceId: string | null = null): AgentContext {
  const now = new Date();
  return { space: null, trigger: 'user', funding: 'own', 
    id: 'agent-1', sessionId: 'session-1', userId, workspaceId, topic: 'general', model: '', role: 'general',
    status: 'running', createdAt: now, updatedAt: now, metadata: {},
  };
}

beforeAll(async () => {
  dataRoot = mkdtempSync(join(tmpdir(), 'octipus-wfs-'));

  aliceFs = WorkspaceFS.forPrincipal(aliceP, { dataRoot });
  bobFs = WorkspaceFS.forPrincipal(bobP, { dataRoot });
  await aliceFs.ensureRoot();
  await bobFs.ensureRoot();
});

afterAll(() => { /* dataRoot is in tmpdir; OS reaps */ });

describe('WorkspaceFS construction', () => {
  test('throws for anonymous principal', () => {
    expect(() => WorkspaceFS.forPrincipal(ANONYMOUS_PRINCIPAL, { dataRoot }))
      .toThrow(WorkspaceFsError);
  });

  test('roots are deterministic and disjoint per user', () => {
    expect(aliceFs.root).not.toBe(bobFs.root);
    expect(aliceFs.root).toContain(ALICE);
    expect(bobFs.root).toContain(BOB);
  });

  test("a workspace's segment is its stored files_dir, whichever is the default", () => {
    noteWorkspaceRows([
      { id: ALICE_DEFAULT_WS, userId: ALICE, filesDir: 'default' },
      { id: ALICE_OTHER_WS, userId: ALICE, filesDir: ALICE_OTHER_WS },
    ]);
    const other = WorkspaceFS.forPrincipal({ ...aliceP, workspaceId: ALICE_OTHER_WS }, { dataRoot });
    expect(other.root).toBe(join(dataRoot, 'users', ALICE, 'workspaces', ALICE_OTHER_WS, 'files'));
    const def = WorkspaceFS.forPrincipal({ ...aliceP, workspaceId: ALICE_DEFAULT_WS }, { dataRoot });
    expect(def.root).toBe(aliceFs.root);
    expect(aliceFs.root).toBe(join(dataRoot, 'users', ALICE, 'workspaces', 'default', 'files'));
  });

  test("an unknown workspace, or another user's, throws instead of guessing", () => {
    expect(() => WorkspaceFS.forPrincipal({ ...aliceP, workspaceId: '99999999-0000-4000-8000-000000000000' }, { dataRoot }))
      .toThrow(WorkspaceFsError);
    expect(() => WorkspaceFS.forPrincipal({ ...bobP, workspaceId: ALICE_OTHER_WS }, { dataRoot }))
      .toThrow(WorkspaceFsError);
  });
});

describe('WorkspaceFS.resolve — relative paths', () => {
  test('relative path lands inside the root', () => {
    const out = aliceFs.resolve('foo/bar.txt');
    expect(out.startsWith(aliceFs.root)).toBe(true);
  });

  test('empty / "." resolves to the root itself', () => {
    expect(aliceFs.resolve('')).toBe(aliceFs.root);
    expect(aliceFs.resolve('.')).toBe(aliceFs.root);
  });

  test('nested ".." inside the workspace is OK as long as the result stays under root', () => {
    // foo/../bar normalizes to bar
    const out = aliceFs.resolve('foo/../bar');
    expect(out).toBe(join(aliceFs.root, 'bar'));
  });
});

describe('WorkspaceFS.resolve — escape attempts', () => {
  test('parent traversal is rejected', () => {
    expect(() => aliceFs.resolve('../../../etc/passwd')).toThrow(WorkspaceFsError);
  });

  test('absolute paths outside the root are rejected', () => {
    expect(() => aliceFs.resolve('/etc/passwd')).toThrow(WorkspaceFsError);
    expect(() => aliceFs.resolve('/tmp/random')).toThrow(WorkspaceFsError);
  });

  test('absolute path inside the root is allowed', () => {
    const inside = join(aliceFs.root, 'inside.txt');
    expect(aliceFs.resolve(inside)).toBe(inside);
  });

  test('null byte is rejected', () => {
    expect(() => aliceFs.resolve('foo\0.txt')).toThrow(WorkspaceFsError);
  });

  test('non-string input is rejected', () => {
    // @ts-expect-error — runtime guard
    expect(() => aliceFs.resolve(null)).toThrow(WorkspaceFsError);
    // @ts-expect-error — runtime guard
    expect(() => aliceFs.resolve(undefined)).toThrow(WorkspaceFsError);
  });
});

describe('WorkspaceFS.resolve — symlink escape', () => {
  test('symlink pointing outside the root is rejected', () => {
    // Pick an out-of-root anchor that actually exists on the host so the
    // symlink resolves on every platform. The previous version hard-coded
    // `/etc`, which doesn't exist on Windows — the symlink got created
    // anyway (Node defaults to a file-typed link) but failed to follow on
    // resolve, so the test passed through without exercising the escape
    // path it was meant to check. tmpdir() is always present and is
    // guaranteed to live outside aliceFs.root.
    const outsideTarget = tmpdir();
    const linkPath = join(aliceFs.root, 'escape');
    try {
      symlinkSync(outsideTarget, linkPath, 'dir');
    } catch (err) {
      // Some sandboxes (and Windows without Developer Mode + admin) disallow
      // symlink creation; skip in that case.
      const code = (err as NodeJS.ErrnoException).code;
      if (code === 'EPERM' || code === 'EACCES') return;
      throw err;
    }

    expect(() => aliceFs.resolve('escape/anything')).toThrow(WorkspaceFsError);
  });

  test('dangling symlink whose target is outside the root is rejected', () => {
    const outsideTarget = join(mkdtempSync(join(tmpdir(), 'wsfs-dangling-')), 'missing', 'evil.txt');
    const linkPath = join(aliceFs.root, 'dangling');
    try { symlinkSync(outsideTarget, linkPath, 'file'); }
    catch { return; } // symlink creation not permitted on this host
    expect(() => aliceFs.resolve('dangling')).toThrow(/outside workspace via symlink/);
    expect(() => aliceFs.resolve('dangling/sub.txt')).toThrow(/outside workspace via symlink/);
  });

  test('dangling symlink whose target is inside the root is allowed and names the link', () => {
    const linkPath = join(aliceFs.root, 'dangling-inside');
    try { symlinkSync(join(aliceFs.root, 'not-yet.txt'), linkPath, 'file'); }
    catch { return; }
    expect(aliceFs.resolve('dangling-inside')).toBe(join(realpathSync(aliceFs.root), 'dangling-inside'));
  });

  test('deep missing path under a symlink pointing outside the root is rejected', () => {
    const outsideTarget = mkdtempSync(join(tmpdir(), 'wsfs-deep-'));
    const linkPath = join(aliceFs.root, 'deep-out');
    try { symlinkSync(outsideTarget, linkPath, 'dir'); }
    catch { return; }
    for (const depth of [1, 31, 32, 33, 64]) {
      expect(() => aliceFs.resolve(`deep-out/${'d/'.repeat(depth)}f.txt`)).toThrow(/outside workspace via symlink/);
    }
  });

  test('dangling link whose target text climbs through another symlink is rejected', () => {
    const outside = mkdtempSync(join(tmpdir(), 'wsfs-dotdot-'));
    mkdirSync(join(outside, 'deep'));
    try {
      symlinkSync(join(outside, 'deep'), join(aliceFs.root, 'inner'), 'dir');
      symlinkSync('inner/../pwned.txt', join(aliceFs.root, 'dotdot-link'), 'file');
      symlinkSync('loop-b', join(aliceFs.root, 'loop-a'), 'file');
      symlinkSync('loop-a', join(aliceFs.root, 'loop-b'), 'file');
    } catch { return; }
    expect(() => aliceFs.resolve('dotdot-link')).toThrow(/outside workspace via symlink/);
    expect(() => aliceFs.resolve('loop-a')).toThrow(/outside workspace via symlink/);
  });

  test('a backslash in a POSIX link name is a literal character, not a separator', () => {
    if (process.platform === 'win32') return;
    const outside = mkdtempSync(join(tmpdir(), 'wsfs-bslash-'));
    try {
      symlinkSync(outside, join(aliceFs.root, 'a\\b'), 'dir');
      symlinkSync('a\\b/new-file', join(aliceFs.root, 'bslash-entry'), 'file');
    } catch { return; }
    expect(() => aliceFs.resolve('bslash-entry')).toThrow(/outside workspace via symlink/);
  });

  test('symlink within the workspace is allowed', () => {
    mkdirSync(join(aliceFs.root, 'real'), { recursive: true });
    writeFileSync(join(aliceFs.root, 'real', 'data.txt'), 'hi');
    const linkPath = join(aliceFs.root, 'lnk');
    try { symlinkSync(join(aliceFs.root, 'real'), linkPath, 'dir'); }
    catch (err) {
      const code = (err as NodeJS.ErrnoException).code;
      if (code === 'EPERM' || code === 'EACCES') return;
      throw err;
    }

    const out = aliceFs.resolve('lnk/data.txt');
    // Compare via `join` so the assertion works on both Windows
    // (`real\data.txt`) and POSIX (`real/data.txt`).
    expect(out).toContain(join('real', 'data.txt'));
  });
});

describe('WorkspaceFS — cross-tenant disjoint paths', () => {
  test('alice and bob resolve "foo" to different absolute paths', () => {
    expect(aliceFs.resolve('foo')).not.toBe(bobFs.resolve('foo'));
  });

  test('alice cannot reach into bob’s root by traversal', () => {
    // bobFs.root is something like .../users/<bob>/workspaces/default/files
    // The relative path from alice.root to bob.root is many `..` ups.
    const traversal = `../../../../${BOB}/workspaces/default/files/secret`;
    expect(() => aliceFs.resolve(traversal)).toThrow(WorkspaceFsError);
  });
});

describe('WorkspaceFS.resolveOptional', () => {
  test('returns null on traversal instead of throwing', () => {
    expect(aliceFs.resolveOptional('../../etc/passwd')).toBeNull();
  });

  test('returns the resolved path on success', () => {
    const out = aliceFs.resolveOptional('hello.txt');
    expect(out).toBe(join(aliceFs.root, 'hello.txt'));
  });
});

describe('WorkspaceFS.extraAllowedPrefixes', () => {
  test('paths under an extra-allowed prefix are accepted', () => {
    const tmp = mkdtempSync(join(tmpdir(), 'octipus-extra-'));
    const fs = WorkspaceFS.forPrincipal(aliceP, {
      dataRoot,
      extraAllowedPrefixes: [tmp],
    });
    const inside = join(tmp, 'transient.txt');
    expect(fs.resolve(inside)).toBe(inside);
  });

  test('paths outside the extra-allowed prefix still fail', () => {
    const tmp = mkdtempSync(join(tmpdir(), 'octipus-extra-2-'));
    const fs = WorkspaceFS.forPrincipal(aliceP, {
      dataRoot,
      extraAllowedPrefixes: [tmp],
    });
    expect(() => fs.resolve('/etc/passwd')).toThrow(WorkspaceFsError);
  });

  test('legacy "/tmp/assistant-" string-prefix is accepted (filesystem-tool back-compat)', () => {
    // The pre-Phase-1b validatePath did `realPath.startsWith('/tmp/assistant-')`
    // — a literal string prefix, not a directory match. Operators rely on
    // this for transient session artifacts whose path encodes the session
    // id directly (`/tmp/assistant-abc123/...`). WorkspaceFS preserves that
    // semantics via the dual match in `isInExtraAllowed`.
    const fs = WorkspaceFS.withRoot(dataRoot, {
      extraAllowedPrefixes: ['/tmp/assistant-'],
    });
    expect(fs.resolveOptional('/tmp/assistant-foo/transient')).not.toBeNull();
    // …but a plain `/tmp/foo` is still rejected.
    expect(fs.resolveOptional('/tmp/foo')).toBeNull();
  });
});

describe('WorkspaceFS.withRoot — flat single-user mode', () => {
  test('flat root accepts relative + absolute paths under it', () => {
    const fs = WorkspaceFS.withRoot(dataRoot);
    expect(fs.resolve('a/b.txt')).toBe(join(dataRoot, 'a/b.txt'));
    expect(fs.resolve(join(dataRoot, 'inside.txt'))).toBe(join(dataRoot, 'inside.txt'));
  });

  test('flat root rejects escapes', () => {
    const fs = WorkspaceFS.withRoot(dataRoot);
    expect(() => fs.resolve('../../etc/passwd')).toThrow(WorkspaceFsError);
    expect(() => fs.resolve('/etc/passwd')).toThrow(WorkspaceFsError);
  });
});

describe('WorkspaceFS.forAgent — user workspaces and system jobs', () => {
  test('a user path never gets the flat root: anything but a user id throws', () => {
    for (const userId of ['system', 'local', '', 'admin', 'alice-uuid']) {
      expect(() => WorkspaceFS.forAgent(agentCtx(userId), { dataRoot })).toThrow(WorkspaceFsError);
    }
  });

  test('a system job gets exactly the root it names, and must name one', () => {
    expect(WorkspaceFS.forAgent({ system: true, root: dataRoot }).root).toBe(dataRoot);
    expect(() => WorkspaceFS.forAgent({ system: true, root: '' })).toThrow(WorkspaceFsError);
  });

  test("an agent without a workspace gets the user's default root", () => {
    expect(WorkspaceFS.forAgent(agentCtx(ALICE), { dataRoot }).root)
      .toBe(join(dataRoot, 'users', ALICE, 'workspaces', 'default', 'files'));
  });

  test("an agent in a non-default workspace gets that workspace's root", () => {
    noteWorkspaceRows([{ id: ALICE_OTHER_WS, userId: ALICE, filesDir: ALICE_OTHER_WS }]);
    expect(WorkspaceFS.forAgent(agentCtx(ALICE, ALICE_OTHER_WS), { dataRoot }).root)
      .toBe(join(dataRoot, 'users', ALICE, 'workspaces', ALICE_OTHER_WS, 'files'));
  });
});

describe('moveWorkspaceFiles / removeWorkspaceFiles — transfer and delete', () => {
  test("a transfer renames the owner's directory into the recipient's tree", () => {
    const root = mkdtempSync(join(tmpdir(), 'octipus-wfs-move-'));
    const from = join(root, 'users', ALICE, 'workspaces', 'default');
    mkdirSync(join(from, 'files'), { recursive: true });
    writeFileSync(join(from, 'files', 'a.txt'), 'alice');

    moveWorkspaceFiles({ userId: ALICE, filesDir: 'default' }, { userId: BOB, filesDir: ALICE_DEFAULT_WS }, root);

    expect(readFileSync(join(root, 'users', BOB, 'workspaces', ALICE_DEFAULT_WS, 'files', 'a.txt'), 'utf8')).toBe('alice');
    expect(existsSync(from)).toBe(false);
  });

  test('a missing source moves nothing; an existing target is refused', () => {
    const root = mkdtempSync(join(tmpdir(), 'octipus-wfs-move-'));
    expect(() => moveWorkspaceFiles({ userId: ALICE, filesDir: ALICE_OTHER_WS }, { userId: BOB, filesDir: ALICE_OTHER_WS }, root)).not.toThrow();
    mkdirSync(join(root, 'users', ALICE, 'workspaces', ALICE_OTHER_WS, 'files'), { recursive: true });
    mkdirSync(join(root, 'users', BOB, 'workspaces', ALICE_OTHER_WS), { recursive: true });
    expect(() => moveWorkspaceFiles({ userId: ALICE, filesDir: ALICE_OTHER_WS }, { userId: BOB, filesDir: ALICE_OTHER_WS }, root))
      .toThrow(/already exists/);
    expect(existsSync(join(root, 'users', ALICE, 'workspaces', ALICE_OTHER_WS, 'files'))).toBe(true);
  });

  test('a directory name or user id that could leave the tree is refused', () => {
    const root = mkdtempSync(join(tmpdir(), 'octipus-wfs-move-'));
    expect(() => removeWorkspaceFiles(ALICE, '..', root)).toThrow(WorkspaceFsError);
    expect(() => removeWorkspaceFiles(ALICE, 'a/b', root)).toThrow(WorkspaceFsError);
    expect(() => removeWorkspaceFiles('../x', 'default', root)).toThrow(WorkspaceFsError);
  });

  test('delete removes the directory', () => {
    const root = mkdtempSync(join(tmpdir(), 'octipus-wfs-rm-'));
    const dir = join(root, 'users', ALICE, 'workspaces', ALICE_OTHER_WS);
    mkdirSync(join(dir, 'files'), { recursive: true });
    writeFileSync(join(dir, 'files', 'a.txt'), 'x');
    removeWorkspaceFiles(ALICE, ALICE_OTHER_WS, root);
    expect(existsSync(dir)).toBe(false);
  });
});

const PERSONAL = { space: null } as const;

describe('WorkspaceFS.forSession — read-back root matches the agent cwd (P1.8)', () => {
  test("a session in a non-default workspace reads back that workspace's root", () => {
    noteWorkspaceRows([{ id: ALICE_OTHER_WS, userId: ALICE, filesDir: ALICE_OTHER_WS }]);
    const fs = WorkspaceFS.forSession({ userId: ALICE, workspaceId: ALICE_OTHER_WS, context: {} }, PERSONAL, { dataRoot });
    expect(fs.root).toBe(join(dataRoot, 'users', ALICE, 'workspaces', ALICE_OTHER_WS, 'files'));
  });

  test('dev-mode session with projectPath roots at the project dir', () => {
    const fs = WorkspaceFS.forSession({
      userId: ALICE,
      context: { devMode: true, projectPath: dataRoot },
    }, PERSONAL);
    expect(fs.root).toBe(dataRoot);
  });

  test('devMode without projectPath falls back to the user workspace', () => {
    const fs = WorkspaceFS.forSession(
      { userId: ALICE, context: { devMode: true } },
      PERSONAL,
      { dataRoot },
    );
    expect(fs.root)
      .toBe(join(dataRoot, 'users', ALICE, 'workspaces', 'default', 'files'));
  });

  test('projectPath without devMode is ignored (mirrors cli-agent-worker)', () => {
    const fs = WorkspaceFS.forSession(
      { userId: ALICE, context: { projectPath: '/somewhere/else' } },
      PERSONAL,
      { dataRoot },
    );
    expect(fs.root)
      .toBe(join(dataRoot, 'users', ALICE, 'workspaces', 'default', 'files'));
  });

  test('non-dev session gets the per-user nested root', () => {
    const fs = WorkspaceFS.forSession(
      { userId: ALICE, context: {} },
      PERSONAL,
      { dataRoot },
    );
    expect(fs.root)
      .toBe(join(dataRoot, 'users', ALICE, 'workspaces', 'default', 'files'));
  });
});

describe('WorkspaceFS.forSession — a space session needs the requester\'s access', () => {
  const SPACE = '33333333-0000-4000-8000-000000000003';
  const OTHER_SPACE = '33333333-0000-4000-8000-000000000004';
  const spaceSession = { userId: ALICE, workspaceId: SPACE, context: { devMode: true, projectPath: '/elsewhere' } };
  beforeAll(() => { noteSharedWorkspace(SPACE); noteSharedWorkspace(OTHER_SPACE); });

  test('opened without space access, a space session throws', () => {
    expect(() => WorkspaceFS.forSession(spaceSession, { space: null }, { dataRoot })).toThrow(WorkspaceFsError);
  });

  test('access for another workspace is refused, personal sessions included', () => {
    const editor = { space: { workspaceId: OTHER_SPACE, role: 'editor' as const, scope: null } };
    expect(() => WorkspaceFS.forSession(spaceSession, editor, { dataRoot })).toThrow(/does not open a session/);
    expect(() => WorkspaceFS.forSession({ userId: ALICE, context: {} }, editor, { dataRoot })).toThrow(/does not open a session/);
  });

  test('a member reaches the whole space; a guest only their folders', () => {
    const member = WorkspaceFS.forSession(spaceSession, { space: { workspaceId: SPACE, role: 'editor', scope: null } }, { dataRoot });
    expect(member.root).toBe(join(dataRoot, 'spaces', SPACE, 'files'));
    expect(member.guestFolders).toBeNull();

    const guest = WorkspaceFS.forSession(spaceSession,
      { space: { workspaceId: SPACE, role: 'guest', scope: { rooms: [], folders: ['shared'] } } }, { dataRoot });
    expect(guest.root).toBe(member.root);
    expect(guest.guestFolders).toEqual(['shared']);
    expect(guest.resolve('shared/a.md')).toBe(join(guest.root, 'shared', 'a.md'));
    expect(() => guest.resolve('private/a.md')).toThrow(expect.objectContaining({ code: 'OUTSIDE_SCOPE' }));
  });

  test('a guest without a scope reaches no folder', () => {
    const guest = WorkspaceFS.forSession(spaceSession, { space: { workspaceId: SPACE, role: 'guest', scope: null } }, { dataRoot });
    expect(guest.guestFolders).toEqual([]);
  });

  test('every forSession call site passes the requester\'s access', () => {
    const src = join(fileURLToPath(new URL('.', import.meta.url)), '..');
    const files = (readdirSync(src, { recursive: true }) as string[])
      .filter((f) => f.endsWith('.ts') && !f.endsWith('.test.ts'));
    const calls: string[] = [];
    for (const file of files) {
      const text = readFileSync(join(src, file), 'utf8');
      for (const match of text.matchAll(/WorkspaceFS\.forSession\(/g)) {
        // The call's arguments, up to its closing parenthesis.
        let depth = 1;
        let i = match.index + match[0].length;
        const start = i;
        let topLevelCommas = 0;
        for (; i < text.length && depth > 0; i++) {
          const c = text[i];
          if ('([{'.includes(c)) depth++;
          else if (')]}'.includes(c)) depth--;
          else if (c === ',' && depth === 1) topLevelCommas++;
        }
        const args = text.slice(start, i - 1).trim().replace(/,$/, '');
        calls.push(`${file}: ${args}`);
        expect(topLevelCommas, `${file}: forSession(${args}) must pass the requester's access`).toBeGreaterThanOrEqual(1);
      }
    }
    expect(calls.length).toBeGreaterThanOrEqual(13);
  });
});

describe('isInside', () => {
  test('win32: case-insensitive, segment-bounded, cross-drive', () => {
    const w = pathMod.win32;
    expect(isInside('C:\\Users\\Me\\ws', 'c:\\users\\me\\ws\\a.txt', w)).toBe(true);
    expect(isInside('C:\\ws', 'C:\\ws', w)).toBe(true);
    expect(isInside('C:\\ws', 'C:\\ws2\\a.txt', w)).toBe(false);
    expect(isInside('C:\\ws', 'C:\\ws\\..\\x', w)).toBe(false);
    expect(isInside('C:\\ws', 'D:\\ws\\a.txt', w)).toBe(false);
  });

  test('a child dir literally named "..foo" is inside', () => {
    expect(isInside('/a', '/a/..foo/b', pathMod.posix)).toBe(true);
    expect(isInside('/a', '/b', pathMod.posix)).toBe(false);
  });
});

describe('WorkspaceFS with a linked root', () => {
  test('junction/symlinked root still resolves files inside it', () => {
    const base = mkdtempSync(join(tmpdir(), 'octipus-wfs-link-'));
    const target = join(base, 'real');
    mkdirSync(target);
    writeFileSync(join(target, 'a.txt'), 'x');
    const link = join(base, 'link');
    symlinkSync(target, link, 'junction'); // type ignored off Windows
    const fs = WorkspaceFS.withRoot(link);
    expect(fs.resolve('a.txt')).toBe(realpathSync(join(target, 'a.txt')));
    expect(() => fs.resolve('new/b.txt')).not.toThrow();
    // Paths returned by read/write tools must work as input to the next tool.
    for (const input of ['a.txt', 'new/b.txt', '.']) {
      const canonical = fs.resolve(input);
      expect(fs.resolve(canonical)).toBe(canonical);
    }

    const outside = join(base, 'real-sibling');
    mkdirSync(outside);
    symlinkSync(outside, join(target, 'escape'), 'junction');
    expect(() => fs.resolve(join(outside, 'a.txt'))).toThrow(/outside workspace/);
    expect(() => fs.resolve('escape/a.txt')).toThrow(/outside workspace via symlink/);
    expect(() => fs.resolve(join(realpathSync(target), 'escape/a.txt'))).toThrow(/outside workspace via symlink/);
  });
});

describe('every forAgent caller passes the agent context', () => {
  // Building it from a bare user id dropped the agent's workspace and filed its files
  // in the default one. Pass the AgentContext (or `{ system: true, root }`);
  // a surface without an agent uses `forPrincipal` / `forRequest` /
  // `forSession`. Built from parts so this file does not match itself.
  test('no source file builds a WorkspaceFS from a bare user id', () => {
    const pattern = new RegExp(['forAgent', '\\(\\s*\\{\\s*userId'].join(''));
    const repoRoot = pathMod.resolve(__dirname, '..', '..');
    const offenders: string[] = [];
    const walk = (dir: string) => {
      for (const entry of readdirSync(dir, { withFileTypes: true })) {
        const full = join(dir, entry.name);
        if (entry.isDirectory()) {
          if (entry.name !== 'node_modules') walk(full);
        } else if (/\.(ts|tsx)$/.test(entry.name) && pattern.test(readFileSync(full, 'utf8'))) {
          offenders.push(pathMod.relative(repoRoot, full));
        }
      }
    };
    for (const dir of ['src', 'scripts', 'mcp-server/src', 'mcp-server/test']) {
      if (existsSync(join(repoRoot, dir))) walk(join(repoRoot, dir));
    }
    expect(offenders).toEqual([]);
  });
});
