# Octipus known issues to fix in the Rust port

This file collects defects in the current Node/TypeScript Octipus that were observed while running the Rust-port pipelines. Each entry records the symptom, the evidence, the root cause where it is known, and the behaviour the Rust implementation must have instead. The Rust port does not reproduce these defects. The item that ports a subsystem fixes the matching entries and adds a regression test for each.

Conformance rule: the differential suite compares Rust against the Node baseline. Where a fix below changes observable behaviour, the scenario records a deliberate deviation in the plan's handoff instead of expecting byte equality.

## Open

Checked on 26 December 2026. Every other entry is fixed or an accepted difference
from the old Node backend.

| # | What | Next step |
|---|---|---|
| 72 | The licences of the Postgres libraries shipped with the embedded database are not reviewed | The owner signs off |
| 51, 52 | The mobile app does not show a pipeline's or an agent's question. The backend half is done | Mobile app |
| 38 | A terminal test sometimes misses the last frame after a resize | Terminal client |
| 89 | No native Windows; WSL2 and Docker work | Later, by the owner's decision of 18 December 2026 |

Source references point to upstream `PatriceA/octipus` at `9f45b3bf`.

Status format: `fixed in <commit>` means the Rust fix and its named regression test are on `rust-port` and the test passed in the latest known-issues gate; `deferred: <reason>` names why the entry is open and which follow-up item owns it. All open Rust gaps are owned by item KI-C (`ad09077b`), which closes them in one item; the group names F1–F8 match the sections of the gate handoff. The known-issues gate (item `7b18a5ce`, 19 Dec 2026, at `213400ae`) set every status below; its evidence and the per-entry gaps are in `docs/handoffs/7b18a5ce.md`. A later item that fixes an entry updates its row. KI-C (`ad09077b`, 19 Dec 2026) closed every entry it owned. Its per-entry commits, regression tests and gate record are in `docs/handoffs/ad09077b.md`. Only the mobile-client halves of #51 and #52 remain deferred.

| # | Entry | Status |
|---|---|---|
| 1 | Pipeline results are lost when the parent turn's wait runs out | fixed in `17a4de67`; tests in `docs/handoffs/ad09077b.md` |
| 2 | User decisions inferred from free-text stage notes | fixed in `3d51909c`; tests in `docs/handoffs/ad09077b.md` |
| 3 | One pending decision pauses every item | fixed in `ffe73713`, `c177b10c`; tests in `docs/handoffs/ad09077b.md` |
| 4 | Contract retry ignores work committed by an earlier attempt | fixed in `7f391692`; tests in `docs/handoffs/ad09077b.md` |
| 5 | Outward actions are not gated by an unanswered question | fixed in `e838cbd6`, `91e04d7c`; tests in `docs/handoffs/ad09077b.md` |
| 6 | Token budget cannot be changed while the pipeline runs | fixed in `6efcb4cb`; tests in `docs/handoffs/ad09077b.md` |
| 7 | A deferred item blocks the whole run | fixed in `c12da7b1`; tests in `docs/handoffs/ad09077b.md` |
| 8 | An expired decision prompt cannot be presented again | fixed in `6467cd31`; tests in `docs/handoffs/ad09077b.md` |
| 9 | Item edits wait while an approval is open | fixed in `0aaa055c`, `27978bf5`, `cebe9930`, `c7fe20fb`, `b40ee3c3`; tests in `docs/handoffs/ad09077b.md` |
| 10 | A short id leaks the SQL query in the error | fixed in `7c558984`; tests in `docs/handoffs/ad09077b.md` |
| 11 | A question without options can only be approved or declined | fixed in `ba2eeb4e`; tests in `docs/handoffs/ad09077b.md` |
| 12 | A model provider's safety refusal fails the whole run | fixed in `90f6dfc5`; tests in `docs/handoffs/ad09077b.md` |
| 13 | A streamed zero-argument Claude tool call throws | fixed in `3ce2bac3` |
| 14 | Streamed Ollama reasoning is cut to its last piece | fixed in `3ce2bac3` |
| 15 | A stage that does no work is accepted as completed | fixed in `6659bb33`; tests in `docs/handoffs/ad09077b.md` |
| 16 | Truncating text that contains a special token throws | fixed in `e5171708` |
| 17 | A standing user authorization does not reach the stages, and a resumed stage re-raises its old open question | fixed in `6efcb4cb`, `74e3be55`; tests in `docs/handoffs/ad09077b.md` |
| 18 | A NUL byte in a tool result kills the worker and pauses the run | fixed in `c99bcdc8`; tests in `docs/handoffs/ad09077b.md` |
| 19 | The pipeline token budget does not match what the user is spending | fixed in `0eb92073`, `ad1a2b7a`; tests in `docs/handoffs/ad09077b.md` |
| 20 | The visible work plan does not show the pipeline's items, so the user cannot see progress | fixed in `ec22015d`; tests in `docs/handoffs/ad09077b.md` |
| 21 | A git push to a repository on this machine fails without `path` | fixed in `ae670f3c`; tests in `docs/handoffs/ad09077b.md` |
| 22 | Local git receivers with whitespace skip repository hardening | fixed in `8bafd282` |
| 23 | The profiles tool reads and changes any user's profile by id | fixed in `fccd3a0f` |
| 24 | Every plan-item write bumps the visible work plan's revision, even when nothing changed | fixed in `7fadd03d`, `b42ca03e`; tests in `docs/handoffs/ad09077b.md` |
| 25 | Compose merge keys hide `extends`, env files and build paths from the raw-file guard | fixed in `bff3db26` |
| 26 | An expired CLI login is reported as "provider quota unavailable" | fixed in `4a99fa47`; tests in `docs/handoffs/ad09077b.md` |
| 27 | A stage's uncertain-action record cannot be resolved by the coordinator it is handed to | fixed in `87ae3ce6`, `2c7428f8`, `57930a05`; tests in `docs/handoffs/ad09077b.md` |
| 28 | Ending the chat turn that resumed a pipeline kills the running stage's shell command | fixed in `46c3d9fa`; tests in `docs/handoffs/ad09077b.md` |
| 29 | A failed swarm child keeps its brief hash, so a refused retry wedges the brief for the session | fixed in `a21ad54a` |
| 30 | Resuming after an unanswered or rejected plan approval runs every item without sign-off | fixed in `79e4c353` |
| 31 | A short user message during a running turn fails the turn with `[ede_diagnostic] … stop_reason=null` | fixed in `39054a5c`; tests in `docs/handoffs/ad09077b.md` |
| 32 | Parallel lanes use the chat session's project folder, not the repository the run works in | fixed in `ae6403b0`, `7bdf3d03`; tests in `docs/handoffs/ad09077b.md` |
| 33 | A POSIX link name containing a backslash escapes the workspace | fixed in `1e14cd98` |
| 34 | The read-only stage check counts gitignored build output as edits | fixed in `7f391692`; tests in `docs/handoffs/ad09077b.md` |
| 35 | `resume_pipeline fromStage` re-enters the legacy serial checkpoint, not the blocked lane | fixed in `aa33407b`; tests in `docs/handoffs/ad09077b.md` |
| 36 | A transient DNS outage fails stages over to a provider whose login is broken, and blocks the lanes | fixed in `fe146cc7`; tests in `docs/handoffs/ad09077b.md` |
| 37 | The read-only stage check counts byte-identical rewrites of tracked files as edits | fixed in `7f391692`, `e1c43e87`; tests in `docs/handoffs/ad09077b.md` |
| 38 | TUI resize e2e test flakes: the final-size frame is sometimes never drawn | deferred: TypeScript TUI test flake; TUIs stay unchanged by the port (plan §1, D3), owner is the TUI renderer, not the Rust backend |
| 39 | QA keeps failing an item against acceptance criteria the owner already waived | fixed in `0583f31a`, `644187d4`, `1c0f3219`, `ad3c3488`; tests in `docs/handoffs/ad09077b.md` |
| 40 | An item requeued to run alone starves behind earlier items that start one by one | fixed in `3269e44f`, `f0f8d623`; tests in `docs/handoffs/ad09077b.md` |
| 41 | Lane footprints with wildcards in the same folder always count as overlapping | fixed in `7fadd03d`; tests in `docs/handoffs/ad09077b.md` |
| 42 | Lane worktrees lack the repository's installed dependencies | fixed in `2f33651c`; tests in `docs/handoffs/ad09077b.md` |
| 43 | A clock-deferred lane deadlocks the run behind an item that must run alone | fixed in `637722e1`; tests in `docs/handoffs/ad09077b.md` |
| 44 | Lanes leave test containers and processes behind | fixed in `b447c025`; tests in `docs/handoffs/ad09077b.md` |
| 45 | A lane requeued to run alone after a merge conflict ignores a later `parallel: auto` | fixed in `6efcb4cb`, `f39b9d4d`; tests in `docs/handoffs/ad09077b.md` |
| 46 | A gate item ordered before its prerequisites loops without limit and starves every lane | fixed in `be98bfac`; tests in `docs/handoffs/ad09077b.md` |
| 47 | `octi plugin keygen` leaves a private key behind when the public key file exists | fixed in `96ebc80d` |
| 48 | A stage cannot set `dependsOn` when it splits an item, so the split does not hold the parent back | fixed in `2fa8be83`, `ad1a2b7a`; tests in `docs/handoffs/ad09077b.md` |
| 49 | `resumeLanes` reports lanes as resumed but blocked lanes stay blocked | fixed in `bd731bd7`, `c177b10c`; tests in `docs/handoffs/ad09077b.md` |
| 50 | A resumed item restarts at its saved stage, so a rewritten scope runs in the wrong stage and skips Testing and Code Review | fixed in `e1a6cfdd`; tests in `docs/handoffs/ad09077b.md` |
| 51 | The QA escalation prompt is not visible in the mobile app | backend half fixed in `4cad87b3` (escalation pushed, listed and answered over the API); deferred: mobile client rendering is outside the Rust port (clients unchanged) |
| 52 | An agent's question dialog is not shown in the mobile app | backend half fixed in `3269e44f`, `410c5cdb` (session question polled and answered with a numbered reply); deferred: mobile client rendering is outside the Rust port (clients unchanged) |
| 53 | Pipeline status clips stage outputs at about 200 characters with no way to read the full text | fixed in `6efcb4cb`; tests in `docs/handoffs/ad09077b.md` |
| 54 | Space-note live refresh and task reconciliation | fixed in `ec3416f4`, `a9328030`, `4674a728`; tests in `docs/handoffs/ad09077b.md` |
| 55 | Room leave, reconnect and federation notices | fixed in `17d8b738`; tests in `docs/handoffs/ad09077b.md` |
| 56 | Browser hidden selectors and CLI approval timeout | fixed in `f8a2f95f`; tests in `docs/handoffs/ad09077b.md` |
| 57 | Production pipeline effects and foreach recovery | fixed in `238122d5`, `ce5d087a`; tests in `docs/handoffs/ad09077b.md` |
| 58 | Calendar web test uses the host locale | fixed in `8d763059`; tests in `docs/handoffs/ad09077b.md` |
| 59 | Vault conformance seed failure lacks diagnostics | fixed in `d655d507`, `accf1e96`; tests in `docs/handoffs/ad09077b.md` |
| 60 | MCP discovery contract text is stale | fixed in `0d1d5908`; tests in `docs/handoffs/ad09077b.md` |
| 61 | Gateway conformance can record an extra agent | fixed in `28d04e3c`, `accf1e96`; tests in `docs/handoffs/ad09077b.md` |
| 62 | Biome schema versions drift from the installed CLI | fixed in `d655d507`; tests in `docs/handoffs/ad09077b.md` |
| 63 | Gate subprocesses and containers need lane-wide isolation | fixed in `d655d507`, `9a542a04`; tests in `docs/handoffs/ad09077b.md` |
| 64 | Partial Node migration fixture fails at pg_dump | fixed in `b282293c`; tests in `docs/handoffs/ad09077b.md` |
| 65 | Native tool scopes, hooks and execution environments | fixed in `a4a335f7`, `078f3968`; tests in `docs/handoffs/ad09077b.md` |
| 66 | Companion, swarm, learning and background agent lifecycle | fixed in `127a6327`, `62b2890f`, `555a54ff`, `db1c2185`, `ad1a2b7a`, `4674a728`; tests in `docs/handoffs/ad09077b.md` |
| 67 | Plugin host capabilities still refuse supported requests | fixed in `1d20d25f` … `46931401`; tests in `docs/handoffs/ad09077b.md` |
| 68 | Channel adapter and addressed room-turn parity | fixed in `70e1505f` … `3e4f53a6`, `6ffc955e`, `3d9fad51`, `b0d02378`, `94e706b2`, `a0734a64`, `d91781a9`, `00ba357b`, `bf8f59f8`; tests in `docs/handoffs/ad09077b.md` |
| 69 | Notes tool and background embedding gaps | fixed in `b7faa28a`, `4a223391`; tests in `docs/handoffs/ad09077b.md` |
| 70 | Credential diagnostics and egress address-family semantics | fixed in `077b5540`; tests in `docs/handoffs/ad09077b.md` |
| 71 | Load-sensitive gate checks still need recurrence evidence | fixed in `f7f79d2c`: `rust/scripts/ki71-stress.sh` runs the five load-sensitive checks side by side 10 times; 10/10 iterations passed in run `20261219T235202Z-750877-23029`; tests in `docs/handoffs/ad09077b.md` |
| 72 | Embedded Postgres bundle review and PGlite upgrade | deferred: import tests pass (`embedded.rs`), but the license review of the redistributed Postgres shared libraries is still open (docs/handoffs/9ad3da88.md) and needs an owner sign-off |
| 73 | Local engine behavior deviations | fixed in `8f5ca500`; tests in `docs/handoffs/ad09077b.md` |
| 74 | OpenAI-compatible request transport and provider behavior | fixed in `b27f9fe3` |
| 75 | Scan-folder ingestion can outlive an incomplete claim | fixed in `2648a3b2` |
| 76 | Native scheduled module actions and eval workflow gaps | fixed in `8dac6f7c`; tests in `docs/handoffs/ad09077b.md` |
| 77 | Native room routing, companion settings and extension funding coverage | fixed in `575cd67f`; tests in `docs/handoffs/ad09077b.md` |
| 78 | Document download response differs from the Node recording | fixed in `45e79a28` |
| 79 | Native recordings and the Node reference differ on audit and runtime representation | fixed in `45e79a28` |
| 80 | Channel unbind decodes `externalId` once; Node decodes twice | fixed in `b27f9fe3` |
| 81 | The native cron tick skips several of Node's sweeps | fixed in `196d3721`; tests in `docs/handoffs/ad09077b.md` |
| 82 | Production knowledge tools run without relevance filtering and file-index abstracts | fixed in `4a223391`; tests in `docs/handoffs/ad09077b.md` |
| 83 | The credential-boundary check refuses text that only mentions a vault or secret placeholder | fixed in `f15cf30a`; tests in `docs/handoffs/ad09077b.md` |
| 84 | A QA escalation offers no rework option, and "Abort" only pauses the run | fixed in `6efcb4cb`; tests in `docs/handoffs/ad09077b.md` |
| 85 | Model health reports the bootstrap provider that Node's stale cache hides | deferred: accepted deliberate conformance deviation (Node bug not reproduced, b5fb2e55 W1); nothing to change in Rust |
| 86 | Writing a secret setting audits one vault read, Node audits two | no longer a deviation: since `1c4a47da` (KI-C review) Rust reads the secret twice per `set`, as Node does; the `32`–`43` audit delta is gone |
| 87 | A scheduled backup without `pg_dump` reports a different error text | deferred: accepted deliberate conformance deviation (b5fb2e55 W1); nothing to change in Rust |
| 88 | The MCP capability path deviation now reaches every recording | deferred: accepted deliberate conformance deviation, wider scope of #79 D-R1-3 (b5fb2e55 W1); nothing to change in Rust |
| 89 | The backend no longer runs natively on Windows | deferred: user decision of 18 Dec 2026, Windows is supported through WSL2 or Docker only (25b4ec7c); native Windows comes later |
| 90 | A secret setting's `settings:changed` event carries no value | fixed in `4288d6d0`; tests in `docs/handoffs/ad09077b.md` |
| 91 | The next item does not start after a lane merges while a stale decision is still recorded | fixed: a question goes away once its stage finishes without asking again, or its item is done or skipped. The Rust scheduler already started the next item after a merge; tests ending in `_issue91` in `rust/crates/octipus-agent/tests/pipeline_lanes.rs` |
| 92 | Fan-out subagents build in separate worktrees with no disk, RAM or concurrency cap | fixed on 26 Dec 2026; the `_issue92` tests in `octipus-tools`, `octipus-agent` and `bin/octipus` |
| 93 | A model with a strict chat template gets several system messages and refuses every turn | fixed; tests `a_custom_model_gets_one_system_message_at_the_front` and the declared deviations in `node_parity.rs` |
| 94 | A local model searches for its file tools and loses its thinking on every step | fixed; tests `a_local_model_is_shown_the_file_and_shell_tools`, `a_custom_server_gets_the_thinking_of_its_tool_calls_back`, `old_thinking.rs`, and the declared deviations in `node_parity.rs` |
| 95 | Without a project, the shell does not start where the file tools write | fixed; tests in `shell_session_folder.rs` |

## 1. Pipeline results are lost when the parent turn's wait runs out

- **Symptom:** a pipeline completed and wrote its Summary & Handoff, but nothing reached the chat.
- **Evidence:** `~/.octipus/backend.log` on 2026-11-24. The parent run auto-collected detached children with `autoTimeoutMs: 6005000`. At 20:56:02 it logged "Cancelling detached children still pending at CLI completion" and "detached child cancel-cascade" for pipeline `e975a9be`. The pipeline kept running and completed at 21:20:34 with no listener. The same happened at 12:09:58.
- **Root cause:** `src/core/cli-agent-worker.ts:1056` and `:1085`. When the wait runs out, the parent finalises and cuts the link to the child. A pipeline is not cancelled by this, but its later result has nowhere to go.
- **Required in Rust:** a pipeline that outlives its parent turn posts its terminal result (completed, failed, paused, or awaiting a decision) to the owning session, as a message or a wake-up. Losing the parent turn never drops a result. Test: start a pipeline, end the parent turn, complete the pipeline, and assert that the session receives the summary.

## 2. User decisions inferred from free-text stage notes

- **Symptom:** the run paused three times with a "question" that had no options and was only a note to the next stage. Examples: "D6 plugin runtime decision still to be raised (item e82f1476)", "Phase 6 DB-copy decision item bbb57c4a still pending recording", and "Pre-existing locale failure calendar.spec.ts:508 … tracked as plan item f8ee11fa". In the second case the user was asked again for an answer they had already given.
- **Root cause:** `src/core/agent/pipeline-manager.ts` around line 3560. With no `blockedOnDecision` in the handoff, the coordinator promotes an `openQuestions` entry to a blocking decision when all of these hold:
  - the entry matches `/user|decision|approval|rule|blocked/`;
  - it contains the id, or the 8-character id prefix, of another unfinished item;
  - that item's title or detail matches `/decision|user|approval|rule/`.

  It never checks whether the referenced item already holds a recorded user answer.
- **Required in Rust:**
  - Only an explicit, structured `blockedOnDecision` with at least one option pauses for the user.
  - `openQuestions` is informational only.
  - A decision whose item already holds a recorded answer is never asked again.

  Tests: a handoff whose `openQuestions` mention another decision item does not pause; asking a decision that was already answered resolves from the stored answer.

- **Repeat, 2026-11-29 (pipeline `1b1a42d5`, item `42bdb916` #72, Testing):** the stage's handoff `openQuestions` listed "a74ffbe4 must reproduce and audit plan approval timeout/resume". The run paused at 10:08 UTC as `awaiting_approval`. Root reworded item `a74ffbe4` to "no user decision", the user declined, and a plain resume continued the saved Testing attempt, whose unchanged handoff re-raised the same question at once (paused 11:05 UTC, "Blocked on user decision a74ffbe4"). Rewording the referenced item does not help: the inference reads the stage output, not the item. Only resuming from the next stage (`fromStage: n3`) cleared it. The Rust requirement stands: never infer a user decision from free-text handoff notes; only an explicit decision request with options pauses the run, and it pauses only the item it concerns.

## 3. One pending decision pauses every item

- **Symptom:** a question that belonged to one item, the plugin runtime or the soak database, stopped all 60+ unrelated items.
- **Root cause:** a pending decision sets the whole pipeline to `paused`/`awaiting_approval` (`pipeline-manager.ts`, around lines 3570–3585).
- **Required in Rust:** a decision blocks only its item and the items that declare a dependency on it. Independent items keep running. Test: with two independent items, a decision raised on one does not stop the other.

## 4. Contract retry ignores work committed by an earlier attempt

- **Symptom:** item `e82f1476` had already committed its work (`eb442a57`). Later attempts correctly changed nothing and were retried twice with "Stage "Implementation" did not do what it declared: changed 0 files". That cost about 120k tokens.
- **Root cause:** the side-effect contract counts only files changed by the current attempt. It does not count commits made by earlier attempts of the same item.
- **Required in Rust:** commits on the working branch that reference the item, or that an earlier attempt of the item recorded, count as evidence of done work. A "verified, already done" handoff that points to such a commit passes the contract. Test: an item whose work is already committed completes without a retry.

## 5. Outward actions are not gated by an unanswered question

- **Symptom:** in pipeline `e975a9be`, the implementation stage asked in prose whether to open an upstream PR. The code review stage then opened PR #590 on GitHub before the user answered.
- **Root cause:** a question written in stage prose is not a gate. Nothing stops later stages of the same item from taking the outward action.
- **Required in Rust:** outward actions (push, opening or commenting on an issue or PR, external messages) require either a recorded approval for that action or a run profile that explicitly allows it. An open question on the item blocks outward actions in all of its later stages. Test: with an open question on an item, a later stage's `gh pr create` is refused with a clear reason.

## 6. Token budget cannot be changed while the pipeline runs

- **Symptom:** the user asked for a 50M pool at 23:58. `resume_pipeline` with `tokenBudget` failed with "Pipeline is already running". The only ways to apply it were to stop the run mid-stage or to wait for a pause.
- **Required in Rust:** raising, or lowering above the amount spent, the token pool of a running pipeline is a direct operation, approval-gated when the policy requires it. It takes effect at once, with no stop or resume. Test: raise the pool of a running pipeline and assert the new pool is in effect without a pause.

## 7. A deferred item blocks the whole run

- **Symptom:** the calendar item was deferred until the user merged PR #589. The whole pipeline paused until 08:00 the next day, and the other items waited with it. After the merge, `resume_pipeline` refused with "Pipeline deferred until 2026-11-25T08:00:00.000Z. Edit the item's scope with evidence to waive this constraint before resuming."
- **Root cause:** `pipeline-manager.ts:2490`. `resumeAfter` is stored at pipeline level, not item level.
- **Required in Rust:** deferral is per item. Other items continue. A deferred item resumes early as soon as its condition is met or the user says so, without editing the item. Test: deferring one item lets the next item start; resuming early with an explicit override works.

## 8. An expired decision prompt cannot be presented again

- **Symptom:** the user said the approval had expired. `answer_pipeline_approval` returned "This pipeline is not waiting on an approval", because the run was `paused` with a `pendingDecision` rather than `awaiting_approval`. The only way to get the prompt back was to resume, which re-runs the stage.
- **Required in Rust:** a pending decision can always be shown again without re-running a stage, whatever the pipeline status. Test: show a pending decision again after its prompt expired; no stage attempt starts.

## 9. Item edits wait while an approval is open

- **Symptom:** while the run was `awaiting_approval` on a false question (#2), skipping the item that caused it was only queued ("appliesAt: next_stage_boundary"). The user still had to answer the bogus prompt before anything moved.
- **Required in Rust:** editing or skipping the item that a pending decision refers to cancels that decision and applies at once. Test: skip the item behind a pending decision; the decision is withdrawn and the run continues.

## 10. A short id leaks the SQL query in the error

- **Symptom:** `get_pipeline_status` with the 8-character id `e975a9be` returned `Failed query: select "id", "root_agent_id", … from "pipelines" where "pipelines"."id" = $1 limit $2 params: e975a9be,1`.
- **Required in Rust:**
  - Ids are validated at the API boundary. A malformed id returns 400 with a plain message, and an unknown id returns 404.
  - Database errors are never sent to the client.
  - A unique short prefix may resolve to the full id where the tool contract allows it.

  Test: a malformed id gets 400 and no SQL text appears in any error body.

## 11. A question without options can only be approved or declined

- **Symptom:** on 2026-11-25 the run paused on "Does the user submit the patch upstream themselves, or explicitly authorize an agent to open the PR?" The approval prompt offered only Approve and Decline, so the user could not answer it. They had to approve the budget change and answer in chat instead.
- **Root cause:** the question came from the stage-note inference (#2), which creates decisions without `options`. `requestPipelineApproval(..., options, 'question')` then falls back to the generic approve/decline prompt (`src/core/agent/pipeline-manager.ts`, around line 3575).
- **Required in Rust:**
  - A pipeline question always shows its options plus a free-text answer.
  - A question with no options takes free text, never just approve or decline.
  - The answer is stored on the decision item.

  Test: a decision without options shows a free-text field, and the typed answer reaches the stage as the recorded decision.

## 12. A model provider's safety refusal fails the whole run

- **Symptom:** at 07:03 UTC on 2026-11-25, the Code Review stage of item 2a-2 (passkeys, TOTP, SAML) ran on `cli/codex`. The provider refused with "This content was flagged for possible cybersecurity risk. … apply for Daybreak access …". The pipeline went to `failed` and stopped all 59 remaining items. The implementation and its tests had passed (commits `9da7c4e4`, `1fbf8f2e`; four Rust gates exit 0; 209 Rust tests).
- **Root cause:** a provider content refusal is treated as a stage failure. There is no fallback to another configured model for that stage and no retry with another provider. Security-sensitive but legitimate work, such as reviewing authentication code, triggers it on some providers.
- **Required in Rust:**
  - A provider refusal is classified separately from an implementation failure.
  - The stage retries once on the next configured provider, for example the Claude CLI.
  - Only if every eligible provider refuses does the item, not the whole run, pause with the refusal text quoted. Other items continue.

  Test: a stage whose first provider returns a refusal completes on the fallback provider, and the run never enters `failed`.

## 13. A streamed zero-argument Claude tool call throws

- **Symptom:** collecting an Anthropic Messages stream whose tool call has no arguments fails with a bare `SyntaxError: Unexpected end of JSON input` instead of returning the call. The error is not a `ClassifiedError`, so failover sees an unclassified failure.
- **Evidence:** the differential case `anthropic stream zero-argument call` in `rust/crates/octipus-models/tests/fixtures/provider-parity.json`, run through `AnthropicProvider.stream` + `collectStream` by `tests/provider-peer.ts` on 2026-11-25: the Node result is `{ reason: null, message: "Unexpected end of JSON input" }`. The stream is the one the API sends for a tool without input: `content_block_start` (`input: {}`), one `input_json_delta` with `partial_json: ""`, `content_block_stop`.
- **Root cause:** `src/models/providers/custom/anthropic-compat-provider.ts`, `parseAnthropicSseStream`, `content_block_stop`: `rawBlocks[data.index].input = JSON.parse(toolJson.get(data.index)!)` runs on the empty accumulated input. The same path throws on any input that does not parse, although the tool-call arguments themselves go through `parseToolCallArguments` (empty is `{}`, truncation repaired).
- **Required in Rust:** the replayable block's `input` is parsed like the tool-call arguments: empty is `{}`, a cut-off input is repaired, anything else is `TOOL_CALL_INVALID`. Implemented in `octipus-models` (`wire.rs`, `AnthropicStream::event`). Test: the parity case above, declared as `rustDeviation` (issue 13). It expects the call `get_time {}` with `anthropicContent` input `{}` and asserts that Node still fails.

## 14. Streamed Ollama reasoning is cut to its last piece

- **Symptom:** the `reasoningContent` of a streamed Ollama completion holds only the last thinking delta, not the whole reasoning.
- **Evidence:** the differential case `ollama v1 stream reasoning` (deltas `"one "`, `"two"`) collects to `reasoningContent: "two"` in Node. The chunk-level case `collect reasoning concatenated, providerRaw merged` (`"first"`, `"second"`) collects to `"second"`.
- **Root cause:** `src/models/stream-collect.ts`, `collectStream`: `if (chunk.reasoningContent) reasoningContent = chunk.reasoningContent;` keeps the last chunk. Ollama's `/v1` (`delta.reasoning`) and native (`message.thinking`) streams yield one chunk per delta (`src/models/providers/ollama-provider.ts`). The providers that report reasoning once, with the finish chunk (DeepSeek, Moonshot, ZAI, Meta), are not affected.
- **Required in Rust:** `collect` concatenates reasoning chunks. Implemented in `octipus-models` (`client.rs`, `collect`). Test: both parity cases above are declared as `rustDeviation` (issue 14) with the concatenated text, and they assert that Node still truncates.

## 15. A stage that does no work is accepted as completed

- **Symptom:** at 12:08:15 UTC on 2026-11-25, the Implementation stage of item 2c-2 (`daa369ee`, octipus-models registry, circuit breaker, cost tracking, token counting) completed in 3 seconds with the output `[object Object]` (15 characters). It spent no tokens and made no commit; HEAD stayed at `afe3c590` (item 2c-1b). The Testing stage then correctly reported that there was nothing to test, four times (attempts 21–24, about 43k tokens each), and the whole run went to `failed`, stopping 59 items.
- **Evidence:** pipeline `1b1a42d5-dace-408b-b68e-6e042fa313b8`, history seq 72588–72590 (`node_entered` → `node_completed`, `outputChars: 15`); seq 72612–72667 (four `node_failed` on Testing). The `incompleteAttempt` output: "`2c-2` implementation still absent at `afe3c590`; working tree clean."
- **Root cause:** not located in source. The stage result is an object that is string-coerced into the stage output (`String(obj)`), and the pipeline accepts any output as a completed coding stage without checking that an agent turn ran or that the item's `side_effect` expectation was met. The same `[object Object]` output appears on Address Review stages that did run, so the coercion alone does not prove a missing run; the 3-second duration and zero tokens do.
- **Required in Rust:**
  - Stage outputs are typed; a structured result is serialised as JSON, never coerced to a string.
  - A coding stage that spent no model tokens, or whose item expects changes and produced none, is not `completed`; it is re-dispatched once, then the item (not the run) pauses with the reason.
  - A downstream stage that reports "nothing to test" sends the item back to Implementation instead of retrying itself.

  Test: a stage executor that returns immediately with an object and zero tokens leaves the item in `pending`/re-dispatch, the stored output is valid JSON, and the run never enters `failed`.

## 16. Truncating text that contains a special token throws

- **Symptom:** `truncateToTokens(text, budget)` throws `Error: The text contains a special token that is not allowed: <|endoftext|>` when `text` contains `<|endoftext|>` or `<|endofprompt|>` (in one encoded piece). Its callers bound context injections (AGENTS.md guides, indexes, maps), so a guide or tool output that quotes such a token fails the prompt build instead of being truncated. `estimateTokens` on the same text does not throw; it catches the error and counts chars/4.
- **Evidence:** the token cases `special endoftext`, `special endofprompt` and `special inside run piece` in `rust/crates/octipus-models/tests/fixtures/models-parity.json`, run through `src/utils/token-count.ts` by `rust/crates/octipus-models/tests/models-peer.ts` on 2026-11-25: every budget returns that error (15 results).
- **Root cause:** `src/utils/token-count.ts`, `truncateToTokens`: `encodeIds(enc, text)` calls js-tiktoken `encode` with its defaults (`disallowedSpecial = "all"`), which throws on any special token, and unlike `estimateTokens` there is no `try`/`catch`.
- **Required in Rust:** truncation never fails on text content. When the text holds a special token, `truncate_to_tokens` takes the chars/4 path Node uses when the encoder is unavailable. Implemented in `octipus-models` (`tokens.rs`). Test: `tests/models_parity.rs` declares those cases as the issue-16 deviation, asserts Node still throws and that the Rust result is the chars/4 truncation.

## 17. A standing user authorization does not reach the stages, and a resumed stage re-raises its old open question

- **Symptom:** on 2026-11-25 the run paused twice on one item for questions the user had already settled.
  - 23:44 UTC: the Implementation stage of item 2-g4 (`87d7dd7f`) listed "Upstream fix for GET /tasks?due=today 500 needs the user's decision (plan item 61e7a6f4)" under `openQuestions`, and the pipeline turned it into a blocking decision. Upstream pull requests were already authorized for the whole run (decision D9, recorded in `docs/plans/rust-port-plan.md` §8 since 2026-11-25 01:33 UTC). The root agent opened PR #596 and rewrote item `61e7a6f4` as "DECIDED under D9 … do not raise questions".
  - 23:51 UTC, after `resume_pipeline`: the resumed stage (attempt 37, same `attemptId` `d2de1b13`) raised a new question: "Plan item 61e7a6f4 was retitled to track upstream PR #596; this stage did not create that PR — confirm the user's recorded approval exists before any further outward action". The stage's brief still carried the hard rule "nothing goes upstream without the user's recorded answer" and did not include D9.
- **Evidence:** pipeline `1b1a42d5-dace-408b-b68e-6e042fa313b8`, `pendingDecision.question` at 23:47 and at 23:54 (history seq 74149–74156). Item `61e7a6f4` detail after the 23:50 edit.
- **Root cause:** extends issue 2 (`src/core/agent/pipeline-manager.ts:3560`, `openQuestions` inferred as a blocking decision). Two further parts:
  - The stage brief is built from the item and the run rules. Decisions the user records during the run (plan §8, chat) are not part of it, so a stage cannot see that an action is already authorized.
  - The item edit applied "before resume" changes only the item's text. The resumed stage continues the old attempt and re-checks it against its own hard rule, so the edit itself became a new question.
- **Required in Rust:**
  - Run-level decisions (an id, the user's wording, the scope, a timestamp) are stored with the pipeline and injected into every stage brief. A stage-level rule such as "ask before outward action" is satisfied by a matching run decision.
  - A stage may only block on a question it declares as a decision with options, the item it blocks, and a reason no recorded decision covers it. Free-text `openQuestions` are kept as notes and never pause the run (see issue 2).
  - An item edit made by the coordinator is recorded with its evidence, and a resumed stage sees that record instead of treating the edit as unexplained.
- **Test:** a pipeline with run decision "upstream PRs authorized", a stage whose output lists an `openQuestion` about an upstream PR, and a coordinator item edit before resume: the run never enters `awaiting_approval` or `paused` for it, and the stage brief contains the decision.
- **Repeat, 2026-11-26 23:53 UTC:** the Testing stage of item #53 (git tool group, `bd859d92`) paused the run on decision `0f600298`, "Authorize upstream submission of the saved quoted-local git receiver hardening patch, or retain it locally?". The user's standing approval for upstream PRs, security fixes included (given at 17:58 UTC), had reached neither the stage nor the decision item. The root coordinator opened PR #600 from the saved patch.

## 18. A NUL byte in a tool result kills the worker and pauses the run

- **Symptom:** at 08:50:28 UTC on 2026-11-26 the Code Review stage of item 3b (`cf60ef11`, octipus-rag) was interrupted with "Worker interrupted (worker_cleanup_or_disconnect); actor: system_or_unknown", and the whole run paused. The review had run a codemode script (4 tool calls, `exitCode: 0`) whose output contained a NUL byte. Persisting that tool result failed, and every follow-up write that carried the same text failed too, so the stage could not even record its own failure.
- **Evidence:** `~/.octipus/backend.log` lines 8932–8938 (pipeline `1b1a42d5-dace-408b-b68e-6e042fa313b8`, agent `5a8c74c4b054bc74ff21d61deb36c388`, session `c2c2a10f`): "CLI tool bridge request failed" (`insert into "messages"` … `invalid byte sequence for encoding "UTF8": 0x00`), then "Failed to audit CLI failure" (`audit_log`), "background task failed in agent-manager" (`agent_events`), "Failed to persist CLI terminal status" (`agents`), "Worker agent failed", "Worker interrupted, not retrying".
- **Root cause:** PostgreSQL rejects `\0` in `text` and `\u0000` in `json`/`jsonb`. Tool output is stored unsanitised: `src/db/repositories/message-repository.ts` `create`/`createMany`/`createForGeneration` (lines 193–235) insert the content as is, and the CLI bridge (`src/core/cli-tool-bridge.ts:280`) answers 500 when that insert throws. The same string then goes into `audit_log`, `agent_events` and `agents.error`. Only a few input paths strip NULs today (`src/core/mail/parse.ts:93`, upload file names). The worker treats the persistence failure as an interruption (`src/core/agent/worker-spawner.ts:1558`) and does not retry, so the pipeline pauses on a system interruption instead of continuing the stage.
- **Required in Rust:**
  - Text from outside the process (tool output, model output, shell and file reads, channel messages) is made storable once, in the persistence layer that all writers share: NUL is replaced with U+FFFD in `text` columns and before JSON serialisation for `json`/`jsonb` columns. No call site needs to remember it.
  - A failure to persist a tool result is reported to the agent as a tool error and does not end the worker; recording a failure never reuses the payload that caused it.
- **Test:** a tool that returns `"a\0b"` and a model message containing `\u0000`: the turn completes, `messages.content` holds `"a\u{FFFD}b"`, and `audit_log`/`agent_events` rows are written. A forced insert failure on the tool message yields a tool error to the agent and the worker continues.

## 19. The pipeline token budget does not match what the user is spending

- **Symptom:** on 2026-11-26 the user saw over 700M tokens across all agents while pipeline `1b1a42d5` reported 25.9M of a 50M pool, and could not tell what the budget limits. The budget messages ("Token pool warning", "Continue with the next item? … may exceed the pool") give a spent/pool figure without saying what it includes. The user is asked to approve budget raises without knowing what they cover.
- **Evidence:** pipeline `1b1a42d5-dace-408b-b68e-6e042fa313b8` status on 2026-11-26 (25.9M spent of a 50M pool, about 55.4M projected for 65 items), compared with the user's report of more than 700M tokens across all agents.
- **Root cause:**
  - `src/core/agent/pipeline-budget.ts`: the pool counts only `pipeline_nodes.tokensUsed`, which is the stage workers' spend.
  - `src/core/agent/pipeline-manager.ts:3493` feeds it `getBillableTokens()` (`src/core/cli-agent-worker.ts:627`): new input, cache writes and output. Cache reads are excluded, and in long CLI stages they make up most of the token volume.
  - The pool leaves out the coordinating root session (resumes, monitor wake-ups, stages the root agent did itself), earlier pipelines for the same goal, and other sessions.
  - The projection is the average per completed item times the remaining items, which the UI does not say.
  - With pool 0 the guards are off (`pool > 0 &&`), and this is not stated anywhere the user sees.
  - The UI never shows the budget as a cost.
- **Required in Rust:**
  - Every budget figure shown to the user names its scope and its token classes. Pipeline status reports, per run and per item: input, cache write, cache read and output tokens, the billable total and the estimated cost in money (per-model prices from the model registry). It also reports the related coordinator-session spend.
  - Every budget prompt states what the pool counts and what it excludes, the projection basis, and the effect of approving.
  - It is clear whether the pool is a guard against runaway runs or a cost cap. It can be configured in either unit (billable tokens or money), and "no limit" is an explicit option, not an undocumented 0.
- **Test:** a pipeline run with a fake model that reports fixed usage per call (input, cache write, cache read, output) across two items plus coordinator turns: the status reports each class per item and per run with the right sums and cost. The budget prompt text contains the scope, the excluded classes and the projection basis. Pool `none` never pauses the run.

## 20. The visible work plan does not show the pipeline's items, so the user cannot see progress

- **Symptom:** on 2026-11-26 the user's work plan for the Rust port showed 19 items plus one placeholder step, "99 additional pipeline items (see details)", while pipeline `1b1a42d5` held 118 items. The items the Requirements stage added (56), the items split off by later stages, and their states existed only in the pipeline's own item list. The user could not tell how far the run was.
- **Evidence:** work plan `01892b9b` revision 1535 had 20 steps. `get_pipeline_status` for `1b1a42d5-dace-408b-b68e-6e042fa313b8` on 2026-11-26 16:55 UTC reported `itemTotal: 118` and `remainingItemCount: 69`, and listed the remaining items only in pages of 50 (`itemOffset`/`itemLimit`).
- **Root cause:** the pipeline's item list (`plan__add_item` / `plan__update_item`) and the session work plan (`update_work_plan`) are separate stores. Items added or split by stages are written to the pipeline only, and nothing copies them into the work plan. The coordinator had to copy them by hand, and could not: `update_work_plan` rejects more than 20 steps (`Too big: expected array to have <=20 items`) and refuses to drop a completed step (`Step "3f9b…" is completed and must stay in the plan as done`). With 19 steps already done, any further pipeline item could only be represented by one placeholder step, and grouping required archiving the plan (`newPlan`).
- **Required in Rust:** a pipeline's items are the single source the user sees. The work plan view of a pipeline run is generated from its items, live: every item with its title, status (pending/working/done/skipped/failed), phase or group, commit and tokens spent. Items added or split by a stage appear immediately. The view shows overall progress (done/total, per phase) without paging.
- **Test:** start a pipeline with 3 items. A stage adds 2 items and splits 1 into 2. The plan view lists all 6 with their current states without any coordinator call, shows `done/total` correctly after each item finishes, and lists more than 100 items without truncation.

## 21. A git push to a repository on this machine fails without `path`

- **Symptom:** `git__push` without a `path` argument, whose remote resolves to a local path (`origin` cloned from a directory, or `remote: "/srv/repo.git"`), fails with `The "paths[0]" argument must be of type string. Received undefined` instead of pushing from the process directory as every other git action does.
- **Evidence:** found while porting the git tool (plan item #53, 2026-11-27); not exercised by `src/tools/git/*.test.ts`, which always pass `path`.
- **Root cause:** `src/tools/git/index.ts` `localReceivePack` calls `resolve(cwd, url)` with `cwd = args.path as string`, which is `undefined` when the call leaves `path` out; `node:path` `resolve` throws a `TypeError` for a non-string argument. The other actions pass `undefined` to `spawn`, which then uses the process directory.
- **Required in Rust:** a local remote is resolved against the same directory git runs in: `path` when given, else the process directory (`rust/crates/octipus-tools/src/git.rs` `local_receive_pack` does this).
- **Test:** `git__push` with no `path` from a process whose directory is a clone of a local bare repository pushes successfully, and the receiving repository's hooks do not run.

## 22. Local git receivers with whitespace skip repository hardening

- **Severity:** high. Without an active egress policy, a valid local push path containing spaces can bypass receiving-repository configuration checks and the hardened receive-pack command.
- **Evidence:** item #53 QA, 2026-11-27, `git_parity` world prefix `octipus git 'qa `. Live Node and Rust agreed on successful pushes to `bad.git` and raw `file://.../bad.git` even though that repository sets `core.gitProxy`; the ordinary-path Node fixture refuses both. The isolated Rust regression `quoted_local_receivers_are_hardened_or_refused` failed with exit 101 before the fix, then passed with exit 0.
- **Root cause:** `localReceivePack` filters receivers with the conservative egress parser. That parser marks whitespace unjudgeable, although git accepts whitespace in local paths. Skipping that receiver also skips its guards.
- **Rust fix:** classify local push destinations using git's colon/slash rule and the file scheme, independently of the policy parser. Keep egress refusals unchanged. The regression checks safe push, two config refusals, and absence of program markers in a private directory containing spaces and an apostrophe.
- **Node status:** fixed upstream in PR #600 (`78e82e23`), merged into `rust-port` on 2026-11-30. Node and Rust both keep the receiving-repository guards for local push targets with spaces; the saved `docs/plans/upstream/git-local-receiver-whitespace.patch` is superseded.

## 23. The profiles tool reads and changes any user's profile by id

- **Severity:** high (cross-tenant read and write).
- **Symptom:** `profiles__get_profile` with an `id`, and `update_profile`, `add_fact`, `remove_fact` and `delete_profile`, act on the profile with that id whoever owns it. A caller who learns another user's profile id can read its facts, rename it, add or remove facts, or delete it.
- **Evidence:** plan item 3e-5 (2026-11-27), `rust/crates/octipus-tools/tests/profiles_parity.rs::rust_matches_node`: with user `22222222-…` as caller, Node's `get_profile` returns user `11111111-…`'s profile `aaaaaaaa-…-aaaaaaaaaaa1` and `update_profile` answers `updated: true` for it. The same test shows known issue 10 here: `get_profile` with id `e975a9be` throws `Failed query: select … from "profiles" …`.
- **Root cause:** `src/db/repositories/profile-repository.ts` `findById`, `update`, `addFact`, `removeFact` and `delete` filter on `profiles.id` only, and `src/tools/profiles/index.ts` calls them without the caller's user id (only `list_profiles`, `get_profile` by name, `create_profile` and `search_profiles` pass it).
- **Required in Rust:** every by-id profile call is limited to the caller's own profiles (`user_id` = the real caller id, `requireRealUserId` first); another user's or a malformed id answers `Profile not found.` and writes nothing; database errors never reach the answer. `rust/crates/octipus-tools/src/profiles.rs` does this.
- **Test:** `profiles_parity.rs::rust_fixes_node_defects` (cross-user get, update, add/remove fact, delete and two malformed ids answer `Profile not found.`; both tables unchanged).
- **Node status:** fixed upstream in PR #602 (`922463d6`), merged into `rust-port` on 2026-11-30: the by-id repository methods match on `user_id` and `id`, and the tool passes the caller's real id. `profiles_parity.rs::rust_matches_node` now asserts that Node answers the cross-user calls with `Profile not found.` and writes nothing, like Rust. Known issue 10 (the leaked query for a malformed id) remains in Node.

## 24. Every plan-item write bumps the visible work plan's revision, even when nothing changed

- **Severity:** low (revision churn; a coordinator's `update_work_plan` hits `Plan changed: the current revision is N` more often than needed).
- **Symptom:** `syncWorkPlan` writes a new revision and a history entry to `sessions.metadata.workPlan` on every plan-item insert, update or delete of the owning pipeline, also when the projected steps and details are identical to the stored ones.
- **Evidence:** plan item 3e-6 (2026-11-27): `workPlanStateSchema.parse` returns steps in schema key order (`pipelineItemId`, `pipelineSnapshot`, `id`, …; checked with tsx on the stored shape), while `projectPipelinePlan` builds steps starting with `id`. Its no-change guard `JSON.stringify(current.steps) === JSON.stringify(steps)` therefore never holds for a pipeline step.
- **Root cause:** `src/db/repositories/pipeline-work-plan.ts` compares two serialisations whose key order differs, instead of comparing the values.
- **Required in Rust:** skip the revision when the projected title, goal, details and steps equal the stored ones by value. `rust/crates/octipus-agent/src/work_plan.rs` ports Node's behaviour (always revises) for now, so the plan-tool parity test can compare `sessions.metadata` with Node; the value comparison goes in when Node parity for the work-plan store ends (item 3b-3 or Phase 6).
- **Test:** two identical `plan__update_item` calls leave `workPlan.revision` unchanged after the second.
- **Node status:** frozen reference unchanged; no upstream patch written.

## 25. Compose merge keys hide `extends`, env files and build paths from the raw-file guard

- **Severity:** high (host file read outside the approved repository without account authority).
- **Symptom:** `docker__compose_project` without account authority vets the raw Compose file before `docker compose config` reads anything: no `include`, no `extends`, literal `env_file` and build paths, every host file inside the repository. A service that takes these keys from a YAML merge (`<<: *anchor`, the usual `x-` fragment pattern) passes the guard, and `docker compose` applies the merge, so `extends: {file: /outside.yaml}` or `env_file: /home/user/secret.env` are read from outside the repository and their values end up in the captured configuration and the container.
- **Evidence:** plan item 3g-1b (2026-11-27), `rust/crates/octipus-tools/tests/docker_parity.rs::rust_fixes_node_defects` with `OCTIPUS_DOCKER_PARITY_NODE_DEFECTS=1`: repository `merge` (`x-base: &b {extends: {service: z}}`, `services.web: {<<: *b, image: x}`) runs `up` in Node (`executed: true`). js-yaml 5.5.0 keeps `<<` as an ordinary key (checked with `node -e`: `{"c":{"<<":{"x":1},"y":2}}`), while Compose's YAML loader merges it.
- **Root cause:** `src/tools/docker/compose-policy.ts` `validateRawCompose` inspects the js-yaml document, whose merge semantics differ from the Compose loader the guard protects.
- **Required in Rust:** the raw guard sees the merged document (explicit keys win, earlier merged maps win), so a merged `extends`, `env_file` or build path is refused exactly like a literal one. `rust/crates/octipus-tools/src/docker.rs` `yaml_to_json` applies merge keys before the checks.
- **Test:** `docker_parity.rs::rust_fixes_node_defects` (Rust refuses with `Compose extends is unsupported; …` and runs no docker command; the live variant also asserts Node still executes).
- **Node status:** frozen reference unchanged; no upstream patch written.

## 26. An expired CLI login is reported as "provider quota unavailable"

- **Symptom:** On 27 Nov 2026 the Claude Code login used by the Implementation stage expired. The pipeline paused with the summary `Provider quota unavailable at "Implementation"; resume after configuring a Backup or quota reset.` The real cause, an expired login that needed `claude auth login`, appeared only in the saved partial output of the interrupted attempt.
- **Evidence:** pipeline `1b1a42d5`, item `d0397ced` (3g-1c), attempt `11a9d917`. History seq 80354 (16:56:49 UTC) shows `startReason: provider_recovery`. The stage's provider then switched to `cli/gemini` with `quota: exhausted` ("Quota exhausted for Antigravity. Resets at unknown"). The incomplete attempt output reads `Failed to authenticate: this login reached its time limit and cannot be renewed. Run claude auth login…`. The orchestrating chat session failed with the same error, so no monitor wake-up could report it.
- **Root cause:** an authentication failure of the primary CLI provider is handled as a provider outage. Provider recovery falls back to a backup whose quota is exhausted, and the pause reason describes the backup's quota instead of the primary's login.
- **Required Rust behaviour:** classify CLI/provider authentication failures separately from quota and transient errors. Do not fall back to a backup for them. Pause the run with an `auth_required` reason naming the provider, the stage and the exact remediation command, and notify the owner through a channel that does not depend on the expired login.
- **Regression test:** a fake CLI provider that exits with the login-expired message during a stage, with a backup provider configured as quota-exhausted. The pipeline must pause with reason `auth_required` naming the primary provider, must not record a `provider_recovery` spawn on the backup, and resuming after the fake login is restored must continue the same attempt.

## 27. A stage's uncertain-action record cannot be resolved by the coordinator it is handed to

- **Symptom:** On 27 Nov 2026 the pipeline paused at QA with `Coordinator action required … Inspect and resolve recovery records before retrying: 0578db2d-…`. The coordinator (root chat session) could not see or resolve that record: `inspect_uncertain_actions` listed only an unrelated record from the root session, and `resolve_tool_action` with id `0578db2d-…` returned `Uncertain action not found, or the original action is still executing`. A plain `resume_pipeline` then succeeded with `recoveryRequired: []`, yet the status kept the stale `coordinatorRequest` naming the unresolved record.
- **Evidence:** pipeline `1b1a42d5`, item `22abd7e8` (3g-1d browser tools), QA attempt `4fae6ab7`, paused 23:27:34 UTC. The uncertain action was the QA agent's `cargo test` in `rust/`, killed by the shell timeout (`timedOut: true`, `SIGKILL`) at 23:08:03 UTC (`~/.octipus/backend.log`). Read-only inspection found no effect: clean tree at `75baac8e`, no surviving test processes, and the six `octipus-rust-db-test-*` containers predate the stage.
- **Root cause:** uncertain-action records are scoped to the stage agent that ran the command, but the pause hands the resolution to a different agent whose `inspect_uncertain_actions` / `resolve_tool_action` only see its own records. The resume path does not check the named record either, so the gate is both unreachable and unenforced.
- **Required Rust behaviour:** a recovery record named in a pipeline coordinator request must be listable and resolvable by that pipeline's coordinator (scoped by pipeline and attempt, not by agent). Resume must refuse while a named record is unresolved, and resolving it must clear the coordinator request. A test-suite timeout with no external side effects should be classified as a retryable timeout, not an uncertain external action.
- **Regression test:** a fake stage whose shell command times out records an uncertain action and pauses the run. The coordinator session must see the record in `inspect_uncertain_actions`, resolve it by id, and then resume; resuming before resolution must be refused; after resolution `get_pipeline_status` must show no `coordinatorRequest`.

## 28. Ending the chat turn that resumed a pipeline kills the running stage's shell command

- **Symptom:** On 28 Nov 2026 the pipeline paused at Testing for item #61 (github tool group) with `Coordinator action required … recovery records … 13b6b0bc-…`. The stage itself had finished its work and committed (`b00eed6e`, `143c86c4`); the "uncertain" command was one Octipus had killed.
- **Evidence:** pipeline `1b1a42d5`, item `ca506efd`, Testing attempt `bd78183b`. In `~/.octipus/backend.log`, under the root chat run `run_c883d039` that had resumed the pipeline at 23:36 UTC: `cargo test --no-fail-fast -- --test-threads=1` ended with `signal: SIGTERM`, `timedOut: false` at 01:09:21 UTC, followed at 01:09:50 by `Cancelling detached children still pending at CLI completion` / `parent completed without collecting all children`. The root turn's `collect_children` wait (6,005 s) had run out. `resolve_tool_action` for `13b6b0bc` again returned `Uncertain action not found` (issue #27); read-only checks found no effect (clean tree, no surviving test processes, only the six pre-existing test containers).
- **Root cause:** a pipeline resumed from a chat turn is registered as that turn's detached child and shares its run id. When the turn ends, the cleanup that cancels uncollected children also terminates the processes of the pipeline's running stage, even though the pipeline itself keeps going. Related to issue #1 (results lost when the chat stops waiting).
- **Required Rust behaviour:** a pipeline run must own its stage processes independently of the chat turn that started or resumed it. Ending, timing out or cancelling that turn must neither signal stage processes nor create uncertain-action records; only an explicit pipeline stop may.
- **Regression test:** resume a pipeline from a fake chat turn whose stage runs a long fake command; end the turn while the command runs. The command must complete with its own exit code, no uncertain-action record may be created, and the pipeline must continue without a coordinator request.

## 29. A failed swarm child keeps its brief hash, so a refused retry wedges the brief for the session

- **Symptom:** after a swarm child fails (or is cancelled), the parent retries the same brief. If that retry is refused before its node registers — fan-out cap, global concurrency, budget, a denied plan — every further identical spawn in the root session is refused as `Subtopic "…" already handled by node <failed child>. Use its result.`, pointing at a node that never produced a result.
- **Evidence:** plan item 3c-2 (2026-11-29), read of `src/core/swarm/call-graph.ts`: `unregisterFingerprint(nodeId)` removes the hash from the live set but leaves `node.briefHash` on the failed node; the retry's `checkSpawn` reserves the hash again; the refusal path calls `releaseFingerprint(hash)`, which returns early because `findByFingerprint` still finds the failed node, so the reservation is never released.
- **Root cause:** ownership of a hash (the node's `briefHash`) and liveness (the `fingerprints` set) are tracked separately, and unregistering clears only liveness.
- **Required in Rust:** unregistering a node's fingerprint also gives up its ownership. `rust/crates/octipus-agent/src/swarm/call_graph.rs` `unregister_fingerprint` takes the node's `brief_hash`.
- **Test:** `rust/crates/octipus-agent/tests/swarm_policy.rs::retry_refused_after_a_failure_does_not_wedge_the_brief` (fail → concurrency-refused retry → third identical spawn runs).
- **Node status:** frozen reference unchanged; no upstream patch written. The parity fixture deliberately avoids this sequence.

## 31. A short user message during a running turn fails the turn with `[ede_diagnostic] … stop_reason=null`

- **Symptom:** On 30 Nov 2026 the user sent "t" while the coordinator chat turn was running. The turn ended with `I encountered an error while processing your request: Claude Code failed during execution: [ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null` instead of handling the message. The same failure tried to cancel the pipeline the turn had resumed.
- **Evidence:** `~/.octipus/backend.log`, run `run_ff947341-…`, root agent `42a44bed…`, session `c2c2a10f`: `05:44:53.604Z Steering message queued for root`, then `05:44:55.091Z … reason: "Claude Code failed during execution: [ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null" … Cancelling pending detached children (parent worker terminating)` and `detached child cancel-cascade` for pipeline `1b1a42d5`. The pipeline survived; it was running again at 05:52 UTC.
- **Recurrence (20 Dec 2026):** a monitor wake-up (`rust-port 13:00 check`) arrived as a steering message while the coordinator turn was running. Log: `13:00:05.929Z` and `13:00:10.927Z Steering message queued for root`, then `13:00:11.677Z` the same `[ede_diagnostic] result_type=user … stop_reason=null` failure, `Cancelling pending detached children` and `detached child cancel-cascade` for pipeline `1b1a42d5` (run `run_1210fc59-…`, agent `8f0e2cf9…`). The pipeline kept running (KI-C lane still in Testing at 13:07). So the trigger is not only a user message: a monitor wake-up delivered during a turn causes it too. The Rust fix must treat monitor and user steers the same way.
- **Root cause:** steering input interrupts the running Claude Code turn. `src/core/cli-agent-worker.ts` (around line 1952) treats a turn that ends after an interrupt as an expected cancellation only for a fixed list of diagnostics, including `[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=tool_use`. This turn ended with `stop_reason=null`, which is not on the list, so the expected cancellation was reported as a failed execution. The failure then ran the parent-termination cleanup, which cancels detached children.
- **Required Rust behaviour:** classify an interrupted turn by the worker's own state (a steering interrupt was sent and acknowledged), not by matching the vendor's diagnostic text. Any result for an interrupted turn, with any `stop_reason`, continues with the queued user message. A coordinator turn ending, failing or being interrupted must never cancel a pipeline it started or resumed (see #28).
- **Regression test:** a fake Claude CLI that ends an interrupted turn with `result_type=user`, `stop_reason=null` and no content, and again with `stop_reason=tool_use`. In both cases the queued steering message is processed, no error is shown to the user, and a detached pipeline child keeps running.

## 30. Resuming after an unanswered or rejected plan approval runs every item without sign-off

- **Symptom:** a loop-over-plan pipeline whose plan needs approval pauses with "Nobody answered the plan approval in time. Resume the pipeline to be asked again." or "Plan rejected by user.". On resume nobody is asked again: every plan item's body runs, the pipeline completes, and the loop head never records an approval (`approved_at` stays null).
- **Evidence:** item #78 (30 Nov 2026), differential scenarios `plan_wait_resume`, `plan_wait_twice`, `plan_wait_then_reject`, `plan_reject_resume` and `plan_wait_resume_unanswered` in `rust/crates/octipus-agent/tests/pipeline_walk_parity.rs`. Against the Node reference each records one plan question, five worker calls (Plan plus Implement and QA for both items), status `completed` and loop head `["For each plan item", false, null]` in the approvals; the second answer scripted for the resume is never consumed.
- **Root cause:** `src/core/agent/pipeline-manager.ts:4044` and `:4049` (`runForeachNode`) ask for plan sign-off only when `node.visits === 1`. The resume re-enters the loop head, which increments its visits to 2, so the approval branch is skipped and `nextPlanItem` hands out the first item.
- **Required Rust behaviour:** plan sign-off is gated on the loop head's recorded approval (`approved_at`), not on its visit count. A resume of a pipeline whose plan was never approved asks again; an unanswered or rejected answer pauses the run again with no item body started; an approved (or automatically approved) plan is not asked again on later loop passes or resumes.
- **Fix:** `rust/crates/octipus-agent/src/pipeline_walk.rs` `run_foreach` reads `approved_at IS NOT NULL` for the head before deciding to ask.
- **Regression test:** `walker_matches_node` in `pipeline_walk_parity.rs`. The five scenarios above compare in full against Node (both backends ask again on resume); the test also asserts the paused or approved outcome, item statuses and worker calls.
- **Node status:** fixed in Node by upstream PR #611 (`c3a1f4c8`), merged into `rust-port` on 2026-11-30 (`472a4e8d`). The gate reads `approvedAt` instead of `visits === 1`, and the approval paths also set `approvedAt` on the walker's cached node row. `walker_matches_node` was re-baselined: the five scenarios are no longer deviations.
- **Numbering note:** two entries were numbered 29. The swarm brief-hash entry keeps #29; the `[ede_diagnostic] … stop_reason=null` entry is now #31.

## 32. Parallel lanes use the chat session's project folder, not the repository the run works in

- **Symptom:** On 30 Nov 2026 `maxParallelItems` was raised to 3 on pipeline `1b1a42d5`. At the next scheduling round the run paused with "Parallel plan items run each item in its own git worktree, so the workspace must be the root of a git repository. Open the run on a repository root, or set maxParallelItems to 1, then resume." Every stage of this run works in `/home/patrice/Github Rep/octipus-rust`, which is a repository root.
- **Evidence:** `get_pipeline_status` 12:17 UTC, status `paused`, `maxParallelItems: 3`, `lanes: []`. The session that created the run is a dev-mode session on project `/home/patrice/docker-services`, which is not a git repository.
- **Root cause:** `src/core/agent/pipeline-manager.ts` `runItemLanes` (around line 4083) takes the repository from `workspaceRoot`, which `resolveWorkspaceRoot` (around line 2991) derives from the session's dev-mode `projectPath` via `WorkspaceFS.forSession`. Neither the run's `permissionProfile.repoPath` nor the directory its stages actually commit in is consulted, and nothing lets the user set the run's repository after creation. The same root also feeds the evidence gate and workspace snapshots, so for this run those inspect the wrong folder.
- **Required Rust behaviour:** a pipeline records its repository explicitly (at creation, editable while paused); lanes, worktrees, evidence and snapshots all use it. Raising `maxParallelItems` validates the repository at that moment and refuses the change with a clear message instead of pausing the run later.
- **Regression test:** create a run from a session whose project is a non-git folder, with the run's repository set to a temp git repo; raise `maxParallelItems` to 2 and run two independent fake items. Both run in worktrees of the temp repo and merge; no pause. With no repository set, the raise is refused and the run keeps going serially.
- **Node status:** fixed in Node by upstream PR #613 (`28328515`), merged into `rust-port` on 2026-11-30 (`472a4e8d`): runs take `repoPath` (explicit or from the permission profile), `update_pipeline_items` accepts `repoPath`, and raising `maxParallelItems` validates the repository instead of pausing later.

## 33. A POSIX link name containing a backslash escapes the workspace

- **Severity:** high. A workspace user who can create symlinks can make a write land outside the workspace.
- **Evidence:** code review of `68cd53c7`, 2026-11-30. In a scratch workspace, a directory symlink named `a\b` pointing outside and a link `entry -> a\b/new-file` made `resolve('entry')` succeed; writing the returned path created `outside/new-file` (probe printed `{"allowed":true,"outsideWrite":true}`).
- **Root cause:** `src/security/workspace-fs.ts` `followedPath` (line 741, introduced by #599, `0764e9a1`) splits paths and link targets on `/[\\/]+/` on every platform. On POSIX a backslash is an ordinary name character, so the walker looks up `a`, then `b`, instead of the link `a\b` the kernel follows, and checks a different path than the write uses.
- **Rust behaviour:** `followed_path` in `rust/crates/octipus-tools/src/workspace_fs.rs` walks `Path::components`, which split on `/` only on Unix. Regression `backslash_link_name_is_literal` refuses the same layout.
- **Node fix:** `docs/plans/upstream/workspace-fs-posix-backslash.patch` splits on backslashes only when `path.sep` is a backslash and adds the regression to `src/security/workspace-fs.test.ts`. Against upstream `main` `0e7894ef` the patch applies; the test exits 1 without the fix and 0 with it (50 passed). Submitted as upstream PR #615 (`fix/workspace-fs-posix-backslash`, head `5b686320`), diff identical to the saved patch, all CI checks green on 2026-11-30. The user approved submission at 15:12 UTC; the PR had already been opened at 14:55 UTC, before that answer.
- **Node status:** fixed in Node: #615 merged as `ac3fa09a` and pulled into `rust-port` on 2026-11-30 (`472a4e8d`).

## 34. The read-only stage check counts gitignored build output as edits

- **Symptom:** On 30 Nov 2026 at 19:30 UTC the Code Review stage of lane item `e4c85c82` (merge of upstream lanes #603–#605) finished with verdict "Ship, quality Good" and green gates, and the lane was blocked with "changed 563 file(s) in a read-only stage — … has invalidated its own verdict". No lane could progress, so the whole run paused.
- **Evidence:** pipeline `1b1a42d5`, attempt `0136e256`. The lane worktree `/home/patrice/.octipus/worktrees/lane-e4c85c82-af4bd715` was clean afterwards (`git status --short` empty, HEAD `e5994632` = Testing's commit). Files modified during the stage window (18:58–19:31 UTC) were 19,628 under `rust/target/debug` (the review's own `cargo test`/`clippy`, required by D10) and 2 under `rust/crates/octipus-agent` dated before the window's tracked commit. `rust/target` and `conformance/runs` are gitignored.
- **Root cause:** `src/core/agent/workspace-snapshot.ts` `snapshotWorkspace` walks the tree by mtime/size and prunes only a fixed name list (`PRUNED_DIRS`, line 60: `node_modules`, `.venv`, …). It does not consult `.gitignore` and does not prune Cargo's `target/`, so a reviewer that runs the checks it is required to run "edits" hundreds of files. `stageEvidenceFailure` (`pipeline-manager.ts:776`) then raises `StageReadOnlyViolation`. The 20,000-file cap (`SNAPSHOT_MAX_FILES`) hides this in large trees (snapshot truncated → `null` → pass), which is why serial stages in the main clone never tripped and the fresh lane worktree did.
- **Required Rust behaviour:** the read-only check measures changes to tracked and untracked-not-ignored files only (`git status --porcelain` / `git diff` against the stage's starting commit, plus new commits on the branch). Gitignored build output never counts. A violation names the changed paths in its message.
- **Regression test:** a git repo with `target/` in `.gitignore`; a fake read-only stage writes 600 files under `target/` and nothing else → stage passes. A second fake stage edits one tracked file → violation naming that file. A third commits a change → violation.
- **Workaround used:** resumed the run from Address Review (`fromStage: n4`), keeping the retained review report.
- **Repeat:** 30 Nov 2026 21:52 UTC, Code Review of lane `63e9f04f` (pull #611–#615): "changed 289 file(s)". Lane worktree clean at `f971d0c7`; files touched were gitignored output under `rust/target`, `data/artifacts`, `conformance/runs`. Resumed with `resumeLanes`. Every lane review and QA that runs the D10 gates can trip this.
- **Node fix:** upstream PR #616 (`fix/snapshot-skip-gitignored`), merged 30 Nov 2026 22:12 UTC as `ddcbba8b`: snapshots record git-ignored paths; read-only and other non-producing stages skip changes there. Regression tests fail on `main`, pass with the fix. Takes effect once the running Octipus is on `ddcbba8b` or later.

## 35. `resume_pipeline fromStage` re-enters the legacy serial checkpoint, not the blocked lane

- **Symptom:** On 30 Nov 2026 at 19:35 UTC, with the run paused only because lane `e4c85c82` was blocked at Code Review (#34), `resume_pipeline` with `fromStage: "n4"` started Address Review for item `61e7a6f4`, which was already `done` (QA passed 17:31 UTC), with `startReason: qa_rework`. The blocked lane stayed blocked.
- **Evidence:** `get_pipeline_status` 19:35:55 UTC: history `node_entered n4 … itemId 61e7a6f4 … attempt 82`, lane `e4c85c82` still `state: blocked`. The lane only continued after `update_pipeline_items resumeLanes: [e4c85c82]`.
- **Root cause:** `resume_pipeline` rewinds the run's single legacy checkpoint (the last serial `currentItemId`/stage), which lanes do not update. It neither refuses `fromStage` when lanes are active nor routes it to the blocked lane.
- **Required Rust behaviour:** with lanes, a resume names the lane (item id) it applies to; `fromStage` without an item is refused when more than one candidate exists, and a `done` item is never re-entered unless explicitly reopened. A lane blocked by a gate can be resumed from a chosen stage of that lane (e.g. skip a falsely flagged review to Address Review).
- **Second gap:** when the whole run is paused, `update_pipeline_items resumeLanes` returns `applied: true` but changes nothing: the lane stays `blocked` and the run stays `paused` (30 Nov 21:58 UTC, lane `63e9f04f`). It only works while the run is running. A plain `resume_pipeline` without `fromStage` did restart the blocked lane at its saved stage. Rust: `resumeLanes` on a paused run resumes the run, or refuses with a message saying a run resume is needed.
- **Regression test:** two fake items; item A completes serially, item B runs in a lane and blocks at stage 3. `resume(fromStage: 4)` without an item → error naming B; `resume(item: B, fromStage: 4)` → B enters stage 4, A has no new attempt.

## 36. A transient DNS outage fails stages over to a provider whose login is broken, and blocks the lanes

**Symptom.** On 1 Dec 2026 between 03:42 and 03:52 UTC, four lanes of pipeline `1b1a42d5` failed within ten minutes: `58c5fd42` and `844aa875` and `d11e52d1` at Implementation, `6b9df8ce` at Address Review. Every one reported `Antigravity failed: authentication failed or timed out`. None of the items had a code problem. The same thing failed the whole run on 30 Nov at 16:36 UTC. The root chat turn also died on `API Error: Can't reach the API server — check your internet or DNS (EAI_AGAIN)`.

**Evidence.**
- `dockerd` logged 1,444 and 839 DNS timeouts against the only resolver, `192.168.38.1`, in the 17:00 and 18:00 local hours of 30 Nov. It logged between 779 and 2,081 per hour from 04:00 to 09:29 local on 1 Dec, ending when the VPN reconnected. The user confirmed the cause is the VPN (`tun0`) disconnecting, not the router's DNS.
- `~/.octipus/backend.log` holds 33 `EAI_AGAIN` lines from 03:42 to 08:18 UTC.
- The stage status shows `provider: cli/gemini, quota: auth_failed` on `n1` and `n4`. The `gemini` binary is not on `PATH`, so the fallback could never have worked.
- 457,710 tokens were billed to the `58c5fd42` attempt before it failed.

**Cause.** The VPN dropped, so name resolution failed. The primary provider failed with a network error. The worker classified that as a provider failure and failed over to the next CLI in the role's fallback list. That provider was Antigravity/Gemini, which is not installed and not logged in. The failover's error then became the stage's error, so the lane was blocked. Nothing retried the primary provider after DNS recovered. A provider already recorded as `quota: auth_failed` stays eligible for failover.

**Required Rust behaviour.**
- Treat resolver and connection errors (`EAI_AGAIN`, `ENOTFOUND`, `ECONNRESET`, connect timeouts) as transient. Retry the same provider with backoff for a bounded window, and do not fail over on them.
- Never fail over to a provider whose binary is missing or whose last recorded state is `auth_failed`, until a health probe passes.
- A stage that fails only because every provider was unreachable parks the lane as `waiting_for_network` and resumes it on its own once a probe succeeds. It does not count as a stage failure.
- The status names the primary error, not only the last failover error.

**Regression test.** A fake primary provider returns `EAI_AGAIN` three times and then succeeds; a fallback provider is marked `auth_failed`. The stage must succeed on the primary, must never call the fallback, and the lane must never show `blocked`. A second case keeps the primary unreachable past the retry window: the lane must show `waiting_for_network` and resume after the fake resolver recovers.

## 37. The read-only stage check counts byte-identical rewrites of tracked files as edits

**Symptom.** After #616 (the fix for #34) was running, pipeline `1b1a42d5` paused again on 1 Dec 2026 at 12:09 UTC with seven lanes blocked by "changed N file(s) in a read-only stage": `098648c9`, `0ec8354b`, `844aa875` and `d11e52d1` at Code Review, and `565b4b25` and `6b9df8ce` at QA Validation, each reported as 1 to 4 files, plus `58c5fd42` at Code Review with 24 files. Every lane worktree had a clean `git status`, and the reviews themselves had completed with a verdict.

**Evidence.** In the review windows, the only non-ignored files with a new mtime were tracked files whose content had not changed: `conformance/coverage.json` (in every lane), `contract/*.json`, `contract/db-schema.sql` and `contract/fixtures/*` (in `58c5fd42`, from the contract capture check), and `docs/handoffs/<id>.md`.

**Cause.** `workspace-snapshot.ts` records `mtime:size` per file. The conformance and contract checks that review and QA stages must run rewrite these tracked files with identical bytes. #616 only exempted paths that git ignores, so these tracked files still counted. There is also no way to accept a retained verdict: `resumeLanes` re-runs the stage, which rewrites the same files and trips the check again.

**Upstream fix.** PR #617 (`fix/snapshot-skip-content-unchanged`): snapshots also record `HEAD` and the tracked files whose content equals it, and a file that is clean on both sides at the same `HEAD` is not counted. The new test fails on `main` and passes with the fix.

**Required Rust behaviour.**
- Judge read-only violations by content against the starting commit (git tree state or content hashes), never by mtime.
- A commit made inside a read-only stage always counts.
- The coordinator can accept a retained verdict and advance the lane without re-running the stage.

**Regression test.** A read-only stage in a git repository rewrites a tracked file with identical bytes and creates ignored build output. The stage passes the gate. A second case changes one byte of the tracked file, and the stage is flagged with exactly 1 file.

## 38. TUI resize e2e test flakes: the final-size frame is sometimes never drawn

**Symptom.** `tests/tui/screen.e2e.test.ts`, case "at 80x24 the composer and status stay pinned through 50 random resizes", fails intermittently during `npm run test:reference` (pipeline item `57a3e842`). The screen still shows a frame drawn for an earlier, narrower size, with the status line missing.

**Evidence.** On 1 Dec 2026 around 21:20 UTC the lane's proposed fix (a `TuiHarness.waitUntil` that waits until the status line is on the last row; patch in `docs/handoffs/57a3e842.md`) was applied to upstream `main` and run 23 times under load average about 24 on 24 cores. It failed 2 times with "Screen did not pin the status to the last row": after 8 s the screen was still the 55-column frame from an earlier resize. `tsc --noEmit` exited 0. So the patch only narrows the test's timing; it does not fix the cause.

**Cause (suspected, not proven).** The last of a burst of resizes is not followed by a redraw at the final size under heavy CPU load. Resize handling lives in `@earendil-works/pi-tui` (`dist/terminal.js`, `process.stdout.on("resize")`) or in the harness's pty resize, not in Octipus backend code.

**Decision.** User decision 1 Dec 2026 21:27 UTC: no upstream PR; keep it as a known flake. The TUIs are frontend and stay TypeScript, so the Rust port does not change this code.

**Required behaviour.** Not a Rust backend requirement. Parity gates must not depend on this test; a failure of this single case in `test:reference` is triaged against this entry, not treated as a port regression.

**Regression test.** When the cause is fixed in the TUI: 50 random resizes followed by a final resize must produce a frame at the final size with the status on the last row, in 100 of 100 runs under a CPU-saturating background load.

## 39. QA keeps failing an item against acceptance criteria the owner already waived

**Symptom.** Pipeline `1b1a42d5`, lane `a1e3b253` (knowledge readiness/search native). On 2 Dec 2026 at 02:58 UTC the owner approved closing the item as partial, with the open parts moved to `27a6555f` and `212ef262`. Every later stage confirmed that decision (Testing, Code Review "Ship owner-approved partial close", Address Review "nothing to address"), yet QA Validation reported "FAIL against original acceptance" on an unchanged tree (`3bbb4c1b`) three times and then escalated "Continue pipeline despite QA failures, or abort?" at 03:36 UTC.

**Cause.** The QA verdict is judged against the item's stored `acceptance` list only. An owner decision that narrows the scope is recorded in the handoff and the stage outputs, but not in the acceptance criteria QA is held to, and the QA retry loop has no input that says the criteria changed. Each loop re-runs Implementation to QA with nothing to do, which costs a full loop per attempt and holds the lane (and, via the merge order, the serial item queued behind it).

**Required Rust behaviour.**
- A decision that closes an item partially rewrites the item's acceptance to the accepted scope, keeps the original criteria as "deferred to <item>", and QA validates against the rewritten list.
- QA on a tree identical to the last verified one, with no change in acceptance, does not trigger another implementation loop; it returns the previous verdict.
- The escalation names the decision that the failing criteria conflict with.

**Regression test.** An item with two criteria; the owner accepts a partial close that defers criterion 2 to a new item. QA must pass on criterion 1 alone, the deferred criterion must appear on the new item, and no second loop may start.


**Repeat, 7 Dec 2026 (4f-4 `90cc9997`):** after the owner's blanket Phase 4 scope decision D13, QA failed 4f-4 three times on the literal criterion "all twelve groups native", although Code Review shipped `48c1c79a` and every gate was green. The run paused with nothing able to progress. Workaround: the coordinator rewrote the acceptance to the D13 form and added a D13 QA rule to `AGENTS.md`. Rust requirement unchanged: a recorded owner scope decision must flow into the acceptance QA judges against, without a manual rewrite per item.
## 40. An item requeued to run alone starves behind earlier items that start one by one

**Symptom.** Pipeline `1b1a42d5`: item 3e-2b (`32fc2637`) hit a merge conflict on 1 Dec around 19:00 UTC and was requeued to run alone. It waited about 12 hours. Its queue reason stayed "runs alone; waiting for 1–2 lanes to finish", because each time a lane ended, the scheduler started the next pending item with a lower ordinal (notes, knowledge, task reads, skills, …). Those items overlap each other, so only one ran at a time, yet the lane set was never empty. Roughly 15 independent tool-group items queued behind 3e-2b ("queued behind … runs alone") sat idle, and the run used one lane out of eight.

**Cause.** `scheduleLanes` (`src/core/agent/pipeline-lanes.ts`) admits pending items in ordinal order. A serial item blocks everything after it but nothing before it, and a requeued item keeps its original ordinal. Items ahead of it keep starting, so the "run alone" condition, no busy lane, is never reached while earlier items remain.

**Workaround used.** `update_pipeline_items` `order` moved 3e-2b to the front (2 Dec 06:45 UTC), with the independent tool groups right after it.

**Required Rust behaviour.**
- An item waiting to run alone reserves the next free slot: once it is the oldest waiting exclusive item, no new lane starts until it has run.
- The status names how long an exclusive item has waited and which items it is blocking.

**Regression test.** Items A (exclusive, ordinal 5) and B, C, D (ordinals 1–3, mutually overlapping, each finishing after one tick), plus E–H independent behind A. A must start as soon as the lane running when it became exclusive finishes, before C or D start; E–H must start in parallel right after A merges.

## 41. Lane footprints with wildcards in the same folder always count as overlapping

**Symptom.** Pipeline `1b1a42d5`, 2 Dec 2026 around 12:30 UTC. While the shell item (`a53b156f`, footprint includes `rust/crates/octipus-tools/tests/shell_*`) ran, all ten tool-group items queued with "touches overlap with 3e-3b shell execution …", although each declared only its own `tests/<group>*` files. One lane ran out of eight.

**Cause.** `touchesOverlap` in `src/shared/pipeline-lanes.ts`, glob-versus-glob branch: when both patterns have a wildcard in the same path segment, it skips the comparison and moves on, so `tests/shell_*` and `tests/tasks*` are treated as overlapping. Only a literal segment that differs proves the two are disjoint.

**Workaround used.** The tool groups' footprints were rewritten with literal file and directory paths (2 Dec 12:40 UTC).

**Required Rust behaviour.** Two glob segments are disjoint when their literal prefixes (or suffixes) differ, e.g. `shell_*` and `tasks*`. Conservative overlap stays only for patterns that can match the same name.

**Regression test.** `touches_overlap("x/tests/shell_*", "x/tests/tasks*") == false`; `touches_overlap("x/tests/shell_*", "x/tests/sh*") == true`; `touches_overlap("x/**", "x/tests/tasks*") == true`.

## 42. Lane worktrees lack the repository's installed dependencies

**Symptom.** Pipeline `1b1a42d5`, skills lane `8d0068fe`, 2 Dec 2026 13:02 UTC: QA Validation was blocked with "Environment blocked … `npm test` … Cannot find package 'lib0' … also missing @playwright/test". The lane stayed blocked for over four hours.

**Cause.** `conformance/` imports `lib0` and `@playwright/test` from the repository root's `node_modules`, and does not declare them itself. The main checkout has that folder, but a new git worktree contains only tracked files, so lanes start without it. Declaring the two packages in `conformance/package.json` does not help: it puts a second copy of `@playwright/test` next to the root one, and the full-stack test then fails with "Requiring @playwright/test second time".

**Workaround used.** The main checkout's root `node_modules` was symlinked into the lane worktree; git ignores it.

**Required Rust behaviour.** When a lane worktree is created, the declared dependency set-up (package installs, a shared read-only dependency folder, or a configured setup command) runs before the first stage. A missing toolchain blocks the lane with a repair hint, and the coordinator can run the repair and resume in one step.

**Regression test.** A repository whose test command needs a package installed only at the repository root. A new lane runs the test command and passes without manual intervention.

## 43. A clock-deferred lane deadlocks the run behind an item that must run alone

**Symptom.** Pipeline `1b1a42d5`, 2 Dec 2026, 20:34 to 21:20 UTC. The artifacts lane (`f7829c34`) deferred itself until 07:00 the next day, "waiting for 52159e16 … to merge". `52159e16` is a plan item, a lane-merge test flake fix, that had not started. The upstream-merge item (`61e7a6f4`, runs alone) then waited for "1 lane to finish", which meant the blocked artifacts lane. Every other item queued behind it, and the run paused with "No plan item can make progress without you", ten hours before the deferral would have woken.

**Cause.**
- A stage can express "wait for another plan item" only as a wall-clock deferral, not as a dependency.
- A blocked or deferred lane keeps counting as busy for an item that must run alone.
- The awaited item sat behind the head-of-line item, so it could never start.

**Workaround used.** `52159e16` moved to the front, and the artifacts wait was rewritten as `dependsOn: [52159e16]`.

**Required Rust behaviour.**
- A stage that names another plan item as a precondition records a dependency, not a time.
- A deferred or blocked lane does not count as busy for an exclusive item; its worktree is parked.
- The scheduler detects a cycle where the head-of-line item waits on a lane that waits on an item behind the head, and starts the awaited item.

**Regression test.** Items X (exclusive), L (blocked, waiting on Y) and Y (behind X). The scheduler must start Y, then resume L, then run X, without any manual step.

## 44. Lanes leave test containers and processes behind

**Symptom.** On 3 Dec 2026 about 90 `octipus-rust-*` test containers (73 running, the oldest 132 hours old), 18 test networks and 4 test processes from finished lanes were still on the machine. Among the processes were a Node backend and esbuild from the vision lane after 17 hours, and a `tail -F` after 105 hours. They were removed by hand with the user's OK.

**Cause.** Test teardown relied on `Drop`, which does not run when a stage's test runner is cancelled or killed by a timeout. Octipus does nothing to clean up a lane when it finishes, and its orphan reaper only removes worktrees.

**User standard.** "After use the lanes clean up, nothing for testing is left behind. That should be an Octipus standard."

**Upstream.** PR #620 (`fix/lane-teardown-cleanup`): lane env `OCTIPUS_LANE_ID`/`OCTIPUS_LANE_WORKTREE` on every stage process; teardown at every stage boundary and lane exit kills processes in the worktree and removes containers/networks labelled `octipus.lane=<id>`; orphan reaper extended; `run_test_container` labels automatically. Linux-only process cleanup.

**Required Rust behaviour.** The same teardown is built into the Rust pipeline lanes: lane env vars, teardown at stage end and at lane end (merged, skipped, failed, requeued), the reaper sweep, and a record of what was removed in the lane log. Nothing outside the lane is touched.

**Regression test.** A lane stage starts a background process in its worktree and a container labelled with its lane id, then exits. After the stage, both are gone, while an unrelated process and an unlabelled container are untouched.

## 45. A lane requeued to run alone after a merge conflict ignores a later `parallel: auto`

**Symptom.** Swarm scorer item `d7342288` hit a merge conflict and was requeued to run alone. On 3 Dec 2026 its conflict was resolved on the lane branch (`50de4232`), then `rust-port` was merged in again at 15:5x UTC (`git merge-tree` clean, `cargo check --workspace --tests` exit 0). `update_pipeline_items` set `parallel: "auto"` on it twice, both reported as applied at the next stage boundary. At 18:54 UTC, after several stage boundaries, the lane list still showed it as "runs alone; waiting for 1 lane to finish", with 18 items queued behind it.

**Cause (suspected).** The requeue after a merge conflict sets a separate run-alone flag on the lane. The item's `parallel` field does not clear that flag, and nothing re-checks whether the conflict is still present.

**Required Rust behaviour.**
- An explicit `parallel: auto` from the owner or coordinator clears the conflict-requeue flag.
- Before an item runs alone because of an earlier conflict, the scheduler re-tests the merge against the current base. If the merge is clean, the item runs as a normal parallel lane.
- The lane list shows which flag holds an item, and how to clear it.

**Regression test.** A lane is requeued to run alone after a conflict, its branch is updated so the merge becomes clean, and `parallel: auto` is set. At the next scheduling round, the lane starts alongside another lane, and the items behind it are no longer queued for it.

**Repeat (4 Dec 2026).** Item 4a-0 (`611396ed`) was added by a stage as "runs alone". It waited for blocked lane 4a (`c22574b9`), which in turn waited for the user, so the run paused at about 18:43 UTC. The coordinator set `parallel: auto` and literal `touches`. The item started, but once admitted it was still treated as running alone ("serial item running: 4a-0"), so every other Phase 4 item stayed queued until it finished. A `parallel: auto` override must also apply to an item that is already running.

## 46. A gate item ordered before its prerequisites loops without limit and starves every lane

**Symptom.** The Phase 3 gate (`be411ec6`) runs alone and has no `dependsOn`. It was ordered before 1bcb2442 (native `/gateway`) and c9764a53 (chat/sessions native), both still pending and never started. From 4 Dec 2026 it went through Implementation → Testing → Code Review → QA about 186 times, each pass confirming "NOT MET" for the same 10 missing route groups, at about 0.9M tokens and with the only run-alone slot occupied, so no other item ran. The user chose to park it at about 17:38 UTC. `dependsOn` cannot be set on an active item, and a plain resume replays the active attempt, so the coordinator had to stop the run, skip the item and add a replacement with `dependsOn` before the Phase 4 gate.

**Rust requirement.**
- The scheduler refuses to start an item whose declared or detected prerequisites (items it names as required, `dependsOn`) are not merged, and shows "waiting for <ids>" instead.
- A QA failure loop on the same item is capped: after N consecutive `qa_fail` verdicts with the same unmet criteria and no new commit, the item is parked as blocked with a clear reason, and its lane is freed.
- An active or blocked item can be parked in place: `dependsOn` can be set on it, which ends its current attempt and returns it to the queue, without a stop/skip/re-add.

**Regression test.** A run-alone gate item whose acceptance names two pending items is ordered first. The scheduler does not start it, other items run, and the gate starts only after both are merged. Separately, an item whose QA fails 3 times with identical criteria and no commits is parked as blocked, and the next item starts.

## 47. `octi plugin keygen` leaves a private key behind when the public key file exists

**Symptom.** `octi plugin keygen <prefix>` when `<prefix>.pub` already exists but `<prefix>.key` does not: the command exits 1 with "No key was written.", yet a new `<prefix>.key` is on disk. The next `keygen` with the same prefix is refused because of that file, and the stray private key pairs with no published public key.

**Evidence.** Found while porting the command to Rust on 14 Dec 2026. `scripts/plugin-offline.ts`, `keygenCommand`: it writes `${prefix}.key` with flag `wx`, then `${prefix}.pub` with flag `wx`; the second write fails with `EEXIST`, `failure()` reports "No key was written." and nothing removes the first file.

**Root cause.** The two files are written one after the other with no rollback of the first when the second fails.

**Rust requirement.** `octipus plugin keygen` removes the `.key` it just wrote when the `.pub` cannot be written, so "No key was written" is true. Implemented in `rust/crates/octipus-plugins/src/signing.rs` (`keygen`).

**Regression test.** `rust/bin/octipus/tests/plugin_signing_cli.rs`: with `<prefix>.pub` present, `keygen <prefix>` exits 1 and `<prefix>.key` does not exist.

## 48. A stage cannot set `dependsOn` when it splits an item, so the split does not hold the parent back

**Symptom.** When a stage splits an oversized item into follow-up items through the stage-side item update, it cannot give the parent (or a later gate) a `dependsOn` on the new items. The parent then closes or the gate starts while the split-off work is still pending. Seen twice in pipeline `1b1a42d5` during the gateway cutover items; the coordinator had to stop the run and set the dependencies with the direct-only `update_pipeline_items`.

**Root cause.** The stage-facing plan update tool accepts title, detail and acceptance but not `dependsOn`; only the coordinator's direct tool can set it, and only while the item is not active.

**Rust requirement.** The stage-facing item update accepts `dependsOn` for items it creates and for items that must wait for them, validated against cycles. Adding an item as a split of the active item records the dependency automatically.

**Regression test.** A stage splits the active item into A and B. The parent cannot reach Summary and a gate that names the parent cannot start until A and B are merged.

## 49. `resumeLanes` reports lanes as resumed but blocked lanes stay blocked

**Symptom.** `update_pipeline_items` with `resumeLanes` returned the lane ids in `resumedLanes`, but the lanes (for example `c3cfbba2` in Testing, and the P3r lane `2318598d`, which waited on a decision the user had already answered at 06:50 on 16 Dec) stayed blocked. The P3r work had to be saved to `backup/lane-2318598d` (`e7521357`), the item skipped and its scope re-added under a new id.

**Root cause.** Not confirmed. The resume path reports success for any listed lane without checking whether the lane's block (pending decision, recovery record) was actually cleared, and an answered decision does not clear the lane block.

**Rust requirement.** `resumeLanes` only reports a lane as resumed after its block is cleared and its next stage is scheduled; otherwise it returns the lane with the reason it is still blocked. Answering a lane's pending decision unblocks that lane.

**Regression test.** A lane blocked on a decision: answer the decision, then `resumeLanes`; the lane's next stage starts and the response lists it. A lane blocked on an unresolved recovery: `resumeLanes` lists it as not resumed with that reason.

## 50. A resumed item restarts at its saved stage, so a rewritten scope runs in the wrong stage and skips Testing and Code Review

**Symptom.** On 17 Dec 2026 at 07:50 UTC the coordinator stopped pipeline `1b1a42d5`, rewrote the detail of N1 (`67921d0e`) to "fan out subagents and finish all remaining groups", and resumed. N1 resumed in Address Review, its saved stage, and did about 67k lines of new implementation work there (commits `9e3a0168`..`f5795656`). That code went straight to QA Validation without its own Testing or Code Review stage. QA failed, retries ran out, and the user accepted the item with "Continue Anyway", so unreviewed code was merged (`4f79e293`).

**Root cause.** `resume_pipeline` replays the active item from its checkpointed stage. A detail or acceptance change made while stopped does not reset the item to Implementation, and nothing marks commits made in Address Review as unreviewed.

**Rust requirement.** When an item's detail or acceptance changes while it is stopped, resume offers (and by default applies) a restart at Implementation. Independently, if Address Review or any later stage adds commits beyond a size threshold, Testing and Code Review run again on those commits before QA.

**Regression test.** Stop a run with an item in Address Review, change its detail, resume: the item restarts in Implementation. Separately, an Address Review stage that commits more than the threshold is followed by Testing and Code Review, not QA.

## 51. The QA escalation prompt is not visible in the mobile app

**Symptom.** On 17 Dec 2026 at about 16:01 UTC N1 (`67921d0e`) exhausted its QA retries and the run went to awaiting approval (`escalateQaFailure`, `src/core/agent/pipeline-manager.ts` around line 4787, options "Continue Anyway" / "Abort Pipeline"). The owner was on the mobile app and did not see the prompt; the run waited until the owner reached it another way.

**Rust requirement.** Pipeline escalations are delivered to every surface the owner uses, including the mobile app and its push notifications, with both options actionable there.

**Regression test.** A run that escalates a QA failure produces an owner notification and a pending decision that the mobile client's decision endpoint lists and can answer.

## 52. An agent's question dialog is not shown in the mobile app

**Symptom.** On 17 Dec 2026 at about 07:45 UTC an agent session asked the owner a multiple-choice question (the ask-user question tool). The owner, on the mobile app, saw no dialog; the agent waited on an answer the owner could not give.

**Rust requirement.** Agent questions are rendered on every client, including mobile, or fall back to plain chat text with numbered options that the agent accepts as the answer.

**Regression test.** An agent question raised in a session is listed by the endpoint the mobile client polls, and a plain-text reply "1" in the chat resolves it.

## 53. Pipeline status clips stage outputs at about 200 characters with no way to read the full text

**Symptom.** `get_pipeline_status` returns stage `output`, item `result` and block reasons cut at about 200 characters ("… [clipped]"). The full QA result of N1 at `f5795656` (which differential differences, which hand-overs remain) could not be read through the tool, only from the lane's files.

**Rust requirement.** The status tool keeps the short form but offers a way to fetch the full text of one stage output or item result by id (a parameter or a separate tool), paged if long.

**Regression test.** A stage output of 20 kB: status shows the clipped form, and the full-text fetch returns all of it unchanged.

## 54. Space-note live refresh and task reconciliation

**R1 sources** `e9093200`, `c3cfbba2`, `730fa9b3`, `772f08d8`.

The native space note and task routes landed in `5aa10210`. Pin typed to-do ticks, owed reconciliation and ghost-link updates through live saves and refresh. Compare Rust `collab_host.rs`, `routes/notes_space.rs` and `routes/tasks/` with `src/core/knowledge/live-documents.ts` and `notes.ts` against Postgres. The HTTP route flip does not verify these side effects.

## 55. Room leave, reconnect and federation notices

**R1 sources** `2aed5b5b`, `c3cfbba2`, `958d67e0`, `231a0630`.

Verify room leave before subsequent resource delivery, federation notice and leave tombstone ordering, and `remote.link` reconnect after the peer restarts. Add socket tests under `conformance/src/gateway-scenario.ts` and `remote-link-scenario.ts` against Node `src/core/gateway/room-handlers.ts` and `src/core/federation/`. An isolated pass and the document-leave regression cover different conditions.

## 56. Browser hidden selectors and CLI approval timeout

**R1 sources** `cd7b586e`.

Pin the hidden-selector timeout under load in `octipus-tools/tests/browser_parity.rs` and one cancellation per expired approval in `cli_tool_bridge_parity.rs`. Match Node’s browser tool under `src/tools/browser/` and the CLI bridge under `src/core/cli-agent-bridge*`. The prior QA result recorded no fix.

## 57. Production pipeline effects and foreach recovery

**R1 sources** `42bdb916`, `a74ffbe4`, `c7c2a124`, `16953043`, `21e44c50`, `c9764a53`. The per-feature table is in `docs/handoffs/61804377.md`, "Walker features". It lists the landed walker features with their tests: approval-wait and foreach resume, stop/pause/interrupted recovery, read-only evidence, auto-approval, companion budgets, coordinator criterion and the work-plan projection. These are not part of this issue.

What remains, each to be fixed in Rust with a regression test on both the serial and the lane path (AGENTS.md "Pipeline walker"):

- **Production effects keep trait defaults.** `rust/crates/octipus-api/src/pipeline_effects.rs` implements only `run_stage`, `ask`, `workspace_head`, `stage_model` and `pipeline_autonomy` of `PipelineEffects` (`rust/crates/octipus-agent/src/pipeline_walk.rs`). The other effects keep their trait defaults:
  - `notify` is a no-op, so the overnight summary, budget, completion and failure notices are never delivered (Node `getNotificationService().notify`, `src/core/agent/pipeline-manager.ts:1357,1660,2377,3934`).
  - `verify_command` has no runner, so a QA stage with a `verifyCommand` and the `shell` tool reports `ENVIRONMENT BLOCKED` and pauses the run (Node `runStageVerifyCommand`).
  - `evidence_hooks_configured` and `run_evidence_hooks` ignore `agent.evidenceHooks` (Node `runStageEvidence`).
  - `qa_decision` always returns `None`, so no decision model is used (Node `applyDecisionQaVerdict`).
  - `lanes` is `None`, so `maxParallelItems` never runs lanes; `post_merge_gates` is always `Ok` (Node `src/core/agent/pipeline-lanes.ts`).
- **Walker effects not ported.**
  - The `pipeline_event` session messages (`pipeline-manager.ts:1165,2363,3535,3812,4356-4773`).
  - Partial-output persistence (`savePartial`, `:3515-3797`).
  - The resume watchdog (`resumeWatchdogs`, `:2550-2580`).
  - The action-recovery replay review on resume (`actionRecovery.reviewPipeline`, `:2679`, `src/core/action-recovery`).

The walker logic for notices, verify commands, evidence hooks, the decision model and lanes is already pinned with test effects (`pipeline_walk_parity.rs`, `pipeline_lanes.rs`, `overnight_summary_parity.rs`). The fix wires real effects into the production implementation and adds the four missing walker effects.

## 58. Calendar web test uses the host locale

**R1 sources** `f8ee11fa`.

Pin locale for the calendar assertion in `tests/web/calendar.spec.ts` and run Playwright with both locale settings against the reference web flow. The parked change had no successor commit.

## 59. Vault conformance seed failure lacks diagnostics

**R1 sources** `69358502`.

Preserve safe `psql` stderr from `conformance/src/db.ts` and reproduce the intermittent seed failure in `39-vault`. Pin useful diagnostics without leaking values. This concerns the shared Node/Rust harness.

## 60. MCP discovery contract text is stale

**R1 sources** `e55d56a3`.

Check discovery text in `contract/mcp-tools.json` against `mcp-server/src` and the Rust MCP tool catalog. Run the existing contract check and keep captured behavioral baselines intact. The parked metadata finding had no identified corrective commit.

## 61. Gateway conformance can record an extra agent

**R1 sources** `e088eef1`, `5d1366fd`.

Diagnose the extra agent and audit row or late frame in `40-gateway-native` against `src/core/gateway/` with repeated seeded recordings. Preserve all rows and frames. The failure was intermittent and the documented fix for deferred document awareness covers a different condition.

## 62. Biome schema versions drift from the installed CLI

**R1 sources** `b5d08674`.

Align root and conformance Biome schemas with the installed version and verify both lint runs without version diagnostics. The dependency audit portion was resolved separately.

## 63. Gate subprocesses and containers need lane-wide isolation

**R1 sources** `744a4828`, `f39df516`, `94105dc7`, `00893955`, `e491b9ae`, `6b9df8ce`, `3437be9a`.

Extend known issue #44 for killed Node/PublicNet fixtures and verify lane-scoped test mounts, cross-lane database test pressure, Docker arguments before the subcommand and path-length-independent workspace prompts. Relevant code is `rust/scripts/gate-run.sh`, `rust/.config/nextest.toml`, `tests/common/mod.rs` and the registered `run_test_container` binding. The Node peer is the resource under test as well as a shared conformance reference. Current controls cover only some invocation and teardown paths.

## 64. Partial Node migration fixture fails at pg_dump

**R1 sources** `92c6ac99`, `0997c405`.

Diagnose `rust_completes_a_database_partially_migrated_by_node` in `octipus-db/tests/migrate_pg.rs` with the fixture Node migrations under `drizzle/`. Preserve the source copy, require a real dump and check restored data. Historical logs do not establish the failure cause.

## 65. Native tool scopes, hooks and execution environments

**R1 sources** `43887d76`, `c7c2a124`, `2318598d`, `6345a944`.

Pin real WASM before/after dispatch, environment selection for direct execute, member/guest/revoked shared-space callers and scorers, and propagated egress spawn roles. Rust paths include `turn_tools.rs`, `routes/tools.rs`, `agent_host.rs`, `scorers.rs` and `middleware.rs`; compare `src/tools/base-tool.ts` and `src/security/approval-route.ts`. Legacy trusted JavaScript requires a native migration path under D14. Hook wiring and isolated approval tests leave runtime coverage gaps.

## 66. Companion, swarm, learning and background agent lifecycle

**R1 sources** `8e0fd770`, `74afb27c`, `1b7061c9`, `6b9df8ce`.

Verify native companion dispatcher, observation and stop, swarm boot cleanup, post-turn memory extraction, `remember_this`, queued learning and work-plan meta tools. Compare `companion.rs`, `octipus-agent/src/persistence/`, `background.rs` and `task_queue.rs` with Node `src/core/companion/`, `src/core/swarm/`, `src/core/memory/`, `src/core/learning/` and `src/core/agent/meta-tools.ts`. Library and CRUD evidence leaves these production call sites open.

## 67. Plugin host capabilities still refuse supported requests

**R1 sources** `2318598d`, `43887d76`, `977b51f7`.

Finish native contribution binding, protected connected-inbox operations, collector execution, spend admission, approved CLI model lanes and remote pseudonymization. Cover install-host browser Login, document decisions and sandbox/in-process/remote isolation. Rust owners are `plugin_runtime.rs`, `routes/plugin_host/` and `install_host.rs`; use Node `src/plugins/packages/`, `src/models/cost-tracker.ts` and `src/channels/` references. Current handlers expose partial coverage or explicit refusal.

## 68. Channel adapter and addressed room-turn parity

**R1 sources** `f3d28736`, `231a0630`, N1 M6–M7.

Pin Slack and Teams thread replies, bound-room and browser-originated relay, entitlement revocation, listen mode, Telegram/WhatsApp media, interaction and delivery callbacks. Compare `routes/channels/` and `routes/rooms_queue.rs` with `src/channels/` and `src/core/rooms/queue.ts`. Group bridge coverage had mixed results and the remaining adapter paths are distinct.

## 69. Notes tool and background embedding gaps

**R1 sources** `29c7ff8e`, `872c410d`, `e90fc75b`.

Native indexing, search and suggestions have evidence in `2e9eb047`. Pin long-chunk abstracts and fuzzy ghost binding with a controlled model, shared-space notes tools, workspace-less principals and calendar meeting import. Compare `notes_tool.rs`, `note_embed.rs` and `routes/notes_write.rs` with `src/tools/notes/`, `src/core/knowledge/link-resolver.ts` and `src/core/calendar/import-meetings.ts`. The embedding transfer and dirty meeting-note work do not cover these paths.

## 70. Credential diagnostics and egress address-family semantics

**R1 sources** `1ada30c0`, `6345a944`, `5d1366fd`.

Pin workspace and expired SQL credential selection, redact short credentials without corrupting unrelated diagnostics, and validate IPv4/IPv6 matching and the address used by guarded egress. Compare `octipus-tools/src/data/`, `octipus-security/src/credential_redaction.rs` and egress policy with `src/security/credential-redaction.ts`, `getForAgent` and `src/shared/egress-policy.ts`. Historical parity intentionally carried these reference behaviors.

## 71. Load-sensitive gate checks still need recurrence evidence

**R1 sources** `1ada30c0`, `8d719102`.

Recheck walker capacity waits, memory access-row tracking and Docker deadlines under workshop-level parallel load. Relevant Rust tests are `pipeline_lanes.rs`, `memory_parity.rs` and `docker_parity.rs`; the memory peer exercises `src/core/memory/` and Docker behavior matches `src/tools/docker/`. Confirm that the later Chromium network-change fix stabilizes the redirect check as well.

## 72. Embedded Postgres bundle review and PGlite upgrade

**R1 sources** `9ad3da88`.

Review redistributed Postgres components and demonstrate a Node-free upgrade on an isolated PGlite data copy through `pglite_import.rs` and the Rust operations CLI. `scripts/update.mjs` is the reference path. A shipped native database process does not eliminate the import command’s legacy runtime dependency.

## 73. Local engine behavior deviations

**R1 sources** `250b0191`, `1d8b8145`.

Pin graceful stop, cross-filesystem install, remove locking, error text and regex compatibility in `local_engine/{process,install}.rs` against `src/core/capabilities/local-engine/`. These differences were recorded during route bring-up and need a regression or a documented accepted disposition.

## 74. OpenAI-compatible request transport and provider behavior

**Status** Fixed in R1 (61804377). M3 was fixed in `35f4f113`; M4 and M5 are closed by the R1 QA follow-up, see `docs/handoffs/61804377.md`, "QA follow-up: N1 M2, M4 and M5 closed". `config.rateLimit` is never set by Node's runtime config, so provider defaults are parity. Cancellation is pinned before and after the first tokens by `openai_compat::tests::client_disconnect_aborts_a_silent_provider`. The known-issues gate has nothing left to change here.

**R1 sources** N1 M3–M5, `67921d0e`.

Commit `35f4f113` pins personal custom provider addresses and stops redirects. Continue with configured limits, the raw-provider routing matrix and cancellation coverage across phases of a silent stream. Compare `routes/openai_compat.rs` and `octipus-models` with `src/api/routes/openai-compat.ts`, provider routing and `src/models/providers/custom/base-custom-provider.ts`.

## 75. Scan-folder ingestion can outlive an incomplete claim

**Status** Fixed in R1 (61804377). A stale claim taken over now adopts the orphan document its crashed run ingested (same folder, same size, same stored-content hash, no claim pointing at it) instead of filing the content again. Adoption writes the document's processing job when its run crashed before the job, and never a second one, before the claim records the document. A database error during that recovery releases the claim and records no failure key, so the next sweep retries the unchanged source. Pinned by `tests/r1_review_scan_folders.rs::only_completed_claims_unlink_and_stale_pending_ones_are_taken_over` and `::adoption_queues_one_job_and_a_failed_recovery_is_retried`. The known-issues gate has nothing left to change here.

**R1 sources** N1 M2, `67921d0e`.

Make ingestion and document association atomic or retry-idempotent when a process exits between those writes. Test in Postgres against `routes/scan_folders.rs` and the behavior of Node’s scan-folder sweep. `7ff0844f` protects the source while a claim is pending and leaves this second window open.

## 76. Native scheduled module actions and eval workflow gaps

**R1 sources** N1 M1/M10, `30decff0`.

Pin due native heartbeat once per slot, module automation and ordinary scheduled spawns. Verify eval route model and grader failure handling and the `--integration`, `--gate` and `--admit` paths. Compare `cron.rs`, `schedule_fire.rs`, `routes/eval_runs/` with `src/core/cron-runner.ts` and `src/core/eval/runner.ts`. The new heartbeat and LLM paths do not exercise all workflow modes.

## 77. Native room routing, companion settings and extension funding coverage

**R1 sources** `231a0630`, `67921d0e`.

Verify request-shape errors and fully native replies against `src/api/app.ts` and Node space, room and companion routes. Pin `ext/` sponsor models under the real extension provider, room inline UI and permission checks, and companion session activation. `78d8c6ca` removed per-request hand-overs and added regression entry points; extension-model support and full integrated parity remain unverified.

## 78. Document download response differs from the Node recording

**Status** Accepted deliberate conformance deviation D-R1-1 (coordinator decision 17 Dec 2026). The known-issues gate has nothing to change in Rust.

**R1 source** `46-documents-native`. Final Rust compare `20261217T200912Z-2092838-26468`, `$.http[10]` and `$.http[11]`.

The Node route in `src/api/routes/documents.ts` returns the object from `src/utils/fs-file.ts`. The two recorded raw GET responses therefore contain `path` and `size` under a `text/plain` content type, and the file itself is never sent. That is a Node bug: the unchanged web routes use this endpoint for images and downloads. The Rust route in `rust/crates/octipus-api/src/routes/documents.rs` returns the file bytes. `tests/chunk_d_native.rs::chunk_d_routes_stay_native` pins the bytes.

The Node reference and the committed baseline stay unchanged, and no normalisation rule hides the difference. Node is deleted in 6ab. The deviation is listed in `docs/plans/rust-port-plan.md`, "Item #30 (R1 61804377): accepted conformance deviations".

## 79. Native recordings and the Node reference differ on audit and runtime representation

**Status** Accepted deliberate conformance deviations D-R1-2 and D-R1-3 (coordinator decision 17 Dec 2026). The known-issues gate has nothing to change in Rust.

**R1 sources** `44-channels-native` to `46-documents-native` (audit) and `48-models-recording` to `58-health-native` (capabilities). Final Rust compare `20261217T200912Z-2092838-26468`.

- **D-R1-2, Teams callback audit status.**
  - The unconfigured `POST /api/channels/teams/webhook` answers 503 on both backends.
  - Node (`src/api/routes/teams-webhook.ts`) returns a bare `Response` without `set.status`. `src/api/middleware/audit-shadow.ts` records `set.status ?? 200`, so its audit row says 200 for a 503. That is a Node bug.
  - Rust records the status it sends (`pipeline::explicit`).
  - Pinned by `tests/chunk_d_native.rs::unconfigured_teams_callback_audits_the_status_it_sends`.
  - Because the audit snapshot is cumulative, the same row and the `audit_log` digest differ in recordings 44, 45 and 46.
- **D-R1-3, MCP capability executable path.**
  - Both backends report the `mcp` capability as available.
  - Node records `<repo>/mcp-server/dist/index.js`. Rust records the native `octipus-mcp` executable it found, preferring the one next to its own binary and then `PATH`.
  - Pinned by `routes::capabilities::tests::mcp_capability_records_the_native_executable_path`.
  - Substituting Node's path into the Rust rows reproduces the baseline digest `8fd2d9533402e326` exactly, so nothing else differs.
  - The cumulative capability digest makes recordings 48 to 58 differ.

The Node reference and the committed baseline stay unchanged, and no normalisation rule hides these differences; the strict compare keeps reporting them. Node is deleted in 6ab. Both deviations are listed in `docs/plans/rust-port-plan.md`, "Item #30 (R1 61804377): accepted conformance deviations".

## 80. Channel unbind decodes `externalId` once; Node decodes twice

**Status** Accepted deliberate deviation D-R1-4 (Node bug, not reproduced; coordinator rule of 17 Dec 2026). The known-issues gate has nothing to change in Rust.

**R1 source** `677673fe` handoff, "Deviations".

`DELETE /api/auth/channel-bindings/{channelType}/{externalId}` in `src/api/routes/channel-bindings.ts:80` runs `decodeURIComponent` on the value Elysia has already decoded. An external id that itself contains a `%` escape therefore unbinds a different chat: `a%41b`, sent as `a%2541b`, unbinds `aAb`. A bare `%` makes the second decode throw. `rust/crates/octipus-api/src/routes/auth_rest.rs` `unbind` uses the router's single decode and unbinds exactly the id the client sent. Pinned by `tests/r1_channel_unbind.rs::unbind_decodes_the_external_id_once`. No conformance recording exercises such an id, so the differential compare does not show the deviation.

## 81. The native cron tick skips several of Node's sweeps

**R1 source** QA of `61804377` at `d55cb25f`. That QA found the session retention sweep missing. It is now fixed in R1 (`cron::cleanup_sessions`, `tests/r1_session_retention.rs`). The rest of the same list had no disposition.

With Rust owning the cron topic, `rust/crates/octipus-api/src/cron.rs` (`run_loop`, `state_tick`, `lib.rs` `sweep_modules`) does not run these parts of Node's `processCronTick` (`src/core/cron-runner.ts`). They are listed in `cron::SWEEPS_NOT_RUN` and `cron::TASK_TYPES_NOT_RUN`:

- Weekly knowledge cleanup: `maybeCleanupKnowledge`, `getEmbeddingService().cleanup` with `maxAgeDays: 30, minContentLength: 50`.
- Weekly agent history cleanup: `maybeCleanupAgents`, `agentRepository.deleteCompletedBefore`, window from `retention_policies` purpose `agent_history`, default 14 days.
- Daily trajectory compression: `maybeCompressTrajectories`, `compressTrajectoryForDate`.
- Daily log and media cache prune: `maybePruneLogs`.
- Plugin schedules, the daily update check and revocation catch-up: `runDuePluginSchedules`, `maybeRunUpdateCheck`, `maybeRunRevocationTick` in `src/plugins/packages/`.
- Channel and room listen ticks: `runListenTick`, `roomListenDeps`.
- The `tasks:queue` task types `artifact:cleanup`, `artifact:refresh` and `artifact:agent-refresh`, which have no handler in `rust/crates/octipus-api/src/task_queue.rs`.

Without them, stale knowledge, agent history, logs and trajectories grow without bound on a Rust-only install, and plugin schedules and listen modes never fire. Each sweep is to be ported into the cron owner's tick with Node's interval and a Postgres regression test, and removed from `SWEEPS_NOT_RUN`.

## 82. Production knowledge tools run without relevance filtering and file-index abstracts

**R1 source** QA of `61804377` at `fbf688b2`. The R1 audit rows for `76d00f06` and `d4a58670` claimed the knowledge group landed, but the handoffs `3a8d8bb2` (row 76d00f06, items (2)–(6)), `11a4c485` ("`filterRelevance` keeps every hit") and `a32da77c` ("no `with_relevance` … no abstract summarizer") left two production paths unwired.

- **Relevance filtering.** `search_knowledge` in Node calls `filterRelevance` (`src/tools/knowledge/relevance.ts`, `src/tools/knowledge/index.ts:174`): with two or more hits it asks the decision model (`decide`, site `knowledge.relevance`, one `noul` question per passage of `(abstract || content).slice(0, 1500)`) and drops a hit only on a `noul` answer below 0.2. `rust/crates/octipus-api/src/turn_tools.rs` (`knowledge`) builds the group without `Knowledge::with_relevance`, so every hit is kept even when a decision model is bound. The filter logic itself is ported and unit-tested (`octipus-tools/src/knowledge.rs`, `relevance_drops_only_confident_noul_answers_below_the_threshold`); what is missing is a native `decide` (`src/models/decision.ts`). `install_host.rs` likewise answers `decision_model_bound` with `false` and `decide_page_state` with `None`.
- **File-index abstracts.** Node's `EmbeddingService.generateAbstracts` (`src/core/rag/embeddings.ts:1309`) summarises each indexed chunk of 200 characters or more with the model bound to topic `background` (skipped when unbound or a CLI model). In Rust, `turn_tools.rs` builds the `FileIndexer` with `summarize: None`, and `note_embed.rs` (`file_indexer`, `index_source`) passes a summarizer that always fails. Long chunks written by `index_file`/`index_directory` and by note/document indexing therefore keep no L0 abstract, so search hits show content prefixes instead of abstracts. `octipus_rag::generate_abstracts` is ported and tested; only the background-topic completion is missing.

Fix in Rust: a native decision call over the `decision` topic model wired into `Knowledge::with_relevance` (and the two `install_host.rs` hooks), and a background-topic completion passed as `summarize` in `turn_tools.rs` and `note_embed.rs`. Pin both with a controlled fake model: a two-hit search that drops the confident-irrelevant hit, and an indexed long chunk that receives the model's abstract while a short chunk keeps its own first 150 characters. Known issue #69 (notes long-chunk abstracts) shares the summarizer and closes with it.

## 83. The credential-boundary check refuses text that only mentions a vault or secret placeholder

**Symptom.** On 17 Dec 2026 at 20:20 UTC pipeline `1b1a42d5` paused with "Policy enforcement requires repair: Vault interpolation is disabled in general tool arguments and persisted content". R1 (`61804377`) had finished its work and gate; its final stage report merely described tests that use the vault and secret placeholder syntax. A few minutes later the same check refused a coordinator `update_pipeline_items` call because the new item detail warned the agent, in prose, not to write that syntax. No credential was involved in either case.

**Root cause.** `assertNoCredentialTemplates` in `src/security/credential-boundary.ts` walks every string of a tool call or persisted value and refuses on any regex match of the placeholder prefixes, whether or not the text would ever be interpolated or passed to a tool. The refusal does not say which field matched.

**Rust requirement.** Refuse placeholder syntax only where the text would be interpolated or handed to a tool as an argument. Stage reports, plan item details, acceptance criteria and notes may quote the syntax. A refusal names the field that matched.

**Regression test.** A stage report that quotes the placeholder syntax in a code span is stored and the run continues. A plan item update whose detail quotes it succeeds. A shell tool argument containing it is still refused, and the refusal names the argument.

## 84. A QA escalation offers no rework option, and "Abort" only pauses the run

**Symptom.** On 18 Dec 2026 R1 (`61804377`) exhausted its QA retries with all gates green and two small, already-diagnosed gateway gaps. The escalation offered only "Continue Anyway" (merge a failing item) or "Abort Pipeline". At 01:37 UTC it was answered with Abort, but the run went to `paused` with the item still pending and its lane blocked at QA, not `failed`. The coordinator had to move the two gaps to new items, narrow R1's acceptance and resume the lane so QA could run again.

**Root cause.** `escalateQaFailure` in `src/core/agent/pipeline-manager.ts` (around line 4750) offers two outcomes only, and the Abort path pauses the lane instead of ending the run.

**Rust requirement.** The escalation offers a third choice, "rework with these findings", which sends the QA findings back to Implementation with one extra retry. "Abort" fails the run as its label says, or the label is changed to describe what it does.

**Regression test.** An item whose QA fails on the last retry: choosing rework starts Implementation with the QA findings and one more QA attempt is allowed. Choosing Abort leaves the run `failed`.

## 85. Model health reports the bootstrap provider that Node's stale cache hides

**Status** Accepted deliberate conformance deviation (Node bug, not reproduced; b5fb2e55 W1, 18 Dec 2026). The known-issues gate has nothing to change in Rust.

**Source** `04-models`, `$.http[1]` (`GET /api/models/health`).

Node starts `HealthChecker.startPeriodicChecks` in `gateway.start`, before `bootstrapDefaultModel` writes the `BOOTSTRAP_PROVIDER` row. The first periodic check caches `health:all` with no providers for its 30 second TTL, so the recorded response lists `providers: []` although the `custom-openai fake-model` row exists and answers. Rust writes the bootstrap model in `boot_workers::bootstrap_default_model` and reports the live provider list, so its response contains the `custom-openai` provider with `fake-model` healthy. Everything else in the response is identical.

## 86. Writing a secret setting audits one vault read, Node audits two

**Update (KI-C `ad09077b`, 20 Dec 2026).** The KI-C code review asked for the Node count. Since `1c4a47da` Rust runs the reload twice per secret `set` and audits two reads, so this deviation no longer appears in the recordings. Test: `pipeline_pg::settings_secret_lifecycle_counts_access_and_keeps_empty_update_ciphertext`.

**Status** Fixed in Rust by `1c4a47da` (KI-C, 20 Dec 2026), no longer a deviation. Confirmed on the final tree `1f091ebd` by the Rust compare in run `20261221T022632Z-627177-20450` (item bba0f02f): `32-settings-native` through `40-gateway-native` differ only in the capabilities digest (#88), with no extra `credential_accessed` row. From 18 to 20 Dec 2026 this was an accepted deviation (b5fb2e55 W1). The paragraph below describes that earlier state.

**Source** `32-settings-native` and every later recording, through the cumulative `audit_log` snapshot.

Before `1c4a47da`: after `PUT /api/settings` stores `litellm.apiKey` in the vault, Node's hot-reload handler runs twice in the same process: once called directly by the settings service and once more from its own subscriber to the `settings:changed` notification it just published. Each run reads `litellm_api_key` from the vault, so Node writes two `credential_accessed` audit rows for one change. Rust (`routes/settings.rs`, `Ctx::set`) reads the secret once and writes one row. The baseline therefore holds one more `credential_accessed` row than the Rust recording, and the shifted audit labels make the later recordings differ.

## 87. A scheduled backup without `pg_dump` reports a different error text

**Status** Accepted deliberate conformance deviation (b5fb2e55 W1, 18 Dec 2026). The known-issues gate has nothing to change in Rust.

**Source** `51-admin-recording`, `GET /api/backups`, `lastRun.error`.

Neither recording host has the PostgreSQL client tools, so the scheduled backup fails on both backends. Node reports `pg_dump failed: pg_dump could not start (ENOENT)`, the launch error of `src/utils/proc.ts` wrapped in the exit-code message, as if `pg_dump` had run and failed. Rust (`octipus-cli/src/backup.rs`, `dump_database`) reports `pg_dump could not run (No such file or directory (os error 2)); install the PostgreSQL client tools`, which names the missing tool and the remedy. The rest of the response is identical.

## 88. The MCP capability path deviation now reaches every recording

**Status** Accepted deliberate conformance deviation, a wider scope of #79 D-R1-3 (b5fb2e55 W1, 18 Dec 2026). The known-issues gate has nothing to change in Rust.

**Source** `00-boot` to `58-health-native`, `$.db.capabilities` (digest `8fd2d9533402e326` in the baseline). `48-models-recording`, `$.http[70].response[20].path`.

Before the cutover Node booted the conformance stack, so its own probe wrote the `capabilities` rows and only recordings 48 to 58 showed the Rust row. Since 6ab the Rust boot writes them, so the `mcp` row carries the native `octipus-mcp` path from `00-boot` on. The snapshot sorts rows by content before numbering their ids, so the different path also moves the row and renumbers the ids of the rows after it. With Node's path substituted into the `mcp` row, the Rust rows equal the baseline rows apart from those id labels, and the digest difference is this path alone.

## 89. The backend no longer runs natively on Windows

**Symptom.** The Node backend ran natively on Windows through `bin/octi.cmd` and `scripts/install.ps1`. The Rust backend does not build for Windows: `cargo check --locked --target x86_64-pc-windows-gnu -p octipus-cli -p octipus -p octipus-mcp` (rust:1.96-bookworm with mingw-w64, 2026-12-18) exits 101 at `crates/octipus-models/src/media.rs:257` (`cannot find unix in os`).

**Cause.** About 40 files in `octipus-tools`, `octipus-api` and `octipus-models` use Unix sockets, Unix signals, `libc` errno and signal constants, and Unix file permissions. These cover the shell sandbox, the egress proxy, the CLI agent workers and spill files. The embedded Postgres bundle (D1) is pinned for `x86_64-unknown-linux-gnu` only.

**Decision (user, 18 Dec 2026).** Windows is supported through WSL2 or Docker only. `scripts/install.ps1` and `scripts/update.ps1` stop with exit 1 and print the WSL2 and Docker instructions. `docs/INSTALLATION.md` and `README.md` describe the same. `bin/octi.cmd` stays for the optional Windows clients, and its backend paths point to the same documentation.

**Deliberate deviation.** This is a platform change against Node, not a defect to reproduce. A native Windows port would be a separate plan item.


## 90. A secret setting's `settings:changed` event carries no value

**Symptom.** Node's generic settings write publishes every change, including secret settings such as the artifact JWT signing key `artifacts.tokenSecret`, as a `settings:changed` PostgreSQL notification with `value` and `oldValue`, and caches the raw value in the shared `kv_store` cache. Any database role that can `LISTEN` or read the cache sees the secret; a failed write can also put it into a logged SQL error. The first-boot bootstrap of the signing key goes through that path.

**Rust behaviour.** For a key the settings registry marks `isSecret`, `rust/crates/octipus-api/src/routes/settings.rs` publishes only `{"key", "updatedBy"}`, deletes the cache entry `settings:<key>` instead of writing it, and redacts the value in a write error. The settings listener in `rust/crates/octipus-api/src/pipeline/settings.rs` reloads its snapshot from the `settings` table when an event has no value. Stored rows are unchanged (same format and upsert), so existing keys keep working. Test: `tests/soak_boot_workers.rs::artifact_signing_key_is_stored_but_never_published_or_cached`.

**Deliberate deviation.** A Node subscriber on the same database would no longer receive secret values; after the cutover there is none.


## 91. The next item does not start after a lane merges while a stale decision is still recorded

**Symptom.** Pipeline `1b1a42d5`, 19 Dec 2026. The known-issues gate (`7b18a5ce`) asked the owner a question and the run paused. The owner answered by editing the plan (`update_pipeline_items`: skip F1–F8 and add KI-C `ad09077b`), and the run was resumed at 10:18 UTC. The gate then passed QA at 10:49:16 UTC and its lane merged into `rust-port` (`4d8a6a07`). After that the run reported `running` with no current item and no new history events for 16 minutes. `get_pipeline_status` still listed the old `pendingDecision` (item `bba0f02f`, the same question), and KI-C stayed queued with "dependency not merged" although its only dependency had merged. A `stop_pipeline` followed by `resume_pipeline` at 11:05 UTC started KI-C immediately.

**Cause (suspected).** Answering a decision through a plan edit plus resume does not clear the recorded `pendingDecision`. The lane scheduler also does not reevaluate queued items after a merge until the next resume.

**Rust requirement.** Settle or withdraw a pending decision when the owner resolves it through a plan edit or a resume (see #9). Reevaluate queued lanes right after every merge, so dependent items start without a manual restart. Regression: a run with a decision answered by a plan edit, whose blocked item then merges, starts the dependent item without a resume and shows no pending decision.


## 92. Fan-out subagents build in separate worktrees with no disk, RAM or concurrency cap

**Symptom.** Pipeline `1b1a42d5`, 19 Dec 2026. KI-C (`ad09077b`) fanned out eight subagents (`kic-w1` to `kic-w1e`, `kic-w2` to `kic-w4`), each in its own git worktree with its own `rust/target`. Each ran the full workspace build and test gate in parallel. Every `rust/target` reached 130–213 GB (63 test binaries of about 1.4 GB each with full debuginfo, plus about 36 GB of incremental data), all `rust/target` directories together about 1.5 TB. The disk filled to 98 % and 74 GB of RAM were in use; the machine stopped responding and needed a hard reset, which paused the run.

**Cause.** Nothing limits how many worktrees build or run the test gate at once, nothing checks free disk or memory before a build, and worktrees are never cleaned of build output after their branch merges. Host-side mitigation (not part of Octipus): `~/.cargo/config.toml` now sets line-tables-only debuginfo, no incremental builds, 12 jobs, and a global rustc slot limit (`~/.local/bin/rustc-slot`, 12 slots).

**Rust requirement.** Cap concurrent heavy commands (builds, test gates) across all lanes and subagents with a configurable limit. Refuse to start a build when free disk or memory is below a threshold, and report it instead of starting. Delete build output from a subagent or lane worktree once its branch has merged. Regression: with the cap at 2, three subagents starting a gate at once run at most two at a time, and a merged worktree has no build directory left.

**Rust behaviour.** `octipus-tools/src/heavy.rs`: a build or test run holds one of `agent.heavyCommandLimit` slots (default 2) while it runs, and none starts below the set free disk space and memory. That covers the shell tool, verification checks and evidence hooks, and Claude Code and Codex through their pre-tool hook; [CLI-AGENTS.md](../CLI-AGENTS.md) lists what is not covered. A merged worktree is removed with its build output, as before; now a test holds it.


## 93. A model with a strict chat template gets several system messages and refuses every turn

**Symptom.** 22 Dec 2026, Qwen3.5 on `llama-server` build 13597 as a `custom-openai` model: every turn ends with HTTP 500, "System message must be at the beginning." The chat template of Qwen3.8-27B has the same rule.

**Cause.** Node and the port send the static prompt as two system messages (install tier first, for prompt caching), and a compaction adds more. A server that applies the model's own template refuses all but one at the front.

**Rust behaviour.** `custom-openai` requests carry one system message at the front, with the texts in their order, except for Claude models, whose cache breakpoints need them apart. `litellm`, Ollama and the hosted providers are unchanged.

## 94. A local model searches for its file tools and loses its thinking on every step

**Symptom.** 22 Dec 2026, a `custom-openai` model at a local address, requests recorded: the prompt tells the model to use the file and shell tools, but the tool list has neither. It must find them through `codemode` or `list_tools` first, and a wrong guess (`filesystem`, `shell__execute`) fails. The `reasoning_content` that llama.cpp returns with a tool call is not in the next request, although Qwen's template expects it.

**Cause.** Both as in Node: with codemode on, every tool a script can call is hidden (`compactCodemodeTools`), and the `custom-openai` client drops the field.

**Rust behaviour.** Models on the user's own hardware (`on_own_hardware`: Ollama, or `custom-openai` at a private address) are shown six file and shell tools, root and child agents alike, so `toolCount` and the tool sizes in `promptComposition` differ from the baseline there. `custom-openai` tool calls carry the thinking the server reported, except for Claude models. Once the request is 70% of the window, all but the newest step's thinking is blanked; that holds for every provider, since the estimate that triggers compaction never counted thinking.

## 95. Without a project, the shell does not start where the file tools write

**Symptom.** 22 Dec 2026: a run without a project writes `calc.py` with `write_file`, then `python3 -c 'import calc'` fails. The model needs extra steps to find its own file.

**Cause.** As in Node: `write_file` puts new files into the session folder (`sessions/<date>-<topic>-<id>/`), and `resolveShellCwd` knows only the project and the workspace root.

**Rust behaviour.** Once the session folder exists, `shell__run` and `shell__run_background` start there, and the result names the folder in `cwd`. A relative `cwd` is looked up in the session folder first, then in the workspace root, as `read_file` does. Runs with a project, pipeline stages (their approved profile names the folders) and SSH environments are unchanged. A command that waited for approval runs in the folder it was approved for, even if the session folder appeared in the meantime.
