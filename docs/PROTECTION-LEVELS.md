# Protection levels

Every piece of business content carries a protection level: how sensitive it
is, which decides where it may be processed. This is point C6 of the
[business OS plan](plans/business-os.md), the privacy gateway. It is built in
four steps: C6a, the levels; C6b, routing by level; C6c, pseudonymization;
C6d, plugin calls.

## The levels

| Level | Name | Meaning | Examples |
|---|---|---|---|
| 1 | Public | May be published. | Price lists, opening hours, the website text |
| 2 | Internal | For the business, not personal. | Procedures, supplier terms, internal notes |
| 3 | Confidential | Personal data. | Customer and patient master data, invoices, ordinary correspondence |
| 4 | Strictly confidential | Special categories and anything that would harm someone if leaked. | Health data, KIM messages, HR files, legal matters, bank data |

**Unclear counts as 4.** Content nobody has classified is treated as the most
sensitive, never the least.

## Where levels live (C6a)

| Content | Level | Starts at |
|---|---|---|
| Documents | `documents.protection_level` | The upload's level, the scan folder's or the mail account's default, else unclear |
| Cases | `cases.protection_level` | The level given at creation, else unclear |
| Records | `records.protection_level` | The level given (null: unclear), else its record type's `defaultProtectionLevel`, copied when the record is created |
| Mail messages | `mail_messages.protection_level` | Its account's `defaultProtectionLevel`, else unclear. A reply draft quotes the original: it starts at the higher of the two |
| Filed attachments | the document's level | Their message's level at filing time |
| Cases opened by a form | the case's level | The level of the record the submission created |

A stored level is the content's own: a default is copied when content is
created, and changing a source's default later does not reach content made
before. Null always means unclear, which counts as 4.

Defaults are set on the source: record types, mail accounts (the KIM mailbox
at 4, info@ at 3), and scan folders (the fax drop at 4).

### Who changes a level

- **A person** may set any level, or clear it back to unclear:
  `PUT /api/protection/:kind/:id { "level": 1-4 | null }`, where kind is
  `document`, `case`, `record` or `mail`. This goes through the caller's
  content scope (in a space: editors). Cases and records also take
  `protectionLevel` at creation, and an upload takes `protectionLevel` as a
  form field.
- **An agent** may only **raise** a level (tool `raise_protection_level`):
  it found health data in a document, or a salary in a record. It can never
  lower one, and never clear one to unclear: lowering decides that data may
  go further, and that is a person's decision. The condition is part of the
  write itself, so an agent's raise that races a person's change never ends
  lower than the person set it.
- Levels are set through the scope alone: an admin's by-id access to another
  user's personal content does not extend to its level.
- The API route counts its caller as a person. An API token given to an
  external agent counts as a person too, so keep such tokens away from
  `/api/protection`.

Lists and reads show the level: the API's rows, and the cases, records,
documents and mail tools (as the effective level, 1-4).

## Routing (C6b)

A session carries the highest level of anything it has read, and that level
never goes down within the session. While the `protection` module is on:

- **Level 4:** the session's model calls go to local models only.
- **Level 3:** the same, unless the owner lets a local model anonymize the
  content for an external one ([below](#level-3-a-local-model-anonymizes-c6c)).
- **Level 1-2:** the bound model, which may be Claude in the EU.

A model counts as local when its data policy says `hosting: local`, as
`rust/crates/octipus-api/src/install_host/decision.rs` decides for decision models: Ollama on a private
endpoint (and not one of Ollama's cloud models), the speech engines and the
local embedding engine Octipus runs itself, or a row with an explicit local
`dataPolicy`. For a custom endpoint (llama.cpp, LM Studio, vLLM, …) that is
the model editor's **Runs on this machine / network** switch: it is offered,
and accepted by the API, only for an endpoint at localhost, a private address
or a `.local`/`.lan` host (`rust/crates/octipus-api/src/install_host/decision.rs`), and moving such a
row to a public endpoint is refused. Tick it only when that server runs the
model itself, not when it forwards to a cloud service. A CLI agent runs on its
vendor's servers and never counts as local, and neither does a LiteLLM proxy
row or a fallback to the LiteLLM proxy.

### What it needs to be on

Protection needs a local model that can call tools: without one, everything
at level 3-4 could only be refused. So the module cannot be turned on while
there is none (Settings → Modules says why and links to Models; the API
answers 409, and the onboarding leaves the module off and says so). Set one up
on **Models**: an Ollama model on this network, or a custom endpoint with
**Runs on this machine / network** switched on. It can always be turned off,
and when the last local model goes while it is on, the same place says that
confidential content is refused until there is one again.

**Which local model.** Settings → Modules → Protection levels → *Local model
for protected content* (`protection.localModel`). *Automatic*, or a model
that is no longer usable, means: the default model when it is local, else the
first local model by priority and name. A user who may not use the install's
models gets their own local ones only.

### What raises the level


| Source | Level |
|---|---|
| The documents, cases, mail and records tools | each item's effective level (lists included: titles are content) |
| `search_documents`, `search_knowledge`, `read_knowledge` | the levels of the documents the hits come from; a document deleted since it was indexed counts as unclear |
| Recall (passages handed to the agent as it starts) | the same, before the model is chosen |
| A file attached in the chat | the sensitivity selected by the user before sending (1–4); unclassified files ask for a choice before reading |
| `raise_protection_level` | the new level |
| Reading through a [connection of a shared space](PROJECT-CONNECTIONS.md#protection-level) | the level an owner gave the connection |

Notes, tasks and contacts carry no level of their own yet and raise nothing
when they are read. The level is
recorded whether or not the module is on, so switching it on later applies
to what a session already read. It is kept in `sessions.protection_level`.

The web composer asks for attachment sensitivity before sending files. The
choice applies to all files in the message, including files attached from the
workspace viewer. The server validates `fileRefs[].protectionLevel` on REST and
gateway turns. While protection is on, a missing choice stops processing before
reading the file or raising the conversation level; it does not label the file
strictly confidential. Existing conversations retain their highest recorded
level. The composer says what each choice means here: which model answers, or
that a level cannot be picked because there is no local model. A file marked 3
or 4 that no local model of the user could read is refused before it is read
and before the conversation's level rises, so the conversation can go on
without it. With protection off the composer does not ask.
The terminal app asks the same when you send a message with files; Esc puts
the message back into the input. Unclassified files that are processed then count
as 4 if protection is enabled later.

### What happens at 3-4

- **Choosing the model.** The root agent and every child are switched to the
  [local model](#what-it-needs-to-be-on) when the bound one may not answer.
- **Mid-turn.** When a tool result raises the level and the model of the running
  turn may not see it, the turn stops before its next call and says why. The
  next turn runs on the local model.
- **No local model.** The turn stops and says so, rather than sending the
  data out, and names where to set one up and which one would be used.
- **CLI agents** are not started for such a session. One already running when
  the level rises is given nothing more of the conversation: the result of the
  call that raised it and of every later one is withheld with the reason, and a
  message sent into the running turn is not passed on: the turn ends and says
  why. The next turn runs on the local model.
- **The turn's helpers** follow the session too. Session compaction, side
  questions, the `/intake` brief, distilling a skill and the replies on a
  phone call run on a local model instead. Memory extraction, the learning
  review and the decision models are refused on a remote model. A helper that
  is refused says why in its own result or in the log; the turn goes on.
- **Recall and tool search** use the user's message as their query. Where a
  remote embedding model may not get it, the remembered facts are picked by
  age and use and the tools by keyword.
- **Every model call** is checked once more before it leaves: completions and
  streams, embeddings, image descriptions, OCR and decision models. An
  embedding model cannot be swapped for another (its vectors would not match
  the index), so a remote one is refused: bind a local embedding model.
- **Images** attached in the chat are described by a local model that reads
  images, or not described at all, and the agent is told why.

### The document pipeline

OCR, category, summary and indexing follow the document's own level the same
way: a document at 3-4 (an unclassified one included) is read by local
models. A remote native-OCR endpoint is skipped for the vision path, and the
default model is replaced by a local one for the category and the summary.
The level is read again before each call, for each page of a scan too, so a
document classified while it is processed follows its new level from there on.
When a step finds no local model, the document is marked failed with the
reason; it is not tried again until someone starts it anew. The search index
comes last and is the exception: when the embedding model may not read the
document, its text, category and summary are kept, the document is completed,
and it is indexed once a local embedding model is bound. The passages that
indexing summarizes and embeds follow the same level. Bind the `ocr`, `vision`
and `embedding` topics to local models.

### Notes, lessons and skills

A note has no level of its own. What an agent writes from a conversation
follows that conversation's level: indexing a note, summarizing its passages,
suggesting links for it, and comparing or merging lessons and proposed skills.
The level is read when the work is done, so a conversation that rose later
counts with its new level. When several texts go into one call, the highest
level counts. Notes, lessons and proposed skills keep a record of the
conversations their text came from, whoever edits or moves them later; the
record is not shown, because a note in a space may come from someone's private
chat. A deleted conversation leaves its id and its level behind, so its notes
and lessons keep that level. A source of which nothing is known counts as
unclear, also for older notes, lessons and skills whose conversation is gone.
Notes written before this record existed (migration 0234) count as unclear too
when the record of the agent that wrote them has been cleaned up (after 14 days
by default), even if the conversation still exists.

At 3-4 the texts are read by a local model. Without one, a note is saved but
not indexed: the agent that wrote it is told why, and it is indexed once a
local embedding model is bound. What was indexed before stays findable until the
text changes; the search then no longer has the old text. Two
lessons or proposals that no model may compare both stay as they are, and a
skill is not distilled; the reason is given. What a person types into a note, a
skill that ships with the install and files of a repository carry no level.

## Pseudonymization (C6c)

Mail read for a summary, a reply or the inbox triage counts at its own level, as
what a conversation has read does.

A conversation at level 2 that uses a remote model sends its personal data as
placeholders: `[PERSON_1]`, `[ADDRESS_1]`, `[PLACE_1]`, `[IBAN_1]`, `[PHONE_1]`,
`[EMAIL_1]`, `[DATE_1]` (dates of birth) and `[ID_1]` (customer, patient and
insurance numbers, file references, tax ids). The answer is translated back
before anyone sees it: its text, a streamed answer (a placeholder split
across two chunks included), and the arguments of the tool calls it makes, so
a tool gets the real e-mail address, not `[EMAIL_1]`.

- **Level 3** goes to a remote model only where the owner allows it, and only
  after a local model read it (next section). Level 4 never leaves the house.
- **What is pseudonymized:** completions and streams, the conversation's
  messages and tool results included. A provider's raw copy of an earlier
  answer (Gemini's parts, Anthropic's content blocks, sent back as they are) is
  left out of such a request, and the provider rebuilds that message from its
  pseudonymized text, as for a conversation restored from the database.
  Embeddings, image descriptions, OCR and CLI agents carry the data as it is,
  so for them level 3 always stays local: a chat bound to a CLI agent is
  answered by the local model from level 3 on, whatever the setting. From
  level 2 on a PDF or a recording attached in the chat reaches a remote model
  as its text only ([MEDIA.md](MEDIA.md)). Decision models do not get
  placeholders: their privacy gate redacts personal data instead (one way),
  or refuses.
- **The mapping** belongs to the session and lives in memory: a value keeps
  its placeholder for the whole conversation, and a person's surname alone
  gets its own. Each request is pseudonymized whole from the stored
  conversation, which always holds the real values, so a restart only
  renumbers the placeholders.
- **What it finds** (`rust/crates/octipus-tools/src/pseudonymize.rs`): a common first
  name and a surname (Anna Müller, Hans-Peter Schmidt-Rottluff); a title and a
  name (Frau Dr. Özdemir, Herrn René Dupont); one or two first names and a
  surname (Anna Lena Müller); a street and number (Lindenstraße 12a,
  Hauptstr. 5, Sophie-Scholl-Straße 4, Am Markt 3); a postcode and place (10115 Berlin); IBANs that
  pass the checksum; phone numbers (+49, 0049, a leading 0); e-mail
  addresses; dates behind a birth label (geb., Geburtsdatum); identifiers
  behind their label (Kundennummer, Vers.-Nr., Patienten-ID, Az.) and
  Krankenversichertennummern. It errs on the side of replacing: a word taken
  for a surname costs some answer quality, a name missed leaves the house.
- A name with no first name from the list and no title is not found by these
  patterns. The evaluation against real-shaped samples is plan point C7.

### Level 3: a local model anonymizes (C6c)

A small local model may be too weak to do the work and still good enough to
find names. Settings → Modules → Protection levels → *Confidential content* →
**Anonymize, then use the external model** (`protection.remoteAtLevel3`,
default off):

1. Before a level 3 request leaves, the local model reads its texts and lists
   what identifies a person or an organisation: names in any language,
   companies (`[ORG_1]`), places, unusual identifiers (`[OTHER_1]`). The
   patterns above apply as well.
2. The chat's API model gets the placeholders and answers.
3. The real values are put back into the answer and the tool calls.

- **Fail closed.** No local model, no answer from it, or an answer that is not
  the list asked for: nothing is sent, and the turn says why.
- **It takes time.** The local model reads every paragraph once per
  conversation, about 6 000 characters per call; the first turn also covers
  the agent's instructions. What was read is kept in memory, so a restart
  reads it again.
- **It is not a guarantee.** A model can miss a value, and a text written to
  trick it can make it miss more. A description can identify someone without
  a name ("the mayor's only daughter"). Content where that matters belongs at
  level 4.
- **Pictures are not covered.** Images stay on local models at level 3.

## Plugin calls (C6d)

An administrator can manage an installed package’s supported data level and trusted
named destinations in **Administration → Plugin packages → Data access**, without
editing signed package files. Protected data uses chat and the host-rendered view;
custom plugin pages stay Public-only. See [Plugin data access](PLUGIN-DATA-ACCESS.md)
for the user and agent procedure, limits and update review.

Every plugin package declares the highest level it may see (`maxProtection`,
see [PLUGIN-PACKAGES.md](PLUGIN-PACKAGES.md)). While the `protection` module
is on, a call to one of its tools, resources or prompts from a conversation
holding content above that level is refused, and the agent is told why. The
arguments are written by an agent that has read that content, so the
conversation's level is what the call may carry.

A package that leaves `maxProtection` out may see level 1 when it lists
`network` hosts (a call to an outside system counts as leaving the house, like
a remote model) or the `web:read` host scope (the host fetches any URL it
names, and a URL can carry data out), and level 4 when it has neither (its
sandbox has no network). A package granted `web:read` or `model:complete`
sees level 1 only, even with a higher `maxProtection`.
The call is refused before anyone is asked to approve it. An artifact data
source on a plugin package's server is checked when the agent creates it: it
refreshes later without the conversation that wrote its arguments.
Operator-configured MCP servers are not plugin packages and are not gated.

A [model a plugin provides](PLUGIN-PACKAGES.md#model-providers) is a remote
model, whatever its settings say. It receives at most the level its package may
see and never level 3 or 4, also with `protection.remoteAtLevel3` on. Level 2
goes to it as placeholders, as to any remote model.

## Not yet

- Reading a memory or a note raises nothing: a fact remembered from a level 4
  conversation (extracted by a local model) can surface in a later
  conversation without raising it. Reading a document's file through the
  filesystem tools raises nothing either.
- Several server processes share a session's level through the database at
  the start of each turn; a raise in one process reaches another at its next
  turn, not mid-turn.
- What a plugin returns carries no level yet.
- Levels on notes, tasks and contacts (contacts hold personal data and will
  likely start at 3).
- A web control to set levels (the API is there).

### An older screenshot conversation is stuck at level 4

Older unclassified uploads may already have raised a conversation to level 4.
Editing one message, clearing the screen or changing a file label cannot
remove copies from tool results, summaries or existing model conversations.

- To keep working with the protected material, [set up a local model](#what-it-needs-to-be-on).
- For other work, choose **Start fresh** in a protected web chat. In Companion,
  choose **New request**. Your new Companion keeps the configured model and
  tools. The previous chat stays in Sessions with its original protection.
- To remove the entire previous chat instead, choose **Delete this chat…**
  and confirm **Delete chat and start fresh**. This deletes the session and
  its run history. Files and records in the workspace are separate.

A fresh chat gets a new identity. No transcript, draft, summary or CLI
conversation is copied from the old chat. Re-enter only safe context.
Accessing protected material again can require a local model again.
