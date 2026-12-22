/**
 * Shell scenario: `POST /api/tools/shell/tools/{name}/execute` (plan item 3e-3b), the shell group of the
 * `tools:/api/tools/{toolId}/tools/{toolName}/execute` operation. Covers the four functions over the API:
 * `run` (tokenised and `useShell`, `cd <dir> &&` and a trailing `2>&1`, the metacharacter refusal, exit-code
 * semantics, a blown deadline, `env`, the credential-scrubbed child environment, the workspace as default cwd
 * and the cwd refusals, the content policy, elevated and destructive permission actions), `run_background`
 * (its refusal; a started job's pid is masked), `which` and `env` (a withheld credential, an unset name), plus
 * the base checks (anonymous, a call before `shell.execute` is granted, the action-recovery block, missing and malformed arguments, an unknown function) and the requests Rust
 * leaves to Node (an `Idempotency-Key`, a percent escape). Appended last, so no earlier step changes: an active
 * `security.egressPolicy` with `shellSandbox` off (the advisory per-command proxy refuses a reserved address, then
 * `requireEnforcement` refuses the command) and an approved kubeconfig of the admin (`KUBECONFIG` for the admin's
 * host run, none for a member, the "changed" refusal, removal). After remote-link.
 */
import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

export async function testShellNative(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (name: string, body: unknown, token: string | null, headers: Record<string, string>) => {
    const res = await fetch(`${base}/tools/shell/tools/${name}/execute`, {
      method: 'POST',
      headers: { Connection: 'close', 'Content-Type': 'application/json', ...(token ? { Authorization: `Bearer ${token}` } : {}), ...headers },
      body: typeof body === 'string' ? body : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (label: string, name: string, args: unknown, ok?: (status: number, data: Body) => boolean, token: string | null = fixtures.authToken, headers: Record<string, string> = {}) =>
    runner.test(label, async () => {
      const { status, data } = await send(name, args === undefined ? {} : { args }, token, headers);
      if (ok) check(ok(status, data), `${name} ${JSON.stringify(args)}: ${status} ${JSON.stringify(data)}`);
    });
  const result = (s: number, d: Body) => s === 200 && d.result !== undefined;
  const failed = (s: number, d: Body) => s === 400 && typeof d.error === 'string';
  const out = (want: string) => (s: number, d: Body) => s === 200 && (d.result as Body | undefined)?.stdout === want;

  // ── base checks ──
  await step('anonymous', 'run', { command: 'echo hi' }, (s) => s === 401, null);
  // `execute` is ASK: grant it, as a user would for the MCP bridge, so the recording does not hang on approval rules.
  // Node's action recovery: an unreviewed action of the API's empty session (the mcp-tools scenario's uncertain
  // gmail search) makes every later mutating call fail in Drizzle's uuid lookup (known-issue candidate, 3e-3b).
  await step('blocked by an unreviewed action', 'run', { command: 'echo ask' });
  await runner.test('review earlier api actions outside the API', async () => {
    seedSql(`UPDATE tool_actions SET reviewed_at = '2099-01-01T00:00:00Z', review_id = 'conformance' WHERE session_id = '' AND reviewed_at IS NULL`);
  });
  await step('before the grant', 'run', { command: 'echo ask' });
  for (const [who, token] of [['admin', fixtures.authToken], ['bob', BOB_TOKEN]] as const) {
    await runner.test(`${who}: grant shell.execute`, async () => {
      const res = await fetch(`${base}/tools/permissions`, {
        method: 'PUT',
        headers: { Connection: 'close', 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
        body: JSON.stringify({ toolId: 'shell', action: 'execute', level: 'ALLOW' }),
      });
      check(res.status === 200, `grant: ${res.status} ${await res.text()}`);
    });
  }
  await step('unknown function', 'nope', {}, (s, d) => s === 200 && typeof d.error === 'string');
  await step('missing command', 'run', {}, (s, d) => s === 200 && typeof (d.result as Body | undefined)?.error === 'string');
  await step('null command', 'run', { command: null });
  await step('non-string command', 'run', { command: 5 }, failed);
  await step('empty command', 'run', { command: '' }, failed);
  await step('args not an object', 'run', 'x');

  // ── run: tokenised, shell, rewrites, refusals ──
  await step('echo', 'run', { command: 'echo hello' }, out('hello\n'));
  await step('quoted arguments', 'run', { command: 'printf "%s|%s" "a b" c' }, out('a b|c'));
  await step('use shell: pipe', 'run', { command: 'echo abc | tr a x', useShell: true }, out('xbc\n'));
  await step('metacharacters refused', 'run', { command: 'echo a | cat' }, failed);
  await step('trailing 2>&1 dropped', 'run', { command: 'printf ok 2>&1' }, out('ok'));
  await step('cd prefix', 'run', { command: 'cd /tmp && pwd' }, failed);
  await step('stderr and exit code', 'run', { command: 'sh -c "echo err >&2; exit 3"' }, result);
  await step('no match is expected', 'run', { command: 'grep -c conf-no-such-text /etc/hostname' }, result);
  await step('test is a condition', 'run', { command: 'test 1 = 2' }, result);
  await step('missing program', 'run', { command: 'conf-no-such-program' }, failed);
  await step('deadline after exit', 'run', { command: 'sleep 1 & exit 0', useShell: true, timeout: 200 }, (s, d) => s === 200 && (d.result as Body).timedOut === false);
  await step('a string timeout is the default', 'run', { command: 'true', timeout: '5' }, result);
  await step('caller env', 'run', { command: 'printenv CONF_SHELL_VAR', env: { CONF_SHELL_VAR: 'set by caller', CONF_N: 7 } }, out('set by caller\n'));
  await step('caller env not an object', 'run', { command: 'true', env: 'x' }, result);
  await step('master key scrubbed', 'run', { command: 'printenv MASTER_KEY' }, (s, d) => s === 200 && (d.result as Body).stdout === '');
  await step('jwt secret scrubbed', 'run', { command: 'printenv JWT_SECRET' }, (s, d) => s === 200 && (d.result as Body).stdout === '');
  await step('temp dir is private', 'run', { command: "sh -c 'case $TMPDIR in */octipus-owned-temp-*/files) echo private;; esac'" }, out('private\n'));
  await step('network flag', 'run', { command: 'true', network: true }, result);

  // ── cwd: the workspace root by default, refusals outside it ──
  await step('default cwd is the workspace', 'run', { command: 'pwd' }, result);
  await step('write in the workspace', 'run', { command: 'sh -c "echo made > conf-shell.txt"', useShell: false }, result);
  await runner.test('filesystem sees the shell file', async () => {
    const res = await fetch(`${base}/tools/filesystem/tools/read_file/execute`, {
      method: 'POST',
      headers: { Connection: 'close', 'Content-Type': 'application/json', Authorization: `Bearer ${fixtures.authToken}` },
      body: JSON.stringify({ args: { path: 'conf-shell.txt' } }),
    });
    const data = (await res.json()) as Body;
    check(JSON.stringify(data).includes('made'), JSON.stringify(data));
  });
  await step('mkdir in the workspace', 'run', { command: 'mkdir -p conf-sub/deeper' }, result);
  await step('relative cwd', 'run', { command: 'pwd', cwd: 'conf-sub/deeper' }, result);
  await step('missing cwd', 'run', { command: 'pwd', cwd: 'conf-missing' }, failed);
  await step('cwd outside', 'run', { command: 'pwd', cwd: '/etc' }, failed);
  await step('cwd escape', 'run', { command: 'pwd', cwd: '../../..' }, failed);
  await step('cwd not a string', 'run', { command: 'pwd', cwd: 5 }, failed);
  await step('cwd is a file', 'run', { command: 'pwd', cwd: 'conf-shell.txt' }, failed);

  // ── policy and permission actions ──
  await step('content policy', 'run', { command: 'grep -rn "chmod 777 /" /etc' }, failed);
  await step('elevated', 'run', { command: 'sudo true' });
  await step('destructive', 'run', { command: 'rm -r conf-nothing-here' });

  // ── run_background ──
  await step('background', 'run_background', { command: 'true' }, result);
  await step('background refused', 'run_background', { command: 'echo a; echo b' }, failed);
  await step('background missing cwd', 'run_background', { command: 'true', cwd: 'conf-missing' }, failed);
  await step('background non-string command', 'run_background', { command: 5 }, failed);

  // ── which, env ──
  await step('which sh', 'which', { name: 'sh' }, result);
  await step('which unknown', 'which', { name: 'conf-no-such-program' }, result);
  await step('which invalid', 'which', { name: 'a b' }, failed);
  await step('which number', 'which', { name: 7 });
  await step('env TZ', 'env', { name: 'TZ' }, (s, d) => s === 200 && (d.result as Body).TZ === 'UTC');
  await step('env withheld', 'env', { name: 'MASTER_KEY' }, result);
  await step('env lower-case credential', 'env', { name: 'my_token' }, result);
  await step('env unset', 'env', { name: 'CONF_UNSET_VARIABLE' }, result);
  await step('env empty', 'env', { name: '' }, failed);
  await step('env non-string', 'env', { name: 3 }, failed);

  // ── a member runs in their own workspace ──
  await step('bob: echo', 'run', { command: 'echo bob' }, out('bob\n'), BOB_TOKEN);
  await step('bob: default cwd', 'run', { command: 'pwd' }, result, BOB_TOKEN);

  // ── a blown deadline leaves an uncertain action: the next mutating call is blocked again ──
  await step('deadline', 'run', { command: 'sleep 5', timeout: 300 }, (s, d) => s === 200 && (d.result as Body).timedOut === true);
  await step('blocked after the deadline', 'run', { command: 'echo after' });
  await step('bob is not blocked', 'run', { command: 'echo bob again' }, out('bob again\n'), BOB_TOKEN);

  // ── Node's own answers ──
  await step('idempotency key', 'run', { command: 'echo keyed' }, undefined, fixtures.authToken, { 'Idempotency-Key': 'conf-shell-1' });
  await runner.test('percent escape', async () => {
    const res = await fetch(`${base}/tools/shell/tools/%72un/execute`, {
      method: 'POST',
      headers: { Connection: 'close', 'Content-Type': 'application/json', Authorization: `Bearer ${fixtures.authToken}` },
      body: JSON.stringify({ args: { command: 'echo escaped' } }),
    });
    await res.text();
  });
  // A decoded NUL (`%00`, `\u0000`) goes to Node, which answers it (items 38, a0ea1082).
  await step('NUL in the command', 'run', { command: 'echo a\u0000b' });
  await step('NUL in which', 'which', { name: 'sh\u0000' });
  await runner.test('NUL in the function name', async () => {
    const res = await fetch(`${base}/tools/shell/tools/run%00/execute`, {
      method: 'POST',
      headers: { Connection: 'close', 'Content-Type': 'application/json', Authorization: `Bearer ${fixtures.authToken}` },
      body: JSON.stringify({ args: { command: 'echo nul' } }),
    });
    await res.text();
  });
  // The filesystem half of the native tool-execute group takes the same NUL guard (item 556f20ed).
  for (const [name, fn, args] of [
    ['NUL in a filesystem path', 'read_file', { path: 'conf-shell.txt\u0000' }],
    ['NUL in a filesystem function name', 'read_file%00', { path: 'conf-shell.txt' }],
  ] as const) {
    await runner.test(name, async () => {
      const res = await fetch(`${base}/tools/filesystem/tools/${fn}/execute`, {
        method: 'POST',
        headers: { Connection: 'close', 'Content-Type': 'application/json', Authorization: `Bearer ${fixtures.authToken}` },
        body: JSON.stringify({ args }),
      });
      await res.text();
    });
  }

  // ── an active egress policy (C1bc-route 6fac04c9): shellSandbox stays off, so the proxy is advisory ──
  // The blown deadline above left the admin blocked; review it as before.
  await runner.test('review the deadline action outside the API', async () => {
    seedSql(`UPDATE tool_actions SET reviewed_at = '2099-01-01T00:00:00Z', review_id = 'conformance' WHERE session_id = '' AND reviewed_at IS NULL`);
  });
  const setting = (label: string, method: 'PUT' | 'POST', path: string, body?: unknown) =>
    runner.test(label, async () => {
      const res = await fetch(`${base}${path}`, {
        method,
        headers: { Connection: 'close', 'Content-Type': 'application/json', Authorization: `Bearer ${fixtures.authToken}` },
        ...(body === undefined ? {} : { body: JSON.stringify(body) }),
      });
      check(res.status === 200, `${method} ${path}: ${res.status} ${await res.text()}`);
    });
  // A deny rule makes the policy active. The refused request below is NOT a policy deny: Node loses the audit row of
  // a policy refusal over `/api/tools` (session id '', known-issue candidate), Rust writes it; that deviation is
  // pinned in egress_policy_parity.rs. The private-address guard refuses with no audit row on either side.
  await setting('egress policy: one deny rule', 'PUT', '/settings/security.egressPolicy', { value: { default: 'allow', rules: [{ action: 'deny', host: 'conf-denied.invalid' }], tools: {}, roles: {} } });
  await step('egress: the proxy variables are set', 'run', { command: "sh -c 'case $HTTP_PROXY in http://127.0.0.1:*) echo proxied;; esac'" }, out('proxied\n'));
  // Asks the proxy named by HTTP_PROXY for a TEST-NET-1 literal: no DNS lookup; the policy allows it, the proxy's
  // private/reserved-address guard refuses it before any connection. Prints the proxy's status.
  const fetchReserved = "python3 -c \"import http.client, os, urllib.parse as p; x = p.urlsplit(os.environ['HTTP_PROXY']); c = http.client.HTTPConnection(x.hostname, x.port, timeout=5); c.request('GET', 'http://192.0.2.1/'); print(c.getresponse().status)\"";
  await step('egress: a reserved address through HTTP_PROXY', 'run', { command: fetchReserved, network: true }, result);
  await step('egress: bob gets the proxy too', 'run', { command: fetchReserved }, result, BOB_TOKEN);
  await setting('egress policy: requireEnforcement', 'PUT', '/settings/security.egressPolicy', { value: { default: 'allow', rules: [], tools: {}, roles: {}, requireEnforcement: true } });
  await step('egress: refused without a sandbox', 'run', { command: 'echo enforced' }, failed);
  await step('egress: which is not a command run', 'which', { name: 'sh' }, result);
  await setting('egress policy: reset', 'POST', '/settings/security.egressPolicy/reset');
  await step('egress: plain again', 'run', { command: 'echo plain' }, out('plain\n'));

  // ── an approved kubeconfig of the admin ──
  const kubeDir = join(process.env.CONFORMANCE_WORK ?? '', 'conf-kube');
  const kubeconfig = join(kubeDir, 'config');
  const writeKubeconfig = (context: string) => {
    mkdirSync(kubeDir, { recursive: true });
    writeFileSync(kubeconfig, [
      'apiVersion: v1',
      'kind: Config',
      `current-context: ${context}`,
      'clusters:',
      '- name: conf-cluster',
      '  cluster:',
      '    server: https://192.0.2.10:6443',
      '    certificate-authority-data: Y29uZm9ybWFuY2U=',
      'contexts:',
      '- name: conf-a',
      '  context: { cluster: conf-cluster, user: conf-user }',
      '- name: conf-b',
      '  context: { cluster: conf-cluster, user: conf-user }',
      'users:',
      '- name: conf-user',
      '  user:',
      '    token: conformance-synthetic-token',
      '',
    ].join('\n'));
  };
  writeKubeconfig('conf-a');
  await setting('kubeconfig: approve', 'PUT', '/settings/cli-tools-kubeconfig', { path: kubeconfig });
  await step('kubeconfig: the admin gets it', 'run', { command: 'printenv KUBECONFIG' }, (s, d) => s === 200 && (d.result as Body).stdout === `${kubeconfig}\n`);
  await step('kubeconfig: a member does not', 'run', { command: 'printenv KUBECONFIG' }, (s, d) => s === 200 && (d.result as Body).stdout === '', BOB_TOKEN);
  await runner.test('kubeconfig: switch its context outside Octipus', async () => writeKubeconfig('conf-b'));
  await step('kubeconfig: changed is refused', 'run', { command: 'printenv KUBECONFIG' }, failed);
  await setting('kubeconfig: remove', 'PUT', '/settings/cli-tools-kubeconfig', { path: null });
  // Node throws the "changed" refusal inside the handler: the action stays uncertain and blocks the admin again.
  await step('blocked after the changed refusal', 'run', { command: 'echo after' });
  await runner.test('review the refused kubeconfig action outside the API', async () => {
    seedSql(`UPDATE tool_actions SET reviewed_at = '2099-01-01T00:00:00Z', review_id = 'conformance' WHERE session_id = '' AND reviewed_at IS NULL`);
  });
  await step('kubeconfig: gone after removal', 'run', { command: 'printenv KUBECONFIG' }, (s, d) => s === 200 && (d.result as Body).stdout === '');
}
