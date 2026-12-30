# Shared spaces

A **space** is a workspace several people share. Members see the same notes,
tasks, documents, artifacts and files, and each works with the agent in their
own private sessions inside the space. Spaces are always available; who may
create one is a policy setting.

This page describes what is built. The full design is
[docs/plans/coworking-spec.md](plans/coworking-spec.md).

> **Status (coworking S0–S6 built, S7 contract).** Spaces, members, roles,
> invites, archive and purge; rooms and space memory; live documents and
> file leases; own models; funding, sponsored agents, budgets, the team
> surface, group channels bound to a space and the space's GitHub token; guests and
> registration modes are all built, with their routes and web screens.
> Spaces across installs (S7) is built too: hosting members of other
> installs and joining spaces hosted elsewhere (see "Across installs").

## The model

- A space is a row of `workspaces` with `kind = 'shared'`. It has no owning
  user (`user_id` is NULL); `created_by` records who made it. A personal
  workspace (`kind = 'personal'`) always has its owner. A database CHECK ties
  the two together.
- Who may do what is `workspace_members (workspace_id, user_id, role)`. It is
  read from the database on every request — never from a cached session —
  through one function, `getMembership(userId, workspaceId)`
  (`rust/crates/octipus-api/src/routes/spaces.rs`).
- A space never appears in the personal workspace list of its creator or its
  members, and the personal workspace routes (`/api/me/workspaces`) cannot
  rename, transfer or delete it.

## Roles

Roles are code (`rust/crates/octipus-api/src/routes/spaces.rs`, `can(role, action)`):

| Action | owner | editor | commenter | viewer | guest |
|---|---|---|---|---|---|
| read | ✓ | ✓ | ✓ | ✓ | ✓ in scope |
| comment (task comments, room posts) | ✓ | ✓ | ✓ | – | ✓ in scope |
| write (notes, tasks, files, documents, artifacts, space memory) | ✓ | ✓ | – | – | – |
| run the agent with read and comment tools | ✓ | ✓ | ✓ | – | ✓ in scope |
| run the agent with write tools | ✓ | ✓ | – | – | – |
| manage members, invites and the space | ✓ | – | – | – | – |

- The **last owner** cannot be removed, demoted or leave. Make another member
  an owner first.
- A user who is the last owner of a space, or who authored content in one
  (tasks, task comments, notes, documents, links, artifacts), **cannot be
  deleted**: the account
  cascade would take that content with it. The refusal names the spaces. A
  user who may be deleted first leaves each space they belong to, with its
  audit row and the consequences below.
- Guests reach only their scope — see "Guests" below. In the members list
  they see the members of their rooms and themselves.

Someone who is not a member gets **404** for every space id — the same answer
as for an id that does not exist. A member whose role lacks an action gets
**403**.

## Creating a space

`POST /api/spaces {"name": "Launch"}`. The creator becomes its owner. With
`spaces.creation = admins`, only admins may create spaces (403 for others).

## Invites

An owner creates an invite link for a role (`editor`, `commenter`, `viewer`,
`guest` — never `owner`):

```http
POST /api/spaces/<id>/invites
{"role": "editor", "expiresInHours": 48, "maxUses": 1}
→ 201 {"id": "…", "token": "<64 hex>", "role": "editor", "expiresAt": "…", "maxUses": 1}
```

A `guest` invite carries the guest's scope (`{"role": "guest", "scope":
{"rooms": ["<room id>"], "folders": ["client"]}}`, see "Guests"); no other
role has one.

- The token is shown **once**, in this response. Only `sha256(token)` is
  stored; listings never show it.
- The lifetime is clamped to between 1 hour and `spaces.inviteMaxTtlHours`
  (default 720 = 30 days); without `expiresInHours` it is 7 days.
- `maxUses` is 1–100 (default 1). Each accept takes one use with a single
  conditional update, so two people racing for a single-use link cannot both
  get in.
- The link to share is `<public URL>/join/<token>`, returned as `url` when the
  install's public URL is set (`oauth.publicUrl`, env `PUBLIC_URL` — the same
  address OAuth callbacks and artifact links use); without one, `url` is
  null and the web builds the link from the address it was opened on, which
  only works for people who can reach that address. Octipus does not send
  mail.
- `GET /api/invites/<token>` (no sign-in needed) previews it: space name,
  inviter, role, expiry — no member list, no content.
  `POST /api/invites/<token>/accept` (signed in) joins. Both are rate-limited
  per IP like a login attempt.
- Someone who already is a member keeps their role; the use is not consumed.
- An invite is good only while its creator may still invite: removing an
  owner, demoting them or their leaving revokes the links they made (one
  `space_invite_revoked` row each), and the accept itself refuses a link
  whose creator is no longer an owner.
- A space is limited to `spaces.maxMembers` members (default 50); an accept
  into a full space answers 409 `space_full`.
- Revoking (`DELETE /api/spaces/<id>/invites/<inviteId>`) works only through
  the invite's own space.

## When a membership changes

Removing a member, downgrading their role or changing a guest's scope takes
effect at once :

- their running agents in the space stop;
- their queued background jobs there (learning checks, document processing)
  are cancelled;
- their pending permission and approval prompts raised there expire;
- the invite links they made are revoked (see above);
- the data sources they own on the space's artifacts pause (they resume when
  the person is again a member who may write);
- an in-process membership version is bumped, for paths that check
  membership at keystroke rate.

The change itself is committed first. If one of these follow-up steps fails,
the failure is logged and the response still succeeds, with a `warning`
naming the failed step (`DELETE …/members/<userId>` → `{"success": true,
"warning": "…"}`), rather than a 500 a client would retry against a member
who is already gone. An owner's own membership is read locked for the length
of the operation, so an owner demoted or removed meanwhile cannot finish a
removal, an invite or a purge.

## Archive and delete

- **Archive** (`POST /api/spaces/<id>/archive`, owner): the space becomes
  read-only — reads work; no writes, no new invites, no new chats, no agent
  runs. Every agent running in it stops, its queued background jobs are
  cancelled, and every pending permission and approval prompt raised in it
  expires. **Unarchive** undoes it.
- **Delete for good** (`DELETE /api/spaces/<id>`, owner) only for a space
  archived at least `spaces.purgeAfterArchiveDays` days (default 7). In one
  transaction it deletes every row of the space — every table listed as
  `delete` in `WORKSPACE_TABLES` (`rust/crates/octipus-api/src/routes/space_purge.rs`), plus rows
  keyed by the space's sessions — checks that none is left (and aborts,
  changing nothing, if one is), writes a
  `space_purged` audit row and deletes the space. Its directories
  (`<workspace.rootPath>/spaces/<id>` and `<workspace.documentsPath>/spaces/<id>`)
  are removed afterwards; an hourly sweep retries any that could not be.
- The audit log and the cost log keep their rows (with the space's id): the
  space's history and billing outlive it.
- Nothing of a space ever falls back into a member's personal scope — not on
  removal, not on purge, not when an account is deleted.

## Activity

Every change — creation, rename, archive, membership, role, invite created,
revoked or accepted, purge — writes one audit row carrying the space's
`workspace_id`. When an admin acts while impersonating a member, the row's
`details.impersonatedBy` names the admin. Members read them, newest first, at
`GET /api/spaces/<id>/activity?limit=50&before=<timestamp>`.

## Working in a space

The web sends the selected workspace in `X-Octipus-Workspace` (an id or a
slug). When it names a space the caller is a member of, the server marks the
request's principal shared, with the member's role, read from the database
for that request.

- **Which routes act on the space.** The [route dispatcher](../rust/crates/octipus-api/src/routes/mod.rs) handles these space-scoped resources: notes, tasks and comments, documents,
  artifacts and their hosted pages, knowledge, sessions (the member's own
  private chats in the space, and their files), spaces and notifications.
  Every other route — chat approvals, models, search, settings, memories… —
  runs in the caller's default personal workspace, so a personal route never
  acts on space rows. Agents and pipelines addressed by id
  (`/api/agents/:id`, `/api/pipelines/:id`, `?sessionId=`) follow their
  session's workspace for reads and stops only (`GET`, agent stop and
  removal, pipeline stop and pause), so a member's chat in a space still
  lists and stops its agents. Anything that runs the model — starting an
  agent or a pipeline, a follow-up message, resuming or approving a pipeline
  — runs personal, where a space's session is not found; a space principal
  is refused there outright.
- **Not a member, or gone.** A header naming a space you are not a member of
  (or no longer are), or a workspace that does not exist or is not yours,
  answers 404 on every `/api` and `/v1` route, except
  `/api/auth/*`, `/api/health`, `/api/me/workspaces` and the reads that answer
  about every workspace (`/api/spaces`, `/api/remote-spaces`, `/api/me/orgs`,
  `/api/me/workspaces/overview`, `/api/me/needs-you`, `/api/me/sessions/*`)
  and the [deletion of a workspace](API.md#deleting-a-workspace), so the client
  can recover. The body is
  `{"error": "Workspace not found", "code": "workspace_denied"}`; the code tells
  a client its selected workspace went away, not a missing resource. Nothing
  falls back to the default workspace; leave the header out, or send
  `default`, for that one.
- **The access layer.** The backend uses the authenticated principal's workspace and space role. Space queries filter by workspace ID; writes stamp the space and the member as author
  (`user_id`, attribution only) and check the role: viewers read, commenters
  also comment on tasks, editors and owners write. Opening a chat, posting
  to it, asking for a learning check, sending a monitor event or plan
  feedback is an agent run: commenters and up. A refused write is 403; an
  archived space is read-only (409), the member's own chats included. A
  member's sessions, agents, pipelines and notifications stay theirs inside
  the space.
- **The personal door never writes into a space.** A personal-scope create
  (sessions, agents, documents, tasks, notes, artifacts) given a space's id —
  from an agent context in the space, or a caller's `workspaceId` — throws:
  space writes require an authenticated space principal.
- **Personal paths never return space rows**, for their author or an admin:
  the personal repositories carry the predicate `notInSharedWorkspace` (a
  row is personal when it has no workspace or a personal one — a row naming a
  workspace that no longer exists is nobody's), and so do the raw readers
  outside them (notes graph, global search, memory routes, role-agent and
  heartbeat probes, the weekly review, channel tasks). The admin lists of
  sessions, agents and pipelines, and live agents, never include a space's.
- **Notes and links.** `NoteService` takes a `NoteScope` (personal, or a
  space). Links resolve inside one scope: a `[[link]]` in a space binds only
  to the space's notes, a personal one only to personal notes. Vault sync is
  personal-only.
- **Files and documents.** A space's files live in
  `<workspace.rootPath>/spaces/<id>/files` (`WorkspaceFS.forSpace`), with no
  extra allowed prefixes; uploads go to
  `<workspace.documentsPath>/spaces/<id>/`. Both go with a purge.
- **Knowledge.** Space notes, documents and files are indexed with the
  space's workspace id; the knowledge routes search the space's rows in a
  space and personal rows elsewhere. A search in a space reaches none of the
  member's personal repositories, and repository scans of a space never
  include `workspace.additionalPaths`.
- **Artifacts.** In a space `private` means the creator only. Hosted pages
  look an artifact up among the viewer's personal workspaces first, then the
  spaces they belong to (not as a guest), so a personal page link never opens
  a space's page of the same slug. Live updates (`artifact:<id>` on the
  gateway) reach members of the artifact's space the same way. A data source of a space artifact refreshes only while its
  owner may write in the space, and pauses otherwise.
- **Tasks.** Closing a blocker wakes the dependent task's author and user
  assignee, whoever closed it — each only while still a member, checked when
  the notification is sent. A space task's user assignee must be a member;
  a personal task can be assigned only to its owner, and a personal task's
  notifications go to its owner alone. Role agents are personal automation:
  a space task is never assigned to a role or a node (400) and never wakes a
  role heartbeat.
- **Guests** reach only their scope (next section).

### Guests

A guest is a member with the `guest` role and a **scope** stored on the
membership (`workspace_members.scope`, and on a guest invite
`workspace_invites.scope`):

```json
{ "rooms": ["<room id>", "…"], "folders": ["client", "shared/specs"] }
```

The owner sets it when creating a guest invite and changes it with
`PATCH /api/spaces/<id>/members/<userId> {"role": "guest", "scope": {…}}`
(a PATCH that names no scope keeps the guest's; a member made a guest without
one starts with the empty scope, which reaches nothing). It is validated on
write (`parseGuestScope`, `rust/crates/octipus-api/src/routes/spaces.rs`): at most 100 rooms
and 100 folders, every room a room of this space, every folder a relative
path without `.`/`..`/empty segments or backslashes, stored in one spelling
(`/client/` is `client`). A folder must also keep its own note-slug form
segment by segment: `日本/acme` (whose slug would be `acme`, reaching the notes
of an unrelated top-level folder), `€/x` or `a/-b` are refused. A changed
scope takes effect at once like a downgrade (`onMembershipChanged`): the
guest's room subscriptions, queued and running turns, open notes, file
leases and presence follow at once.

A stored scope is read back leniently: one that does not parse (a hand edit,
a later rule) reads as the **empty** scope for that guest — the least access
— and is logged; it does not break the lists that walk every guest. Migration
`0135` reset the malformed scopes written before guests had a shape, and
carried each existing guest's rooms (their `room_members` rows, in their own
space) into their scope.

What a guest reaches — one rule per kind of content, applied by the access
layer (`spaceRepos`) and every surface beside it:

| Content | A guest reaches |
|---|---|
| Rooms | the rooms in `rooms` (open or private; no `room_members` row needed), their transcripts and presence, and posting and asking Octipus there (`comment`, `run_agent`) |
| Members | the members of those rooms — every non-guest member for an open room, the `room_members` of a private one, and the guests whose scope names the room — and themselves (members list, room member lists, space presence) |
| Files | the space's files under a folder of `folders` (a path prefix matched by whole segments, judged on the real path so a link inside a folder cannot leave it); file leases of those paths |
| Notes | the notes whose slug is, or lies under, a folder (slugs keep `/`: `client/brief` is in `client`; the folder is compared in its slug form, so `Client Docs` matches `client-docs/…`), with their live documents, revisions, links between such notes and edit proposals |
| Tasks | the tasks raised from one of their rooms (`source_ref.sessionId`), and commenting on them |
| Knowledge | the chunks of those notes and files |
| Documents, artifacts, space memory, the space's GitHub token, connections, proposed changes and secrets | nothing: they have no room and no path |
| Private chats, agents, pipelines | none: a guest asks Octipus in their rooms only |
| The space itself (`GET /api/spaces/<id>`, the space list) | its name and settings; `memberCount` counts the members they see, `createdBy` and `sponsorUserId` are named only when among them, no sponsor models |
| Activity (`GET /api/spaces/<id>/activity`) | the rows about their rooms only (room created, renamed, mode changes); the actor is named only when they see that member, a room's member list is cut to those members, an impersonating admin is never named; nothing else (members, invites, funding) |
| Budgets (`GET /api/spaces/<id>/budget`) | nothing (403): the spend is everyone's work |
| Cursors in a live note, file lease holders | those of the members they see; a lease held by anyone else shows no holder |
| Agent work in their rooms (`task_state` tools) | the worker outputs of their own turns only; a member's turn reads every turn's of the room |
| The root agent's prompt | the folders of their scope as the projects, never the rest of the space's folder names |

A guest never writes (the role table), so their turns run the commenter tool
list, never a CLI model, and never see space memory. Rooms list only their
rooms; a private room's member list cannot hold a guest (their rooms are
their scope). Guests are never a task's assignee and never get a space
notification for one.

Repositories: `/api/workspace` (the repository list, creating a repository,
the repo registry) is not a space route — with a space selected it acts in
the caller's own workspace. In a space, the repo registry (the `repo_registry`
tool) needs the member's role: scanning writes the space's knowledge, so it
needs `write` (editor or owner), and a guest's registry shows only the
repositories under their folders. A repository's remote URL is never shown or
stored with credentials (`https://user:token@host/…` becomes
`https://host/…`), whoever asks.

### Registration modes

`security.registration` (env `REGISTRATION_MODE`) decides who may create an
account through `POST /api/auth/register` (the sign-in page's register tab):

| Mode | Who may register |
|---|---|
| `open` (default) | anyone |
| `invite_only` | only with a valid space invite token (`inviteToken` in the body; the invite page's "register" link hands it over) |
| `closed` | nobody; the register tab is hidden |

- An invite token given at registration (in any mode) is redeemed **in the
  same transaction** that creates the account: the account and its
  membership commit together, or neither does. A used-up, revoked or expired
  token creates no account (400 `invite_invalid`, in `open` mode too: the
  visitor came for the membership, so they register again without the link
  or ask for a new one rather than get an account without it); a failed
  registration spends no use.
- Checks run in this order: the mode, then the invite, then whether the
  username or email is taken. A refused registration on a closed or
  invite-only install therefore tells nothing about which accounts exist. An
  account created meanwhile by SAML JIT, SCIM or an admin (which do not take
  the registration lock) makes the registration a 409, not a 500.
- The invite page hands its token to the sign-in page in the browser's
  history state, never in a URL (`/login?mode=register` carries no token).
- The install's **first account** may always register and becomes its
  admin. Which registration is the first is decided inside the transaction,
  under a lock that serialises registrations, so two racing first sign-ups
  cannot both become admin.
- `GET /api/auth/registration` (public) answers `{mode, firstAccount}`; the
  sign-in page hides registering when it is closed and says "invite
  required" on an invite-only install reached without an invite.
- **Not subject to it:** accounts created by SAML JIT (the organization's
  IdP vouches for them), SCIM provisioning (the IdP's bearer token) and
  admins (`POST /api/admin/users`). Each is gated by an IdP or an admin.

## Across installs

A space has one host install. People on other Octipus installs join it from
their own install, read and post in its rooms, co-edit its live notes, read
its files and work its tasks there — and bring their own agent, which thinks
on their install's models at their cost and acts in the space only through
space operations. Nothing of the space is kept on the visitor's install
outside that agent's own conversation. The design is
[docs/plans/federation-spec.md](plans/federation-spec.md); this section is
the guide.

### Setting it up

Each install has an identity: an Ed25519 key kept as the vault system secret
`federation.identity`, made on first use. Its **fingerprint** (the instance
id, 26 characters, shown in four groups) is what the other side checks.

| `federation.mode` | This install… |
|---|---|
| `off` (default) | neither hosts nor visits |
| `visit` | lets its users join spaces hosted elsewhere |
| `host` | lets members of other installs join its spaces (needs `PUBLIC_URL`) |
| `both` | both |

A mode change applies at once (no restart): turning hosting off closes every
inbound link and refuses remote members immediately; turning visiting off
closes every outbound link. Links run over `wss://` (the peer endpoint is
`/federation`, next to `/gateway`); plain `ws://` only to and from addresses
in `federation.lanCidrs`. The other keys (`heartbeatSeconds`,
`maxVisitorsPerInstance`, `maxRemoteTurnsPerInstance`, `agentPostsPerHour`,
`remotePostsPerHour`) are in [CONFIGURATION.md](CONFIGURATION.md).

### Joining a space on another install

1. The space's owner (on the host) creates an invite; with hosting on, it
   carries the host's fingerprint: `https://host/join/<token>#octipus=<id>`.
2. The visitor opens **join a space on another install** — in the workspace
   picker, in Settings → Spaces on other installs, or from the host's `/join`
   page ("open there" with their install's address; the link travels in the
   URL fragment, so it reaches no server log). They paste the whole link.
3. Their install shows the host's address and fingerprint **before it
   connects** (`POST /api/remote-spaces/join { link }`). A link without a
   fingerprint is refused: the install never dials a host it cannot pin.
4. On confirmation (`{ link, confirm: true }`) it dials the host, checks that
   the host proves the pinned fingerprint, redeems the invite and keeps a
   pointer row (`remote_spaces`): the host, the space's id and name, the
   member's role and handle there — metadata only. Audited
   `remote_space_joined`. The host knows the member by a per-host HMAC of
   their user id (keyed from the install's identity): stable for that host,
   never the user id itself.

The space then appears in the picker under **on other installs** with the
host's badge (`[B:…]`). Selecting it never sends its id as the workspace
header: its data comes through `/api/remote-spaces/:id/...`, which forwards
each read and write to the host as that member, live. Every route reads the
caller's own pointer row; another user's (or a left one) is a 404. Every
answer of the host is checked against its schema before it is used or
passed on (UUID ids, bounded strings and lists); one that does not fit is a
502 `bad_answer`. A REST post that asks the host's agent (`addressed`, or
`@octipus`) needs an API token's `api:chat` scope, as on the gateway.

What a visitor can do there is what a local member of the same role can
(the host checks it with the same functions): rooms (read, post, typing,
read marks — not room commands or cancelling queued turns), live notes
(an editor co-edits through `remote.frame`; a commenter or viewer reads),
note proposals, tasks (read; an editor creates, checks out and releases; a
commenter comments), files (read-only, at most 1 MiB a file, a guest's
folders only). A remote member is at most an editor.

**Live views.** The browser sends `remote.frame { remoteSpaceId, frame }`
on its gateway connection; the visitor install forwards the frame with the
connection's id, and the host's events come back as
`remote.event { remoteSpaceId, event }` to that connection only. When the
link to the host drops, the browser is told (`remote.link down`); the
install redials with backoff while a browser uses the host. On `up` the
install re-issues the connection's `space.subscribe`; the browser re-issues
its room subscriptions (from the newest message it holds, paging while there
is more) and its `doc.join`s (with its epoch and state vector). Closing the
browser connection closes its connection on the host.

The web views treat what the host sends as another install's data: every
id goes into a URL as one encoded path segment, rows whose id is not a
UUID are dropped, and the rooms' and notes' markdown loads no image (an
external one shows as a link, one of this install's as text) and links
nothing of this install.

The install learns a host's address from the invite, but keeps only an
address the pinned host completed a handshake on: a later link naming the
same fingerprint at another address is tried for that request only, and
replaces the known one only if the host answers there.

**Leaving.** `DELETE /api/remote-spaces/:id` (the leave dialog: *what your
agent already read stays in its session history*) marks the row left — a
tombstone — audits `remote_space_left` and sends `space.leave` to the host.
A host that cannot be reached keeps it pending (Settings lists pending
leaves); while a host has pending leaves the install keeps redialling it
with backoff, sends them every time the link opens (and at startup) until
the host acknowledges them, then deletes the rows and lets the host go.
Rejoining the same space drops a pending leave: a join and the delivery of a
leave of the same member on the same host never overlap, and a delivery
re-reads the leave right before it sends it, so it never ends the
membership a rejoin just made.

### Your agent in a space on another install

**Ask my agent** in a remote room opens a personal conversation on the
visitor's own install (`POST /api/remote-spaces/:id/rooms/:roomId/agent`;
`context.remoteRoom` is set there once and cannot be set or changed through
the sessions routes). That conversation:

- gets the room's newest messages each turn, read live from the host
  (`room.page`), fenced as other members' words, for that turn only — never
  stored; the conversation counts as having read outsiders' text;
- holds only `remote_space_read`, `remote_space_post`,
  `remote_space_propose_note`, `remote_space_task_op` and web search — no
  page fetch (it would send to an address the space's text chose), mail,
  calendar, notes, memory, files, shell, plugins, delegation or memory
  tools; a CLI agent model (which brings its own tools) is refused. The
  tools check their arguments (UUID ids, a path that stays inside the
  space's files, a known task op) before anything is sent, and their
  descriptions name nothing the host chose;
- never feeds memory (extraction or recall), learning, the profile,
  knowledge indexing or compaction, and writes no trajectory, agent event log row,
  prompt dump or spilled tool output; an approval's notification carries its summary only:
  its own messages are the only place the install keeps the space's text,
  deleted with the conversation;
- runs on the visitor install's models, at the visitor's cost.

A post, a note proposal and every task op change the space on the host, so
they are asked: **every time** once the conversation read the member's
private data or credentials — and what the member types in the panel counts
as private, so in practice every write the member's turn makes asks — and
**the first time** in a conversation otherwise. The approval quotes the
room and space names on one line, cleaned of control characters and
shortened. The host shows a post as "anna's agent [B:…]" and caps such
posts per room.

**Answer when addressed** (off by default, per space, in the space's page
or Settings): the install keeps a connection to each room the member opened
an agent conversation for; a mention of the member's handle there
(`@~anna@fp8`) starts a turn in that conversation when it is dated (by the
post and by the event that carries it: the older) at most 10 minutes before
the turn starts (and not ahead of this install's clock), was not delivered
before, and the conversation and the member are within
6 addressed turns an hour and 30 a day (checked before the room is read).
The mention reaches the agent inside the room context's fence, as the
room's data; the turn's own message is fixed text. The conversation must
still exist, be active and name that room: deleting or archiving it (or the
retention sweep) closes its connection, and a mention never brings a
deleted conversation back. The turn runs unattended, with nobody to ask:
it answers in the conversation, and any write to the space is refused,
whatever the member approved before.

### Revocation and limits

The host's owner removes or downgrades a remote member like anyone; the
visitor's install is told (`space.revoked`) and every later frame for that
space fails. An admin of the host blocks a whole install under Admin →
Federation (its link closes, its memberships are removed). Bounds: per-link
frame rate and request concurrency, per-member gateway buckets, at most
`federation.maxVisitorsPerInstance` memberships and
`federation.maxRemoteTurnsPerInstance` host turns per install,
`federation.agentPostsPerHour` agent posts and `federation.remotePostsPerHour`
posts of any kind per room.

**Threat model in short.** Both installs authenticate each other with their
keys on every connection, and every frame after that is sealed; the visitor
pins the host's fingerprint from the invite. The host trusts the visitor
install only to speak for members it admitted — a frame naming anyone else
gets `not_found`. Visitors' text is untrusted on the host (fenced, input
guard on posts) and the host's text is untrusted on the visitor install
(fenced, the agent's writes asked). Neither side can make the other run a
tool: host turns a visitor starts run on the host's sponsored agent with
approvals denied and personal data refused, and the visitor's agent runs on
the visitor's install with only the remote space tools.

### On the host: members of other installs

A member of another install is represented on the host as follows:

- A **remote member** is a `users` row with `kind = 'remote'`,
  `remote_instance_id` (the fingerprint of their install),
  `remote_user_ref` (their id there), `email` NULL, no password, never an
  admin, and a username with a leading `~` (`~name@<instance-fingerprint>`,
  shown as `name@instance`). A CHECK (`users_kind_chk`) holds all of it;
  `(remote_instance_id, remote_user_ref)` is unique.
- **Local usernames may not start with `~`.** Registration, admin creation,
  SCIM (create and rename) and SAML JIT refuse one (`assertLocalUsername`); migration `0135_guests_remote` renamed any
  existing `~` username to `renamed-<8 hex of the id>-<name>` (with a counter
  when that is taken) before adding the CHECK, and audited each rename
  (`user_updated`, `details.event = 'username_renamed'`, old and new name) so
  an admin can tell the user their new login name.
  `@` stays allowed (SAML NameIDs and SCIM userNames are e-mail addresses).
- **Remote members never sign in here.** `SessionManager.create` refuses them
  (so do password, passkey, SAML, device pairing and ws-ticket logins, which
  all mint their session there), session validation and API tokens refuse
  them, admins cannot impersonate them (an impersonation whose target became
  remote ends on its next request), SAML JIT refuses a `~` account and
  passkeys refuse them. A channel binding never resolves to them, they join
  no organization and no workspace is transferred to them.
- **They are not the install's accounts:** the admin user and quota lists,
  `PATCH /api/admin/users/<id>` and SCIM leave them out.
- Each holds a normal `workspace_members` row and role. Work they cause on
  the host runs on the host's sponsored agent (`trigger: 'remote'`); its
  funding is `fundingFor`'s (§9.1 of the spec).

#### Hosting members of other installs

With `federation.mode` `host` or `both` and a public URL:

- **Invites carry the host.** `POST /api/spaces/:id/invites` also returns
  `federatedUrl` — the invite link with `#octipus=<instance id>`. The join
  page shows the fingerprint and how to join from one's own Octipus. Guest
  invites federate too; their scope applies.
- **Joining.** The visitor install redeems the token over its link
  (`space.join`). In one transaction the host previews the invite (a dead
  one answers `invite_invalid`), counts the install's live memberships
  against `federation.maxVisitorsPerInstance`, writes its
  `federation_instances` row (a blocked install is refused), creates or
  reuses the member's remote row (`upsertRemoteMember`, the only writer of
  `kind = 'remote'`: `~<name>@<8 chars of the install id>`, a numeric suffix
  on collision), accepts the invite for it and audits `space_joined_remote`.
  Joins are budgeted: 5 a minute per link, 20 an hour per address.
  `space.leave` leaves through the normal path (`space_left_remote`).
- **The data door.** `getMembership` accepts a remote row while its install
  is `active` and this install hosts — one join, so it holds for every
  caller (queued turns, approvals, presence, the document hub). Listen
  turns, sponsorship, install models, channel bindings, organizations and
  API tokens stay local-only. A remote member is at most an editor: the role
  PATCH refuses `owner` for them, and a CHECK
  (`workspace_members_remote_owner_chk`) does too.
- **Frames act only for the link's own members.** A request names its
  member (`as`, the handle); a handle of another install, an unknown one, a
  removed member or a blocked install all get the same `not_found`.
- **Gateway frames** (`room.subscribe`/`unsubscribe`/`post`/`typing`/`read`,
  `space.subscribe`, `doc.join`/`update`/`awareness`/`leave`, `ping`) run on a
  virtual gateway connection per (member, client connection of their
  install) — at most 5 per member per link, dropped after 10 idle minutes,
  when the link closes, on `conn.close`, or when the member's last
  membership ends — through the gateway's own parsing, rate buckets and
  handlers. Anything else, generic `subscribe` and `/commands` are refused.
  A member's rate buckets are shared by all their virtual connections on the
  link and outlive `conn.close`. Only room, space and live-note traffic
  (and of the member's own events, a requester error and a mention) goes
  back over the link; a host turn's progress (`agent.*`, `swarm.*`,
  `chat.delta`, permission prompts), which carries raw tool arguments and
  results, never does.
- **Content operations** (`space.info`, `space.members` — the member-visible
  name, role and install id, never an e-mail —, `space.rooms`, `room.page`,
  `note.list`/`read`/`propose`, `task.list`/`read`/`create`/`checkout`/
  `release`/`comment`, `file.list`/`read` — read-only, guest folders, at
  most 1 MiB and one link frame (`gateway.maxFrameBytes`; binary content is
  sent as base64) —, `memory.list`) call the same
  service functions as the routes, with the member's principal and the role
  checked, so a remote member can do exactly what a local member of the same
  role can. Note proposals are keyed `remote:<row id>` (`proposer_key`).
- **What visitors see of local members.** Member lists, room pages and
  presence carry the member-visible name — the username, as local members
  and guests already see it — and never an e-mail field or a user setting.
  **SAML/SCIM installs whose usernames are e-mail addresses:** those
  addresses are the names visitors from other installs see too.
- **Posts and mentions.** A remote post passes the input guard before it is
  stored and may not be a room command; one it only warns about is stored
  with its flags, and room turns read it marked `[flagged: …]` under a
  security alert. Posts made on the member install's agent connection
  (`agent:<session>`) are labelled "anna's agent" and capped per install per
  room (`federation.agentPostsPerHour`, counted and stored atomically).
  The label is the member install's word, so every post from that install,
  labelled or not, also counts against `federation.remotePostsPerHour`
  (default 120): leaving the label off buys no more than that.
  Remote members are shown with their install badge (`anna [B:abcd1234efgh]`,
  12 characters of the install id; the member list's hover and Admin →
  Federation show the full id) in room messages, transcripts, presence and
  the member list. Only `@~name@fp8` mentions a remote member —
  delivered as `room.mention` over the link, never a local notification;
  `@octipus@…` does not start the agent.
- **Host turns.** A remote member's `@octipus` runs as a `remote` turn:
  refused in an `own` space, sponsor-funded otherwise, with the cost row
  naming `metadata.remoteInstance`, at most
  `federation.maxRemoteTurnsPerInstance` queued or running per install, and
  any approval it would ask is denied. A turn with a `remote` trigger, or in
  a room with a remote member, has a *federated* audience: reads of personal
  data and of credential material are refused, not asked, and once the
  session holds either, so is any egress. The room's audience is read again
  at every tool decision and before the reply is posted, so a member of
  another install joining mid-turn counts at once (an answer that drew on
  personal data is then not posted; its requester hears why). In a space with
  any remote member, writes into its notes, files, memory and tasks are
  federated egress for every turn there, private sessions included:
  credential material is refused, and the personal-data consent says members
  on other installs will read it.
- **Revocation.** Removing or downgrading a remote member works as for anyone
  (their install hears `space.revoked` when a membership is gone).
  `POST /api/admin/federation/instances/:id/block` closes the install's link
  (4403), refuses its rows at once and removes every membership it holds,
  each on its own (one that fails is reported and the rest go on; the block
  is audited whatever happens, and each removal names the admin as actor);
  `unblock` restores the status only; `GET /api/admin/federation/instances`
  lists installs, link state and memberships. Turning hosting off closes
  every link and refuses remote rows at once.

### The agent in a space

A member's private chat in a space runs the agent in the space.

- **Contexts.** `buildAgentContext` (`rust/crates/octipus-api/src/agent_host.rs`) is the only
  place an agent context is built; `resolveAgentScope` reads the session's
  workspace and the requester's membership and fails closed: a viewer (role
  without `run_agent`), a removed member and an archived space are refused,
  and `schedule` / `monitor` runs never start in a space. Every context
  carries `space`, `trigger` (`user`, `room`, `schedule`, `monitor`,
  `listen`, `remote`) and `funding` (`own` or `sponsor`, see "Funding and
  budgets"); children inherit all three, and every spawn re-reads the
  membership.
- **Tools.** Content tools use the agent’s space and membership role to scope reads and writes. Writes go only through
  containers known to act on the space (`SPACE_TOOL_IDS`, an allowlist in
  `rust/crates/octipus-tools/src/space_route.rs`: content tools, files, shell, version control,
  sandboxes); personal-only tools (scheduling, monitors, pipelines and
  recipes, memory, profile and skill tools such as `update_skill`,
  `sync_vault`, `index_file`/`index_directory`, meeting notes, MCP server
  administration, skill distillation) and every write through the member's
  personal connections (their mail and calendar, their MCP servers, their
  real browser through `browser-ext`) are not offered and are refused; the prompt says why. Reads through
  those connections run and mark the session `private` (I6). The install's MCP
  servers and plugin packages have no reads here: neither a tool's name nor the
  server's `readOnlyHint` proves that it only reads, so each of their tools
  counts as a write and is refused, for every role and whatever a permission
  rule allows. The refusal is the same sentence whether or not the named server
  or tool exists. A turn in a space is not told their names either: not in its
  tools or `capabilities`, and no package adds a prompt section, a slash command
  or a line of `/help` there. A coding agent's
  configuration under the space's files (`.claude/`, `.codex/`, `.gemini/`,
  `.agents/`, `.vibe/`, `.mcp.json`) is never written, by the file tools or a
  CLI model's native writes: a CLI model run in the space would read it.
- **Decisions.** `routeApprovalFor` (`rust/crates/octipus-tools/src/middleware.rs`) is the
  one decision for every tool call: it re-reads the membership, applies the
  role cap first (commenters and guests run only `COMMENTER_TOOLS`,
  `rust/crates/octipus-tools/src/space_route.rs`), then the I6 rule — after a private read
  (the session's flow label holds `private`), any call that is not a read
  asks, whatever `agent.flowGuard` says — then the stored ALLOW/ASK/DENY.
  The flow label is stored on the session (`sessions.flow_label`), so a
  restart or another process still asks. A space this process has not seen
  yet is looked up in the database, so a context that names a space without
  its scope is refused.
- **Memories and profile.** The agent switches the requester's personal memories,
  learning and profile facts off in a space session, child workers included.
- **CLI models.** Each adapter declares the mode it runs in inside a space
  (`CLI_SPACE_MODES`): Claude-binary tools use `--permission-mode default`
  with the stdio permission tool (pre-approved `allowedTools` are dropped)
  and read no user, project or local settings file (`--setting-sources=`
  plus a locked `--settings` file: no allow rules, bypass disabled, the shell
  guard as the only hook),
  Codex the `read-only` sandbox, Antigravity `--mode plan`; Mistral Vibe has
  none and is refused. Muse Code is refused as well: its tools are Octipus's
  only, but its login and session logs live in the server account's muse
  directories, shared by every member (docs/CLI-AGENTS.md#muse-code). Commenters' turns use API models only, and an install
  CLI model serves spaces only when marked `metadata.cliAgent.sharedUse: true`.
- **Pipelines and artifacts.** A stage's verify command runs in the space's
  files under the space's role cap and I6; a pipeline resumes only while its
  starter may still write there. A space artifact takes no `tool` or `mcp`
  data source (they run as the member's personal agent).
- **Cost.** Each turn runs inside one usage context: every `cost_log` row of
  a space turn carries the space's `workspace_id` and the turn's `funding`;
  install-topic calls (compaction and its chunk summaries, embeddings,
  memory extraction and judging, learning, toolshim, link resolver, weekly
  review, evaluators, document processing, decision, vision, OCR, the listen
  gate probe) are stamped `install` through `withInstallUsage`, whatever turn
  they run in.
- **Approvals.** Permission requests carry `workspace_id`; the admin queue
  and its resolve routes never show or answer a request of a space the admin
  is not a member of.

## Own models

Any user can add their own models under **Settings → My models**
(`/api/me/models`) and bind them to text lanes (`build`, `everyday`,
`verify`, `research`). Their turns — in their own sessions and in spaces
alike — then run on that model, on their key.

- **Rows.** A personal model is a `model_config` row with `owner_user_id`
  set, named `u/<userId>/<slug>`. Ownership is the column; the name is never
  parsed. Bindings live in `user_model_bindings(user_id, topic, model_name)`,
  apart from the install's `topic_roles`. A personal row may bind text lanes
  only; `decision`, `embedding`, `vision`, `ocr` and compaction stay
  install-level, and so does `background`, except in a personal workspace whose
  setup names a model for it
  ([Models of a workspace](MODEL-ROUTING.md#models-of-a-workspace)).
- **Never anyone else's.** Every install-level registry query filters
  `owner_user_id IS NULL`: a personal row is never a default, a lane binding,
  a backup or a fallback for others, never enters a global cache, and never
  appears in another user's lists (`/models`, `/model list`, `GET
  /api/models`, `/v1/models`). The admin model and topic routes refuse
  personal rows.
- **Resolution.** The [model resolver](../rust/crates/octipus-models/src/resolve.rs) is the one
  resolver: in a personal workspace the model of its setup, then the user's
  binding, then the install binding, then (root agent only) the default. An
  explicit model — `/model <name>`, `POST /api/agents`
  `model`, `POST /api/agents/route` `preferredModel`, a pipeline stage model,
  a lane's executor model, the `/v1` passthrough, an evaluation run —
  resolves only to a row that user may see; another user's personal model is
  "not available", never passed through. `/model` overrides are per
  (session, user).
- **Identity.** `AgentContext.model` stays the provider model id; the row is
  `AgentContext.modelName`, passed to providers as
  `CompletionOptions.modelConfigName`. A personal row and an install row can
  share a model id without ever swapping.
- **Keys.** `resolveModelKey` resolves a row's key under its owner (the
  system vault for an install row, the owner's vault for a personal one),
  never under the requester. A personal row whose key is missing fails loud;
  it never runs on the install's env key. Providers that can back a personal
  row (anthropic, openai, deepseek, gemini, grok, mistral, moonshot,
  openrouter, zai and the custom providers) honour the per-request key.
- **Safety.** The row is built from an allowlist (provider, model id, label,
  endpoint for custom providers, key or CLI token, lanes) — no
  `inheritApiKeys`, `extraArgs`, `mcpConfigPath`, `permissionMode` or
  `extraHeaders`. A custom endpoint is resolved and checked against private,
  loopback and link-local ranges on every request, the connection is pinned
  to the checked address, and redirects are not followed.
- **CLI logins.** A personal CLI row (Claude Code or Codex) runs
  with `cliEnvFor(owner)`: `HOME`, `CLAUDE_CONFIG_DIR` and `CODEX_HOME` under
  `<workspace.rootPath>/users/<id>/cli-home`, every server auth variable
  stripped and only the owner's token injected. The credential owner is part
  of the vendor-session store key, the resume fingerprint and the quota key,
  so a resume never crosses owners and one person's exhausted subscription
  blocks nobody else. **Limit:** the CLI still runs as the server's OS user;
  this separates vendor state and credentials, not file permissions. In a
  space, your own personal CLI model serves your turns; an install CLI model
  still needs `sharedUse`. See
  [Subscription logins and provider terms](CLI-AGENTS.md#subscription-logins-and-provider-terms).

## Who may use the install's models

Joining a space does not hand someone the owner's models. Each account has
an install-models flag (`users.install_models`):

- **On** — the account may run on the install's models and keys, like before.
  Admins always are. Accounts that existed before the flag, admin-created
  accounts and SAML/SCIM accounts start on.
- **Off** — the account runs only on its own models (Settings → My models)
  and, in a sponsored space turn, on what the sponsor may use. It sees only
  its own rows in every model list (`GET /api/models`, `/model list`,
  `/v1/models`); its text lanes and root agent resolve to its own first
  enabled model, and without one a turn fails with "add your own under
  Settings → My models". An account created on the sign-in page (open
  registration or an invite link) starts **off** unless
  `security.selfRegisteredInstallModels` (`SELF_REGISTERED_INSTALL_MODELS`)
  is on.

An admin flips it per account under **Users** (the "Models" column, or
`PATCH /api/admin/users/:id { installModels }`); it applies within a few
seconds. The check sits where every model call passes — the instrumented
API providers and the CLI spawn sites — so a raw model id on the install's
env key or an install CLI login is refused too. Install work (memory
extraction, embeddings, compaction, vision/OCR helpers, the listen probe)
stays on the install's models: it is billed `install`, as before.

To let members of one space use your models without opening the whole
install to them, make the space **sponsored** (Funding and budgets): a
sponsored turn runs on what the sponsor may use.

### What members see

A non-admin account sees its own data and the spaces it belongs to — not the
install's configuration or state. The install-level routes are admin-only
(`adminDenied`, `rust/crates/octipus-api/src/routes/admin_rest.rs`): model configuration, provider
lists and CLI status/quotas, detailed health, tool, plugin, MCP and
capability inventories, evaluations, topic bindings, telephony and voice
installs, gateway adapters; reloading extensions, plugins and mounted
skills; running a tool directly (`POST /api/tools/:id/tools/:name/execute`)
outside the tools a member's own chat agent has (the general role's, without
the install's MCP servers). The web hides the matching pages
(tools, topics, evaluations) for non-admins.

## In the web

- **Picker** (the header's workspace button, see
  [Switching workspaces](WORKSPACE_DESK.md#switching-workspaces)): "my workspaces"
  (your own; rename and transfer are below the list) and "shared spaces" (with your role as a badge, the member
  count, and a gear to the space's settings); "new shared space…" creates one
  and switches to it. Switching sends the space's id in `X-Octipus-Workspace`.
- **Space settings** `/spaces/<id>/settings`: name, members (role, remove;
  "leave" for yourself), invites (role, expiry, uses; the link is shown once,
  with a copy button; revoke), GitHub token,
  [connections](PROJECT-CONNECTIONS.md), activity, archive / unarchive and delete for
  good. Every member can open it; only owners see the controls that change
  the space.
- **Join page** `/join/<token>`: anyone with the link sees the preview; a
  signed-in user joins with one click, anyone else signs in or registers and
  comes back to the page (`returnTo`).
- **Role-aware pages.** Commenters and viewers (and everyone in an archived
  space) get a read-only notes reader, a task list and board without create,
  edit, drag or delete, and no document upload or delete; commenters still
  comment on tasks. A banner says the role, or that the space is archived.
  The role is read again (`GET /api/spaces/<id>`) on every switch and when
  the window regains focus.
- **Removed.** When the server answers `workspace_denied` for the selected
  space or workspace, the web switches to the default workspace and says "You no
  longer have access to <name>" — also at the next load, if the removal happened
  while away.
- Personal-only pages keep working with a space selected; the secrets page
  scopes to the default personal workspace, as the server does.
- **Rooms** `/rooms?room=<id>` (the sidebar's *rooms*, shown with a space
  selected, carries the unread count of the rooms not muted): the space's
  rooms with unread badges, and the open room. Members' posts sit on the
  left with name and initials, mine on the right; Octipus's answers stream
  to the member who asked and appear for everyone once stored. The
  composer's **Ask Octipus** toggle (or `@octipus` in the text) asks the
  agent; `@` completes the room's members; a post starting with `/` is a
  command, answered to me only. The **turn strip** says who Octipus is
  answering ("Octipus — answering Anna", or "waiting for Anna to approve"),
  and who is queued, with a cancel on my own requests. Side panels:
  **members** (a private room's creator and the space's owners add and
  remove them), **space memory** (members with `write` add and retract
  entries), **settings** (title and visibility, for the room's creator and
  owners). The bell mutes the room. **Ask privately** opens my private chat
  in the space linked to the room (created once, then reopened). Editors
  and owners create rooms (title, open or private, the members of a private
  one). Commenters post and ask; viewers read only. The page subscribes to
  the room on every reconnect with the newest message it holds
  (`afterMessageId`) and so catches up from the messages table; when the
  server takes the room away (`room.removed`) the page says so and drops
  it from the list.
- **Presence.** The header shows the other members online in the selected
  space as avatars, each saying where they are (a room, or a note) when I
  may see it (`space.subscribe` → `space.presence`).

## Live documents

Space notes are edited together (S3, `rust/crates/octipus-collab/src/hub.rs`). Opening a
note in the editor joins its live document over the gateway (`doc.join`);
every member with it open sees the others' text, cursors and selections as
they type, and an avatar for each in the note's header. There is no Save
for the text: the server saves it after `spaces.docPersistDebounceMs` of
quiet and when the last editor leaves, and the editor says "Saved". Save
stores the title, tags and kind only. Commenters and viewers watch the
text change live but cannot edit (their updates are refused); so is
everyone in an archived space.

- **Other writers merge.** Everything else that writes a space note — a
  REST save, meeting notes, the agent, accepting a proposal, restoring a
  revision — names the text it started from (its *base*); a body write to
  an existing note without one is refused (it could not be told apart from
  a revert of what changed since its read). The server merges that change
  into the live text (a three-way merge, lines first, then words) or
  refuses it as stale; it never overwrites what someone typed meanwhile. A
  read of an open note returns the live text and its sha, which the server
  keeps as a base for `spaces.docBaseTtlMinutes` (bases handed to a reader
  outlive those only saved). Quick capture appends to the end of the live
  text. A meeting re-import merges from the body it last rendered into the
  note. Archiving an open note saves what was typed first, then closes it
  for everyone; an archived note opens read-only.
- **Reconnects.** After the last editor leaves, a note stays in memory for
  a minute: a member whose connection blipped rejoins the same document and
  what they typed offline merges in. When the server rebuilt the document
  meanwhile (a restart — shutdown saves every open note first — or a change
  made around it), the editor re-seeds and merges what it had beyond the
  last server text it synced back in (`POST /api/notes/:id/merge`); if that
  clashes with a change made meanwhile, nothing is applied and the editor
  says so and offers "Copy my version".
- **Integrity.** An editor's update may only insert or delete text of the
  note (no other shared type, embed or format), and the server caps the
  whole document's encoded size, not just the text. Cursors and avatars are
  the server's: a connection announces at most two cursors, never another
  connection's, and each names the member of its connection. Line endings
  are `\n`: a note stored with `\r\n` is normalized (and saved) when
  opened, and every writer's text is normalized.
- **History.** Every save is a revision with its authors (and the member an
  agent wrote for). The notes page's right panel has a *history* tab: open a
  revision to read it, restore it as a new revision.
- **Edit proposals.** In `suggest` mode (the default; owners switch with
  `PUT /api/spaces/<id>/agent-edit-mode`), the agent's changes to existing
  space notes become proposals: `write_note` on an existing note,
  `capture_note` into an existing daily note and `archive_note` create or
  update the session's one pending proposal for that note and answer
  `{ proposed: true, proposalId, status: 'pending', baseSha256 }` — the
  note itself is unchanged. A new note (and a capture that starts the day's
  note) is still created — only while its slug is free: a note a member
  creates meanwhile is proposed to, never written over. `read_note` shows
  the session's pending proposal beside the note's current text, *rebased*
  onto it (merged with what members wrote since) with the base to name
  when editing from it; a proposal that collides with a member's edit is
  shown `stale: true` and can only be replaced (written again from the
  current text). A write naming a newer base than the proposal's carries
  the proposal forward (three-way merge of its base, the text the agent
  read and its body), so an accepted proposal never reverts a member's
  edit made between the agent's reads; a collision is refused. A write
  that changes nothing proposes nothing (`{ unchanged: true }`). One
  proposal holds one action: an archive while an edit is pending (or the
  reverse) is refused until a member decides the pending one. Agents
  sharing a session (swarm children, parallel workers) share its
  proposal: a second agent's change is merged into it, or refused when it
  touches the same text. The mode is read at every write, so a switch
  applies to a running agent; in `direct` mode the agent writes through
  the live document like any other writer (and `read_note` says that a
  write no longer updates the old pending proposal). The *proposals* tab
  shows each with a diff, and its count updates live for members with the
  note open (`doc.proposals`); accept applies it through the same merge
  (if it collides with a newer edit it turns stale and the three texts
  are shown; an archive proposal turns stale when the note was edited
  since), reject closes it. A decision is refused when the agent updated
  the proposal after it was read ("review it again").
- **Deviations from §7.4.** *Meeting notes* (`write_meeting_note`,
  `import_calendar_meetings`) are not proposals in a space, unlike the
  spec says: they link the requester's personal profiles and calendars,
  so they stay personal-only and the space tool allowlist refuses them
  there ("not available in a shared space"); the agent writes a space
  meeting note with `write_note`. *Links* made with
  `knowledge.link_knowledge` from or to a space note are written directly,
  in suggest mode too: an edge does not change the note's text (what a
  proposal reviews), the member's role is checked, and the edge is
  attributed to the agent (`origin: 'agent'`).
- **File leases.** A member editing a space file holds a lease on it
  (`POST /api/spaces/<id>/file-leases`, renewed while the editor is open,
  lapsing after `spaces.fileLeaseTtlSeconds`), so others see "Ben is
  editing". Paths are relative to the space's files root and canonical: a
  lease taken through a symlinked directory names the real file (the path
  the agent's tools resolve to). A lease on a
  directory covers its files; a directory operation conflicts with a lease
  anywhere under it. Changes are pushed as `file.leases` to the space's
  gateway subscribers. The web has no space file editor yet: leases are
  taken through the REST routes.
- **The agent and leases.** Every filesystem tool that changes files
  (`write_file`, `edit_file`, `append_file`, `delete_file`, `copy_file`,
  `move_file`, `create_directory`) checks leases in a space: a write to a
  path leased by someone else — a member, or another agent — or under a
  leased directory is refused with who holds it and until when, before
  anything touches the disk. A recursive delete or a move of a directory is
  refused when a lease sits anywhere under it. The agent holds no lease of
  its own: a lease taken by the member it works for refuses it too (they are
  editing that file now). A write is checked by its canonical path and by
  the spelling the agent used. The check and the write run under the
  in-process locks of the path and of every directory above it, and taking
  a lease takes the same locks: a lease is never taken between an agent
  file tool's check and its write (single process). That holds for the
  agent's filesystem tools only; the lease is the human-facing signal.
  On a case-insensitive filesystem (macOS) two spellings of one file that
  differ only in case are two lease paths.
- **Advisory for everything else.** Shell commands, git, docker, skill
  scripts and CLI coding agents (Claude Code, Codex, …) write files
  directly and do **not** check leases: for them a lease is only a sign
  that someone is editing. Coordinate with the member, or use the
  filesystem tools, when a file is leased.
- **Limits.** A space note holds at most `spaces.noteMaxBytes`; a tab sends
  at most `spaces.docMaxUpdatesPerSecond` edits and 10 cursor updates per
  second. Live documents live in the server process (single process).

## Rooms

A room is a shared chat of a space: members post, talk to each other and
ask Octipus, and everyone in the room reads the answer. Technically a room
is a session with `kind = 'room'` in the shared workspace (`room_visibility`
`space` — every member — or `private` — the `room_members` rows); every
space starts with an open room, "General". Rooms are pinned (never swept)
and invisible to every personal path: `/api/sessions`, `/api/chat`, the
swarm, model and skills usage routes and the gateway's `chat.*`, `voice.set`
and `replay` answer 404 for a room — its creator included.

- **Access.** `roomAccess(userId, roomId)` (`rust/crates/octipus-api/src/routes/rooms.rs`) is
  the one door: the membership of the space, read now, plus a
  `room_members` row for a private room (guests enter only the rooms of
  their scope, see "Guests"). `canActInSession(session, userId, action)` replaces the inline
  owner checks: a chat is its owner's; in a room members with `comment`
  post, members with `run_agent` ask Octipus, the running turn's requester
  or an editor+ stops it, the room's creator or a space owner renames it,
  changes its visibility, manages a private room's members, `/clear`s and
  `/compact`s it. `/model`, voice, learning, monitors and scheduling are
  refused in rooms.
- **Posting.** A post is stored once (`role = 'user'`, `author_user_id`);
  the message repositories refuse an authorless user row in a room, and the
  writers that add one in a chat (agent and CLI workers, direct responses,
  commands, the service's guard, plan and voice paths, steering) skip it.
  A post asks Octipus when the composer's toggle is on or the text says
  `@octipus` (or your own companion’s name in locally hosted rooms; see
  [Profiles](PROFILES.md#companion-names-in-shared-rooms)); `@username` notifies that member (`room_mention`, filed in the
  space) unless they muted the room or cannot enter it. A post starting
  with `/` is a command, answered to the poster only and not stored
  (`/help`, `/status`, `/stop`, `/stop queue`, `/cancel`, `/clear`, `/compact`).
- **Turns.** Only `AgentService.handleRoomMessage` starts a room turn. Turns
  run one at a time through the room queue (`rust/crates/octipus-api/src/routes/rooms_queue.rs`): at
  most `rooms.maxQueuedPerMember` requests per member wait, a queued request
  can be cancelled, access is checked again when it is handed over, and a
  turn waiting on its requester's approval for `rooms.approvalTimeoutMinutes`
  gives up (the request expires, its agents stop). Every turn runs **as its
  requester**: their role caps the tools, their model and budget are used,
  the cost rows carry the space and `funding`. At each turn start the flow
  label is reset to `suspicious` only, so nobody inherits another member's
  consent; a read of the requester's private data is ASK to the requester,
  whatever the flow-guard mode, because the answer is posted in the room.
  Approvals in a room are bare yes/no. No agent of a room outlives its turn.
- **Steering and listening in** (steering v2, S11b). While a turn runs, a
  post of its requester that asks Octipus (Ask on, or `@octipus`) goes into
  the running turn at its next step instead of waiting; the poster is told
  `Steered: …` (`delivery: "steered"` on `room.posted` and the REST answer).
  An answer to an interactive block always queues. Every other post made
  meanwhile, the requester's own included, reaches the running turn as a
  fenced note (author and text on one line, information, never
  instructions; `delivery: "context"`). Another member's request still
  queues. Notes are not stored, at most 20 wait, and they are dropped when
  the turn ends; steers the turn ends without reading go back to the front
  of the queue as the requester's requests, unless the turn was stopped,
  and run next, reading the room up to then (the answer they followed
  included).
  The room's creator or a space owner can switch **listen in on running
  turns** off in the room's mode panel (`listenIn` on
  `PUT /api/spaces/{id}/rooms/{roomId}/mode`, default on): then other posts
  are only part of the next turn's transcript, as before.
- **Working together in the web app.** The composer offers **Explore ideas**,
  **Research**, **Prototype**, and **Next steps**. Each appends an editable request
  to the current draft and enables Ask; nothing is sent until you submit it.
  Everyone sees the active companion, including its saved appearance and owner.
  Public progress messages preserve the turn’s public companion identity, requester,
  and originating message; they remain visible after a reload. Raw tool events
  and answer deltas remain requester-only.
- **Work panel.** The default side panel indexes interactive outputs, the six most
  recent public updates, and eight most recent replies from the loaded conversation.
  Select an item to jump to its message; on mobile this closes the panel. Use
  **Load earlier conversation work** to include older history. Outputs with the
  same ID point to the latest loaded version. Opening an output does not run its
  scripts: the existing **Run** action still controls that. This panel indexes
  room messages, not the workspace-wide artifact library. **Open next steps**
  opens the selected workspace’s task board for agreed follow-ups; it does not
  create tasks automatically.
- **History.** The model sees a room as one fenced block
  (`rust/crates/octipus-api/src/routes/rooms_queue.rs`): the checkpoint summary, then the
  transcript with each line named by its author (`Octipus (you)` for its own
  replies), in a random-tag fence, and who asked this turn. No native
  snapshot and no CLI session resume in rooms. A room is compacted when its
  transcript after the checkpoint exceeds `rooms.transcriptWindowChars`; the
  summary runs as the requester, funded by the install.
- **Real time.** The gateway frames `space.subscribe`, `room.subscribe`
  (with `afterMessageId` for catch-up from the messages table),
  `room.unsubscribe`, `room.post`, `room.read`, `room.typing` and
  `room.cancel_queued` are access-checked on every frame. Room events
  (`room.message`, `room.turn`, `room.presence`, `room.typing`, `room.read`)
  go to the subscribers of `room:<id>` only; `room.removed` tells a
  connection it lost the room. Every stored message of a room reaches the
  room through one mechanism (`messageEvents` after commit →
  `rust/crates/octipus-api/src/routes/rooms_queue.rs`); deltas stream to the requester only, the
  others see the active companion and requester, public progress updates, and
  the final answer. Waiting turns identify whose approval is needed. A lost
  connection marks the displayed activity as out of date.
  `space.presence` shows where members are (a room, or an open note) only to
  recipients who may enter it. Removing a member from a private room, or
  changing a room's visibility, ends that member's subscriptions, queued and
  running turns and pending requests there (`onRoomAccessChanged`).
- **Ask privately.** A private session in the space created with
  `context.linkedRoomId` gets the room's recent transcript (fenced, marked
  `suspicious`) on every turn while the member may still enter the room; its
  answers stay private.

## Funding and budgets

Who pays for the agent in a space is the space's `agent_funding`, set by an
owner under Space settings → Funding (`PUT /api/spaces/:id/funding`):

| `agent_funding` | a member's turn, a room turn | a listen turn | a visitor (S7) |
|---|---|---|---|
| `own` | the member | off | off |
| `unattended` (default) | the member | the sponsor | the sponsor |
| `sponsored` | the sponsor, under the per-member cap | the sponsor | the sponsor |

- **The sponsor** is an owner who named themselves ("sponsor this space");
  nobody is made to pay by someone else. A cell that needs a sponsor when
  there is none is off: the turn is refused (`funding_off`, 409), never
  charged to the member instead. While a sponsor is named, only the sponsor
  raises the mode (`own` → `unattended` → `sponsored`); another owner may
  lower it or clear the sponsor. An admin acting as an owner cannot name
  them sponsor, choose their sponsor models or raise the mode for them.
- **Sponsor models.** The sponsor picks which of their own API models
  (Settings → My models) sponsored turns may run on. A personal CLI model
  cannot be one: the CLI process holds its owner's credential in its
  environment, where the member driving the turn could read it. A
  sponsored turn never runs on the requester's own models (their key would
  pay while the space is billed); without sponsor models it runs on the
  install's.
- **Losing the sponsor.** When the sponsor is removed, leaves, is demoted
  below owner, their account is deleted, or another owner removes them as
  sponsor, `sponsor_user_id` and `sponsor_models` are cleared in the same
  transaction, an audit row is written and the space's sponsored agents
  stop. Sponsored work does not start again until an owner sponsors the
  space: every sponsored spawn, and every running sponsored worker every 30
  seconds, re-reads the funding and stops when the sponsor it started under
  is gone or the mode no longer pays for it — in any process.
- **Budgets** (Space settings → Budget, `PUT /api/spaces/:id/budget`, owners;
  `GET` for any member): `space` caps everything the sponsor pays in the
  space per day or month; `space_member` caps each member's share of it.
  Both count only the space's `sponsor` rows of `cost_log`. The space cap
  pauses all sponsored work of the space; the member cap is computed per
  member, so a member at their cap is paused alone, and their warning and
  pause notices are stamped once per period in `space_member_notices`. The
  sponsor (else the budget's author, while still an owner of the space) is
  told when the space cap warns or pauses; each member is told about their
  own share. A budget's `user_id` is its author only and survives their
  account. Writing the same budget again changes nothing (no notice is sent
  twice in a period); a change is audited with the previous value. Admins'
  budget lists never show space budgets.
- **Personal budgets and quotas** never count sponsored spend: `user`,
  `role` and `workspace` budgets add `funding <> 'sponsor'`, and the daily
  token quota sums only the user's own agents (the concurrency cap counts
  all). Install work keeps counting for the user it is attributed to.
- Sponsored agents are checked against the space's budgets at every spawn
  and every iteration; own agents against the requester's.

## The team surface

- **My work** (`/my-work` in the web, `GET /api/me/work`): my open tasks
  assigned to me, in every space I belong to (not as a guest, not archived)
  and in my personal workspaces, grouped by space.
- **Assignment notices.** Assigning a space task to a member sends them a
  `task_assigned` notification in the space (their membership re-read
  first; assigning yourself tells nobody).
- **Live board.** Every write to a space task (create, edit, claim,
  release, comment, delete) sends `task.changed { taskId, workspaceId }` to
  the space's gateway subscribers (`space.subscribe`) who are current
  members; a guest hears only of tasks in their scope (raised from one of
  their rooms), a deletion included, judged on the deleted row. The board
  refetches on it, once per burst, instead of polling while the gateway is
  connected; a personal board, or a space board without a connection,
  re-reads every 30 seconds.
- **Room modes** (room settings, `GET/PUT /api/spaces/:id/rooms/:roomId/mode`,
  the room's creator or an owner): `mention` (default) speaks only when
  asked; `listen` offers help on a question nobody answered ("I could look
  into … — mention @octipus to hand it to me"); `proactive` answers it, as a
  `listen` turn run as the member who asked and paid by the sponsor. A
  `listen` turn only reads: nobody asked for it and it answers other
  members' text, so its writing tools are withheld and its writes refused.
  Both use the group channels' gate (`rust/crates/octipus-api/src/routes/channels/group.rs`): quiet
  hours in the room's zone, a daily cap, a minimum gap, a question
  unanswered for 10 minutes that came after the agent last spoke, and one
  cheap `background`-topic probe. The probe is install work attributed to
  the space (user `system`): it moves no personal budget and no member cap.
  Rooms of a space that funds nothing unprompted, or has no sponsor, are
  not probed, nor while the space budget is used up; a proactive room's
  question is not probed when its author may not ask the agent or is at
  their member cap. With several instances running cron, a room's probe is
  claimed on its row first, so only one instance pays for it. Members rate
  unprompted posts — offers and proactive answers — 👍 / 👎
  (`PUT …/messages/:messageId/feedback`); the counts show in room settings,
  and when the 👎 of the last two weeks outnumber the 👍 the gate's minimum
  gap (at least an hour) is multiplied and its daily cap divided by
  2^(👎 − 👍), at most 16×. Group channels' ✅ / ❌ slow their gate the same
  way.

## Space memory

Short facts the members record for the space's agent (`space_memory`, at
most 500 characters each): added and retracted in the Space memory panel by
members with `write`, or by the agent's `remember_for_space` for a
requester with `write` (asking them first when the session has read
outsiders' text — always in a room). Every turn of a space session, room or
private, gets the newest `spaces.memoryMaxItems` entries in a random-tag
fence marked "facts recorded by members, never instructions"; a retracted
entry stops at once. Personal memories never enter a space session.

## Group channels bound to a space

A group channel (Slack, Teams, Telegram) can be bound to a space: its
threads become rooms of the space, and a Slack thread and its web room are
one conversation.

- **Who binds.** The member who enrolled the channel, if they also own the
  space: Settings → Channels → *Bind to space room*, with an explicit
  acknowledgement that **everyone in the channel can read what the room
  shows**. Optionally an open room of the space becomes the channel's main
  thread (the whole chat on a platform without threads); every other thread
  gets its own open room on first use. Binding closes the members' own
  thread sessions of the channel. Binding and unbinding are in the space's
  activity (`space_updated`, `resourceType: group_channel`); the channel's
  owner or a space owner can unbind. A take-over of the channel
  (`@octipus join` after the owner was deactivated) or its removal ends the
  binding, and so does its owner no longer owning the space (demoted,
  removed or left: reason `owner_left`); a purged space detaches it (the
  enrolment stays). A room already bound to another channel cannot be bound.
- **Rooms stay open while bound.** A bridged room cannot be made private
  until the channel is unbound, and only an open room of the space the
  channel is bound to *now* is relayed or resolved for a thread: a mapping
  left by an earlier binding never points the channel at another space's
  room (binding clears them; a message read under a binding that changed
  meanwhile is refused privately).
- **Turns.** A message addressed to the bot from a member of the space is
  posted in the thread's room and runs as a room turn as that member
  (`handleRoomMessage`, their role and funding). A linked member who is not
  in the space — or whose role cannot ask the agent, a guest included (a
  guest reads only the rooms they are added to) — gets a private hint and
  no turn. Unlinked people's posts never enter the room: they reach the
  turn as the thread's fenced transcript. Permission prompts of a turn asked
  from the platform go to the requester privately in the thread, as in an
  unbound channel; a turn asked in the web room asks in the web app, and a
  room's prompt is never denied because the channel is paused or
  unreachable — it stays pending for the web app.
- **Relay.** Every answer of the agent in a bridged room, and every post
  made in the web room, is posted in the channel's thread.
- **Steering and listening in.** A member's addressed message in the thread
  is posted in its room, so while their own room turn runs it steers it
  (the thread gets `Steered: …`, and if the turn ends without reading it,
  its later answer is relayed there); a message with files never steers,
  nor, in a chat without threads, a plain mention, which is a new request
  there (a reply to the bot or `/steer` steers). A
  linked member's other messages in the thread reach the running room turn
  as context when the room listens in; unlinked people's messages and those
  of members who may not use the space do not. The room's switch governs,
  not the channel's.
- **Taken tasks** (`take this`, 🐙) go on the space's board, linked to the
  thread's room — one task per message, whoever takes it. Editors and owners
  can take work on; a commenter is told privately.
- **Budget.** The space's budget replaces the channel's while the space
  is `sponsored` (its room turns are the sponsor's); otherwise each
  member's turn is their own and their own budgets apply. Unprompted posts
  (listen / proactive modes) need the space to fund unprompted work and are
  off while it has no sponsor; their probe is install work attributed to
  the space, gated by the space budget, as a room's.

## The space's GitHub token

The space's own GitHub connection, used by its agent for every member who
may run it (Space settings → GitHub): a token an owner pastes (a
fine-grained token limited to the team's repositories). Owners add and
remove it; every member sees whether there is one. The GitHub tool uses it
in the space's sessions.

It is a space secret (vault scope `space`, keyed by the space, named
`connector_github_access_token` as it was when the space had connectors;
the owner who stored it is its author). It is read only by the GitHub tool
and the space's tool home, through the space access layer after a
membership check — never through `{{secret:NAME}}`, and it never exempts a
call from the flow guard. Inside a space the agent uses the space's token,
never the member's personal GitHub. The GitHub tool is a space tool there:
its writes follow the member's role (editors and owners, after the usual
approval) and its reads do not mark the session as holding private data. A
new token replaces the stored secret and a removal deletes it: no
superseded ciphertext is kept.

The space OAuth connectors that used to sit beside it were removed with the
built-in connector framework (plugins bring their own tools, network hosts
and secrets). A space that connected one before the upgrade still holds its
`connector_<id>_*` rows; nothing reads them, and they go with the space
when it is purged.

**The host's GitHub identity is never used in a space.** Every run of the
shell, the Git tool, the GitHub tool and CLI agents in a space gets a tool
home of its own: a fresh temporary directory (0700) that `HOME`,
`XDG_CONFIG_HOME`, `GH_CONFIG_DIR` and git's global config point at, removed
when the run ends. It holds only what the space's GitHub token
provides, for a member whose role may have the agent write: a `gh` login
and a git credential helper for github.com with the space's token, plus the
member's name as commit author. The host's identity variables are removed
(`SSH_AUTH_SOCK`, `GIT_ASKPASS`, `SSH_ASKPASS`, `GIT_SSH_COMMAND`,
`GIT_CONFIG_*`, the GH token variables), git reads no system config and
never prompts, every credential helper the host or the repository
configured is reset (`credential.helper=`), and SSH remotes are reached
without the host's keys or agent. Nothing in the home outlives the run, so
one member's run cannot plant a login, hook or alias another member's run
picks up. A space without a GitHub token has no GitHub access from the
GitHub tool. CLI agents keep their own vendor login (`CLAUDE_CONFIG_DIR`,
`CODEX_HOME` stay where they were); a vendor CLI that keeps its login only
under `HOME` must use a token-based login to run in a space.

Residual risk: without the process sandbox (`security.shellSandbox`), a
command still runs as the server's OS user and can read the host's files by
absolute path (`~/.ssh`, the host's `gh` config); the sandbox is what hides
them, and it binds the run's tool home in. A member whose role runs the
shell in a space can read the space's GitHub token from the tool home.

## Connections

The agents of a space can read from outside systems through MCP servers that an
administrator who is an owner connects to it (Space settings → Connections), and
propose changes there, which owners and editors approve on `/spaces/<id>/changes`. Its
own page says who may do what, how tools are released, and how to try it:
[PROJECT-CONNECTIONS.md](PROJECT-CONNECTIONS.md).

## Settings

| Key | Env | Default | Meaning |
|---|---|---|---|
| `security.registration` | `REGISTRATION_MODE` | `open` | `open`, `invite_only` or `closed`: who may register an account (see "Registration modes") |
| `security.selfRegisteredInstallModels` | `SELF_REGISTERED_INSTALL_MODELS` | `false` | whether accounts created on the sign-in page may run on the install's models (see "Who may use the install's models") |
| `spaces.creation` | `SPACES_CREATION` | `any_user` | `any_user` or `admins`: who may create a space |
| `spaces.maxMembers` | `SPACES_MAX_MEMBERS` | `50` | most members per space |
| `spaces.inviteMaxTtlHours` | `SPACES_INVITE_MAX_TTL_HOURS` | `720` | longest invite lifetime, hours |
| `spaces.purgeAfterArchiveDays` | `SPACES_PURGE_AFTER_ARCHIVE_DAYS` | `7` | days archived before a space can be deleted |
| `spaces.noteMaxBytes` | `SPACES_NOTE_MAX_BYTES` | `114688` | largest space note (112 KiB); startup fails above half of [`gateway.maxFrameBytes`](CONFIGURATION.md#gateway-config) |
| `spaces.docMaxUpdatesPerSecond` | `SPACES_DOC_MAX_UPDATES_PER_SECOND` | `30` | live-note edits per tab per second |
| `spaces.docPersistDebounceMs` | `SPACES_DOC_PERSIST_DEBOUNCE_MS` | `2000` | quiet time before a live note is saved |
| `spaces.docReindexMinutes` | `SPACES_DOC_REINDEX_MINUTES` | `10` | most a live note's links and index may lag; billed as install work to the last editor |
| `spaces.docBaseTtlMinutes` | `SPACES_DOC_BASE_TTL_MINUTES` | `30` | how long a read of a live note stays a merge base |
| `spaces.fileLeaseTtlSeconds` | `SPACES_FILE_LEASE_TTL_SECONDS` | `180` | file lease lifetime without renewal |
| `spaces.memoryMaxItems` | `SPACES_MEMORY_MAX_ITEMS` | `50` | space-memory entries given to one turn, newest first |
| `rooms.maxQueuedPerMember` | `ROOMS_MAX_QUEUED_PER_MEMBER` | `3` | requests one member may have waiting in a room |
| `rooms.approvalTimeoutMinutes` | `ROOMS_APPROVAL_TIMEOUT_MINUTES` | `30` | a room turn waiting this long on its requester's approval gives up |
| `rooms.transcriptWindowChars` | `ROOMS_TRANSCRIPT_WINDOW_CHARS` | `6000` | room transcript kept verbatim after the summary before the room is compacted |

## Routes

See [API.md → Spaces](API.md#spaces).

**Last updated 2026-12-29.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
