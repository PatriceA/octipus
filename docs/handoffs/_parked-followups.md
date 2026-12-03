# Parked follow-ups (user decision, 3 Dec 2026)

Taken out of pipeline 1b1a42d5 because they do not block an acceptance criterion or a required gate, or because another item already covers them. Revisit after the cutover. Stage handoffs add new ones under `## Parked follow-ups`.

## Duplicates (merged into the kept item)

| Skipped | Kept / covered by |
|---|---|
| 65ba79c9, bbca07c4, ef2b2eea stray-container cleanup kills other lanes | 668e9312 |
| 2f43e6b7 leaked db-test containers, 94105dc7 reap test Node backends + orphans | 3437be9a + Octipus #620 lane teardown + manual cleanup 3 Dec |
| 6ffe16df git_parity letter-only stash hashes | bd085944 |
| 20e07d33 embedding client + notes/knowledge hand-over | fa97dd63 (scope extended) |
| 28cbbf66 37-knowledge equal-score order | df06c7a4 (done) |
| a4fef346, 96f94dda pipeline capacity regressions under load | 67307143 |
| 9dda6e78 Docker deadline parity under gate | eeeec155 |
| 0b02b7f4 notes deferred-reindex ordering | b42ae844 |
| 29d081de detached gate TMPDIR | 35dd4387 |
| 6b0cb570 memory accessed-row divergence | 890a8758 |
| 158008bd artifacts carried-bundle order | 7ce54713 (done) |
| 03c1e73d conformance npm critical vuln | ab4eae06 |
| 1c8493c5 conformance deps in fresh lanes | 3343bdc0 |

## Parked (not blocking)

- 097ccaa5 deterministic concurrent lane worktree add/remove
- e088eef1 gateway-native extra-agent snapshot divergence (3j-3 owns gateway parity)
- 20e94b6f live-document doc.awareness frame instability (4e owns yrs)
- ee940375 browser redirect refusal on ERR_NETWORK_CHANGED
- 2e91a485 Chromium SIGTRAP root cause in browser parity
- b5d08674 MCP test dependency / Biome version audit
- 744a4828 bound aggregate gate concurrency across lanes
- f39df516 bind run_test_container to the active lane repository
- 00893955 gate-run Docker ownership via global CLI options
- e491b9ae conformance temporary-root contract in managed shell runs
- f9be3ce1 cron exactly-once interop under full load (investigation)
- cafb10b7 storage TTL assertions vs peer startup time
- 92c6ac99 partial-Node-upgrade pg_dump failure in gate (investigation)
- 6ff2ef31 websearch Node-peer parity determinism
- 02f7a4ac 07-agents recording snapshot race
- f4c12844 audit_log id-label swaps in Node compare
- 69358502 seedSql stderr / vault seed UPDATE flake
- e55d56a3 re-capture contract/mcp-tools.json
- 958d67e0 remote.link recovery after federation host restart
- a74ffbe4 audit foreach plan approval after timeout/resume (failed item)
