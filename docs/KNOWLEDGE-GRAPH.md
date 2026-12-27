# Knowledge Graph

## Overview

The knowledge graph is the *authored* half of Octipus's memory: ideas the
user (or an agent, deliberately) wrote down and connected on purpose.
Everything else in the platform is passive — `memories` are extracted from
conversation, `embeddings` are ingested from uploads and file writes, and
similarity is recomputed at query time and never persisted. `knowledge_links`
is the first place two knowledge items are connected by an explicit,
explainable edge, and `notes` is the surface that authors them.

Four Postgres-backed surfaces make up the platform's memory, all sharing the
same pgvector install:

| Surface | What it stores | Schema | Hot files |
|---|---|---|---|
| **Knowledge base** | Chunked documents, captions, per-repo maps, agent artefacts. Never raw source code. | `embeddings` | `rust/crates/octipus-rag/src/` — see [RAG.md](RAG.md) |
| **Long-term memory** | Atomic user-scoped facts with supersession history | `memories` | `rust/crates/octipus-memory/src/` |
| **Workflow state** | Typed sibling-agent outputs scoped to a session | `task_state` | `rust/crates/octipus-tools/src/task_state.rs` |
| **Knowledge graph** | Authored notes and the edges between knowledge entities | `notes`, `knowledge_links` | `rust/crates/octipus-api/src/notes_tool.rs` |

The code is organised in three tiers, and the source files name their tier in
their header comment:

| Tier | What | Files |
|---|---|---|
| **Tier 1 — edges** | The `knowledge_links` table, `[[wikilink]]`/`#tag` parsing, bounded graph traversal | `rust/crates/octipus-api/src/routes/notes_write.rs`, `rust/crates/octipus-api/src/routes/graph.rs` |
| **Tier 2 — authoring** | Notes, the save pipeline, link resolution, suggestions, weekly review | `rust/crates/octipus-api/src/routes/notes_write.rs`, `rust/crates/octipus-api/src/notes_tool.rs` |
| **Tier 3 — interop** | JSON Canvas projection | `rust/crates/octipus-api/src/routes/graph.rs` |


---

## Tier 1 — edges

### The `knowledge_links` table

One row per directed edge. Backlinks ("what links to X") query the `to_*`
side; outgoing edges query the `from_*` side. There is no reverse-row
duplication.

| Column | Meaning |
|---|---|
| `user_id`, `workspace_id` | Owner. Every query filters on `user_id`; workspace NULL = user-level. |
| `from_type` / `from_id` | Source endpoint. |
| `to_type` / `to_id` | Target endpoint — **NULL until resolved** (see [ghost edges](#ghost-edges)). |
| `to_ref` | Canonical target reference (slug/tag). Always present; the dedup key. |
| `link_type` | `references` \| `derived_from` \| `contradicts` \| `mentions` \| `child_of` \| `tagged` \| `attended` (free text — a new kind needs no migration). |
| `label` | Edge label / wikilink alias. |
| `origin` | `user` \| `agent` \| `wikilink` \| `suggestion`. |
| `confidence` | Set for non-authored edges, and for a *guessed* binding (see [fuzzy resolution](#fuzzy-resolution-of-ghost-links)). NULL for exact/authored edges. |
| `created_by_agent_id` | NULL = user-authored. |

The edge is **polymorphic by design**: endpoints address `note`, `document`,
`memory`, `artifact`, `profile`, or `tag` rows, so there is no real FK on
`from_id`/`to_id`. Referential cleanup is app-side in
`KnowledgeLinkRepository` (see [Lifecycle](#lifecycle-and-retention)).

**Edge identity** is `(user_id, workspace_id, from_type, from_id, to_ref,
link_type)`, where a missing workspace counts as a value (migration
`0224_link_key_workspace`). Two workspaces can link the same shared note to the
same name, and each keeps its own edge. It is
keyed on the *authored target*, not the resolved id, so dedup works before and
after resolution. Consequence: `[[A#Intro]]` and `[[A#Risks]]` from the same
note collapse to one `references` edge to `a`. The heading is parsed and kept
for display but is deliberately not part of edge identity.

Indexes cover the four real access patterns: backlinks
`(user_id, to_type, to_id)`, outgoing `(user_id, from_type, from_id)`,
by-ref `(user_id, to_ref)`, and a partial index over ghost rows only
(`WHERE to_id IS NULL`).

### Wikilink syntax

The parser in `notes_write.rs` interprets `[[ ]]` and `#tag` syntax. It uses a
dependency-free parser of pure functions — no DB, no I/O.

```
[[Target]]                 → ref = slug(Target)
[[Target|Alias]]           → ref = slug(Target), alias = "Alias"
[[Target#Heading]]         → ref = slug(Target), heading = "Heading"
[[Target#Heading|Alias]]   → all of the above
#tag, #nested/tag          → tag = "tag" / "nested/tag"
```

- `slugify()` lowercases, turns whitespace into `-`, **preserves `/`** (so
  `daily/2026-06-09` stays a path), strips everything else, and is idempotent.
- Wikilinks and tags inside fenced code blocks and inline code spans are
  ignored — a code sample mentioning `[[x]]` is not an authored edge.
- `#123` is not a tag (an issue reference), and `# Heading` is not a tag (the
  space disqualifies it). A tag must contain at least one non-digit.

### Ghost edges

A `[[Target]]` may point at something that doesn't exist yet. The edge is
stored with `to_id`/`to_type` NULL and `to_ref` holding the slug — Obsidian's
"ghost" target. This is why `to_ref` is the dedup key rather than `to_id`.

Ghost edges are **not traversable** (there is nothing to traverse *to*) and
are **not drawn** in the graph view. They still appear in backlink lists.

### Resolution

Resolution binds `to_id`/`to_type` on a ghost edge. It never rewrites
`to_ref`, so the authored intent survives verbatim.

Saving a note runs three passes:

1. **Incoming** — when a note is created or renamed, ghost edges whose
   `to_ref` equals its slug bind to it. ("B linked to [[Target]] before Target
   existed.")
2. **Outgoing** — each of the saved note's own refs that matches an existing
   note's slug (or a slug a note was moved away from, see below) binds
   immediately. Without this pass, linking A→B when B
   already exists left the edge a ghost until B was next saved, and the graph
   drew no line between two freshly-linked notes.
3. **Fuzzy** — refs that matched nothing exactly get one similarity guess (see
   below).

`tagged` edges are intentionally never resolved to an id: a tag is a
pseudo-entity, not a row.

### Renames and moves

A note's slug is fixed when it is created: changing its title renames it
without touching the slug, so `[[links]]` to it are unaffected. Moving it to
another folder or name (`NoteService.move`, `POST /api/notes/:id/move`) does
change the slug; the old one is kept in `frontmatter.movedFrom` (written by
`move` alone, and held by one note at a time). Edges already
bound keep their `to_id`, ghost edges waiting for the new slug bind at once,
and a ref resolves to the note at that exact slug, else to an active note
that was moved away from it (`NoteRepository.resolveSlug`) — so a link written
with the old slug after the move binds too. An exact slug always wins: a new
note created at an old slug takes the links saved after it.

### Fuzzy resolution of ghost links

the note writer. `[[Octipus Architecture]]` slugs to
`octipus-architecture`; if the note the author meant is titled "Octipus
architecture overview", exact resolution never binds it and the two ideas stay
disconnected forever.

The shape is standard entity resolution — cheap embedding **blocking** to
propose candidates, then a **pair resolver** to adjudicate, then a canonical
policy:

1. Hybrid-search the author's *display text* (not the slug — `[[Octipus
   Architecture]]` is a better query than `octipus-architecture`) over that
   user's notes, floor 0.35 similarity.
2. Collapse chunk hits into at most 3 distinct, titled notes, excluding the
   linking note itself.
3. A small model on topic `background` answers `{"match": <n>|null}`. The
   prompt insists that related, same-topic, or "parent subject" is **not** a
   match — a wrong link is worse than no link.
4. Bind the edge with `confidence` = the candidate's retrieval score.

The policy is the safety rail:

- **Notes are never merged, renamed, or rewritten.** The only write is filling
  `to_id` on one edge.
- A guess only ever fills an empty slot on a `wikilink` edge. It cannot
  displace an exact binding, churn a previous guess, or touch an
  agent/suggestion edge (whose `confidence` means something else).
- **An exact match reclaims what a guess bound** and clears the score. Create
  the note the ref actually names and the edge moves to it.

Cost is one search plus one small LLM call per *unresolved* ref, capped at 5
refs per save. With no embedding model or no model bound to `background` the
whole pass is a logged no-op — a link that can't be guessed must never fail a
note save.

### Traversal

The graph route uses bounded breadth-first search over resolved edges, the model-friendly half of
retrieval. Composed with hybrid search (semantic entry → link BFS), it reaches
items the author *said* are related and can explain *why* something is in
context ("followed [[X]] → [[Y]]"), which cosine ranking cannot.

```ts
getKnowledgeGraph().traverse(userId, [{ type: 'note', id }], {
  hops: 2,            // default 2
  direction: 'both',  // 'out' | 'in' | 'both'
  linkTypes: ['references'],  // default: all
  maxNodes: 200,      // default 200 — EXCEEDING THIS THROWS
});
```

- `userId` is mandatory; a traversal never crosses tenant boundaries even when
  handed another user's entry id (it simply finds no edges).
- Seed nodes are excluded from the result; only reached neighbours are
  returned, each with `depth`, `viaEdgeId`, and `viaDirection` so callers can
  reconstruct the path.
- Each BFS level batches its queries by entity type — a handful of `IN (...)`
  queries per level, not one query per node.
- Exceeding `maxNodes` **throws** rather than silently truncating (house rule:
  no unbounded loops, no silent caps).

---

## Tier 2 — notes

### The `notes` table

Postgres is the source of truth — that keeps multi-user scoping, retention,
and hybrid search consistent with the rest of the platform — but the body is
plain markdown, so it stays human- and model-readable and exports to a real
Obsidian vault.

| Column | Meaning |
|---|---|
| `slug` | Wikilink target + URL slug. Unique per owner scope. |
| `title`, `body` | Markdown; the `[[wikilinks]]` live in the body. |
| `body_sha256` | Change detection — an unchanged save is a no-op. |
| `frontmatter` | Obsidian-style properties (jsonb). |
| `tags` | Denormalised from `#tags` for cheap filtering (GIN index). |
| `note_kind` | `note` \| `daily` \| `moc` \| `literature` \| `meeting` \| `lesson` (free text). `lesson` is a note a learning review wrote ([SESSION-LEARNING.md](SESSION-LEARNING.md#lesson-notes)). |
| `note_date` | The calendar day a daily note covers. |
| `pinned`, `archived_at` | Archive is a soft delete; notes don't hard-delete by default. |
| `created_by_agent_id` | NULL = user-authored. |

Slug uniqueness uses **two partial unique indexes** (workspace NULL and
workspace NOT NULL). A single unique index over `(user, workspace, slug)`
would let duplicate user-level slugs through, because Postgres treats NULL
workspace values as distinct.

`workspace_id` references `workspaces(id) ON DELETE SET NULL` (migration
`0127_workspace_integrity`): deleting a workspace leaves its notes user-level.
The note routes apply the personal workspace rule — the request's workspace
plus user-level notes (`workspace_id IS NULL`) — and a slug lookup in a
workspace prefers that workspace's note, then falls back to a user-level one.

### Meetings

A meeting is a note of kind `meeting`, plus one `attended` edge per person.
There is no meetings table: the note already indexes into `embeddings` with
`purpose='note'`, so it inherits search, scoping and retention for free, and
the only genuinely new thing is who was in the room.

`ingestMeeting` (`rust/crates/octipus-api/src/notes_tool.rs`) is the single entry point,
behind `notes.write_meeting_note` for pasted notes and transcripts, and
`notes.import_calendar_meetings` for the connected Google / Microsoft
calendars.

- **The slug is date + title**, so re-saving the same meeting updates one note
  instead of accumulating a copy per sync. That is what makes a scheduled
  morning import safe.
- **An imported note is never overwritten once someone writes into it.** The
  invite body ends with a placeholder; its absence means a human has been
  here, and the import skips the event with a reason.
- **Attendees bind exactly or not at all.** An attendee matches a profile by an
  `email` fact or an exact name. A partial name match is refused — binding
  "Ada" to "Ada Lovelace" is a guess, and a wrong edge on a meeting record is
  worse than an unresolved one.
- **An unknown attendee leaves a ghost edge** keyed by their name slug.
  Creating the profile later binds every past meeting they attended, through
  `resolveAttendeeLinks`, which `profiles.create_profile` calls.

### The save pipeline

`NoteService.save()` is the single entry point for creating and updating a
note. Every other surface — API, tools, chat command, vault import, weekly
review — goes through it, so links and search stay consistent by construction.

1. **Change-detect** via body SHA. An unchanged body refreshes metadata and
   skips re-link and re-index entirely. It reports the *actual* index state
   (a prior save may have failed to index) rather than assuming success.
2. **Re-link** — parse `[[wikilinks]]`/`#tags`, sync `knowledge_links` (a
   diff: edges the body no longer contains are removed), run the three
   resolution passes.
3. **Re-index** — chunk the body into `embeddings` with `purpose='note'`
   (`'lesson'` for a lesson note) and `source_id='note:<id>'`, so notes are
   first-class hybrid-search hits with no new retrieval code. A save that
   changes a note's kind between `lesson` and any other kind re-indexes it
   under the new purpose; the old purpose's chunks are removed.

**Degradation contract:** indexing needs an embedding model; the note and its
links do not. With no model configured, the note still saves and the result
carries `indexed: false` — logged loudly, never swallowed.

### Daily notes and capture

`getOrCreateDaily(userId, workspaceId, day)` lazily creates `daily/YYYY-MM-DD`
from a minimal template, unless the workspace already has one. Each workspace has
its own note of a day. A user-level daily note does not stand in for it: it
stays in the note list and is left as it is, also when a note is saved with the
slug `daily/YYYY-MM-DD`. Without a workspace the user-level
note is used. `capture()` appends a timestamped bullet to today's
daily note through the same `save()` pipeline, so links and tags in captured
text are wired immediately. `/capture <text>` is the chat command; it works on
every channel because commands go through the gateway. It saves in the
workspace of the chat, or of the connection when the chat has none. In a space's
chat it saves in your own user-level note, not in the space. When the workspace
it was sent from has been deleted meanwhile, it says so and saves nothing. The
same goes for `/todo`. Captures made at the same time all keep their line.

> **Timezone caveat:** day normalisation is UTC. A capture made late in the
> day in a UTC− timezone lands on the next day's note. Callers that need
> local-day behaviour must pass an explicit `day`.

### Link suggestions

Link suggestions use embeddings and the graph
complementary: embeddings stop pretending to *be* the graph and instead
*propose* edges. For a note, it hybrid-searches that user's notes, excludes
self and already-linked targets, and returns candidates with similarity.
Fetching the candidates is not counted as reading them (`skipAccess`): it
does not stamp `last_accessed_at` or `access_count`. Ghost-link resolution
fetches its candidates the same way.

It **computes only — it never persists.** Accepting a suggestion is what
writes a real edge (with `origin='user'`). Reachable via
`GET /api/notes/:id/suggestions` and the notes tool's `suggest_links`.

### Weekly review

The weekly review assembles the week's daily notes, completed `task_state`
rows, and new memories, then asks the model bound to the `background`
topic to write a review note that `[[wikilinks]]` what it references — so the
review connects into the graph instead of dead-ending. The model comes from
the registry topic; an unbound topic throws (never a hardcoded model).

> **Status:** built and unit-tested, but `generateWeeklyReview()` has no
> production caller yet — no cron, command, or route invokes it.

---

## Tier 3 — interop

### JSON Canvas

Use `GET /api/graph/canvas` or the notes tool’s `export_canvas` action to build a [JSON Canvas](https://jsoncanvas.org/) from a note and its links. Save the result as a `.canvas` file to open in Obsidian. Each node carries an `octipus:entityRef` extension that identifies the underlying entity.

The notes tool reports that vault sync is disabled. Markdown notes and links are stored in PostgreSQL.

## Surfaces

### HTTP API

| Route | What |
|---|---|
| `GET /api/notes` | List (filter by `kind`, `tag`, `includeArchived`; max 500). `q` searches title, slug, tags and body on the server (every word must match); `archived=only` lists the archived notes |
| `POST /api/notes` | Create/update via the save pipeline. The route defers the re-index (`deferIndex`): the note is re-embedded once it has had no save for 5 seconds, so an editor's autosave does not embed on every pause. `createOnly` and, for personal notes, `ifSha256` guard against overwrites |
| `POST /api/notes/query` | Bases-style property query (kind, tag, frontmatter, sort) |
| `GET /api/notes/index` | Lightweight `{id,title,slug,kind}` — the source for `[[` autocomplete |
| `GET /api/notes/tags` | Tag → count across active notes; powers the tag tree and `#tag` autocomplete |
| `POST /api/notes/capture` | Append to today's daily note |
| `GET /api/notes/:id` | Read with backlinks |
| `GET /api/notes/:id/suggestions` | Computed link suggestions |
| `PATCH /api/notes/:id/pin` | Pin/unpin |
| `DELETE /api/notes/:id` | Archive; `?hard=true` removes the note, its chunks, and its edges |
| `POST /api/notes/:id/restore` | Undo an archive: the note and its chunks are searchable again |
| `GET /api/graph` | Global mode: active notes + resolved edges (capped 2000 nodes / 5000 edges). With `entryType`+`entryId`: local neighbourhood via traversal, `hops` clamped 1–5 |
| `GET /api/graph/canvas` | JSON Canvas of a neighbourhood, `hops` clamped 1–5 |

Only **resolved** edges are returned by the graph route — a ghost edge has no
target to draw a line to.

### Agent tools

- **`notes` tool** — `write_note`, `read_note`, `list_notes`, `search_notes`,
  `capture_note`, `suggest_links`, `archive_note`, `query_notes`,
  and `export_canvas`. `read_note` lists the note's linked to-dos
  (`linkedTasks`); the tasks tool's `todos_from_note` makes to-dos of its task
  lines.
- **`knowledge` tool** — `link_knowledge` (create an edge, including a ghost
  by `to_ref`; lands with `origin='agent'`), `get_backlinks`,
  `traverse_knowledge` (bounded BFS), plus
  `search_knowledge` with **`mode='graph'`**: hybrid search finds entry
  points, then the graph is followed one hop in both directions (max 25
  nodes), returning `linked` alongside the ranked hits. Entry points come from
  hits whose `source_id` matches `<type>:<uuid>`; a hit keyed by file path
  addresses no entity and is skipped.

An agent in a workspace reads, changes and links the entries of that workspace
and those that apply to everything. An entry of another workspace answers as a
missing one, and an edge that leads to one is left out of backlinks, traversal
and graph. A `[[wikilink]]` binds by the same rule, from the workspace of its own
note. A link that an earlier version bound to a note of another workspace shows
as unresolved, and saving either note again binds it to the workspace's own note
of that name. A link bound to a note that applies to everything moves to the
workspace's own note of that name once there is one. The shared rule is `workspace_rule` and `link_rule` in
`rust/crates/octipus-rag/src/scope.rs`.

### Web UI

`/notes` is a notepad (`web/app/notes/notes-workspace.tsx`): a list (Recent
first with a line of each note, A–Z, or the folder tree; filters for pinned,
daily notes, lessons and the archive), the open note as one live-preview
editor (`markdown-codemirror.tsx` + `live-preview.ts`: the text stays
markdown, its markup is hidden off the caret's line, `- [ ]` tasks are
checkboxes and `[[links]]` open on click) with a reading view, and the links
panel on request. A new note takes its title from its first line; a note
whose title is its first line keeps following it (a rename: the slug never
changes). Title, tags, kind, folder and pin are in the note's details menu;
"Move to…" and dragging a note onto a folder call `POST /api/notes/:id/move`.
The draft, autosave and live-note logic is `use-note-draft.ts`, so another
page can embed the same editor (the Today page does, for the daily note,
created by its first keystroke through the hook's `create`). A personal
note's save refused as stale is merged with the server's text (diff3) and
saved again when the two changes do not overlap.

**Note lines as to-dos.** A task line made a to-do ends in ` ^todo-<anchor>`
(`src/shared/note-todos.ts`), drawn as a chip in the editor and the reading
view; ⌘⇧Enter, the line's "+ To-do" or the toolbar makes one of the caret's
line or the selection (`use-note-todos.ts`), and the context panel lists the
note's to-dos. The tick of a marked line and its to-do follow each other on
the server (`rust/crates/octipus-api/src/routes/tasks/note_lines.rs`, hooked into `NoteService.save`,
the live note's refresh and `TaskRepo.update`). See
[API.md](API.md#note--to-do-links). The graph is a view of the same page:
`/graph` redirects to `/notes?view=graph` so old links keep working.

---

## Lifecycle and retention

| Event | What happens |
|---|---|
| Note body changes | Chunks are deleted by source and re-indexed; edges are diffed (added/removed) |
| Note archived | Soft delete — row, chunks, and edges all stay, but every knowledge search and recall leaves its chunks out ([RAG.md](RAG.md#archived-notes)). Unarchiving makes them findable again without a re-index |
| Note hard-removed | Chunks deleted by source, then `deleteForEntity`: outbound edges **dropped**, inbound edges **reverted to ghost** (`to_id`/`to_type` cleared) so the authored backlink isn't silently lost and re-resolves if the note is recreated |
| Cleanup sweep | See below |

Retention for `embeddings` is per-purpose and driven by `retention_policies`.
**There is no policy row for `note` or `lesson`**, so note chunks are never age-reaped —
they are replaced on save and deleted with the note.

Two caveats worth knowing:

- The KB cleanup's short-content pass (`length(content) < min_content_length`,
  default 50) is **purpose-agnostic**. A very short note can lose its
  embedding chunks to it and drop out of semantic search; the note row itself
  is untouched.
- `reapUnacceptedSuggestions(cutoff)` exists on the repository to drop
  suggestion edges the user never accepted (accepted ones are rewritten to
  `origin='user'`), but **nothing calls it** — no cron, route, or service. It
  is currently a no-op in practice, and harmless because nothing persists
  suggestion edges yet either.

---

## Invariants

- **Tenant scoping is not optional.** Every graph query takes `userId` and
  every index leads with it. Traversal cannot cross tenants.
- **Bounded, never silently truncated.** Traversal throws past `maxNodes`; the
  graph route caps and the fuzzy resolver caps, and both say so in the code.
- **No hardcoded models.** The weekly review and fuzzy resolver both bind to
  the `background` topic; embedding comes from the `embedding` topic.
  Unbound = throw or degrade, never a silent default.
- **One parser, one save path.** `[[ ]]` is interpreted only in
  the note writer.
- **Exact beats guessed.** A similarity-bound edge is always reclaimable by
  the note the ref actually names.

## Related

- [RAG.md](RAG.md) — the knowledge base, chunking, hybrid search, retention
- [MULTI-USER.md](architecture/MULTI-USER.md) — tenant scoping model

**Last updated 2026-12-27.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
