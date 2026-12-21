# Observability

Use the Rust backend’s Prometheus endpoints to check health and HTTP request activity. Use the verification ledger to inspect recorded completion checks for a session.

## Prometheus endpoints

| Path | Authentication | Samples |
|---|---|---|
| `GET /api/metrics` | `METRICS_TOKEN` | Build and uptime, process memory, database status and storage status |
| `GET /metrics` | `OCTIPUS_FRONT_METRICS_TOKEN`, falling back to `METRICS_TOKEN` | `http_requests_total` by route kind and status, and `http_request_duration_seconds` by route kind |

Supply the configured token in the Bearer authorization header. A disabled endpoint returns `404`. An enabled endpoint with a missing or invalid token returns `401`. The application endpoint preserves the legacy domain metric family definitions for agents, tools, models and channels. The Rust backend emits no samples for those families.

For example, point the Prometheus scrape job at `octipus:3005`, set its metrics path to `/metrics`, and configure Bearer authentication using the token set for that endpoint. See the [HTTP registry](../rust/crates/octipus-api/src/lib.rs) and the [metrics handlers](../rust/crates/octipus-api/src/native.rs).

## Verification evidence

Completion checks are recorded to an append-only `verification_evidence` ledger
to preserve the checks recorded for a task. A QA verdict may itself be
model-generated; the ledger does not turn that verdict into independent proof. QA-validation verdicts can be recorded in the ledger.

| Column | Meaning |
|---|---|
| `kind` | `qa_verdict` \| `schema_gate` \| `pre_verify` \| `adhoc` |
| `passed` | Did the deliverable pass this check? |
| `confidence` | `high` \| `medium` \| `low` (verdict-style checks) |
| `detail` | Check-specific payload (issues, feedback, retry count) |
| `session_id` / `pipeline_id` / `stage` | Where the check ran |

Read a session's evidence (ownership-scoped — you only see your own sessions;
admins see all):

```
GET /api/verification/:sessionId
→ { sessionId, verified, evidence: [ … ] }
```

`verified` **fails loud**: a session with *no* recorded evidence is **not**
verified (never assume a pass we can't show); it is `true` only when at least
one check ran and none failed. This aggregate describes recorded checks, not
all required acceptance criteria, and does not certify task correctness. Recording is best-effort at the call site — a
ledger write can never break the pipeline.

## Trajectories

The [trajectory recorder](../rust/crates/octipus-agent/src/trajectories/mod.rs) stores run metadata and daily JSONL records under the user’s workspace when trajectory recording is enabled.

**Last updated 2026-12-21.** Checked against the Rust source and local documentation links. Runtime examples were not executed.
