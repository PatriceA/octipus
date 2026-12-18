/**
 * Remote-link scenario: the last server → client message type, `remote.link`
 * (plan item 3j-2). Node sends it only when a federation link that a browser
 * connection uses changes state (`visitor-client.ts` `linkClosed` →
 * `visitor-ops.ts` `announce`), and a self-link is refused, so this starts a
 * second install as the host:
 *
 * - vault-native's undecryptable `federation.identity` stand-in is deleted, so
 *   joining generates this install's real identity;
 * - a peer Node stack (`startStack(…, peer)`) in `host` mode with its own
 *   database, public URL and `127.0.0.1/32` as LAN range; its admin creates a
 *   space and a member invite, outside the recording;
 * - the backend under test turns visiting on (`PUT /settings/batch`), joins
 *   the space with the federated link;
 * - a dedicated gateway socket subscribes with `remote.frame space.subscribe`,
 *   awaits the wrapped `subscribed` and then the wrapped `space.presence` (the
 *   host sends it after the acknowledgement, asynchronously) and closes; the
 *   close is awaited, so no frame of it can land after the recording settles;
 * - a second socket uses the link with `remote.frame ping` (no presence fanout);
 * - the host is stopped: the link closes and the socket gets
 *   `remote.link { state: 'down' }`. The socket closes and visiting goes off
 *   again, so no redial outlives the scenario.
 *
 * The host's origin, instance id (and its fingerprint, badge and prefix), the
 * invite token, this install's label in the member handle and this install's
 * badge in the presence username vary by run: they go into `peerReplace` (the
 * host key is already masked as `<b64>`). Ids (space, member, pointer row) stay
 * as recorded and are numbered by the generic uuid rule. Runs after
 * gateway-native; last, so no earlier recording changes.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { GatewayWSClient, type WsFrame } from '../node-reference/scripts/e2e/ws-client.ts';
import { seedSql } from './db.ts';
import type { Stack } from './run.ts';

/** The placeholder `federation.identity` row vault-native seeds (src/vault-scenario.ts): undecryptable on purpose. */
const SEEDED_IDENTITY = '2c2c2c2c-2c2c-4c2c-8c2c-2c2c2c2c2c2c';

type Body = Record<string, unknown>;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

/** A JSON call on the peer host, never recorded (the recorder only sees the backend under test). */
async function hostCall(origin: string, method: string, path: string, body: unknown, token?: string): Promise<{ status: number; data: Body; cookie: string }> {
  const res = await fetch(`${origin}/api${path}`, {
    method,
    headers: { 'Content-Type': 'application/json', ...(token ? { Authorization: `Bearer ${token}` } : {}) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const data = (await res.json().catch(() => ({}))) as Body;
  return { status: res.status, data, cookie: res.headers.get('set-cookie') ?? '' };
}

/** This install's member as the host's own member list shows it, read before any presence frame. */
export interface ExpectedRemoteMember { userId: string; instanceId: string; handleName: string }

/**
 * The raw (pre-normalization) identity check of a forwarded space.presence: exactly one member, the host's id
 * for this install's member, no place, and `<handle name> [B:<first 12 chars of this install's instance id>]`.
 * Returns the badge literal to canonicalize, or throws. Normalization later masks both values, so only this
 * check sees a wrong member id or a changed badge suffix.
 */
export function checkPresenceIdentity(members: Array<{ userId?: unknown; username?: unknown; where?: unknown }>, expected: ExpectedRemoteMember): string {
  const badge = `[B:${expected.instanceId.slice(0, 12)}]`;
  const [member] = members;
  check(/^[a-z2-7]{26}$/.test(expected.instanceId) && members.length === 1 && member.where === undefined
    && member.userId === expected.userId && member.username === `${expected.handleName} ${badge}`,
  `presence members ${JSON.stringify(members)}, expected ${JSON.stringify(expected)}`);
  return badge;
}

export async function testRemoteLink(runner: TestRunner, client: APIClient): Promise<void> {
  const { startStack, peerReplace } = await import('./run.ts');
  let host: Stack | undefined;
  let link = '';
  let remoteSpaceId = '';
  let hostSpaceId = '';
  let memberHandle = '';
  let hostToken = '';
  let ws: GatewayWSClient | undefined;
  try {
    // Joining needs this install's own identity; vault-native left an undecryptable stand-in under its reserved name.
    await runner.test('drop the seeded placeholder identity', async () => {
      seedSql(`DELETE FROM vault WHERE id = '${SEEDED_IDENTITY}'`);
    });

    await runner.test('a second install hosts a space with a federated invite', async () => {
      host = await startStack('fedhost', (port) => ({
        FEDERATION_MODE: 'host',
        PUBLIC_URL: `http://127.0.0.1:${port}`,
        FEDERATION_LAN_CIDRS: '127.0.0.1/32',
      }), true);
      const origin = host.backend.origin;
      const reg = await hostCall(origin, 'POST', '/auth/register', { username: 'fed_host_admin', password: 'FedHostPassword1' });
      const token = (reg.data.token as string | undefined) ?? reg.cookie.match(/session_token=([^;]+)/)?.[1];
      check(reg.status < 300 && Boolean(token), `host register: ${reg.status} ${JSON.stringify(reg.data)}`);
      hostToken = token as string;
      const space = await hostCall(origin, 'POST', '/spaces', { name: 'conf-fed-host' }, token);
      check(space.status === 201, `host space: ${space.status} ${JSON.stringify(space.data)}`);
      hostSpaceId = String(space.data.id ?? '');
      const invite = await hostCall(origin, 'POST', `/spaces/${hostSpaceId}/invites`, { role: 'editor' }, token);
      link = String(invite.data.federatedUrl ?? '');
      const m = link.match(/\/join\/([^#]+)#octipus=([a-z0-9]{26})$/);
      check(invite.status === 201 && Boolean(m), `host invite: ${invite.status} ${JSON.stringify(invite.data)}`);
      const [, inviteToken, instanceId] = m as RegExpMatchArray;
      peerReplace.push([origin, '<fed-host>'], [`127.0.0.1:${host.port}`, '<fed-host-addr>'], [inviteToken, '<fed-invite>'], [instanceId, '<fed-host-id>']);
    });

    await runner.test('visiting on, then joining the host space with the federated link', async () => {
      check(Boolean(link), 'no federated link');
      const on = await client.request('PUT', '/settings/batch', { settings: { 'federation.mode': 'visit', 'federation.lanCidrs': ['127.0.0.1/32'] } });
      check(on.status === 200, `settings: ${on.status} ${JSON.stringify(on.data)}`);
      const { status, data } = await client.request<{ remoteSpace?: { id: string; spaceId: string; hostInstanceId: string; hostFingerprint: string; memberHandle: string } }>('POST', '/remote-spaces/join', { link, confirm: true });
      check(status === 201 && Boolean(data.remoteSpace?.id), `join: ${status} ${JSON.stringify(data)}`);
      const row = data.remoteSpace as { id: string; spaceId: string; hostInstanceId: string; hostFingerprint: string; memberHandle: string };
      check(row.spaceId === hostSpaceId, `joined space ${row.spaceId}, host space ${hostSpaceId}`);
      remoteSpaceId = row.id;
      memberHandle = row.memberHandle;
      // Derived from the two random instance ids: the host's grouped fingerprint, its 12-character badge (before its
      // 8-character prefix), and this install's 8-character label in the member handle the host gave.
      const visitorLabel = row.memberHandle.split('@')[1] ?? '';
      check(visitorLabel.length === 8, `member handle: ${row.memberHandle}`);
      peerReplace.push(
        [row.hostFingerprint, '<fed-host-fingerprint>'],
        [row.hostInstanceId.slice(0, 12), '<fed-host-badge>'],
        [row.hostInstanceId.slice(0, 8), '<fed-host-fp8>'],
        [`@${visitorLabel}`, '@<fed-visitor-fp8>'],
      );
    });

    await runner.test('remote.frame space.subscribe: wrapped subscribed, then wrapped space.presence', async () => {
      check(Boolean(remoteSpaceId) && Boolean(host), 'not joined');
      const sub = new GatewayWSClient({});
      try {
        await sub.connect();
        await sub.waitFor((f) => f.type === 'permission.pending', 5_000);
        // The expected member comes from the host's member list (host admin, unrecorded), not from the presence frame.
        const listed = await hostCall((host as Stack).backend.origin, 'GET', `/spaces/${hostSpaceId}/members`, undefined, hostToken);
        const remoteMembers = ((listed.data.members ?? []) as Array<{ userId?: string; remote?: boolean; instanceId?: string }>).filter((m) => m.remote);
        const [handleName, visitorLabel = ''] = memberHandle.replace(/^~/, '').split('@');
        const expected = { userId: String(remoteMembers[0]?.userId ?? ''), instanceId: String(remoteMembers[0]?.instanceId ?? ''), handleName };
        check(listed.status === 200 && remoteMembers.length === 1 && expected.instanceId.startsWith(visitorLabel) && visitorLabel.length === 8,
          `host members: ${listed.status} ${JSON.stringify(listed.data)} for ${memberHandle}`);
        sub.send({ type: 'remote.frame', remoteSpaceId, frame: { type: 'space.subscribe' } });
        const remote = (f: WsFrame) => f.type === 'remote.event';
        // Host order: `subscribed`, then publishSpacePresence (room-handlers.ts spaceSubscribe). Both are awaited by
        // type, so neither an error nor a reordering passes as the acknowledgement.
        const ack = await sub.waitFor(remote, 10_000);
        check(ack.remoteSpaceId === remoteSpaceId && JSON.stringify(ack.event) === JSON.stringify({ type: 'subscribed', resources: [`space:${hostSpaceId}`] }), JSON.stringify(ack));
        const presence = await sub.waitFor(remote, 10_000);
        const inner = (presence.event as { type?: string; event?: { type?: string; payload?: { spaceId?: string; members?: Array<{ userId?: string; username?: string | null; where?: unknown }> } } } | undefined);
        check(presence.remoteSpaceId === remoteSpaceId && inner?.type === 'event' && inner.event?.type === 'space.presence', JSON.stringify(presence));
        const payload = inner?.event?.payload;
        // Isolation: only this install's member is online in the host space (the host admin has no socket), with no
        // place; its id and full badge (host-ops.ts FI5) must equal the host's member list before normalization.
        check(payload?.spaceId === hostSpaceId, JSON.stringify(payload));
        peerReplace.push([checkPresenceIdentity(payload?.members ?? [], expected), '[B:<fed-visitor-badge>]']);
        // No further frame for this subscription before the close (one presence per subscribe).
        const gone = sub.waitFor(remote, 5_000).then((f) => `extra frame ${JSON.stringify(f)}`, (err: Error) => err.message);
        sub.close();
        const closed = await gone;
        check(closed === 'WS closed while waiting', `close: ${closed}`);
      } finally {
        sub.close();
      }
    });

    await runner.test('remote.frame ping, then the host stops: remote.link down', async () => {
      check(Boolean(remoteSpaceId) && Boolean(host), 'not joined');
      ws = new GatewayWSClient({});
      await ws.connect();
      await ws.waitFor((f) => f.type === 'permission.pending', 5_000);
      ws.send({ type: 'remote.frame', remoteSpaceId, frame: { type: 'ping' } });
      // A remote ping tracks this connection's link without scheduling space.presence.
      // A space.subscribe acknowledgement can race that async fanout when the host stops.
      // Assert the actual wrapped pong so a remote refusal cannot masquerade as a working link.
      const ack = await ws.waitFor((f) => f.type === 'remote.event', 10_000);
      check(ack.remoteSpaceId === remoteSpaceId && (ack.event as { type?: unknown } | undefined)?.type === 'pong', JSON.stringify(ack));
      await (host as Stack).cleanup();
      host = undefined;
      const down = (await ws.waitFor((f) => f.type === 'remote.link', 15_000)) as WsFrame & { remoteSpaceId?: string; state?: string };
      check(down.remoteSpaceId === remoteSpaceId && down.state === 'down', JSON.stringify(down));
      ws.send({ type: 'ping' });
      await ws.waitFor((f) => f.type === 'pong', 5_000);
    });
  } finally {
    ws?.close();
    await host?.cleanup();
    // Visiting off closes the pool: no redial to the stopped host outlives the scenario.
    await runner.test('visiting off again', async () => {
      const off = await client.request('PUT', '/settings/batch', { settings: { 'federation.mode': 'off', 'federation.lanCidrs': [] } });
      check(off.status === 200, `settings: ${off.status} ${JSON.stringify(off.data)}`);
    });
  }
}
