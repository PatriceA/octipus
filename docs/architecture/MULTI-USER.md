# Multi-user architecture

This guide describes how the Rust backend identifies callers and scopes access to personal workspaces, shared spaces, rooms, and live documents.

## Identity and access

The HTTP API resolves a [principal](../../rust/crates/octipus-api/src/pipeline/auth.rs) from the caller’s authentication. A browser session and a personal access token identify a user. External MCP clients use the same backend identity and permission checks through the [MCP server](../MCP-SERVER.md).

Administrative actions check the caller’s system role. Tools and agents also pass through their own permission and approval checks. For example, an authenticated tool call that needs approval still needs the operator’s decision. See [flow guard](../FLOW-GUARD.md) for outbound decisions and [authenticated connections](../AUTHENTICATED-CONNECTIONS.md) for delegated credential access.

The [native route inventory](../../rust/crates/octipus-api/native-routes.json) and [OpenAPI contract](../../contract/openapi.json) locate the HTTP surface. The [gateway](gateway.md) authenticates WebSocket connections and checks access to subscribed resources.

## Workspaces and storage

Personal workspaces are scoped to their owners. A request can select a workspace, subject to the backend’s [workspace resolution](../../rust/crates/octipus-api/src/pipeline/workspace.rs). Shared spaces have their own membership and roles. For example, a viewer can read a space note while an editor can change it.

The same [SQL migrations](../../rust/crates/octipus-db/migrations) apply to external PostgreSQL and embedded storage, which bundles PostgreSQL 18.7 and pgvector. Use the [workspaces API implementation](../../rust/crates/octipus-api/src/routes/workspaces.rs) for workspace operations and [spaces](../SPACES.md) for shared resources.

## Vault, files and execution

The [vault implementation](../../rust/crates/octipus-security/src/vault.rs) handles protected stored values. Authenticated connections bind credentials within their trusted integrations. For master-key maintenance, `octipus rotate-master-key --dry-run` previews affected rows using the operator-provided rotation settings. See [vault rotation](../../rust/crates/octipus-cli/src/vault_rotation.rs).

[Workspace filesystem rules](../../rust/crates/octipus-tools/src/workspace_fs.rs) constrain file access. Shell command isolation depends on the selected [execution environment](../EXECUTION_ENVIRONMENTS.md) and its [sandbox](../../rust/crates/octipus-tools/src/shell/sandbox.rs). [Egress policy](../EGRESS-POLICY.md) describes the network boundary for shell commands and tools.

## Administration

The admin API covers user lifecycle, organizations, quotas and audit access. See the [admin routes](../../rust/crates/octipus-api/src/routes/admin_rest.rs), [user lifecycle handlers](../../rust/crates/octipus-api/src/routes/admin_lifecycle.rs) and [organization handlers](../../rust/crates/octipus-api/src/routes/admin_orgs.rs). [SAML sign-in](../../rust/crates/octipus-api/src/routes/saml_rest.rs) uses a configured identity provider. The [SCIM handlers](../../rust/crates/octipus-api/src/routes/scim.rs) implement provisioning.

## Shared spaces

A space is a workspace with `kind = 'shared'` and `user_id` NULL (migration
`0128_spaces`; operator and user guide: [docs/SPACES.md](../SPACES.md)).
Access to it is membership, never ownership:

- **Membership is the only door.** `workspace_members (workspace_id, user_id,
  role, scope)` is read per request through `getMembership`
  ([spaces.rs](../../rust/crates/octipus-api/src/routes/spaces.rs)). The roles are `owner`, `editor`, `commenter`, `viewer` and `guest`. Non-members get 404 for every space id, admins included; an admin
  reaches a space only by being a member of it.
- **No owner row, no personal leak.** Every personal workspace query filters
  `user_id = me`, so a space never matches it: the creator's workspace list,
  `findOwned*`, rename, transfer and the personal delete never see a space.
  The personal delete also refuses `kind <> 'personal'` explicitly.
- **Invites are bearer secrets**: `sha256(token)` at rest, one conditional
  `UPDATE` per use, expiry clamped to `spaces.inviteMaxTtlHours`, revoke scoped
  to the invite's space. `GET /api/invites/:token` is the one public route,
  listed in the [native route inventory](../../rust/crates/octipus-api/native-routes.json); both
  invite routes count as credential attempts in the per-IP rate limiter.
- **Removal and downgrade take effect at once** (`onMembershipChanged`): the
  member's agents in the space stop (`AgentManager.stopWorkspace`), their
  pending permission requests there expire (`permission_requests.workspace_id`,
  or a session of the space) along with their root-agent approvals, and data
  sources they own on the space's artifacts pause
  (`artifact_data_sources.paused_at`).
- **Last owner.** No path removes, demotes or lets the last owner leave, and
  `assertDeletable` refuses to delete a user who is the last owner of a space.
- **Purge** ([space_purge.rs](../../rust/crates/octipus-api/src/routes/space_purge.rs)) is the only deletion of
  a shared workspace: owner-only, after `spaces.purgeAfterArchiveDays` of
  archive, one transaction over `WORKSPACE_TABLES` (`delete` tables, plus rows
  keyed by the space's sessions), verified empty before the workspace row goes.
  `audit_log` and `cost_log` (`keep`) carry `workspace_id` without a foreign
  key and survive. Space directories are removed after commit; the cron runner
  sweeps leftovers hourly.
- **Audit.** Every space change writes an audit row with `workspace_id`, in the
  same transaction (actions `space_*`); `GET /api/spaces/:id/activity` lists
  them for members.

- **The header names the space; the route decides.** `resolveWorkspace` turns
  a space in the request header into `{ workspaceKind: 'shared', spaceRole }`
  for a member and a 404 (`workspace_denied`) for anyone else. Only the routes
  with shared-space support act on it through their space access checks; every other
  route runs in the caller's default personal workspace. Agents and
  pipelines addressed by id follow their session's space for reads and stops
  only. See [docs/SPACES.md](../SPACES.md), "Working in a space".

## Rooms

- **Rooms are sessions** with `kind = 'room'` in a shared workspace.
  Every personal session path filters `kind = 'chat'` , `resolveSession` refuses rooms, and
  `channelType: 'room'` is refused on personal creates — so a room is
  invisible to every personal route, its creator included.
- **One door, one helper.** `roomAccess(userId, roomId)` reads the space
  membership and, for a private room, `room_members`, per request.
  `canActInSession(session, userId, action)` replaces inline owner checks; a
  source test fails on a new `session.userId !==` comparison.
- **Turns run as the requester**, entered only through
  `handleRoomMessage`, serialized by the room queue, with the flow label reset
  per turn and private reads ASK to the requester. No room agent outlives its
  turn. Approvals are answered by the requester only.
- **Delivery.** Room events go to the `room:<id>` resource only, filled by
  `room.subscribe` after `roomAccess` and pruned by `onRoomAccessChanged` and
  `onMembershipChanged`; every other event keeps the user rule.
- **Membership changes.** Removal from a space or a private room stops
  the member's running and queued room turns there, expires their requests
  there and ends their room and space subscriptions.
- **Space memory** replaces personal memories in space sessions.

## Live documents

Space notes are live documents (migration `0130_live_documents`; details in
[docs/SPACES.md](../SPACES.md), "Live documents").

- **One hub per process** ([hub.rs](../../rust/crates/octipus-collab/src/hub.rs)) holds a Yjs document per
  open note and checks the member's role on every frame: commenters and
  viewers read, editors and owners write. A membership change takes effect
  on the next frame. Frames are capped by `spaces.noteMaxBytes` and
  `spaces.docMaxUpdatesPerSecond`.
- **Every writer merges or is refused.** Saves, captures, archive and meeting
  imports go through the hub: a write names its base (`baseSha256`) and is
  merged three-way, or refused as stale; it never reverts a member's edit.
  Revisions record authors and on-behalf-of.
- **The agent proposes.** In `suggest` mode (the default) the notes tool's
  writes in a space become the session's pending edit proposal, which a
  member accepts or rejects.
- **File leases.** A member editing a space file holds a lease; every
  file-changing tool checks it under per-path locks. Shell, git, docker,
  skill scripts and CLI agents are advisory only.
- **Reindex is install work** billed to the space's last editor, with the
  space on the cost row (`funding: 'install'`, `workspace_id`).

## Own models

Users bring their own models: personal `model_config` rows
(`owner_user_id`, named `u/<userId>/<slug>`, migration `0131_personal_models`)
with their key in the owner's vault, bound to text lanes through
`user_model_bindings`. The full contract is in `docs/SPACES.md` ("Own
models"); the multi-user invariants it keeps:

- **No cross-user reach.** Install-level registry queries filter
  `owner_user_id IS NULL`; modelId lookups take `{ userId }` and fall back to
  that user's own rows only; explicit names resolve through
  `resolveModel({ userId, name })`. Another user's personal row is never
  listed, routed, defaulted, cached or passed through.
- **Row identity, not modelId.** `AgentContext.modelName` /
  `CompletionOptions.modelConfigName` carry the row; providers re-read it by
  name. Pricing by modelId reads install rows only.
- **Keys under the row owner** (`resolveModelKey`), never under the
  requester; the instrumented provider boundary injects a personal row's key
  and fails loud without one.
- **Admin surfaces stay install-level**: the admin model and topic routes
  refuse personal rows; the owner manages them at `/api/me/models`.
- **CLI credentials per owner** (`cliEnvFor`): per-user CLI home, server auth
  stripped, the owner part of the session store key, resume fingerprint and
  quota key. Same-OS-user limits are documented in `docs/SPACES.md`.

## Sponsors and teams

- **Funding is explicit**. `fundingFor(trigger, space, settings)`
  decides `own` or `sponsor` from the space's `agent_funding` (migration
  `0132_space_funding`); a cell without a sponsor is refused
  (`funding_off`), never charged to someone else. A sponsor names
  themselves; losing owner rights (removal, demotion, leaving) clears the
  sponsor in the same transaction, audits it and stops sponsored agents.
- **Sponsored turns run on the sponsor's models** (`AgentSponsor`,
  inherited by children), never on the requester's personal rows.
- **Budgets per payer.** Sponsored work checks the space's `space` and
  `space_member` budgets; own work the requester's. Personal scopes never
  count sponsored rows; the token quota sums own agents only. Install-topic
  calls are stamped `install` (`withInstallUsage`) in every turn.
- **Space events** stay on the `space:<id>` resource: `task.changed`
  carries ids only; assignment notices re-read the assignee's membership.
- **Room modes** reuse the group channels' gate; the probe is install work,
  the answering turn a `listen` turn run as the member who asked.

## Group-channel bridge and GitHub connection

Details: [docs/SPACES.md](../SPACES.md), "Group channels bound to a space"
and "The space's GitHub token" (migration `0133_space_bridge_connectors`,
named when the token was one of the space's connectors, a framework since
removed).

- **Binding needs both owners.** Only a member who owns both the group channel
  and the space can bind them, with an explicit acknowledgement that everyone
  in the channel can read what the room shows; it is audited. Losing space
  ownership, a channel take-over or removal ends the binding.
- **Turns run as the requester.** A bound thread is a room of the space; a
  member's message runs as a room turn as that member, with their role and
  funding. Linked people outside the space get a private hint and no turn;
  unlinked people's posts are only fenced transcript context.
- **Space secrets are their own vault scope** (`space`, keyed by the space
  through `dekForRow`), read only by the GitHub tool and the space's tool
  home after a membership
  check, never through `{{secret:}}`, and never exempt from the flow guard.
- **No host identity in a space.** Each run of the shell, the Git and GitHub
  tools and CLI agents in a space gets a fresh temporary tool home (0700),
  removed after the run; the host's credential variables and helpers are
  stripped.

## Remote members

The [federation membership handlers](../../rust/crates/octipus-api/src/federation/remote_membership.rs) manage joining and leaving a space hosted by another Octipus instance. The host applies the member’s shared-space permissions to remote access.

## Guests and registration modes

Details: [docs/SPACES.md](../SPACES.md), "Guests" and "Registration modes"
(migration `0135_guests_remote`).

- **Guests reach only their scope.** A guest's `{ rooms, folders }` scope lives
  on the membership (a CHECK ties it to the `guest` role) and is applied by
  every space repo and route: the named rooms and their members, files and
  notes under the folders, tasks raised from those rooms and the matching
  knowledge chunks. Documents, artifacts, space memory and private chats are
  out of reach. A malformed stored scope reads as the empty scope.
- **Registration modes.** `security.registration` (`open`, `invite_only`,
  `closed`) gates `POST /api/auth/register`, which runs in one transaction
  with first-account detection and the invite's redemption. SAML JIT, SCIM
  and admin-created accounts are gated by the IdP or an admin instead.

**Last updated 2026-12-21.** Checked against the Rust source and local documentation links. Runtime examples were not executed.
