# RAG / Knowledge Base

## Overview

Octipus uses four Postgres-backed surfaces to remember things across
turns and sessions, all sharing the same pgvector install:

| Surface | What it stores | Schema | Hot files |
|---|---|---|---|
| **Knowledge base** | Document chunks, message chunks, image captions, per-repo maps + `AGENTS.md`, agent-flagged knowledge artefacts. **Never raw source code** — see [Code-exclusion policy](#code-exclusion-policy-raw-code-is-never-indexed). | `embeddings` | `rust/crates/octipus-rag/src/search.rs`, `rust/crates/octipus-api/src/cron_sweeps.rs` |
| **Long-term memory** | Atomic user-scoped facts (preference, profile, relationship, …) learned only from your own messages, each with the quote it came from, with supersession history; retrieval is scoped to the current workspace (rows written under another workspace never surface — a fact learned for one client stays with that client; user-level rows with no workspace surface everywhere) | `memories` (+ `memories_active` view) | `rust/crates/octipus-memory/src/` |
| **Workflow state** | Typed sibling-agent outputs scoped to a session, with LISTEN/NOTIFY fan-out | `task_state` | `rust/crates/octipus-tools/src/task_state.rs`, `rust/crates/octipus-db/migrations/0050_task_state.sql` |
| **Knowledge graph** | Authored markdown notes and the explicit edges between knowledge entities (`[[wikilinks]]`, `#tags`) — see [KNOWLEDGE-GRAPH.md](KNOWLEDGE-GRAPH.md) | `notes`, `knowledge_links` | `rust/crates/octipus-api/src/notes_tool.rs` |

The original RAG layer (this doc's subject) is the first row. The memory
and task-state surfaces shipped May 2026, the knowledge graph after them;
runtime behaviour lives in `rust/crates/octipus-memory/src/`, `rust/crates/octipus-api/src/notes_tool.rs`, and
`rust/crates/octipus-db/migrations/`.

The graph is the *authored* counterpart to this doc's *ingested* content:
the knowledge base stores what was uploaded or written to disk, the graph
stores what someone deliberately wrote down and connected. Notes are
indexed into `embeddings` (`purpose='note'`, or `'lesson'` for a lesson note
a learning review wrote) so both are reachable from one hybrid search.

- **Embedding model:** anything mapped to topic `embedding` in the
  model registry. **Optional:** without one the knowledge base is off, not
  broken — nothing is chunked or embedded, its tools and pages are hidden, and
  documents, notes and repositories saved meanwhile are indexed by a one-time
  catch-up once a model is bound ([MODULES.md → Capability
  gates](MODULES.md#capability-gates)). The dimension is auto-detected and pinned by migration
  0055 once the table has data — see [Vector indexing](#vector-indexing).
  If the model is asymmetric, configure its prefixes — see
  [Asymmetric retrieval prefixes](#asymmetric-retrieval-prefixes).
- **Vector storage:** PostgreSQL with pgvector. Column type is
  `vector` (dimensionless) until 0055 pins it at the prevailing
  dimension; index is HNSW with cosine ops once pinned.
- **Full-text search:** PostgreSQL `tsvector` column with GIN index,
  PostgreSQL full-text ranking via `ts_rank_cd`.
- **Hybrid search:** Reciprocal Rank Fusion (RRF, `k=60`,
  `alpha=0.6`) merges PostgreSQL full-text and vector result lists.
- **Chunk size:** at most 1000 characters per chunk, whole paragraphs
  together where they fit; a paragraph longer than that is split at
  sentence ends, then at whitespace. The structural Markdown chunker
  emits one chunk per heading + one per body block (the heading line
  counts toward the 1000) and threads the `section_path` so retrieval
  can pull the matching clause plus its ancestor headings. Rows indexed
  before the split of long paragraphs can be longer.
- **Batched embedding:** chunks are embedded `EMBED_BATCH_SIZE` (64) at a
  time via `EmbeddingService.embedBatch`, not one HTTP call per chunk.
  Failures are still accounted per chunk: a failed batch marks only its
  own chunks, so partial indexing stores what worked and "every chunk
  failed" still throws. A provider that returns the wrong number of
  vectors fails the batch rather than misattributing them.
- **Tiered content:** Each chunk stores an `abstract` (L0, ~1-2
  sentences, generated async post-indexing), an `overview` (L1, key
  points), and full `content` (L2).
- **Per-purpose retention:** rows are tagged with a `purpose` and
  retention is driven by `retention_policies` (per-purpose age cap
  + optional LFU). See [Retention](#retention).

## The `purpose` column

Every embedding row carries a `purpose` field. This is the single
categorisation column (the legacy `source_type` was retired in
PR #28 / migration 0056). Valid values:

| Purpose | What writes it | Default retention |
|---|---|---|
| `document` | Document uploads via `/api/documents/upload` and `index_file(path, 'document')` | Tied to the parent `documents` row (cascade delete via FK) |
| `code` | **Retired.** Raw source code is never indexed (see [Code-exclusion policy](#code-exclusion-policy-raw-code-is-never-indexed)). The value is kept only so the indexer can reject it loudly. | n/a |
| `image_description` | Vision-LLM caption + OCR text written by the document worker for image uploads | Tied to the parent `documents` row |
| `knowledge_artifact` | Reserved for agent-flagged outputs worth long-term storage | 365 days, LFU prune below 1 access after 180 days |
| `message` | Conversation chunks indexed for recall (not currently auto-written; compaction handles long-term recall via `compaction_entries`) | 90 days |
| `note` | Note bodies chunked by `NoteService.save` (`source_id='note:<id>'`), including meeting notes written by `write_meeting_note` / `import_calendar_meetings` — see [KNOWLEDGE-GRAPH.md](KNOWLEDGE-GRAPH.md) | **No policy row**: never age-reaped. Chunks are replaced on every save and deleted with the note |
| `lesson` | The body of a lesson note (`notes.note_kind = 'lesson'`), written by a learning review ([SESSION-LEARNING.md](SESSION-LEARNING.md#lesson-notes)); `NoteService` picks `lesson` or `note` from the note's kind. Same `source_id='note:<id>'` | **No policy row**, as for `note`. A lesson note expires by being archived, not by retention |
| `ephemeral` | Health probes, transient observations | 7 days |

`agent_output` is no longer a value. Memory-redesign Phase B moved
sibling-agent results to the typed `task_state` table; specialists
discover each other's outputs via the `task_state` MCP tool
(`list_recent_session_tasks`, `read_task_state`), not via cosine
similarity over `embeddings`.

## How data gets indexed

### Filesystem auto-index

Writes to project files via the `filesystem` tool fire a
fire-and-forget index for the touched path — **prose only**:

- `.md`, `.txt`, `.rst`, `.csv`, `.log` → `purpose = 'document'`
- Everything else (including all source code) → **not indexed**
  (`autoIndexPurpose` returns `null`). Code is deliberately excluded; see
  [Code-exclusion policy](#code-exclusion-policy-raw-code-is-never-indexed).

### Document uploads

`rust/crates/octipus-api/src/routes/documents_worker.rs` handles uploads end-to-end:
extraction (PDF text, OCR via Tesseract, structural Markdown
parsing), categorisation, summarisation, and indexing into
`embeddings` with the right `purpose`. PDFs and DOCX go in at
`purpose='document'`; standalone image uploads land as
`purpose='image_description'`. Both populate `doc_id` so the
ON DELETE CASCADE FK reaps the chunks with the parent.

PDF text reaches the chunker already in reading order: a two- or
three-column page is emitted column by column, and a table as a
Markdown table ([Documents → PDF — Text Layer](DOCUMENTS.md#pdf--text-layer)).
A Markdown table longer than one chunk — from a PDF or an `.xlsx`
sheet (`.docx` tables reach the chunker one paragraph per cell, since
mammoth's Markdown output has no tables) — is split between rows, and
each piece opens with the table's header row and separator, so a chunk
retrieved from the middle of a table still says what its columns are.
The chunk size still holds: a row that does not fit under the header is
cut like prose, and a header over a quarter of a chunk (a sheet dozens
of columns wide) is not repeated — that table is cut like prose.

### Manual indexing

- **Knowledge tool** — any agent with the `knowledge` tool can call
  `search_knowledge`, `read_knowledge`, `index_file`,
  `index_directory`, `cleanup_knowledge`, `knowledge_stats`.
  `index_file`/`index_directory` index prose only and **reject code files**
  (a `**/*.ts` directory glob is skipped per file).
- **API** — `POST /api/knowledge/index` with `{ path, type:
  'file'|'directory', patterns? }`. Everything indexable lands as
  `'document'`; a code-file path or `purpose: 'code'` is rejected with `400`.
- **MCP server** — `octipus_index_file` and `octipus_search_knowledge`
  for external models (Claude Code, Antigravity, …).

Agents also get the closest passages without asking: the knowledge recall
context hook searches with each message and injects what is near enough. See
[CONTEXT-HOOKS.md](CONTEXT-HOOKS.md).

### Product help without embeddings

Octipus's bundled manual is searched locally **only when requested**. Startup
and cron no longer embed the manual or generate abstracts. No embedding model,
provider credentials or knowledge database is needed for product help.

- `/docs <keywords>` returns relevant passages with source files and line numbers.
- Agents use `search_product_docs` followed by `read_product_doc` for bounded,
  source-grounded answers. User knowledge still uses `search_knowledge`.
- The in-memory keyword catalog is built lazily on the first request and reused
  for a minute. It covers top-level `docs/*.md`, architecture and guides; plans,
  generated catalogs, changelogs and symlinked files are excluded.
- The manual ships with the application and Docker image. Search uses the
  installation directory, independently of the process's working directory.
- An upgrade migration removes only the old globally owned `octipus-docs`
  document embeddings. User uploads, notes and workspace knowledge remain intact.

## Who sees what (knowledge scope)

Every chunk has an owner: `user_id` plus an optional `workspace_id`, set at
write time from the user an agent works for (or the signed-in caller of
`POST /api/knowledge/index`). Every read and mutation runs inside a
`KnowledgeScope` (`rust/crates/octipus-rag/src/scope.rs`), turned into SQL by one
`scopePredicate`:

| Scope | Reads | Writes (delete, cleanup, verify) |
|---|---|---|
| `personal` (default everywhere) | the user's own rows, narrowed to the current workspace when one is set (rows with no workspace show in every workspace) | the user's own rows only |
| `install` | every row | every row |

Legacy product docs (`user_id` NULL, `metadata.source = 'octipus-docs'`) were
readable under every scope and never writable outside `install`. A row with no
owner that is not a product doc is an *install row*: admins and system jobs
only. Admins get the personal scope like everyone else; the install scope is
reached only with `?scope=install` on the `/api/knowledge` routes, which writes
a `knowledge_install_access` audit row per request. Agents (including an
admin's) never get it. The scheduled cleanup runs install-wide.

Migration `0125_knowledge_scope.sql` gave existing rows their owner: document
chunks from their `documents` row, note chunks from their note, file chunks
from their path (`…/users/<uid>/workspaces/<segment>/files/…`, segment
`default` = that user's default workspace). Anything else stayed an install
row.

## How data gets retrieved

`search_knowledge(query, limit?, purpose?, mode?, min_similarity?, repos?)`
runs the chosen mode against the `embeddings` table. The `mode`
parameter:

| Mode | Description |
|---|---|
| `hybrid` (default) | PostgreSQL full-text + vector cosine via RRF. Best overall recall. |
| `semantic` | Vector cosine only. Best for conceptual / paraphrased queries. |
| `keyword` | PostgreSQL full-text only via `plainto_tsquery` + `ts_rank_cd`. Fast for exact-term queries. |

The `purpose` filter is optional — omit to search the whole base, or
pass a value (e.g. `'document'`) to narrow the result space. `'note'` now
means the user's own notes only; lesson notes are `'lesson'`. `search_notes`
searches both.

`min_similarity` filters by raw cosine similarity. Defaults: 0.35
for `semantic`, 0.3 for `hybrid`, 0 for `keyword`. The hybrid mode
keeps an entry if either similarity passes the bar *or* it had an
FTS match (keyword presence is its own signal).

Results carry the section path when the structural chunker produced
them, so callers can render "you are reading under § A / § B"
context next to a hit without a second query. `getAncestorHeadings`
remains for callers that want the full ancestor chunk objects.
For indexed Excel workbooks, `search_knowledge` and `read_knowledge` include
`sectionPath` with the workbook and worksheet names. That path is available
even when the matching chunk comes from the middle of a sheet.

### Freshness

Every row carries `last_verified_at` (migration 0097): when the content was
written, or when someone last confirmed it is still true. It is stamped by
`store()` — writing content is confirming it — and refreshed when byte-identical
content is re-indexed, so a nightly re-crawl keeps unchanged facts current
without rewriting a row. It is deliberately NOT the same as `last_accessed_at`:
reading a stale fact does not make it fresher, and folding the two together
would make the most-retrieved wrong answer look like the most recently
confirmed one.

Retrieval multiplies a row's score by a freshness factor: a linear decay to a
floor of 0.6 at one year since verification (`MAX_STALENESS_PENALTY`,
`STALENESS_HORIZON_DAYS` in `rust/crates/octipus-db/migrations/`). The ceiling is the
point — a 40% penalty re-orders near-ties and lets a fresh answer win, but
never buries a chunk that is the only real match. Rows written before the
column existed have NULL there and fall back to `created_at`, so they rank
exactly as they did before.

The multiplier applies to the ordering only. The reported `similarity` stays
the raw cosine value, so `min_similarity` means what it always meant and an
old-but-exact match ranks lower rather than disappearing.

Search results report `ageDays` and `stale` so a model can say "this is two
years old" instead of quoting it as current fact. `verify_knowledge(ids)` is
how a fact that is still true gets its standing back — call it only for
entries actually checked against a current source, since verifying something
unchecked makes stale knowledge look fresh, which is worse than leaving it old.

### Archived notes

An archived note or lesson note is left out of every knowledge search:
`search`, `ftsSearch`, `hybridSearch` and `hybridSearchAnyTerm` (so
`search_knowledge`, `search_notes`, the knowledge API, link suggestions and
recall), and the Recall page's check for whether the user has any row of a
purpose (`hasReadableRows`). Each search drops, in SQL and in each leg before
its limit, a chunk whose `source_id` is `'note:' || id` of a note with
`archived_at` set. Before this, archiving kept a note's chunks and no search
looked at `notes.archived_at`, so an archived note kept being found and
recalled.

Archiving does not delete the chunks. Unarchiving, by any path, makes the
note findable again at once with no re-index, and the lesson filer still sees
an archived lesson so it can tell a duplicate of it
([SESSION-LEARNING.md](SESSION-LEARNING.md#lesson-notes)). Migration 0201 adds
a partial expression index over archived notes only
(`notes_archived_source_idx`), so the anti-join reads that set instead of
scanning `notes`. Rows whose source is not a note are not affected. Browsing
the knowledge base (`GET /api/knowledge`) leaves them out as well. Reading
one entry by id (`read_knowledge`, `GET /api/knowledge/:id`) still returns an
archived note's chunk to a caller that already holds its id.

### What counts as a read

`last_accessed_at` and `access_count` on a chunk say when, and how often, a
search returned it to someone. They are stamped by:

- `search_knowledge`, `search_notes` and the knowledge API: every row they
  return;
- recall: only the passages it shows, once the block is committed
  ([CONTEXT-HOOKS.md](CONTEXT-HOOKS.md#side-effects-only-for-what-is-shown)).

They are not stamped by:

- indexing. Re-indexing byte-identical content (a re-crawl, a repeated chunk)
  refreshes `last_verified_at`, `repo_id` and `metadata` only; before this it
  also stamped `last_accessed_at`;
- a caller that passes `skipAccess` (it records what it used itself). The
  semantic-only search now honours it, as the keyword and hybrid searches
  already did;
- link suggestions and ghost-link resolution in the notes editor, which fetch
  four times their limit as candidates and are not an agent reading them.

This matters for the LFU retention axis and for lesson-note expiry, which
treats a lesson whose chunks were not returned within `learning.lessonTtlDays`
as not shown.

`read_knowledge(id)` returns the full L2 content + metadata for a
specific entry.

The optional `repos` filter scopes a search to one or more repositories — see
[Repo-scoped knowledge](#repo-scoped-knowledge-multi-repo).

## Long-term memory retrieval

A different table (`memories`) and a different question. The knowledge base
answers "what do we have written down about this"; memory answers "what do I
know about the person I am talking to". Every turn injects a block of it into
the system prompt, bounded at 250 tokens (`DEFAULT_MEMORY_TOKEN_BUDGET`).

Two orderings feed that block, and the reason there are two is the whole of
this section.

`retrieveTop` ranks by **standing value** — how often a fact has been reached
for, faded by how long ago that was (`standingScoreSql`, with
`MAX_STANDING_DECAY` and `STANDING_HORIZON_DAYS` in
`rust/crates/octipus-db/migrations/`). It is the right answer to "what is always worth
knowing about this user" and it never looks at the question. While the whole
corpus fits the budget that costs nothing, because every fact is injected
either way. That is the case for a new user, and it is why the ordering was
fine for a year.

Once the corpus outgrows the budget, ranking by standing value alone
40-fact corpus — the size a daily user reaches in a few months — and asks
twelve questions each of which exactly one fact answers:

| Ordering | Answers that reached the model |
|---|---|
| standing value alone | 50% |
| interleaved with relevance | 100% |

Half is not bad luck, it is the ceiling: a query-independent ordering returns
the *same* block for every question, so the answer is present only if it
happens to be one of the rows the budget admitted, and no phrasing of the
question can change that.

So above the budget the corpus is asked a second question — `retrieveRelevant`,
nearest the turn by cosine — and the two lists are **interleaved**, not
concatenated. Alternating bounds each ordering's share of the block: the most
relevant fact is always in, and one topical question can never evict everything
the assistant always needs to know. There is no similarity floor; the rows are
the user's own facts, so the eight nearest the turn are the eight most related
things known about them, and a cosine threshold would be a model-specific
constant tuned on nothing.

### What counts as an access

`access_count` is bumped only for the rows the **relevance pass found** — the
ones the turn reached for — and never for rows that were merely included.

That distinction is load-bearing, and getting it wrong is what made the old
ordering a ratchet. Retrieval used to mark every row it returned as accessed,
so the standing page was measuring its own output: the page was fetched, every
row on it was counted, those rows scored highest next turn, and a row that had
never made the page had no way to ever be counted. Whatever twenty rows
happened to be there when the install warmed up stayed there for good, and a
fact learned last week started at zero and could not climb past them. You told
the assistant something, it agreed, and from the next turn the fact was
invisible.

Under the current rule `access_count` means "how often has this fact turned out
to bear on something" — a property of the fact rather than of the query that
fetched it — and a starved row can earn its way onto the standing page, because
the relevance pass reaches rows the page never shows. Nothing is counted at all
on the paths where the whole corpus is injected: when every fact is in the
block, "which one was accessed" carries no information.

The score fades for the same reason it is logarithmic. `ln(1 + access_count)`
because the difference between two recalls and ten is real and the difference
between forty and fifty is noise; a recency multiplier because without one, a
fact that mattered during a project that ended last spring outranks everything
learned since, forever. The fade is bounded at half — like the knowledge base's
freshness factor above, it re-orders near-ties and lets a current fact win, but
never buries the thing genuinely most used about the user.

### When the relevance pass is skipped

The semantic pass is skipped entirely when it cannot help or cannot run:

- the corpus already fits the budget (the common case, and the cheap one — no
  embedding call is made at all),
- the caller passed no turn text,
- no model is bound to the `embedding` topic, or the embedding call fails.

Each of those falls back to exactly the pre-Phase-6 block, so the feature has
no configuration and no failure mode beyond "you get what you got before".

## Where a memory comes from

Long-term memory learns **only from your own messages**, and every memory
written since migration 0190 keeps the words it came from.

- **Your words are the only evidence.** A message counts as yours when it is a
  stored `role='user'` row in your own session, written by you, typed by a
  person (`metadata.trigger` absent or `user` — not a schedule, a monitor, a
  Companion handoff, a listen probe or a remote member), not text the service
  composed for the agent (`metadata.synthetic` — the plan brief run on "go"
  is stored as a user row and marked so), not an internal coordination input,
  and in the session's current conversation (not from before a clear). The
  assistant's replies, tool output, web pages, compaction summaries and plan
  briefs are never evidence. A turn whose stored row is not yours spends no
  extractor call at all.
- **Every fact carries a quote.** The per-turn extractor, the learning review
  (`docs/SESSION-LEARNING.md`) and `remember_this` all hand in a verbatim
  `quote` and the messages it cites. The server loads those messages from the
  database, keeps only the ones that are yours, and keeps the fact only if
  one of them contains the quote after normalisation (NFKC, case folded,
  accents stripped, typographic quotes and dashes made plain, whitespace
  collapsed). The quote must also be at least three words and share a
  content word (four letters or more, not a stopword; inflections count;
  CJK words from two characters) with the fact written from it, so "I need"
  cannot carry an invented fact. Empty quotes, quotes over 400 characters and
  quotes that look like a secret (API keys, card or social security numbers,
  an IBAN, "my password is …", "PIN: …") are refused.
  Rejections are logged with their reason, never the quote
  (`rust/crates/octipus-memory/src/quote_basis.rs`, `rust/crates/octipus-memory/src/owner_messages.rs`).
- **The extractor may still read context.** After a turn it sees your
  message as numbered, citable evidence, and up to three earlier turns —
  the assistant's included — under a *REFERENCE ONLY* heading, so "that
  one" can be resolved. Reference text has no number and cannot be cited.
- **On `memory.extractionCadence: on_compaction`** the extractor reads your
  own messages in the stretch the checkpoint summarized (newest first, at most
  three batches of eight), not the summary. The plan-execution path ("go")
  no longer extracts at all: the brief is the planner's text, and your
  messages that shaped it were read on their own turns.
- **What is stored.** `source_quote` (PII-redacted, ≤ 400 characters) next to
  `source_message_id`; `kind` (`fact`, `preference`, `plan`, `event`,
  `possession`); `status` — `tentative` (said once), `observed` (said in more
  than one message) or `stated` (you asked for it to be remembered); and
  `expires_at` when you said when it stops being true — a date is the end of
  that day in your timezone (your profile's, else UTC), and "today" in the
  extractor's prompt is your local date. The Memory page shows
  the quote under each fact, and `GET /api/memory` returns all of these.
- **Temporal hygiene.** Recall skips a fact from its `expires_at` on. A daily,
  model-free repair pass (`rust/crates/octipus-memory/src/repair.rs`, from the cron tick)
  retires those still active (`archive_reason = 'expired'`; a fact you or the
  judge already retired keeps its own date and reason) and folds exact
  duplicates — same text after normalisation, same workspace, role scope,
  fact type, kind and end (a permanent fact is never folded into one that
  ends) — into one (`merged`; a tentative survivor becomes observed when the
  duplicate came from another message). When a new fact arrives the judge
  compares it only with live facts, never ended or retired ones. A superseded
  fact records `superseded`, a fact you negated `contradicted`. A delete from
  the Memory page leaves the reason empty.

What this does **not** cover:

- The quote proves the words are yours and share a word with the fact, not
  that the fact follows from them: a quote that shares one word with an
  invented fact still passes. The extractor is told a quote must state the
  fact on its own, but the check cannot judge meaning.
- If you paste text — an email, a web page — into your own message, it is
  your message, and a quote from it passes.
- Paraphrases are not merged by the repair pass ("prefers tabs" / "likes tabs
  better"); that is still the judge's job when a new fact arrives. Facts that
  go stale without an end date are not retired (`stale` is reserved for that
  and nothing writes it yet).
- Memories written before migration 0190 have no quote, kind or status. They
  are still recalled and shown; nothing back-fills them.
- A scheduled prompt is your earlier words, but its run is not read for
  memory: the run may splice fetched content into the stored row.

## Seeing and undoing changes

When a turn changes something about the assistant itself, the conversation shows
one line with **View** and **Undo**: a memory saved, updated or forgotten (by
`remember_this`, by what is learned after a turn, or by a learning check), a
standing instruction saved or removed, the persona written, or a skill edited
with `update_skill`. A memory learned after the answer appears a little later.

**Undo** puts the item back only while it is still as that change left it; if it
has moved on since, nothing is written and the line says so. Lines are kept per
conversation (the newest 100 are shown) and go when the conversation is deleted.

Not listed: edits you make yourself on the Memory, Persona or Skills pages,
people profiles, notes, skill proposals awaiting your approval, and the daily
upkeep of memories and lesson notes. The lines are shown in the web and desktop
chat only, not in linked chat apps. The routes are
`GET /api/sessions/{id}/self-changes` and
`POST /api/sessions/{id}/self-changes/{changeId}/undo`.

## Code-exclusion policy (raw code is never indexed)

**Raw source-code files are excluded from the general knowledge base.** Earlier
whole-file indexing reduced retrieval quality by mixing code chunks with curated
and generated knowledge. This policy does not prohibit dedicated code indexes:
optional MCP code-search services can maintain separate, rebuildable indexes
without adding source chunks to Octipus's document retrieval. Agents should use
indexed results to locate code and verify the current files before editing.
The built-in navigation tools (`repo_registry`, text search, and file reads)
remain available without an external index. What the KB stores for a repo
are **generated summaries** — repo-map digests and `AGENTS.md` (see
[Repo-scoped knowledge](#repo-scoped-knowledge-multi-repo)).

### What counts as "code"

`isCodeFile()` (`rust/crates/octipus-rag/src/chunker.rs`) decides, by:

- **Extension** — `.ts/.tsx/.js/.go/.rs/.py/.java/.rb/.php/.c/.cpp/.cs/.swift/
  .kt/.scala/.sh/.lua/.vue/.svelte/…` (the full set is in `CODE_EXTENSIONS`).
- **Bare filename** — extension-less build/script files: `Dockerfile`,
  `Makefile`, `Rakefile`, `Gemfile`, `Jenkinsfile`, `Vagrantfile`, …

Prose and data stay indexable: `.md`, `.txt`, `.rst`, `.csv`, `.log`.

### Where it's enforced (defense in depth)

The guard lives at the indexer chokepoint so **no caller can bypass it**:

| Layer | Behaviour |
|---|---|
| `FileIndexer.indexFile` | Throws `CodeFileNotIndexableError` for a code file **regardless of the requested purpose** — this also closes the `index_directory --patterns '**/*.ts'` bypass (a glob that would otherwise index code under `'document'`). |
| `FileIndexer.indexDirectory` | Silently skips code files (debug-logged), so a mixed glob indexes the prose and ignores the code. |
| `EmbeddingService.indexText` | Throws on the retired `purpose='code'` — a backstop for any direct caller that doesn't go through `FileIndexer`. |
| Knowledge tool `index_file` | Returns a clear "not indexed" message for a code file before calling the indexer. |
| REST `POST /api/knowledge/index` | `400` for a code-file path or `purpose='code'` (fail-loud — no silent coercion to `'document'`). |

The shared explanation text is `CODE_NOT_INDEXED_MESSAGE`
(`rust/crates/octipus-rag/src/chunker.rs`), reused everywhere so the message never drifts.

## Repo-scoped knowledge (multi-repo)

In a [multi-repo workspace](./MULTI-REPO.md), the knowledge base carries a
`repo_id` dimension so search can target one repo, a chosen subset, or span the
whole suite — instead of one undifferentiated per-user corpus.

### What gets indexed per repo

When the repo registry is scanned (`scan_repos` / `POST /workspace/repos/scan`),
each repo's **generated/curated** content is indexed into `embeddings`, tagged
with its `repo_id` — and **never any raw code**:

| Content | `purpose` | `source_id` |
|---|---|---|
| Repo-map digest (top-level dirs, entry points, build/test/lint commands) | `knowledge_artifact` | `repo:<repoId>:map` |
| Curated `AGENTS.md` (the project guide) | `document` | `repo:<repoId>:agents` |

Embedding work is incremental: each item is stamped with a `fileSha` and an unchanged
repo-map/`AGENTS.md` is skipped (`isFileIndexed`), so a scan only re-embeds what
actually changed.

Missing or empty guides are removed from repo knowledge on rescan; symlinked
`AGENTS.md` files are not indexed. Embedding failures do not prevent native
registry and symbol navigation. Scanning does not automatically erase historical
knowledge for repositories removed from disk; delete unwanted indexed content
separately if needed.

### Scoping a search

- **Agents** — `search_knowledge(query, …, repos: "core, web")`. `repos` is a
  comma-separated list of repo **unique names, ids, or absolute paths** (get them from the
  `repo_registry` tool); it resolves to registry ids and filters
  `embeddings.repo_id`. Omit it to search visible repo artifacts plus non-repo content. Agent searches
  exclude artifacts belonging to other users’ registry entries or unavailable roots.
  Explicit unknown, unavailable or ambiguous repository references fail with an
  error; they never silently broaden an agent search to the whole knowledge base.
- **REST** — `POST /api/knowledge/search` with `repoIds: ["<uuid>", …]`.
- Every hit carries its `repoId`, so results are attributed to a source repo
  without parsing file paths.

Under the hood, `SearchScope.repoIds` adds a parameterized `repo_id IN (…)`
predicate to `search` / `ftsSearch` / `hybridSearch` (both RRF CTEs). Non-repo
surfaces (notes, the global `/docs` corpus) are unaffected.

## Roles with `knowledge` tool

Ten roles carry both `knowledge` and `task_state` as of the May
2026 memory-redesign cleanup. The pairing is intentional —
specialists that look up documents also look up sibling outputs.

| Role | `knowledge` | `task_state` | Rationale |
|---|:---:|:---:|---|
| research | ✓ | ✓ | Primary knowledge consumer/producer |
| coding | ✓ | ✓ | Look up past solutions, see peer review findings |
| review | ✓ | ✓ | Reference past decisions and standards |
| general | ✓ | ✓ | General-purpose needs broad access |
| ai | ✓ | ✓ | RAG / model integration work |
| writing | ✓ | ✓ | Reference existing docs |
| data | ✓ | ✓ | Look up schemas and patterns |
| security | ✓ | ✓ | Reference past audits and findings |
| qa | ✓ | ✓ | Cross-reference test reports |
| architecture | ✓ | ✓ | Reference design notes + audits |
| design, devops, finance, automation, pm, communication | ✗ | ✗ | Domain-bounded; lookups come via the root agent |

## Retention

Per-purpose retention lives in the `retention_policies` table
(seeded by migration 0051; editable in place). Each row carries an
age cap and an optional LFU axis:

| Purpose | Max age | LFU prune below | After (days) |
|---|---|---|---|
| `document` | none | none | (cascade with documents) |
| `code` | — | — | (retired — raw code is never indexed) |
| `image_description` | none | none | (cascade with documents) |
| `knowledge_artifact` | 365 | < 1 access | 180 |
| `message` | 90 | none | — |
| `ephemeral` | 7 | none | — |

The cleanup loop (`rust/crates/octipus-api/src/cron_sweeps.rs`) runs four
passes in order:

1. Per-purpose retention (the table above)
2. Orphaned `document` rows whose parent is missing
3. Legacy `ephemeral` sweep (rare; mostly catches probe rows)
4. Short / low-quality entries (`length(content) < minContentLength`)

A weekly run is wired into the cron runner with default thresholds.
The audit log lands in `cleanup_audit_log`, stamped with the user whose
knowledge base was cleaned (NULL for an install-wide run).

### Manual cleanup

```bash
curl -X POST http://localhost:3005/api/knowledge/cleanup \
  -H "Authorization: Bearer <token>" \
  -H "Content-Type: application/json" \
  -d '{"dryRun": true}'
```

This cleans the caller's own rows. An admin cleans the whole install with
`/api/knowledge/cleanup?scope=install` (audited).

Agents can call `cleanup_knowledge(dry_run?, max_age_days?,
min_content_length?)` via the knowledge tool; it cleans the user's own rows.

### Asymmetric retrieval prefixes

Many retrieval models are trained with a task instruction on each side
and lose recall without it: `nomic-embed-text` expects
`search_document: ` on stored chunks and `search_query: ` on the query;
instruct-style models want a preamble on the query only; most hosted
APIs (OpenAI, and anything symmetric) want neither.

Nothing is inferred from the model id — which model is bound to topic
`embedding` is a per-install choice, and the model may not even exist on
another machine. The prefixes live on the model row itself, in
`model_config.metadata`:

```json
{ "embedPrefixes": { "document": "search_document: ", "query": "search_query: " } }
```

Unset (the default) = no prefix on either side, which is correct for
symmetric models. Consult the model card of whatever you bind; a wrong
prefix is worse than none.

Every embedding call declares its side (`generateEmbedding(text, 'query')`);
storage paths default to `'document'`. When prefixes are configured, the
row's `embedding_version` gains a `+p<hash>` suffix, so switching schemes
on a populated table shows up as drift instead of silently degrading
similarity — re-index those rows.

### Embedding-drift check

Multiple `embedding_version` values in the same table mean cosine
similarity across them is meaningless. The startup path logs a
warning when drift is detected; the operator can get the breakdown
with:

```bash
octipus check-embedding-drift
```

The script exits 1 on drift so a CI gate can pick it up.

## Vector indexing

Migration 0047 made the embedding column dimensionless to support
embedding-model swaps; the cost was pgvector couldn't build HNSW on
a dimensionless column. Migration 0055 restored HNSW for tables that
had rows when it ran; since a migration runs once, the same decision
now runs at boot and daily from the cron runner
([vector index maintenance](../rust/crates/octipus-db/src/vector_indexes.rs)).

- **Empty table** → leave dimensionless. HNSW arrives on the first
  check after data lands (at most a day, or the next restart).
- **Single distinct dimension** → `ALTER COLUMN TYPE vector(N)` +
  `CREATE INDEX CONCURRENTLY … USING hnsw (embedding vector_cosine_ops)`.
  One-time table rewrite, data preserved; views over the column
  (`memories_active`) are recreated around it.
- **Multiple distinct dimensions** → warn with the drift count and
  skip. Run the drift-check script for the breakdown.

Both `embeddings.embedding` and `memories.embedding` are handled; once
a valid HNSW index exists the check is a catalog lookup. Vector
queries order by the bare distance (`embedding <=> $q` ascending) —
`ORDER BY 1 - (embedding <=> $q) DESC` is the same order but cannot
use the index.

## Local embeddings

An **optional** embedding model that runs on the Octipus server itself: no
key, no cloud, content at protection levels 3–4 may be embedded. Nothing is
downloaded unless an admin says yes; Octipus runs without any embedding model
(search and memory recall are then off, and nothing is chunked).

| Where | How |
|-------|-----|
| Topics page | Embedding lane → **Install local embeddings** (progress shown; Remove when installed) |
| `octi setup` | Optional "Search & memory" step, only while no embedding model is bound (default: skip). `--quick` never asks; it prints a tip. Non-interactive: `OCTIPUS_SETUP_EMBEDDING=local\|ollama\|openai` |
| Topics → Local Embedding | Install the engine and select an embedding model. |
| Web onboarding | "Search across your documents…" → **Yes, on this server** (only where a build exists) |

Files listed in the [pinned engine manifest](../rust/crates/octipus-models/src/local_engine/manifest.json):

- **Engine:** llama.cpp `llama-server`, one release tag, the build for this
  platform (Linux x64/arm64, macOS arm64/x64, Windows x64/arm64; Metal on
  Apple silicon). `--gpu vulkan` takes the Vulkan build where one exists
  (Linux x64, Windows x64; native installs with a Vulkan driver — the
  Docker image has none, and llama.cpp falls back to the CPU when no GPU
  backend loads). The archive must come from the release's own download
  location and match its SHA-256 from the pinned manifest or the GitHub release digest, and the binary must run (`--version` exits 0 and
  prints its build) with the library path it starts with, before it is used.
- **Model** (default `embeddinggemma-2`, Q8_0, about 310 MB, 768 dimensions,
  100+ languages; also `embeddinggemma-300m` and `qwen3-embedding-0.6b`), at
  a pinned Hugging Face revision, SHA-256 verified, with its query/document
  prefixes set on the row (see Asymmetric retrieval prefixes).
- Before the row is created, the engine is started and a probe text is
  embedded; the vector's dimension must match the manifest.

**Binding.** The model is bound to the embedding lane **only when the lane is
unbound**. An embedding model already in use is never replaced: the local
row is added unbound and the install says so. To switch, bind it on the
Topics page and rebuild the vectors (Vector indexing, Embedding-drift check).

**Running.** `llama-server` listens on 127.0.0.1, on a free port, with a new
API key each start, passed in its environment (never on the command line,
which other local users can read); the slots endpoint is off. It starts on the first embedding (and at boot only when
its row is the bound embedding model), stops after
`localEngine.idleStopMinutes` idle (default 30; 0 = never) and with Octipus,
and restarts on demand after a crash (not after three crashes in five
minutes). `/api/health` and `octi doctor` report it only when installed.

**Updates.** A new engine tag in the manifest is fetched at boot beside the
build in use and switched to after its probe passes; vectors are unaffected.
A new default model is never swapped under an existing binding.

Only one install, update or removal runs at a time: a different request
meanwhile is refused (HTTP 409), the same one joins it.

To run chat models on llama.cpp yourself, see
[CUSTOM-PROVIDERS.md → Running your own models with llama.cpp](CUSTOM-PROVIDERS.md#running-your-own-models-with-llamacpp).

**Remove.** Stops the engine and deletes its files and rows. If the local
model was bound, the lane is unbound and search reports that no embedding
model is configured.

## Dedup

A unique index on `(purpose, source_id, content_sha256, user_id,
workspace_id) NULLS NOT DISTINCT` makes re-inserting the same content into
the same source by the same owner a no-op rather than a duplicate row; two
owners indexing the same path keep separate rows. The previous "find duplicates by content
match" cleanup pass was retired with the index in place.

## Schema

```sql
CREATE TABLE embeddings (
  id                 uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  source_id          text NOT NULL,
  user_id            uuid,
  workspace_id       uuid,
  content            text NOT NULL,
  embedding          vector NOT NULL,     -- vector(N) once 0055 pins it
  content_tsv        tsvector,            -- auto-generated for PostgreSQL full-text
  model              text NOT NULL,
  abstract           text,                -- L0 summary
  overview           text,                -- L1 key points
  metadata           jsonb DEFAULT '{}',
  purpose            text NOT NULL,       -- see "The purpose column"
  content_sha256     text NOT NULL,       -- dedup key
  embedding_version  text NOT NULL,       -- "<model>/<dim>" drift detection
  access_count       integer NOT NULL DEFAULT 0,
  last_accessed_at   timestamptz,
  parent_chunk_id    uuid REFERENCES embeddings(id) ON DELETE SET NULL,
  section_path       text[],              -- root → leaf heading titles
  heading_level      smallint,            -- 0=body, 1=H1, …
  doc_id             uuid REFERENCES documents(id) ON DELETE CASCADE,
  repo_id            uuid REFERENCES workspace_repos(id) ON DELETE SET NULL,
                                          -- multi-repo scope (0073); NULL = non-repo
  created_at         timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX embeddings_dedup_idx
  ON embeddings (purpose, source_id, content_sha256);
CREATE INDEX embeddings_repo_id_idx ON embeddings (repo_id);
-- HNSW + GIN indexes created by 0055 once dimension is homogeneous.
```

## Configuration

| Env / setting | Default | Description |
|---|---|---|
| `memory.extractionCadence` (config) | `per_turn` | When the memory extractor runs: `per_turn` (after every user turn, on that turn's message), `on_compaction` (on session compaction, on your own messages in the compacted stretch — never the summary), or `off`. Knowledge-base indexing is unaffected. |
| `AGENT_TASK_RECORDING` (env) | `true` | Toggle whether completed agents record their outputs to `task_state`. |
| `RAG_AUTO_INDEX` (env) | `true` | Reserved — agent-output auto-index was removed in Phase B; this flag is now used only by tests. |

## Setup requirements

1. PostgreSQL with the `pgvector` extension installed.
2. Optional: an embedding model bound to topic `embedding`. The local
   engine (Local embeddings above) needs no key; or `ollama pull
   nomic-embed-text` and create the row on the Models page. Without one,
   search and memory recall are off and nothing is chunked.
3. Start the backend to apply pending migrations.
4. Optionally bind a model to topic `memory_extraction` to enable
   the long-term memory pipeline (Phase D); the knowledge-base path
   is independent.

## Key files

| File | Purpose |
|---|---|
| `rust/crates/octipus-rag/src/search.rs` | Vector, full-text, and hybrid search |
| `rust/crates/octipus-api/src/cron_sweeps.rs` | Per-purpose retention + cleanup audit |
| `rust/crates/octipus-rag/src/index.rs` | Chunk indexing and storage |
| `rust/crates/octipus-rag/src/chunker.rs` | Markdown chunking and code exclusion |
| `rust/crates/octipus-api/src/repo_graph.rs` | `indexRepoKnowledge()` — indexes each repo's map + `AGENTS.md` scoped to `repo_id` |
| `rust/crates/octipus-api/src/routes/health.rs` | Boot-time KB self-check (DB + embedding model + vector write round-trip) |
| `rust/crates/octipus-api/src/routes/documents_worker.rs` | Document upload pipeline (extract → categorise → summarise → index) |
| `rust/crates/octipus-tools/src/knowledge.rs` | MCP-style tool — search, read, index, cleanup, stats |
| `rust/crates/octipus-tools/src/task_state.rs` | Sibling-agent output discovery (memory-redesign Phase B) |
| `rust/crates/octipus-db/migrations/` | SQL schema and migrations |
| `rust/crates/octipus-db/migrations/0049_embeddings_purpose_versioning.sql` | Added `purpose`, dedup unique index, access tracking |
| `rust/crates/octipus-db/migrations/0051_retention_policies.sql` | Seeded per-purpose retention defaults |
| `rust/crates/octipus-db/migrations/0052_embedding_hierarchy.sql` | Document hierarchy columns (`parent_chunk_id`, `section_path`, `doc_id`) |
| `rust/crates/octipus-db/migrations/0055_vector_hnsw_when_homogeneous.sql` | Auto-pin vector dimension + create HNSW |
| `rust/crates/octipus-db/migrations/0056_drop_source_type.sql` | Retired the legacy `source_type` column |
| `rust/crates/octipus-db/migrations/0073_cloudy_glorian.sql` | Added `embeddings.repo_id` (multi-repo scope) + index |
| `rust/crates/octipus-mcp/src/groups.rs` | External-model MCP bridge |
| `rust/crates/octipus-memory/src/` | Layer 1 — long-term user-fact memory (extract → verify quote → judge → apply, turn-start retrieve, supersession chain) |
| `rust/crates/octipus-memory/src/repair.rs` | Daily model-free repair: expire past `expires_at`, merge exact duplicates |
| sql` | PostgreSQL trigger that publishes changes on `task_state_<session_id>` |
| `rust/crates/octipus-api/src/meta_tools.rs` (`remember_this`) | Agent-callable memory write — requires a quote from one of your recent messages in the session |
| `rust/crates/octipus-api/src/routes/memory.rs` | Operator REST — list / chain / soft-delete user memories |
| `web/app/memory/page.tsx` | UI for the same — including supersession-chain view |

**Last updated 2026-12-21.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
