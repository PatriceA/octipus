//! The pipeline walker (`octipus_agent::pipeline_walk`) against the answers
//! saved from Node's `PipelineManager` (`fixtures/node-answers/pipeline-walk.json`):
//! every scenario runs with scripted stage replies and answers on one throwaway
//! Postgres (Docker, labelled `octipus-rust-test=1`, removed on drop). The
//! traces compared are the worker calls, the questions asked, and what each
//! run persisted: pipeline status and summary head, node visits and status,
//! plan-item statuses, edge traversals and every checkpoint's node, step,
//! item and traversal counters.
//!
//! Five answers are Rust's own, on purpose: `qa_decision_bare_approval`,
//! `qa_decision_blank_answer`, `decision_declined`, `decision_declined_resume`
//! and `deferred`. Node paused the run at once; here an unanswered decision or
//! a deferral holds only its own item and the run pauses when no other item
//! can go on (`pipeline_sched`, known issues #3, #7 and #43). The saved
//! `decision_declined_resume` also still records its question after the resumed
//! stage finished without asking; the run drops it now (known issue #91).
//! The two `quota_` answers are Rust's own too: Node asked whether to retry;
//! here the run pauses and is due to resume by itself (`resumeAfter`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use common::{Pg, repo_root};
use octipus_agent::pipeline::Stage;
use octipus_agent::pipeline_evidence::{EvidenceHookResult, EvidenceRun};
use octipus_agent::pipeline_stops::StageCounters;
use octipus_agent::pipeline_walk::{
    Answer, Ask, AutonomyEnvironment, EvidenceRequest, FailureKind, HumanField, PipelineEffects,
    PipelineManager, RunConfig, StageResult, StageRun, StageSpec, StopActor,
};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

const USER: &str = "00000000-0000-4000-8000-0000000000a7";
const SESSION: &str = "00000000-0000-4000-8000-0000000000c7";
const WORKSPACE: &str = "00000000-0000-4000-8000-0000000000e9";
const OTHER_SESSION: &str = "00000000-0000-4000-8000-0000000000c8";

const QA_PASS: &str = "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"Implement: ran the item end to end.\",\n \"whatIDidNotCheck\": [\"performance under load\"], \"confidence\": \"high\"}\n```";

fn qa_fail(issue: &str) -> String {
    format!(
        "```json\n{{\"passed\": false, \"issues\": [\"{issue}\"], \"feedback\": \"Implement: {issue}\",\n \"whatIDidNotCheck\": [], \"confidence\": \"high\"}}\n```"
    )
}

fn qa_fail_n(issues: &[&str]) -> String {
    format!(
        "```json\n{{\"passed\": false, \"issues\": {}, \"feedback\": \"Implement: {}\",\n \"whatIDidNotCheck\": [], \"confidence\": \"high\"}}\n```",
        json!(issues),
        issues.join("; ")
    )
}

/// pipeline-loop.test.ts reply shapes the real gate must route as Node does.
const PROSE_ONLY: &str =
    "Implement: I ran the item end to end and it holds up. Overall I am satisfied.";
const THIN_PASS: &str = "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"Implement: ran it.\", \"confidence\": \"high\"}\n```";

fn templates() -> Value {
    let loop_steps = |implement: Value| {
        json!([
            { "name": "Plan", "topic": "architecture", "producesPlan": true, "promptTemplate": "plan: {{description}}" },
            implement,
            { "name": "QA", "runsCommands": true, "topic": "qa", "loopOverPlan": true, "stageType": "qa_validation",
              "maxRetries": 2, "promptTemplate": "qa: {{description}}" },
        ])
    };
    let mut result = json!({
        "walk-loop": loop_steps(json!({ "name": "Implement", "topic": "coding", "loopOverPlan": true, "promptTemplate": "implement: {{description}}" })),
        "walk-capped": loop_steps(json!({ "name": "Implement", "topic": "coding", "loopOverPlan": true, "maxPlanItems": 1, "promptTemplate": "implement: {{description}}" })),
        "walk-approve": loop_steps(json!({ "name": "Implement", "topic": "coding", "loopOverPlan": true, "requiresApproval": true,
            "autoApproveUnattended": true, "promptTemplate": "implement: {{description}}" })),
        "walk-human": [
            { "name": "Ask", "topic": "coding", "stageType": "human_input", "promptTemplate": "which colour for {{description}}?" },
            { "name": "Do", "topic": "coding", "promptTemplate": "paint: {{previousOutput}}" },
        ],
        "walk-human-choice": [
            { "name": "Ask", "topic": "coding", "stageType": "human_input", "promptTemplate": "ship {{description}}?",
              "humanFields": [{ "key": "go", "label": "Ship it", "options": ["Yes", "No"] }] },
            { "name": "Do", "topic": "coding", "promptTemplate": "ship: {{previousOutput}}" },
        ],
        "walk-human-form": [
            { "name": "Ask", "topic": "coding", "stageType": "human_input", "promptTemplate": "details for {{description}}",
              "humanFields": [
                  { "key": "colour", "label": "Colour", "options": ["red", "blue"] },
                  { "key": "size", "label": "Size" },
                  { "key": "finish", "label": "Finish", "options": [] },
              ] },
            { "name": "Do", "topic": "coding", "promptTemplate": "paint: {{previousOutput}}" },
        ],
        "walk-gated": [
            { "name": "Draft", "topic": "coding", "promptTemplate": "draft {{description}}" },
            { "name": "Publish", "topic": "coding", "requiresApproval": true, "promptTemplate": "publish {{previousOutput}}" },
        ],
        "walk-empty": [
            { "name": "Implement", "topic": "coding", "loopOverPlan": true, "promptTemplate": "implement {{description}}" },
        ],
    });
    for (name, field) in [
        (
            "walk-human-text",
            json!({ "key": "memo", "label": "Notes" }),
        ),
        (
            "walk-human-empty-options",
            json!({ "key": "memo", "label": "Notes", "options": [] }),
        ),
        (
            "walk-human-one-option",
            json!({ "key": "答え", "label": "Größe 🦀", "options": ["größer / 大"] }),
        ),
    ] {
        let mut steps = result["walk-human"].clone();
        steps[0]["humanFields"] = json!([field]);
        result[name] = steps;
    }
    let mut steps = result["walk-human"].clone();
    steps[0]["humanFields"] = json!([]);
    result["walk-human-no-fields"] = steps;
    // Item 3c-5c: a QA stage's `verifyCommand`. Without the shell tool it
    // cannot run, which pauses for the environment; an unresolved template
    // reference is no command at all.
    for (name, command, tools) in [
        ("walk-verify", "cargo test --workspace", json!(["files"])),
        (
            "walk-verify-unresolved",
            "{{param.verifyCommand}}",
            json!(["shell"]),
        ),
    ] {
        let mut steps = result["walk-loop"].clone();
        steps[2]["verifyCommand"] = json!(command);
        steps[2]["toolIds"] = tools;
        // Node refuses `runsCommands` on a stage without the shell tool.
        steps[2]["runsCommands"] = json!(false);
        result[name] = steps;
    }
    let mut steps = result["walk-loop"].clone();
    steps[2]["readOnly"] = json!(true);
    result["walk-readonly"] = steps;
    let mut steps = result["walk-loop"].clone();
    steps[1]["producesArtifacts"] = json!(true);
    result["walk-produce"] = steps;
    result["walk-produce-flat"] = json!([
        { "name": "Implement", "topic": "coding", "producesArtifacts": true, "promptTemplate": "implement {{description}}" },
    ]);
    result["walk-verify-flat"] = json!([
        { "name": "Draft", "topic": "coding", "promptTemplate": "draft {{description}}" },
        { "name": "QA", "topic": "qa", "stageType": "qa_validation", "maxRetries": 2, "toolIds": ["files"],
          "verifyCommand": "npm test -- {{description}}", "promptTemplate": "qa: {{previousOutput}}" },
    ]);
    result
}

fn scenarios() -> Vec<Value> {
    let fail = qa_fail("the tests do not pass");
    let stuck = qa_fail("still broken");
    let yes = json!({ "approved": true, "response": "Approve" });
    let timed_out = json!({ "approved": false, "reason": "Approval timed out" });
    let go_on = json!({ "approved": true, "response": "Continue Anyway" });
    let mut out = vec![
        json!({ "name": "success", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "qa_retry", "template": "walk-loop", "replies": { "QA": [fail, QA_PASS] }, "answers": [] }),
        json!({ "name": "qa_exhausted_abort", "template": "walk-loop", "replies": { "QA": [stuck] }, "answers": [] }),
        json!({ "name": "qa_exhausted_continue", "template": "walk-loop", "replies": { "QA": [stuck] }, "answers": [go_on, go_on] }),
        json!({ "name": "audit_exhausted", "template": "walk-loop", "replies": { "QA": ["Nothing to report yet."] }, "answers": [] }),
        json!({ "name": "contract_retry", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "contractFail": { "QA": [0] }, "answers": [] }),
        json!({ "name": "capped", "template": "walk-capped", "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "plan_rejected", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true,
                "answers": [{ "approved": false, "response": "Stop Pipeline" }] }),
        json!({ "name": "plan_unanswered", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "answers": [timed_out] }),
        json!({ "name": "plan_approved", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true, "answers": [yes] }),
        json!({ "name": "plan_unattended", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": false, "answers": [] }),
        json!({ "name": "human_answered", "template": "walk-human", "replies": {}, "answers": [{ "approved": true, "response": "  blue \n" }] }),
        json!({ "name": "human_wait_resume", "template": "walk-human", "replies": {}, "resumes": 1,
                "answers": [timed_out, { "approved": true, "response": "green" }] }),
        json!({ "name": "step_skip", "template": "walk-gated", "replies": {}, "answers": [{ "approved": true, "response": "Skip" }] }),
        json!({ "name": "step_unanswered", "template": "walk-gated", "replies": {}, "answers": [timed_out] }),
        json!({ "name": "stop_resume", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "stopAt": { "QA": 0 }, "resumes": 1, "answers": [] }),
        json!({ "name": "pause_resume", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "pauseAt": { "Implement": 0 }, "resumes": 1, "answers": [] }),
        json!({ "name": "empty_plan", "template": "walk-empty", "replies": {}, "answers": [] }),
        json!({ "name": "empty_reply", "template": "walk-loop", "replies": { "QA": [" \n\t"] }, "answers": [] }),
        json!({ "name": "contract_exhausted", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "contractFail": { "QA": [0, 1, 2] }, "answers": [] }),
        json!({ "name": "audit_repaired", "template": "walk-loop", "replies": { "QA": ["Unparseable audit", QA_PASS] }, "answers": [] }),
        json!({ "name": "step_wait_resume", "template": "walk-gated", "replies": {}, "answers": [timed_out, yes], "resumes": 1 }),
        json!({ "name": "human_choice", "template": "walk-human-choice", "replies": {}, "answers": [{ "approved": true, "response": "No" }] }),
        json!({ "name": "human_form", "template": "walk-human-form", "replies": {}, "answers": [{ "approved": true, "response": "red\nL\nmatte" }] }),
        json!({ "name": "stop_actor", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "stopAt": { "QA": 0 },
                "stopActor": { "userId": USER, "event": "chat_stop_command" }, "answers": [] }),
        json!({ "name": "human_wait_twice", "template": "walk-human", "replies": {}, "answers": [timed_out, timed_out, { "approved": true, "response": "red" }], "resumes": 2 }),
        json!({ "name": "human_text", "template": "walk-human-text", "replies": {}, "answers": [{ "approved": true, "response": "memo" }] }),
        json!({ "name": "human_empty_options", "template": "walk-human-empty-options", "replies": {}, "answers": [{ "approved": true, "response": "memo" }] }),
        json!({ "name": "human_one_option", "template": "walk-human-one-option", "replies": {}, "answers": [{ "approved": true, "response": "größer / 大" }] }),
        json!({ "name": "human_no_fields", "template": "walk-human-no-fields", "replies": {}, "answers": [{ "approved": true, "response": "blue" }] }),
        json!({ "name": "human_choice_resume", "template": "walk-human-choice", "replies": {}, "answers": [timed_out, { "approved": true, "response": "Yes" }], "resumes": 1 }),
        json!({ "name": "human_choice_rejected", "template": "walk-human-choice", "replies": {}, "answers": [{ "approved": false, "response": "No" }] }),
        json!({ "name": "stop_actor_resume", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "stopAt": { "QA": 0 },
                "stopActor": { "userId": USER, "event": "chat_stop_command" }, "resumes": 1, "answers": [] }),
        json!({ "name": "stop_actor_empty", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "stopAt": { "QA": 0 },
                "stopActor": { "userId": "", "event": "" }, "answers": [] }),
        // A saved approval survives a later pause inside the item loop.
        json!({ "name": "plan_signed_off_resume", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true,
                "answers": [yes], "pauseAt": { "Implement": 0 }, "resumes": 1 }),
        // Rejecting again after resume must still leave every item pending.
        json!({ "name": "plan_reject_twice", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true,
                "answers": [{ "approved": false, "response": "Stop Pipeline" }, { "approved": false, "response": "Stop Pipeline" }], "resumes": 1 }),
        // Plan sign-off across a timeout and resume (item #78).
        json!({ "name": "plan_wait_resume", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true,
                "answers": [timed_out, yes], "resumes": 1 }),
        json!({ "name": "plan_wait_twice", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true,
                "answers": [timed_out, timed_out, yes], "resumes": 2 }),
        json!({ "name": "plan_wait_then_reject", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true,
                "answers": [timed_out, { "approved": false, "response": "Stop Pipeline" }], "resumes": 1 }),
        json!({ "name": "plan_reject_resume", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true,
                "answers": [{ "approved": false, "response": "Stop Pipeline" }, yes], "resumes": 1 }),
        json!({ "name": "plan_wait_resume_unanswered", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true,
                "answers": [timed_out, timed_out], "resumes": 1 }),
        // The real gate (item #64): a thin pass and a prose-only report are
        // repaired, not retried; repairs never spend the QA retry budget.
        json!({ "name": "thin_pass_repaired", "template": "walk-loop", "replies": { "QA": [THIN_PASS, QA_PASS] }, "answers": [] }),
        json!({ "name": "prose_never_answers", "template": "walk-loop", "replies": { "QA": [PROSE_ONLY] }, "answers": [] }),
        json!({ "name": "misses_around_failures", "template": "walk-loop",
                "replies": { "QA": [PROSE_ONLY, qa_fail_n(&["first defect"]), PROSE_ONLY, qa_fail_n(&["second defect"]), PROSE_ONLY, QA_PASS] }, "answers": [] }),
        // The attempt ledger: the first attempt (one issue) beats the later ones.
        json!({ "name": "qa_exhausted_best", "template": "walk-loop",
                "replies": { "QA": [qa_fail_n(&["one"]), qa_fail_n(&["one", "two"]), qa_fail_n(&["one", "two", "three"])] }, "answers": [] }),
        // Doubt debt: Implement hands off with LOW confidence (a structured
        // handoff block), so a pass that never names it is re-audited on the
        // audit_gate_failed edge.
        json!({ "name": "doubt_reaudit", "template": "walk-loop",
                "replies": { "Implement": ["done\n```handoff\n{\"completedWork\": \"did it\", \"confidence\": \"low\"}\n```"],
                             "QA": ["```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"looked fine\", \"whatIDidNotCheck\": [\"x\"], \"confidence\": \"high\"}\n```", QA_PASS] }, "answers": [] }),
    ];
    out.extend(grant_scenarios());
    out.extend(stop_scenarios());
    out.extend(check_scenarios());
    out
}

/// Item C1bc-rest: who signs a gate off without asking (an execution
/// environment with pipeline autonomy, the run's profile with
/// `autoApproveGates` from the walk's start) and the supervising companion
/// goal's explicit budget (stage reservations, the node-boundary pause).
fn grant_scenarios() -> Vec<Value> {
    let yes = json!({ "approved": true, "response": "Approve" });
    let timed_out = json!({ "approved": false, "reason": "Approval timed out" });
    let env = |autonomy: bool| {
        json!([{ "id": "env-auto", "revision": 3, "name": "Workstation", "userId": USER, "backend": "host",
                 "hostIdentity": true, "authority": "account", "pipelineAutonomy": autonomy,
                 "background": "automatic", "roots": ["/"] }])
    };
    let context = json!({ "executionEnvironmentId": "env-auto" });
    let profile = |by: &str| json!({ "Draft": [0, format!("UPDATE pipelines SET metadata = metadata || '{{\"permissionProfile\": {{\"approvedBy\": \"{by}\", \"profile\": {{\"autoApproveGates\": true}}}}}}'::jsonb WHERE id = $PIPELINE")] });
    let supervised = |budget: u64| {
        format!(
            "INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{WORKSPACE}', '{USER}', 'personal', 'W', 'w', '/w') ON CONFLICT DO NOTHING;
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{OTHER_SESSION}', '{USER}', '{WORKSPACE}', 'api', 'walk-2') ON CONFLICT DO NOTHING;
             UPDATE sessions SET workspace_id = '{WORKSPACE}' WHERE id = '{SESSION}';
             WITH g AS (INSERT INTO companion_goals (user_id, workspace_id, request_key, title, request, outcome, acceptance_criteria, state, token_budget)
                        VALUES ('{USER}', '{WORKSPACE}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active', {budget}) RETURNING id)
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership) SELECT id, '{SESSION}', 'work', 'owner' FROM g;"
        )
    };
    let unsupervised = format!(
        "DELETE FROM companion_actions; DELETE FROM companion_goals; DELETE FROM companion_stage_reservations;
         UPDATE sessions SET workspace_id = NULL WHERE id = '{SESSION}';"
    );
    let taken = |cap: u64| {
        json!({ "Plan": [0, format!("INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, status, token_cap)
            SELECT goal_id, gen_random_uuid(), '{OTHER_SESSION}', 'start_session', 'other', 'running', {cap} FROM companion_session_links LIMIT 1")] })
    };
    vec![
        json!({ "name": "env_plan_attended", "template": "walk-approve", "replies": { "QA": [QA_PASS] }, "attended": true,
                "environments": env(true), "sessionContext": context, "answers": [] }),
        json!({ "name": "env_step_attended", "template": "walk-gated", "replies": {}, "attended": true,
                "environments": env(true), "sessionContext": context, "answers": [] }),
        json!({ "name": "env_without_autonomy_asks", "template": "walk-gated", "replies": {}, "attended": true,
                "environments": env(false), "sessionContext": context, "answers": [yes] }),
        json!({ "name": "profile_gates_resume", "template": "walk-gated", "replies": {}, "attended": true,
                "sqlAt": profile(USER), "answers": [timed_out], "resumes": 1 }),
        json!({ "name": "profile_foreign_resume", "template": "walk-gated", "replies": {}, "attended": true,
                "sqlAt": profile("00000000-0000-4000-8000-0000000000ff"), "answers": [timed_out, yes], "resumes": 1 }),
        json!({ "name": "companion_budget_runs", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "answers": [],
                "workspaceId": WORKSPACE, "setupSql": supervised(1_000_000), "teardownSql": unsupervised }),
        json!({ "name": "companion_budget_exhausted", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "answers": [],
                "workspaceId": WORKSPACE, "setupSql": supervised(500), "teardownSql": unsupervised }),
        json!({ "name": "companion_budget_reserved", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "answers": [],
                "workspaceId": WORKSPACE, "setupSql": supervised(1_200), "teardownSql": unsupervised, "sqlAt": taken(500) }),
    ]
}

/// Item 3c-5c: the checks before a stage runs: `verifyCommand` and
/// coordinator-owned acceptance criteria. Kept last: the coordinator
/// scenarios switch the shared session to plan mode, which stops Node's
/// work-plan projection (`syncWorkPlan`, not ported) from overwriting the
/// visible plan they write.
/// What Node's `runStageEvidence` reports for the peer's invalid hook name
/// (zod's message, verbatim).
const HOOKS_INVALID: &str = "The agent.evidenceHooks setting is invalid: [\n  {\n    \"origin\": \"string\",\n    \"code\": \"invalid_format\",\n    \"format\": \"regex\",\n    \"pattern\": \"/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,39}$/\",\n    \"path\": [\n      0,\n      \"name\"\n    ],\n    \"message\": \"Use a short name such as \\\"test\\\" or \\\"build\\\"\"\n  }\n]";

const QUOTA: &str = "You've hit your usage limit. Try again at 2099-01-01T00:00:00Z.";

fn check_scenarios() -> Vec<Value> {
    let plan = |step: &str| {
        json!({
            "Plan": [0, format!(
                "UPDATE sessions SET context = COALESCE(context, '{{}}'::jsonb) || '{{\"planMode\": true}}'::jsonb,
                   metadata = COALESCE(metadata, '{{}}'::jsonb) || jsonb_build_object('workPlan', jsonb_build_object('revision', 7, 'previous', '[]'::jsonb,
                     'current', jsonb_build_object('id', 'wp-1', 'revision', 7, 'kind', 'execution', 'title', 'Visible', 'goal', 'Ship',
                       'steps', '[{{\"id\": \"{step}\", \"title\": \"step\", \"status\": \"done\", \"evidence\": \"\"}}]'::jsonb,
                       'updatedAt', '2026-12-04T00:00:00.000Z', 'feedback', '[]'::jsonb, 'history', '[]'::jsonb)))
                 WHERE id = '{SESSION}'"
            )],
            "Implement": [0, "UPDATE plan_items SET acceptance = '[\"visible plan step g01 is done\"]'::jsonb WHERE pipeline_id = $PIPELINE AND ordinal = 1"],
        })
    };
    vec![
        json!({ "name": "verify_no_shell", "template": "walk-verify", "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "verify_no_shell_resume", "template": "walk-verify", "replies": { "QA": [QA_PASS] }, "answers": [], "resumes": 1 }),
        json!({ "name": "verify_unresolved", "template": "walk-verify-unresolved", "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "verify_flat", "template": "walk-verify-flat", "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "coordinator_unmet", "template": "walk-loop", "sqlAt": plan("g02"), "replies": { "QA": [QA_PASS] },
                "answers": [], "resumes": 1 }),
        // Worker failures that pause instead of failing the item.
        json!({ "name": "role_unknown", "template": "walk-loop", "failKind": { "Implement": "role" },
                "fail": { "Implement": { "0": "Role 'ghost' is not registered. It may have been removed, or the plugin package that contributed it disabled or uninstalled; nothing was run as another role in its place." } },
                "replies": { "QA": [QA_PASS] }, "answers": [], "resumes": 1 }),
        json!({ "name": "worker_interrupted", "template": "walk-loop", "failKind": { "Implement": "interrupted" },
                "fail": { "Implement": { "0": "Worker interrupted (shutdown); actor: system. Resume from the saved checkpoint." } },
                "replies": { "QA": [QA_PASS] }, "answers": [], "resumes": 1 }),
        json!({ "name": "quota_paused_resume", "template": "walk-loop", "failKind": { "Implement": "quota" }, "fail": { "Implement": { "0": QUOTA } },
                "replies": { "QA": [QA_PASS] }, "answers": [], "resumes": 1 }),
        json!({ "name": "quota_unattended", "template": "walk-loop", "failKind": { "Implement": "quota" }, "fail": { "Implement": { "0": QUOTA } },
                "attended": false, "replies": { "QA": [QA_PASS] }, "answers": [] }),
        // A read-only QA stage that wrote a file: its verdict is kept for
        // the coordinator, the item is not failed, resume audits again.
        json!({ "name": "readonly_write_resume", "template": "walk-readonly", "writeAt": { "QA": [0] },
                "replies": { "QA": [QA_PASS] }, "answers": [], "resumes": 1 }),
        // Evidence hooks: run on the last item before its auditor, sent
        // back for repair while they fail, stopped after two repairs, and
        // again at the end of the run; an invalid setting pauses there and
        // a resume runs only that check again.
        json!({ "name": "hooks_pass", "template": "walk-produce", "writeAt": { "Implement": [0, 1, 2, 3, 4, 5] },
                "evidenceHooks": [{ "name": "unit", "command": "true", "root": "$PROJECT" }],
                "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "hooks_repair", "template": "walk-produce", "writeAt": { "Implement": [0, 1, 2, 3, 4, 5] },
                "evidenceHooks": [{ "name": "unit", "command": "test -e $PROJECT/probe-2.txt", "root": "$PROJECT" }],
                "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "hooks_exhausted", "template": "walk-produce", "writeAt": { "Implement": [0, 1, 2, 3, 4, 5] },
                "evidenceHooks": [{ "name": "unit", "command": "false", "root": "$PROJECT" }],
                "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "hooks_final_fail", "template": "walk-produce-flat", "writeAt": { "Implement": [0] },
                "evidenceHooks": [{ "name": "unit", "command": "false", "root": "$PROJECT" }],
                "replies": {}, "answers": [] }),
        json!({ "name": "hooks_no_producer", "template": "walk-loop",
                "evidenceHooks": [{ "name": "unit", "command": "true", "root": "$PROJECT" }],
                "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "hooks_invalid_final_resume", "template": "walk-produce-flat", "writeAt": { "Implement": [0, 1] },
                "evidenceHooks": [{ "name": "bad name!", "command": "true", "root": "$PROJECT" }],
                "hooksInvalid": HOOKS_INVALID, "replies": {}, "answers": [], "resumes": 1 }),
        json!({ "name": "coordinator_met", "template": "walk-loop", "sqlAt": plan("g01"), "replies": { "QA": [QA_PASS] }, "answers": [] }),
    ]
}

/// A reply carrying a `handoff` fence with these fields.
fn handoff(fields: &Value) -> String {
    let mut h = json!({ "completedWork": "see report" });
    for (k, v) in fields.as_object().unwrap() {
        h[k] = v.clone();
    }
    format!("report\n```handoff\n{h}\n```")
}

const DECISION_ITEM: &str = "UPDATE plan_items SET title = 'user decision: colour' WHERE pipeline_id = $PIPELINE AND ordinal = 1";

fn budget(pool: u64) -> Value {
    json!({ "Plan": [0, format!("UPDATE pipelines SET metadata = metadata || '{{\"tokenBudget\": {pool}}}'::jsonb WHERE id = $PIPELINE")] })
}

/// Item 3c-5c: the walker's stop paths after a stage reply, queued plan
/// edits and the token-pool warning and acknowledgement.
fn stop_scenarios() -> Vec<Value> {
    let ok = "Implement ok";
    let timed_out = json!({ "approved": false, "reason": "Approval timed out" });
    let env = handoff(&json!({ "environmentBlocked": "cargo test: docker: command not found" }));
    let decide = handoff(
        &json!({ "blockedOnDecision": { "itemId": "{{item1}}", "question": "Which colour?" } }),
    );
    let edit = |skip_ordinal: u8| {
        format!(
            "UPDATE pipelines SET metadata = metadata || jsonb_build_object('pendingItemEdits', jsonb_build_array(jsonb_build_object(
               'skip', jsonb_build_array((SELECT id::text FROM plan_items WHERE pipeline_id = $PIPELINE AND ordinal = {skip_ordinal})),
               'add', '[{{\"title\": \"item three\", \"acceptance\": [\"it works\"]}}]'::jsonb, 'evidence', 'user edit')))
             WHERE id = $PIPELINE"
        )
    };
    vec![
        // QA: ambiguous reports must obey stop precedence; an approval
        // without an answer must not settle a free-text decision.
        json!({ "name": "qa_uncertain_precedes_policy_and_deferral", "template": "walk-loop",
                "uncertain": { "Implement": [0] }, "answers": [],
                "replies": { "Implement": [handoff(&json!({ "blockedOnPolicy": "binding requires repair", "deferredUntil": "2099-01-01T00:00:00Z" }))] } }),
        json!({ "name": "qa_policy_precedes_deferral", "template": "walk-loop", "answers": [],
                "replies": { "Implement": [handoff(&json!({ "blockedOnPolicy": "binding requires repair", "deferredUntil": "2099-01-01T00:00:00Z" }))] } }),
        json!({ "name": "qa_decision_bare_approval", "template": "walk-loop", "sqlAt": { "Implement": [0, DECISION_ITEM] },
                "replies": { "Implement": [decide.clone(), ok], "QA": [QA_PASS] },
                "answers": [{ "approved": true, "response": " approve " }] }),
        json!({ "name": "qa_decision_blank_answer", "template": "walk-loop", "sqlAt": { "Implement": [0, DECISION_ITEM] },
                "replies": { "Implement": [decide.clone(), ok], "QA": [QA_PASS] },
                "answers": [{ "approved": true, "response": " \t\n" }] }),
        json!({ "name": "qa_invalid_deferral", "template": "walk-loop", "answers": [],
                "replies": { "Implement": [handoff(&json!({ "deferredUntil": "not-a-date" })), ok], "QA": [QA_PASS] } }),
        json!({ "name": "deferred", "template": "walk-loop", "answers": [],
                "replies": { "Implement": [handoff(&json!({ "deferredUntil": "2099-01-01T00:00:00Z", "deferredReason": "not before the freeze" }))] } }),
        json!({ "name": "deferred_past", "template": "walk-loop", "answers": [],
                "replies": { "Implement": [handoff(&json!({ "deferredUntil": "2001-01-01T00:00:00Z" })), ok], "QA": [QA_PASS] } }),
        json!({ "name": "decision_answered", "template": "walk-loop", "sqlAt": { "Implement": [0, DECISION_ITEM] },
                "replies": { "Implement": [decide.clone(), ok], "QA": [QA_PASS] }, "answers": [{ "approved": true, "response": "blue" }] }),
        json!({ "name": "decision_declined", "template": "walk-loop", "sqlAt": { "Implement": [0, DECISION_ITEM] },
                "replies": { "Implement": [decide.clone(), ok], "QA": [QA_PASS] }, "answers": [timed_out.clone()] }),
        json!({ "name": "decision_settled", "template": "walk-loop", "answers": [],
                "replies": { "Implement": [handoff(&json!({ "blockedOnDecision": { "itemId": "00000000", "question": "Which colour?" } }))] } }),
        json!({ "name": "env_blocked", "template": "walk-loop", "replies": { "Implement": [env.clone()] }, "answers": [] }),
        json!({ "name": "env_corrected", "template": "walk-loop", "replies": { "Implement": [env.clone(), ok], "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "env_qa_verdict", "template": "walk-loop", "answers": [],
                "replies": { "QA": [qa_fail("ENVIRONMENT BLOCKED: docker: command not found")] } }),
        json!({ "name": "worker_env_failure", "template": "walk-loop", "fail": { "Implement": { "0": "docker: command not found" } },
                "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "tool_unavailable", "template": "walk-loop", "fail": { "Implement": { "0": "Tool is not available to this agent: get_work_plan" } },
                "replies": {}, "answers": [] }),
        json!({ "name": "stopped_retry", "template": "walk-loop", "answers": [],
                "replies": { "Implement": [handoff(&json!({ "stopped": true })), ok], "QA": [QA_PASS] } }),
        json!({ "name": "policy_repair", "template": "walk-loop", "answers": [],
                "replies": { "Implement": [handoff(&json!({ "blockedOnPolicy": "docker run was refused by the sandbox policy" }))] } }),
        json!({ "name": "uncertain_actions", "template": "walk-loop", "uncertain": { "Implement": [0] }, "replies": {}, "answers": [] }),
        json!({ "name": "edit_skip_add", "template": "walk-loop", "sqlAt": { "Implement": [0, edit(1)] },
                "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "edit_skip_current", "template": "walk-loop", "sqlAt": { "Implement": [0, edit(0)] },
                "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "budget_warning", "template": "walk-loop", "sqlAt": budget(1000), "tokens": { "Implement": 450 },
                "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "budget_acknowledged", "template": "walk-loop", "sqlAt": budget(1000), "tokens": { "Implement": 600 },
                "replies": { "QA": [QA_PASS] }, "answers": [{ "approved": true, "response": "Approve" }] }),
        json!({ "name": "budget_paused", "template": "walk-loop", "sqlAt": budget(1000), "tokens": { "Implement": 600 },
                "replies": { "QA": [QA_PASS] }, "answers": [{ "approved": true, "response": "Pause" }] }),
        json!({ "name": "budget_unattended", "template": "walk-loop", "sqlAt": budget(1000), "tokens": { "Implement": 600 },
                "attended": false, "replies": { "QA": [QA_PASS] }, "answers": [] }),
        json!({ "name": "budget_exhausted_boundary", "template": "walk-loop", "sqlAt": budget(1000), "tokens": { "Implement": 1000 },
                "replies": { "QA": [QA_PASS] }, "answers": [] }),
        // Resuming each pause: the saved attempt runs again (afresh after an
        // environment block or an approved policy repair, with its recheck).
        json!({ "name": "decision_declined_resume", "template": "walk-loop", "sqlAt": { "Implement": [0, DECISION_ITEM] },
                "replies": { "Implement": [decide, ok], "QA": [QA_PASS] }, "answers": [timed_out], "resumes": 1 }),
        json!({ "name": "decision_settled_resume", "template": "walk-loop", "answers": [], "resumes": 1,
                "replies": { "Implement": [handoff(&json!({ "blockedOnDecision": { "itemId": "00000000", "question": "Which colour?" } }))] } }),
        json!({ "name": "env_blocked_resume", "template": "walk-loop", "replies": { "Implement": [env.clone()] }, "answers": [], "resumes": 1 }),
        json!({ "name": "env_recheck_idle", "template": "walk-loop", "replies": { "Implement": [env.clone()] }, "answers": [], "resumes": 1,
                "noCommands": { "Implement": [2, 3] } }),
        json!({ "name": "env_recheck_passes", "template": "walk-loop", "replies": { "Implement": [env.clone(), env.clone(), ok], "QA": [QA_PASS] },
                "answers": [], "resumes": 1 }),
        json!({ "name": "tool_unavailable_resume", "template": "walk-loop", "fail": { "Implement": { "0": "Tool is not available to this agent: get_work_plan" } },
                "replies": { "QA": [QA_PASS] }, "answers": [], "resumes": 1 }),
        json!({ "name": "policy_repair_resume", "template": "walk-loop", "answers": [], "resumes": 1,
                "replies": { "Implement": [handoff(&json!({ "blockedOnPolicy": "docker run was refused by the sandbox policy" })), ok], "QA": [QA_PASS] } }),
        json!({ "name": "policy_recheck", "template": "walk-loop", "answers": [], "resumes": 1,
                "sqlAt": { "Implement": [0, format!("UPDATE pipelines SET metadata = metadata || '{{\"permissionProfile\": {{\"approvedBy\": \"{USER}\", \"profile\": {{\"executionScope\": \"run\"}}}}}}'::jsonb WHERE id = $PIPELINE")] },
                "replies": { "Implement": [handoff(&json!({ "blockedOnPolicy": "docker run was refused by the sandbox policy" })), ok], "QA": [QA_PASS] } }),
        json!({ "name": "uncertain_resume", "template": "walk-loop", "uncertain": { "Implement": [0] }, "replies": { "QA": [QA_PASS] },
                "answers": [], "resumes": 1 }),
        json!({ "name": "budget_paused_resume", "template": "walk-loop", "sqlAt": budget(1000), "tokens": { "Implement": 600 },
                "replies": { "QA": [QA_PASS] }, "answers": [{ "approved": true, "response": "Pause" }, { "approved": true, "response": "Approve" }], "resumes": 1 }),
        json!({ "name": "budget_exhausted_resume", "template": "walk-loop", "sqlAt": budget(1000), "tokens": { "Implement": 1000 },
                "replies": { "QA": [QA_PASS] }, "answers": [], "resumes": 1 }),
    ]
}

#[test]
fn human_field_wire_shape_preserves_absent_and_empty_options() {
    for field in [
        json!({ "key": "memo", "label": "Notes" }),
        json!({ "key": "memo", "label": "Notes", "options": [] }),
        json!({ "key": "答え", "label": "Größe 🦀", "options": ["größer / 大"] }),
    ] {
        let decoded: HumanField = serde_json::from_value(field.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), field);
    }
}

#[test]
fn human_field_rejects_invalid_wire_types_and_missing_required_fields() {
    for field in [
        json!({ "label": "Notes" }),
        json!({ "key": "memo" }),
        json!({ "key": null, "label": "Notes" }),
        json!({ "key": "memo", "label": 42 }),
        json!({ "key": "memo", "label": "Notes", "options": "Yes" }),
        json!({ "key": "memo", "label": "Notes", "options": [false] }),
    ] {
        assert!(
            serde_json::from_value::<HumanField>(field.clone()).is_err(),
            "{field}"
        );
    }
}

fn spec(step: &Value) -> StageSpec {
    let s = |k: &str| step.get(k).and_then(Value::as_str).map(str::to_owned);
    let b = |k: &str| step.get(k).and_then(Value::as_bool).unwrap_or(false);
    let n = |k: &str| step.get(k).and_then(Value::as_u64);
    let produces_artifacts = b("producesArtifacts");
    StageSpec {
        stage: Stage {
            name: s("name").unwrap(),
            stage_type: s("stageType"),
            max_retries: n("maxRetries").map(|v| u32::try_from(v).unwrap()),
            retry_target_stage: step.get("retryTargetStage").and_then(Value::as_i64),
            loop_over_plan: b("loopOverPlan"),
        },
        role: s("role").unwrap_or_else(|| "general".into()),
        prompt_template: s("promptTemplate").unwrap_or_default(),
        requires_approval: b("requiresApproval"),
        auto_approve_unattended: b("autoApproveUnattended"),
        produces_plan: b("producesPlan"),
        max_plan_items: n("maxPlanItems").map(|v| u32::try_from(v).unwrap()),
        human_fields: serde_json::from_value(
            step.get("humanFields")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )
        .unwrap(),
        produces_artifacts,
        verify_command: s("verifyCommand"),
        read_only: b("readOnly"),
        tool_ids: step
            .get("toolIds")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        ..StageSpec::default()
    }
}

#[derive(Default)]
struct Script {
    scenario: Value,
    replies: HashMap<String, Vec<String>>,
    calls: Vec<Value>,
    asks: Vec<String>,
    /// Each human question as the approval channel and a form would see it.
    questions: Vec<Value>,
    answers: VecDeque<Value>,
    per_stage: HashMap<String, u64>,
    /// Files the peer's worker would have written into the project.
    written: std::collections::HashSet<String>,
}

struct Fx {
    pool: PgPool,
    script: Mutex<Script>,
    manager: OnceLock<Weak<PipelineManager<Fx>>>,
}

impl Fx {
    fn manager(&self) -> Arc<PipelineManager<Self>> {
        self.manager.get().and_then(Weak::upgrade).unwrap()
    }
}

impl Fx {
    fn scenario_template(&self) -> String {
        self.script.lock().unwrap().scenario["template"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// `{{item1}}` → the id of the plan item at ordinal 1 (the peer does the same).
    async fn fill(&self, pipeline: &str, text: String) -> String {
        if !text.contains("{{item1}}") {
            return text;
        }
        let id: String = sqlx::query_scalar(
            "SELECT id::text FROM plan_items WHERE pipeline_id = $1::uuid AND ordinal = 1",
        )
        .bind(pipeline)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        text.replace("{{item1}}", &id)
    }
}

impl PipelineEffects for Fx {
    /// The scenario's `environments` as Node resolves them for the session
    /// context's `executionEnvironmentId` (`hasPipelineAutonomy`).
    async fn pipeline_autonomy(
        &self,
        user_id: &str,
        _workspace_id: Option<&str>,
        context: &Value,
    ) -> Result<Option<AutonomyEnvironment>, String> {
        let s = self.script.lock().unwrap();
        let Some(requested) = context["executionEnvironmentId"].as_str() else {
            return Ok(None);
        };
        Ok(s.scenario["environments"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| e["id"] == requested && e["userId"] == user_id)
            .filter(|e| {
                e["pipelineAutonomy"] == true
                    && e["authority"] == "account"
                    && e["background"] == "automatic"
            })
            .map(|e| AutonomyEnvironment {
                id: e["id"].as_str().unwrap().into(),
                name: e["name"].as_str().unwrap().into(),
                revision: e["revision"].as_i64().unwrap(),
            }))
    }

    async fn run_stage(&self, run: StageRun) -> StageResult {
        let (stop, pause, broken, sql, tokens, uncertain, failure, idle, wrote) = {
            let mut s = self.script.lock().unwrap();
            let n = *s.per_stage.get(&run.name).unwrap_or(&0);
            s.per_stage.insert(run.name.clone(), n + 1);
            // Read from the prompt text, as the peer reads Node's.
            let item = run
                .input
                .split_once("CURRENT PLAN ITEM (#")
                .and_then(|(_, rest)| rest.split_once("): "))
                .map(|(_, rest)| rest.split('\n').next().unwrap_or_default().to_owned());
            s.calls.push(json!({
                "stage": run.name,
                "item": item,
                "feedback": run.input.starts_with("Previous attempt had issues:"),
                "contract": run.input.contains("Previous attempt failed its stage contract"),
                "repair": run.input.contains("Your audit REPORT below was rejected"),
                "decision": run.input.contains("RECORDED USER DECISION"),
                "correction": run.input.contains("ENVIRONMENT REPORT NEEDS CORRECTION"),
                "recheck": run.input.contains("RECHECK: "),
                "verify": run.input.contains("VERIFY COMMAND"),
                "readOnly": run.input.starts_with("READ-ONLY STAGE: "),
                "hooks": run.input.contains("EVIDENCE HOOKS (run by the pipeline"),
                "hookRepair": run.input.contains("The project's evidence hooks failed against your work"),
                "coordinator": run.input.contains("Coordinator verified these visible-plan checks"),
            }));
            let sc = &s.scenario;
            let at = |k: &str| sc[k][&run.name].as_u64() == Some(n);
            let listed = |k: &str| {
                sc[k][&run.name]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!(n)))
            };
            let broken = listed("contractFail");
            let idle = listed("noCommands");
            let actor = sc["stopActor"].as_object().map(|a| StopActor {
                user_id: a["userId"].as_str().unwrap().into(),
                event: a["event"].as_str().unwrap().into(),
            });
            let sql = sc["sqlAt"][&run.name]
                .as_array()
                .filter(|a| a[0].as_u64() == Some(n))
                .map(|a| a[1].as_str().unwrap().to_owned());
            let wrote = listed("writeAt");
            let failure = sc["fail"][&run.name][n.to_string()]
                .as_str()
                .map(|m| {
                    // The error class the peer throws (`failKind`).
                    let kind = match sc["failKind"][&run.name].as_str() {
                        Some("role") => FailureKind::UnknownRole,
                        Some("quota") => FailureKind::Quota,
                        Some("interrupted") => FailureKind::Interrupted(
                            json!({ "reason": "shutdown", "actor": "system", "at": "2026-12-04T00:00:00.000Z" }),
                        ),
                        _ => FailureKind::Other,
                    };
                    (m.to_owned(), kind)
                });
            (
                at("stopAt").then_some(actor),
                at("pauseAt"),
                broken,
                sql,
                sc["tokens"][&run.name].as_i64().unwrap_or(0),
                listed("uncertain"),
                failure,
                idle,
                wrote,
            )
        };
        if let Some(sql) = sql {
            let sql = sql.replace("$PIPELINE", &format!("'{}'", run.pipeline_id));
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&self.pool)
                .await
                .unwrap();
        }
        if let Some(actor) = stop {
            self.manager()
                .stop(&run.pipeline_id, actor.as_ref())
                .await
                .unwrap();
        }
        if pause {
            self.manager().pause(&run.pipeline_id).await.unwrap();
        }
        if broken {
            return StageResult::ContractFailure {
                message: format!(
                    "Stage \"{}\" did not do what it declared: ran 0 commands (1 tool calls, 0 tool errors) — a stage that verifies by executing cannot have executed nothing. Reporting it complete would claim work that did not happen.",
                    run.name
                ),
                tokens: 0,
            };
        }
        if let Some((message, kind)) = failure {
            return StageResult::Failed {
                message,
                tokens,
                kind,
            };
        }
        let reply = if run.name == "Plan" {
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM plan_items WHERE pipeline_id = $1::uuid")
                    .bind(&run.pipeline_id)
                    .fetch_one(&self.pool)
                    .await
                    .unwrap();
            if count > 0 {
                "retained existing plan".to_owned()
            } else {
                sqlx::query(
                    "INSERT INTO plan_items (pipeline_id, ordinal, title) VALUES ($1::uuid, 0, 'item one'), ($1::uuid, 1, 'item two')",
                )
                .bind(&run.pipeline_id)
                .execute(&self.pool)
                .await
                .unwrap();
                "planned 2 items".to_owned()
            }
        } else {
            let scripted = {
                let mut s = self.script.lock().unwrap();
                match s.replies.get_mut(&run.name) {
                    Some(r) if r.len() > 1 => r.remove(0),
                    Some(r) if !r.is_empty() => r[0].clone(),
                    _ => format!("{} ok", run.name),
                }
            };
            self.fill(&run.pipeline_id, scripted).await
        };
        let read_only = templates()[self.scenario_template()]
            .as_array()
            .unwrap()
            .iter()
            .any(|st| st["name"] == run.name.as_str() && st["readOnly"] == true);
        if wrote && !read_only {
            // The peer writes `probe-<n>.txt` into the project the hooks check.
            let n = self.script.lock().unwrap().per_stage[&run.name] - 1;
            self.script
                .lock()
                .unwrap()
                .written
                .insert(format!("probe-{n}.txt"));
        }
        if wrote && read_only {
            // What Node's workspace snapshot reports for the peer's write.
            return StageResult::Failed {
                message: "changed 1 file(s) in a read-only stage — it was asked to inspect and report, and a validator that edits what it is validating has invalidated its own verdict".into(),
                tokens,
                kind: FailureKind::ReadOnly { report: reply },
            };
        }
        StageResult::Reply {
            output: reply.clone(),
            raw: reply,
            tokens,
            counters: StageCounters {
                uncertain_action_ids: if uncertain {
                    vec!["act-1".into()]
                } else {
                    Vec::new()
                },
                commands_run: u32::from(!idle),
                ..StageCounters::default()
            },
        }
    }

    async fn evidence_hooks_configured(&self) -> bool {
        self.script.lock().unwrap().scenario["evidenceHooks"]
            .as_array()
            .is_some_and(|h| !h.is_empty())
    }

    /// What Node's `runEvidenceHooks` reports for the peer's hooks: `true`
    /// passes, `false` exits 1, `test -e $PROJECT/<file>` passes once the
    /// worker wrote that file.
    async fn run_evidence_hooks(&self, _req: EvidenceRequest) -> EvidenceRun {
        let s = self.script.lock().unwrap();
        if let Some(invalid) = s.scenario["hooksInvalid"].as_str() {
            return EvidenceRun {
                blocked: Some(invalid.to_owned()),
                ..EvidenceRun::default()
            };
        }
        let results = s.scenario["evidenceHooks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let command = h["command"].as_str().unwrap().to_owned();
                let passed = match command.strip_prefix("test -e $PROJECT/") {
                    Some(file) => s.written.contains(file),
                    None => command == "true",
                };
                EvidenceHookResult {
                    name: h["name"].as_str().unwrap().into(),
                    command,
                    root: Some("$PROJECT".into()),
                    passed,
                    exit_code: Some(i64::from(!passed)),
                    reason: (!passed).then(|| "exited 1".to_owned()),
                    ..EvidenceHookResult::default()
                }
            })
            .collect();
        EvidenceRun {
            results,
            ..EvidenceRun::default()
        }
    }

    async fn ask(&self, _pipeline_id: &str, ask: Ask) -> Answer {
        // #57: the resume replay review is approved, outside the script.
        if matches!(ask, Ask::Replay { .. }) {
            return Answer {
                approved: true,
                ..Answer::default()
            };
        }
        let mut s = self.script.lock().unwrap();
        match &ask {
            Ask::Human {
                title,
                question,
                options,
                fields,
                ..
            } => s.questions.push(
                json!({ "title": title, "question": question, "options": options, "fields": fields }),
            ),
            Ask::Decision {
                title,
                question,
                options,
                ..
            } => s
                .questions
                .push(json!({ "title": title, "question": question, "options": options })),
            _ => {}
        }
        s.asks.push(
            match ask {
                Ask::Step { .. } => "step",
                Ask::Plan { .. } => "plan",
                Ask::Human { .. } | Ask::Decision { .. } => "human",
                Ask::QaEscalation { .. } => "qa_escalation",
                Ask::Budget { .. } => "budget",
                Ask::Replay { .. } => "replay",
                Ask::Profile { .. } => "profile",
            }
            .into(),
        );
        let a = s
            .answers
            .pop_front()
            .unwrap_or_else(|| json!({ "approved": false, "response": "Abort Pipeline" }));
        Answer {
            approved: a["approved"].as_bool().unwrap_or(false),
            response: a["response"].as_str().map(str::to_owned),
            reason: a["reason"].as_str().map(str::to_owned),
        }
    }
}

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    for sql in [
        format!(
            "INSERT INTO users (id, username, email) VALUES ('{USER}', 'walker', 'walker@example.test')"
        ),
        format!(
            "INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{SESSION}', '{USER}', 'webchat', 'walk-1')"
        ),
        // The peer's evidence hooks run through Node's shell permission check.
        format!(
            "INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES ('{USER}', 'shell', 'execute', 'ALLOW')"
        ),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
    }
    (pg, pool)
}

fn config(scenario: &Value) -> RunConfig {
    RunConfig {
        root_agent_id: "orch-parity".into(),
        session_id: SESSION.into(),
        user_id: USER.into(),
        workspace_id: scenario["workspaceId"].as_str().map(str::to_owned),
        title: scenario["name"].as_str().unwrap().into(),
        type_: scenario["template"].as_str().unwrap().into(),
        description: format!("parity {}", scenario["name"].as_str().unwrap()),
        params: Vec::new(),
        max_retries: None,
        attended: scenario["attended"].as_bool(),
        // Node's `agent.pipelineTokenBudget` default.
        default_token_budget: 10_000_000,
        remote: false,
        space: false,
    }
}

async fn rust_run(manager: &Arc<PipelineManager<Fx>>, scenario: &Value) -> Value {
    let specs: Vec<StageSpec> = templates()[scenario["template"].as_str().unwrap()]
        .as_array()
        .unwrap()
        .iter()
        .map(spec)
        .collect();
    {
        let mut s = manager.effects().script.lock().unwrap();
        *s = Script {
            scenario: scenario.clone(),
            replies: serde_json::from_value(scenario["replies"].clone()).unwrap(),
            answers: scenario["answers"]
                .as_array()
                .unwrap()
                .iter()
                .cloned()
                .collect(),
            ..Script::default()
        };
    }
    let cfg = config(scenario);
    let pool = &manager.effects().pool;
    if let Some(sql) = scenario["setupSql"].as_str() {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
            .execute(pool)
            .await
            .unwrap();
    }
    if let Some(context) = scenario.get("sessionContext") {
        sqlx::query("UPDATE sessions SET context = COALESCE(context, '{}'::jsonb) || $1::jsonb WHERE id = $2::uuid")
            .bind(context.to_string())
            .bind(SESSION)
            .execute(pool)
            .await
            .unwrap();
    }
    let (id, _) = manager.create_and_run(&cfg, &specs, |_| {}).await.unwrap();
    let mut snapshots = vec![snapshot(pool, manager, &id).await];
    for _ in 0..scenario["resumes"].as_u64().unwrap_or(0) {
        manager
            .resume(&cfg, &id, &specs, None, false)
            .await
            .unwrap();
        snapshots.push(snapshot(pool, manager, &id).await);
    }
    if let Some(context) = scenario["sessionContext"].as_object() {
        for key in context.keys() {
            sqlx::query("UPDATE sessions SET context = context - $1 WHERE id = $2::uuid")
                .bind(key)
                .bind(SESSION)
                .execute(pool)
                .await
                .unwrap();
        }
    }
    if let Some(sql) = scenario["teardownSql"].as_str() {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
            .execute(pool)
            .await
            .unwrap();
    }
    let s = manager.effects().script.lock().unwrap();
    json!({ "pipelineId": id, "calls": s.calls, "asks": s.asks, "questions": s.questions, "snapshots": snapshots })
}

/// What one run (the first or a resume) left saved, before the next one:
/// the peer records the same shape after each Node run.
async fn snapshot(pool: &PgPool, manager: &Arc<PipelineManager<Fx>>, id: &str) -> Value {
    let (status, summary): (String, String) = sqlx::query_as(
        "SELECT status::text, COALESCE(summary, '') FROM pipelines WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let nodes: Vec<(String, i32, String)> = sqlx::query_as(
        "SELECT name, visits, status::text FROM pipeline_nodes WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let items: Vec<(String, String)> = sqlx::query_as(
        "SELECT title, status::text FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let s = manager.effects().script.lock().unwrap();
    json!({
        "status": status,
        "summaryHead": summary.lines().next().unwrap_or_default(),
        "asks": s.asks.len(),
        "calls": s.calls.len(),
        "nodes": nodes.iter().map(|(n, v, st)| json!([n, v, st])).collect::<Vec<_>>(),
        "items": items.iter().map(|(t, st)| json!([t, st])).collect::<Vec<_>>(),
    })
}

/// Text with the peer's project folder as `$PROJECT` and measured
/// durations as `Nms`.
fn normalized(text: &str) -> String {
    static PROJECT: OnceLock<regex::Regex> = OnceLock::new();
    static MS: OnceLock<regex::Regex> = OnceLock::new();
    let project =
        PROJECT.get_or_init(|| regex::Regex::new(r"/tmp/walk-peer-[A-Za-z0-9]+").unwrap());
    let ms = MS.get_or_init(|| regex::Regex::new(r"\b\d+ms\b").unwrap());
    ms.replace_all(&project.replace_all(text, "$$PROJECT"), "Nms")
        .into_owned()
}

/// Everything one run persisted, with ids replaced by what they name.
async fn persisted(pool: &PgPool, id: &str) -> Value {
    let p = sqlx::query("SELECT status::text, COALESCE(summary, ''), completed_at IS NOT NULL,
            ((metadata->'interruption') - 'at')::text, metadata->'interruption' ? 'at', COALESCE(metadata, '{}'::jsonb)::text
            FROM pipelines WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    let summary: String = p.get(1);
    let items: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT id::text, title, status::text, COALESCE(error, '') FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal, created_at",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let titles: HashMap<String, String> = items
        .iter()
        .map(|(i, t, _, _)| (i.clone(), t.clone()))
        .collect();
    let nodes: Vec<(String, i32, String)> =
        sqlx::query_as("SELECT name, visits, status::text FROM pipeline_nodes WHERE pipeline_id = $1::uuid ORDER BY ordinal")
            .bind(id)
            .fetch_all(pool)
            .await
            .unwrap();
    let edges: Vec<(String, i32)> = sqlx::query_as(
        "SELECT from_node_key || '->' || to_node_key || ':' || condition::text, traversals FROM pipeline_edges
          WHERE pipeline_id = $1::uuid ORDER BY 1",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let approvals: Vec<(String, bool, Option<String>)> = sqlx::query_as(
        "SELECT name, approved_at IS NOT NULL, approved_by::text FROM pipeline_nodes WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    // Automatic sign-offs as the chat and the run log record them (ids and
    // times are each run's own).
    let auto_messages: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM messages WHERE metadata->>'pipelineId' = $1 AND metadata->>'pipelineEvent' = 'auto_approved' ORDER BY content",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let auto_events: Vec<String> = sqlx::query_scalar(
        "SELECT (event::text || ' ' || subject::text || ' ' || (payload - 'pipelineId' - 'decidedAt')::text) FROM run_events
          WHERE (subject = 'pipeline_node' AND payload->>'pipelineId' = $1 AND payload->>'decision' = 'auto_approved')
             OR (subject = 'pipeline' AND subject_id = $1 AND (event = 'budget_exhausted' OR payload->>'source' = 'execution-environment'))
          ORDER BY 1",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let reservations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM companion_stage_reservations WHERE pipeline_id = $1::uuid",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let checkpoints: Vec<(String, String)> =
        sqlx::query_as("SELECT node_key, state::text FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid ORDER BY seq")
            .bind(id)
            .fetch_all(pool)
            .await
            .unwrap();
    let rename = |v: &Value| -> Value {
        // `<itemId>:<node>` keys and item ids → the item's title.
        let Some(o) = v.as_object() else {
            return json!({});
        };
        o.iter()
            .map(|(k, v)| {
                let k = titles.iter().fold(k.clone(), |k, (id, t)| k.replace(id, t));
                (k, v.clone())
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    let checkpoints: Vec<Value> = checkpoints
        .iter()
        .map(|(node, state)| {
            let s: Value = serde_json::from_str(state).unwrap();
            json!({
                "node": node,
                "steps": s["steps"],
                "item": s["currentItemId"].as_str().map(|i| titles.get(i).cloned().unwrap_or_else(|| "?".into())),
                "traversals": rename(&s["traversals"]),
                "contractRetries": rename(&s["contractRetries"]),
                "verdictRepairs": rename(&s["verdictRepairs"]),
                "pendingFeedback": s["pendingFeedback"].as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()),
                "pendingRejection": s["pendingRejection"].is_string(),
                "loopMarks": s["loopMarks"],
                // `head` depends on the workspace each side resolved.
                "qaAttempts": rename(&s["qaAttempts"]).as_object().map(|o| o.iter().map(|(k, v)| {
                    let entries: Vec<Value> = v.as_array().into_iter().flatten().map(|a| {
                        let mut a = a.clone();
                        a.as_object_mut().map(|o| o.remove("head"));
                        a
                    }).collect();
                    (k.clone(), Value::from(entries))
                }).collect::<serde_json::Map<_, _>>()),
                "resumable": s["attemptId"].is_string(),
            })
        })
        .collect();
    let meta: Value = serde_json::from_str(&p.get::<String, _>(5)).unwrap();
    let named = |v: &Value| -> Value {
        // Ids in strings (summaries, reasons, edit history) → titles.
        match v {
            Value::String(t) => json!(
                titles
                    .iter()
                    .fold(t.clone(), |t, (id, title)| t.replace(id, title))
            ),
            Value::Null => Value::Null,
            other => other.clone(),
        }
    };
    let pick = |v: &Value, keys: &[&str]| -> Value {
        if v.is_null() {
            return Value::Null;
        }
        keys.iter()
            .map(|k| ((*k).to_owned(), named(&v[*k])))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    let mut warning = meta["budgetWarning"].clone();
    if warning.is_object() {
        warning["byItem"] = rename(&warning["byItem"]);
    }
    let stops = json!({
        "resumeAfter": meta["resumeAfter"],
        "deferredReason": meta["deferredReason"],
        "deferredItem": named(&meta["deferredItemId"]),
        "coordinatorRequest": pick(&meta["coordinatorRequest"], &["nodeKey", "itemId", "reason", "action"]),
        "environmentBlock": pick(&meta["environmentBlock"], &["nodeKey", "itemId", "reason"]),
        "environmentCorrections": meta["environmentCorrections"].as_object().map(serde_json::Map::len),
        "pendingDecision": pick(&meta["pendingDecision"], &["itemId", "blockedItemId", "nodeKey", "question", "options", "report"]),
        "userDecisions": meta["userDecisions"].as_array().map(|a| a.iter()
            .map(|d| pick(d, &["itemId", "blockedItemId", "nodeKey", "question", "response", "decidedBy"]))
            .collect::<Vec<_>>()),
        "itemEdits": meta["itemEditHistory"].as_array().map(|a| a.iter().map(|e| e["evidence"].clone()).collect::<Vec<_>>()),
        "pendingItemEdits": meta.get("pendingItemEdits").is_some(),
        "budgetWarning": warning,
        "budgetAcknowledgedPool": meta["budgetAcknowledgedPool"],
        "providerBlock": pick(&meta["providerBlock"], &["nodeKey", "resetsAt", "error"]),
        "quotaPrompted": meta.get("quotaPrompted").is_some(),
        "stageProviders": meta["stageProviders"].as_object().map(|o| o.values().map(|p| pick(p, &["quota", "resetsAt", "error"])).collect::<Vec<_>>()),
        "readOnlyViolation": pick(&meta["readOnlyViolation"], &["nodeKey", "itemId", "reason", "report"]),
        "readOnlyVerdict": meta["readOnlyViolation"]["verdict"]["passed"],
    });
    let node_errors: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT name, error FROM pipeline_nodes WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let evidence: Vec<(String, String, bool, Option<String>, String)> = sqlx::query_as(
        "SELECT stage, kind::text, passed, confidence, detail::text FROM verification_evidence
          WHERE pipeline_id = $1::uuid AND kind IN ('qa_verdict', 'audit_coverage', 'pre_verify') ORDER BY kind, created_at, id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let evidence: Vec<Value> = evidence
        .into_iter()
        .map(|(stage, kind, passed, confidence, detail)| {
            let mut detail: Value = serde_json::from_str(&detail).unwrap();
            if let Some(d) = detail.as_object_mut() {
                // Durations are measured; the project folder is the peer's.
                d.remove("durationMs");
                if let Some(c) = d.get("command").and_then(Value::as_str) {
                    let c = normalized(c);
                    d.insert("command".into(), json!(c));
                }
            }
            if let Some(scope) = detail.get("checkScope").and_then(Value::as_str) {
                let renamed = titles
                    .iter()
                    .fold(scope.to_owned(), |k, (id, t)| k.replace(id, t));
                detail["checkScope"] = json!(renamed);
            }
            json!([stage, kind, passed, confidence, detail])
        })
        .collect();
    json!({
        "evidence": evidence,
        "bestAttempt": summary.lines().find(|l| l.starts_with("Best attempt so far")),
        "status": p.get::<String, _>(0),
        "completedAt": p.get::<bool, _>(2),
        "summaryHead": named(&json!(summary.lines().next().unwrap_or_default())),
        "stops": stops,
        "nodeErrors": node_errors.iter().map(|(n, e)| json!([n, e.as_deref().map(|e| named(&json!(normalized(e))))])).collect::<Vec<_>>(),
        // `at` is a timestamp: compared only for presence.
        "interruption": p.get::<Option<String>, _>(3).map(|j| {
            let mut i: Value = serde_json::from_str(&j).unwrap();
            // A worker interruption names its attempt: compared by item title.
            if let Some(c) = i
                .get_mut("checkpoint")
                .and_then(Value::as_object_mut)
                .filter(|c| c.contains_key("attemptId"))
            {
                let item = c.get("itemId").map_or(Value::Null, named);
                c.insert("itemId".into(), item);
                c.insert("attemptId".into(), json!(c.get("attemptId").is_some_and(Value::is_string)));
            }
            i
        }),
        "interruptionAt": p.get::<Option<bool>, _>(4),
        "items": items.iter().map(|(_, t, s, e)| json!([t, s, e])).collect::<Vec<_>>(),
        "nodes": nodes.iter().map(|(n, v, s)| json!([n, v, s])).collect::<Vec<_>>(),
        "edges": edges.iter().map(|(e, t)| json!([e, t])).collect::<Vec<_>>(),
        "approvals": approvals.iter().map(|(n, at, by)| json!([n, at, by])).collect::<Vec<_>>(),
        "autoApproved": auto_messages,
        "autoEvents": auto_events,
        "reservations": reservations,
        "checkpoints": checkpoints,
    })
}

/// The run as compared: calls and questions from the run, the rest from the rows.
async fn trace(pool: &PgPool, run: &Value) -> Value {
    let mut t = persisted(pool, run["pipelineId"].as_str().unwrap()).await;
    t["calls"] = run["calls"].clone();
    t["asks"] = run["asks"].clone();
    t["questions"] = run["questions"].clone();
    // Snapshot summaries name item ids: compared by title.
    let titles: Vec<(String, String)> =
        sqlx::query_as("SELECT id::text, title FROM plan_items WHERE pipeline_id = $1::uuid")
            .bind(run["pipelineId"].as_str().unwrap())
            .fetch_all(pool)
            .await
            .unwrap();
    let mut snapshots = run["snapshots"].clone();
    for snap in snapshots.as_array_mut().into_iter().flatten() {
        if let Some(head) = snap["summaryHead"].as_str() {
            let named = titles
                .iter()
                .fold(head.to_owned(), |h, (id, t)| h.replace(id, t));
            snap["summaryHead"] = json!(named);
        }
    }
    t["snapshots"] = snapshots;
    t
}

/// The reported reset (2099) is too far off to believe, so a quota pause is
/// due an hour from the run's own clock.
fn mask_resume_time(got: &mut Value) {
    if let Some(at) = got["stops"]["resumeAfter"].as_str() {
        let wait = chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .signed_duration_since(chrono::Utc::now());
        assert!((55..=62).contains(&wait.num_minutes()), "{at}");
        got["stops"]["resumeAfter"] = json!("<in an hour>");
    }
    let time = regex::Regex::new(r"by itself at \d{4}-\d\d-\d\d \d\d:\d\d UTC").unwrap();
    let text = time
        .replace_all(&got.to_string(), "by itself at <time> UTC")
        .into_owned();
    *got = serde_json::from_str(&text).unwrap();
    println!("QUOTA {got}");
}

#[tokio::test]
async fn walker_matches_node() {
    let (_pg, pool) = migrated().await;
    let fx = Fx {
        pool: pool.clone(),
        script: Mutex::new(Script::default()),
        manager: OnceLock::new(),
    };
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    manager.effects().manager.set(Arc::downgrade(&manager)).ok();

    let mut by_name = HashMap::new();
    for scenario in &scenarios() {
        let name = scenario["name"].as_str().unwrap();
        let rust = rust_run(&manager, scenario).await;
        let mut got = trace(&pool, &rust).await;
        if name.starts_with("quota_") {
            mask_resume_time(&mut got);
        }
        let mut expected = saved::saved("pipeline-walk", name);
        if name == "decision_declined_resume" {
            expected["stops"]["pendingDecision"] = Value::Null;
        }
        assert_eq!(
            got.as_object().unwrap().len(),
            expected.as_object().unwrap().len()
        );
        for (field, value) in expected.as_object().unwrap() {
            assert_eq!(
                &got[field], value,
                "scenario {name}: {field} differs from the saved answer"
            );
        }
        by_name.insert(name.to_owned(), got);
    }

    // What the traces must say, so a shared regression cannot pass as parity.
    let t = |n: &str| &by_name[n];
    for name in [
        "qa_uncertain_precedes_policy_and_deferral",
        "qa_policy_precedes_deferral",
    ] {
        assert_eq!(t(name)["status"], "paused", "{name}");
        assert!(t(name)["asks"].as_array().unwrap().is_empty(), "{name}");
        assert_eq!(t(name)["stops"]["resumeAfter"], Value::Null, "{name}");
    }
    assert!(
        t("qa_uncertain_precedes_policy_and_deferral")["summaryHead"]
            .as_str()
            .unwrap()
            .contains("uncertain"),
        "uncertain actions must win over the other handoff fields"
    );
    for name in ["qa_decision_bare_approval", "qa_decision_blank_answer"] {
        assert_eq!(t(name)["status"], "paused", "{name}");
        assert_eq!(t(name)["asks"], json!(["human"]), "{name}");
        assert_eq!(t(name)["items"][0][1], "pending", "{name}: held");
        assert_eq!(t(name)["items"][1][1], "done", "{name}: went on");
        assert_eq!(t(name)["stops"]["userDecisions"], Value::Null, "{name}");
        assert_eq!(
            t(name)["stops"]["pendingDecision"]["question"],
            "Which colour?"
        );
    }
    assert_eq!(t("qa_invalid_deferral")["status"], "completed");
    let visits = |n: &str| -> Vec<i64> {
        t(n)["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r[1].as_i64().unwrap())
            .collect()
    };
    let stages = |n: &str| -> Vec<String> {
        t(n)["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["stage"].as_str().unwrap().to_owned())
            .collect()
    };
    // Environment autonomy and run-profile grants (C1bc-rest).
    for name in ["env_plan_attended", "env_step_attended"] {
        assert_eq!(t(name)["status"], "completed", "{name}");
        assert_eq!(t(name)["asks"], json!([]), "{name}");
        let auto = t(name)["autoApproved"].as_array().unwrap();
        assert!(
            !auto.is_empty()
                && auto.iter().all(|m| m.as_str().unwrap().contains(
                    "under the owner’s saved environment Workstation (env-auto, revision 3) policy"
                )),
            "{name}: {auto:?}"
        );
        assert!(
            t(name)["autoEvents"].as_array().unwrap().iter().any(|e| e
                .as_str()
                .unwrap()
                .contains("\"source\": \"execution-environment\"")),
            "{name}"
        );
    }
    assert_eq!(t("env_without_autonomy_asks")["asks"], json!(["step"]));
    assert_eq!(t("env_without_autonomy_asks")["autoApproved"], json!([]));
    assert_eq!(t("profile_gates_resume")["asks"], json!(["step"]));
    assert_eq!(t("profile_gates_resume")["status"], "completed");
    assert_eq!(
        t("profile_gates_resume")["autoApproved"],
        json!([format!(
            "Approved \"Publish\" under the permission profile approved by {USER}. Commands remain limited to that profile."
        )])
    );
    assert_eq!(t("profile_foreign_resume")["asks"], json!(["step", "step"]));
    assert_eq!(t("profile_foreign_resume")["autoApproved"], json!([]));
    // Supervising goal budgets.
    assert_eq!(t("companion_budget_runs")["status"], "completed");
    for name in [
        "companion_budget_runs",
        "companion_budget_exhausted",
        "companion_budget_reserved",
    ] {
        assert_eq!(t(name)["reservations"], 0, "{name}: released");
    }
    assert_eq!(t("companion_budget_exhausted")["status"], "paused");
    assert_eq!(
        t("companion_budget_exhausted")["summaryHead"],
        "Explicit supervised goal token budget exhausted. Checkpoint preserved; update the goal budget to continue."
    );
    assert_eq!(t("companion_budget_exhausted")["calls"], json!([]));
    assert_eq!(t("companion_budget_reserved")["status"], "paused");
    assert_eq!(
        t("companion_budget_reserved")["summaryHead"],
        "Explicit supervised goal token budget is reserved or exhausted; checkpoint preserved."
    );
    assert_eq!(stages("companion_budget_reserved"), ["Plan"]);
    assert_eq!(t("success")["status"], "completed");
    assert_eq!(t("success")["completedAt"], true);
    assert_eq!(visits("success"), [1, 3, 2, 2]);
    assert_eq!(t("qa_retry")["calls"][3]["feedback"], true);
    assert_eq!(visits("qa_retry"), [1, 3, 3, 3]);
    assert_eq!(
        (
            t("qa_exhausted_abort")["status"].clone(),
            t("qa_exhausted_abort")["asks"].clone()
        ),
        (json!("failed"), json!(["qa_escalation"]))
    );
    assert_eq!(t("qa_exhausted_continue")["status"], "failed");
    assert_eq!(
        t("qa_exhausted_continue")["asks"],
        json!(["qa_escalation", "qa_escalation"])
    );
    assert_eq!(t("audit_exhausted")["status"], "failed");
    assert_eq!(
        stages("audit_exhausted"),
        ["Plan", "Implement", "QA", "QA", "QA"]
    );
    assert_eq!(t("audit_exhausted")["calls"][4]["repair"], true);
    assert_eq!(t("contract_retry")["calls"][3]["contract"], true);
    assert_eq!(
        t("capped")["items"][1],
        json!([
            "item two",
            "skipped",
            "Not run: the plan loop is limited to 1 item per run."
        ])
    );
    assert_eq!(
        (
            t("plan_rejected")["status"].clone(),
            t("plan_rejected")["summaryHead"].clone()
        ),
        (json!("paused"), json!("Plan rejected by user."))
    );
    assert_eq!(t("plan_unattended")["asks"], json!([]));
    assert_eq!(t("plan_unattended")["status"], "completed");
    assert_eq!(t("human_wait_resume")["asks"], json!(["human", "human"]));
    assert_eq!(t("human_wait_resume")["status"], "completed");
    assert_eq!(t("step_skip")["nodes"][1], json!(["Publish", 1, "skipped"]));
    assert_eq!(t("step_unanswered")["status"], "paused");
    // Item 3c-5c stop paths.
    let stop = |n: &str| t(n)["stops"].clone();
    let flags = |n: &str, k: &str| -> Vec<bool> {
        t(n)["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c[k].as_bool().unwrap())
            .collect()
    };
    assert_eq!(t("deferred")["status"], "paused");
    assert_eq!(
        t("deferred")["summaryHead"],
        "No plan item can start: \"item one\" Item item one deferred until 2099-01-01T00:00:00.000Z: not before the freeze; \"item two\" Item item two deferred until 2099-01-01T00:00:00.000Z: not before the freeze. Resume once the holds are settled."
    );
    assert_eq!(
        (
            stop("deferred")["deferredItem"].clone(),
            stop("deferred")["resumeAfter"].clone()
        ),
        (json!("item one"), json!("2099-01-01T00:00:00.000Z"))
    );
    assert_eq!(
        t("deferred")["nodes"][2],
        json!(["Implement", 2, "pending"])
    );
    assert_eq!(t("deferred_past")["status"], "completed");
    assert_eq!(t("decision_answered")["status"], "completed");
    assert_eq!(t("decision_answered")["asks"], json!(["human"]));
    assert_eq!(
        t("decision_answered")["questions"][0]["title"],
        "User decision required before this item can proceed: user decision: colour"
    );
    assert_eq!(
        flags("decision_answered", "decision")[..3],
        [false, false, true]
    );
    assert_eq!(
        stop("decision_answered")["userDecisions"],
        json!([{ "itemId": "user decision: colour", "blockedItemId": "item one", "nodeKey": "n1",
                 "question": "Which colour?", "response": "blue", "decidedBy": USER }])
    );
    assert_eq!(stop("decision_answered")["pendingDecision"], Value::Null);
    assert_eq!(t("decision_declined")["status"], "paused");
    assert_eq!(
        t("decision_declined")["summaryHead"],
        "Blocked on user decision user decision: colour: Which colour?"
    );
    assert_eq!(
        stop("decision_declined")["pendingDecision"]["question"],
        "Which colour?"
    );
    assert_eq!(t("decision_settled")["status"], "paused");
    assert!(
        t("decision_settled")["summaryHead"]
            .as_str()
            .unwrap()
            .starts_with(
                "Coordinator action required at \"Implement\": Decision reference is unavailable"
            )
    );
    for (n, calls, status) in [
        ("env_blocked", 3, "paused"),
        ("env_qa_verdict", 4, "paused"),
        ("env_corrected", 6, "completed"),
        ("worker_env_failure", 6, "completed"),
    ] {
        assert_eq!(t(n)["status"], status, "{n}");
        assert_eq!(t(n)["calls"].as_array().unwrap().len(), calls, "{n}");
        assert_eq!(stop(n)["environmentCorrections"], 1, "{n}");
    }
    assert!(flags("env_blocked", "correction")[2]);
    assert!(
        t("env_blocked")["summaryHead"]
            .as_str()
            .unwrap()
            .starts_with("Environment blocked at \"Implement\".")
    );
    assert_eq!(
        stop("env_blocked")["environmentBlock"]["itemId"],
        "item one"
    );
    assert_eq!(stop("env_corrected")["environmentBlock"], Value::Null);
    assert_eq!(
        stop("tool_unavailable")["coordinatorRequest"]["nodeKey"],
        "n1"
    );
    assert_eq!(t("tool_unavailable")["status"], "paused");
    assert_eq!(t("stopped_retry")["status"], "completed");
    assert_eq!(
        flags("stopped_retry", "contract")[..3],
        [false, false, true]
    );
    for n in ["policy_repair", "uncertain_actions"] {
        assert_eq!(t(n)["status"], "paused", "{n}");
        assert_eq!(stop(n)["coordinatorRequest"]["nodeKey"], "n1", "{n}");
    }
    assert!(
        stop("policy_repair")["coordinatorRequest"]["reason"]
            .as_str()
            .unwrap()
            .starts_with("Policy enforcement requires repair: docker run")
    );
    assert_eq!(
        t("edit_skip_add")["items"],
        json!([
            ["item one", "done", ""],
            ["item two", "skipped", ""],
            ["item three", "failed", ""]
        ])
    );
    assert_eq!(stop("edit_skip_add")["itemEdits"], json!(["user edit"]));
    assert_eq!(stop("edit_skip_add")["pendingItemEdits"], false);
    assert_eq!(
        t("edit_skip_current")["items"],
        json!([
            ["item one", "skipped", ""],
            ["item two", "done", ""],
            ["item three", "failed", ""]
        ])
    );
    assert_eq!(
        stages("edit_skip_current")[..4],
        ["Plan", "Implement", "Implement", "QA"]
    );
    assert_eq!(t("budget_warning")["status"], "completed");
    assert_eq!(stop("budget_warning")["budgetWarning"]["spent"], 900);
    assert_eq!(stop("budget_warning")["budgetWarning"]["warning"], true);
    assert_eq!(t("budget_acknowledged")["asks"], json!(["budget"]));
    assert_eq!(t("budget_acknowledged")["status"], "completed");
    assert_eq!(stop("budget_acknowledged")["budgetAcknowledgedPool"], 1000);
    assert_eq!(
        (
            t("budget_paused")["status"].clone(),
            t("budget_paused")["summaryHead"].clone()
        ),
        (
            json!("paused"),
            json!(
                "Token pool warning: paused at item boundary; raise tokenBudget on resume_pipeline."
            )
        )
    );
    assert_eq!(t("budget_unattended")["asks"], json!([]));
    assert_eq!(t("budget_unattended")["status"], "paused");
    // Resumes of the new pauses.
    assert_eq!(t("decision_declined_resume")["status"], "completed");
    assert_eq!(t("decision_settled_resume")["status"], "paused");
    assert_eq!(t("env_blocked_resume")["status"], "paused");
    assert_eq!(stop("env_blocked_resume")["environmentCorrections"], 2);
    assert_eq!(flags("env_blocked_resume", "recheck")[3..], [true, true]);
    assert_eq!(t("env_recheck_idle")["status"], "paused");
    assert_eq!(stop("env_recheck_idle")["environmentBlock"], Value::Null);
    assert!(
        stop("env_recheck_idle")["coordinatorRequest"]["reason"]
            .as_str()
            .unwrap()
            .starts_with("The environment recheck did not execute the required command.")
    );
    assert_eq!(t("env_recheck_passes")["status"], "completed");
    assert_eq!(stop("env_recheck_passes")["environmentBlock"], Value::Null);
    for n in [
        "tool_unavailable_resume",
        "policy_repair_resume",
        "uncertain_resume",
        "policy_recheck",
    ] {
        assert_eq!(t(n)["status"], "completed", "{n}");
        assert_eq!(stop(n)["coordinatorRequest"], Value::Null, "{n}");
    }
    assert_eq!(flags("policy_repair_resume", "recheck"), vec![false; 6]);
    assert!(flags("policy_recheck", "recheck")[2]);
    assert_eq!(
        t("budget_paused_resume")["asks"],
        json!(["budget", "budget"])
    );
    assert_eq!(t("budget_paused_resume")["status"], "completed");
    assert_eq!(t("budget_exhausted_resume")["status"], "paused");
    assert!(
        t("budget_exhausted_boundary")["summaryHead"]
            .as_str()
            .unwrap()
            .starts_with(
                "Pipeline token pool exhausted (1000/1000) after finishing the current item."
            )
    );
    // Resume never repeats a completed stage: the stopped QA visit re-runs,
    // then only the remaining item; Plan and item one's Implement stay at one.
    assert_eq!(
        stages("stop_resume"),
        ["Plan", "Implement", "QA", "QA", "Implement", "QA"]
    );
    assert_eq!(visits("stop_resume"), [1, 3, 2, 3]);
    assert_eq!(
        t("stop_resume")["items"],
        json!([["item one", "done", ""], ["item two", "done", ""]])
    );
    assert_eq!(
        stages("pause_resume"),
        ["Plan", "Implement", "QA", "Implement", "QA"]
    );
    assert_eq!(t("pause_resume")["status"], "completed");
    for name in ["empty_plan", "empty_reply", "contract_exhausted"] {
        assert_eq!(t(name)["status"], "failed", "{name}");
        assert_eq!(t(name)["completedAt"], false, "{name}");
    }
    assert!(stages("empty_plan").is_empty());
    assert_eq!(stages("empty_reply"), ["Plan", "Implement", "QA"]);
    assert_eq!(t("empty_reply")["items"][0][1], "failed");
    assert_eq!(t("empty_reply")["items"][1][1], "pending");
    assert_eq!(
        stages("contract_exhausted"),
        ["Plan", "Implement", "QA", "QA", "QA"]
    );
    assert_eq!(t("contract_exhausted")["asks"], json!([]));
    assert_eq!(t("audit_repaired")["status"], "completed");
    assert_eq!(visits("audit_repaired"), [1, 3, 2, 3]);
    assert_eq!(t("audit_repaired")["calls"][3]["repair"], true);
    assert_eq!(t("step_wait_resume")["asks"], json!(["step", "step"]));
    assert_eq!(stages("step_wait_resume"), ["Draft", "Publish"]);
    assert_eq!(t("step_wait_resume")["status"], "completed");
    assert_eq!(
        t("human_wait_twice")["asks"],
        json!(["human", "human", "human"])
    );
    assert_eq!(stages("human_wait_twice"), ["Do"]);
    assert_eq!(t("human_wait_twice")["status"], "completed");

    // The real gate (item #64): repairs, re-audits and the attempt ledger.
    let edge = |n: &str, cond: &str| -> i64 {
        t(n)["edges"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e[0].as_str().unwrap().ends_with(cond))
            .map(|e| e[1].as_i64().unwrap())
            .sum()
    };
    let kinds = |n: &str| -> Vec<(String, bool)> {
        t(n)["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r[1].as_str().unwrap().to_owned(), r[2].as_bool().unwrap()))
            .collect()
    };
    assert_eq!(
        kinds("success").len(),
        4,
        "two items: one qa_verdict and one audit_coverage each"
    );
    assert_eq!(t("audit_repaired")["evidence"][0][4]["fault"], "report");
    assert_eq!(t("audit_repaired")["evidence"][1][4]["repairAttempt"], 1);
    assert_eq!(t("thin_pass_repaired")["status"], "completed");
    assert_eq!(t("thin_pass_repaired")["calls"][3]["repair"], true);
    assert_eq!(edge("thin_pass_repaired", ":audit_gate_failed"), 0);
    assert_eq!(t("prose_never_answers")["status"], "failed");
    assert_eq!(visits("prose_never_answers"), [1, 1, 1, 3]);
    assert_eq!(t("misses_around_failures")["status"], "completed");
    assert_eq!(edge("misses_around_failures", ":qa_fail"), 2);
    assert_eq!(edge("doubt_reaudit", ":audit_gate_failed"), 1);
    assert_eq!(
        t("doubt_reaudit")["evidence"][0][4]["unaddressedDoubt"],
        json!(["Implement"])
    );
    assert!(
        t("qa_exhausted_best")["bestAttempt"]
            .as_str()
            .unwrap()
            .starts_with(
                "Best attempt so far was #1: 1 issue. The latest, #3, is worse: 3 issues."
            ),
        "{}",
        t("qa_exhausted_best")["bestAttempt"]
    );
    assert_eq!(t("qa_exhausted_abort")["bestAttempt"], Value::Null);
    let ledger = t("qa_exhausted_best")["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find_map(|c| {
            c["qaAttempts"]
                .as_object()
                .filter(|o| !o.is_empty())
                .cloned()
        })
        .unwrap();
    // The third verdict is judged after the last checkpoint (the run ends at
    // the escalation), so the saved ledger holds the first two.
    assert_eq!(ledger.values().next().unwrap().as_array().unwrap().len(), 2);

    // Human-input metadata: no fields, one choice field, several fields.
    let q = |n: &str| t(n)["questions"][0].clone();
    assert_eq!(
        (
            q("human_answered")["options"].clone(),
            q("human_answered")["fields"].clone()
        ),
        (Value::Null, json!([]))
    );
    assert_eq!(
        q("human_answered")["title"],
        "Pipeline \"human_answered\" — Ask"
    );
    assert_eq!(q("human_choice")["options"], json!(["Yes", "No"]));
    assert_eq!(
        q("human_choice")["title"],
        "Pipeline \"human_choice\" — Ask\n\nAnswer with one line per field:\n- Ship it (Yes / No)"
    );
    assert_eq!(q("human_form")["options"], Value::Null);
    assert_eq!(
        q("human_form")["title"],
        "Pipeline \"human_form\" — Ask\n\nAnswer with one line per field:\n- Colour (red / blue)\n- Size\n- Finish"
    );
    assert_eq!(q("human_form")["fields"].as_array().unwrap().len(), 3);
    assert_eq!(t("human_choice")["calls"][0]["stage"], "Do");
    for name in ["human_text", "human_empty_options"] {
        assert_eq!(q(name)["options"], Value::Null);
        assert_eq!(
            q(name)["title"],
            format!("Pipeline \"{name}\" — Ask\n\nAnswer with one line per field:\n- Notes")
        );
        assert_eq!(t(name)["status"], "completed");
    }
    assert!(q("human_text")["fields"][0].get("options").is_none());
    assert_eq!(q("human_empty_options")["fields"][0]["options"], json!([]));
    assert_eq!(q("human_one_option")["options"], json!(["größer / 大"]));
    assert_eq!(
        q("human_one_option")["title"],
        "Pipeline \"human_one_option\" — Ask\n\nAnswer with one line per field:\n- Größe 🦀 (größer / 大)"
    );
    assert_eq!(q("human_no_fields")["fields"], json!([]));
    assert_eq!(q("human_no_fields")["options"], Value::Null);
    let resumed = t("human_choice_resume")["questions"].as_array().unwrap();
    assert_eq!(resumed.len(), 2);
    assert_eq!(
        resumed[0], resumed[1],
        "resume must retain all question metadata"
    );
    assert_eq!(t("human_choice_resume")["status"], "completed");
    assert_eq!(stages("human_choice_resume"), ["Do"]);
    assert_eq!(t("human_choice_rejected")["status"], "paused");
    assert!(stages("human_choice_rejected").is_empty());

    // Stop provenance: an actor's event is kept; a system stop keeps the defaults.
    let stop = |n: &str| t(n)["interruption"].clone();
    assert_eq!(
        (
            stop("stop_actor")["reason"].clone(),
            stop("stop_actor")["actor"].clone(),
            stop("stop_actor")["event"].clone()
        ),
        (
            json!("explicit_user_stop"),
            json!(USER),
            json!("chat_stop_command")
        )
    );
    assert_eq!(t("stop_actor")["interruptionAt"], true);
    assert_eq!(stop("stop_actor")["checkpoint"], json!({ "nodeKey": "n2" }));
    assert_eq!(stop("stop_actor_resume"), stop("stop_actor"));
    assert_eq!(t("stop_actor_resume")["status"], "completed");
    assert_eq!(stages("stop_actor_resume"), stages("stop_resume"));
    assert_eq!(stop("stop_actor_empty")["reason"], "explicit_user_stop");
    assert_eq!(stop("stop_actor_empty")["actor"], "");
    assert_eq!(stop("stop_actor_empty")["event"], "");
    // The aborted walk rewrites the summary in both backends; status stays.
    assert_eq!(t("stop_actor")["status"], "stopped");
    assert_eq!(
        (
            stop("stop_resume")["reason"].clone(),
            stop("stop_resume")["actor"].clone(),
            stop("stop_resume")["event"].clone()
        ),
        (
            json!("pipeline_stop"),
            json!("system_or_unknown"),
            json!("pipeline_stop")
        )
    );

    // Plan sign-off across timeout and resume (known issue #30, fixed in Node
    // by upstream #611): both backends ask again on resume until signed off.
    let item_bodies = |n: &str| stages(n).iter().filter(|s| *s != "Plan").count();
    let first_pause = |n: &str, summary: &str| {
        let snap = &t(n)["snapshots"][0];
        assert_eq!(snap["status"], "paused", "{n}");
        assert_eq!(snap["summaryHead"], summary, "{n}");
        assert_eq!(
            snap["nodes"][1],
            json!(["For each plan item", 1, "skipped"]),
            "{n}"
        );
        assert_eq!(
            snap["items"],
            json!([["item one", "pending"], ["item two", "pending"]]),
            "{n}"
        );
    };
    let unanswered =
        "Nobody answered the plan approval in time. Resume the pipeline to be asked again.";
    // Answered on resume: asked twice, signed off by the user, then the items run.
    first_pause("plan_wait_resume", unanswered);
    assert_eq!(t("plan_wait_resume")["asks"], json!(["plan", "plan"]));
    assert_eq!(t("plan_wait_resume")["status"], "completed");
    assert_eq!(item_bodies("plan_wait_resume"), 4);
    assert_eq!(
        t("plan_wait_resume")["approvals"][1],
        json!(["For each plan item", true, USER])
    );
    // Two timeouts: the first resume pauses again with no item body run.
    first_pause("plan_wait_twice", unanswered);
    let snaps = t("plan_wait_twice")["snapshots"].as_array().unwrap();
    assert_eq!(
        (snaps[1]["status"].clone(), snaps[1]["summaryHead"].clone()),
        (json!("paused"), json!(unanswered))
    );
    assert_eq!(
        (snaps[1]["asks"].clone(), snaps[1]["calls"].clone()),
        (json!(2), json!(1))
    );
    assert_eq!(snaps[1]["items"], snaps[0]["items"]);
    assert_eq!(
        t("plan_wait_twice")["asks"],
        json!(["plan", "plan", "plan"])
    );
    assert_eq!(t("plan_wait_twice")["status"], "completed");
    assert_eq!(item_bodies("plan_wait_twice"), 4);
    // Unanswered again, or rejected on resume, or rejected then resumed and
    // rejected: paused, no item body, no approval recorded.
    for (name, summary) in [
        ("plan_wait_resume_unanswered", unanswered),
        ("plan_wait_then_reject", "Plan rejected by user."),
        ("plan_reject_twice", "Plan rejected by user."),
    ] {
        assert_eq!(t(name)["asks"], json!(["plan", "plan"]), "{name}");
        assert_eq!(t(name)["status"], "paused", "{name}");
        assert_eq!(t(name)["summaryHead"], summary, "{name}");
        assert_eq!(item_bodies(name), 0, "{name}");
        assert_eq!(
            t(name)["approvals"][1],
            json!(["For each plan item", false, null]),
            "{name}"
        );
        assert_eq!(
            t(name)["items"],
            json!([["item one", "pending", ""], ["item two", "pending", ""]]),
            "{name}"
        );
    }
    // Rejected, then the user resumes and approves.
    first_pause("plan_reject_resume", "Plan rejected by user.");
    assert_eq!(t("plan_reject_resume")["asks"], json!(["plan", "plan"]));
    assert_eq!(t("plan_reject_resume")["status"], "completed");
    assert_eq!(item_bodies("plan_reject_resume"), 4);
    // A persisted sign-off also survives resume, without asking or planning again.
    let signed = t("plan_signed_off_resume");
    assert_eq!(signed["snapshots"][0]["status"], "paused");
    assert_eq!(signed["status"], "completed");
    assert_eq!(signed["asks"], json!(["plan"]));
    assert_eq!(
        signed["approvals"][1],
        json!(["For each plan item", true, USER])
    );
    assert_eq!(
        stages("plan_signed_off_resume")
            .iter()
            .filter(|s| *s == "Plan")
            .count(),
        1
    );
    assert_eq!(
        signed["items"],
        json!([["item one", "done", ""], ["item two", "done", ""]])
    );
    // An approved plan is not asked again on later loop passes.
    assert_eq!(t("plan_approved")["asks"], json!(["plan"]));

    // verifyCommand: run on the last item only; without the shell tool the
    // run pauses for the environment before the auditor is asked, again on
    // resume; an unresolved template never runs.
    let qa_calls = |n: &str| -> Vec<Value> {
        t(n)["calls"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["stage"] == "QA")
            .cloned()
            .collect()
    };
    for name in ["verify_no_shell", "verify_flat"] {
        assert_eq!(t(name)["status"], "paused", "{name}");
        assert!(
            t(name)["summaryHead"]
                .as_str()
                .unwrap()
                .starts_with("Environment blocked at \"QA\""),
            "{name}"
        );
        assert!(
            qa_calls(name).iter().all(|c| c["verify"] == false),
            "{name}"
        );
    }
    assert_eq!(
        t("verify_no_shell")["stops"]["environmentBlock"]["itemId"],
        "item two"
    );
    assert_eq!(qa_calls("verify_no_shell").len(), 1, "item one's QA ran");
    assert_eq!(t("verify_no_shell")["items"][0][1], "done");
    assert_eq!(
        t("verify_flat")["stops"]["environmentBlock"]["itemId"],
        Value::Null
    );
    assert_eq!(
        t("verify_no_shell_resume")["snapshots"][1]["status"],
        "paused"
    );
    assert_eq!(t("verify_unresolved")["status"], "completed");
    assert!(
        t("verify_unresolved")["calls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["verify"] == false)
    );
    // Coordinator-owned criteria: unmet pauses item two before its stage
    // runs, again on resume; met puts the coordinator's note on its stages.
    let unmet = t("coordinator_unmet");
    assert_eq!(unmet["status"], "paused");
    assert_eq!(
        unmet["summaryHead"],
        "Coordinator action required at \"Implement\": Coordinator-owned criterion is unmet: visible plan step g01 is done"
    );
    assert_eq!(unmet["stops"]["coordinatorRequest"]["itemId"], "item two");
    assert_eq!(unmet["snapshots"][1]["status"], "paused");
    assert_eq!(
        unmet["snapshots"][1]["calls"],
        unmet["snapshots"][0]["calls"]
    );
    // Failures that pause: the item is not failed, resume runs the attempt.
    for name in ["role_unknown", "worker_interrupted", "quota_paused_resume"] {
        let snaps = &t(name)["snapshots"];
        assert_eq!(snaps[0]["status"], "paused", "{name}");
        assert_eq!(snaps[0]["items"][0][1], "running", "{name}");
        assert_eq!(snaps[1]["status"], "completed", "{name}");
    }
    assert!(
        t("role_unknown")["snapshots"][0]["summaryHead"]
            .as_str()
            .unwrap()
            .starts_with("Paused at \"Implement\": Role 'ghost'")
    );
    assert_eq!(
        t("worker_interrupted")["interruption"]["checkpoint"],
        json!({ "nodeKey": "n1", "itemId": "item one", "attemptId": true })
    );
    // A usage limit asks nobody: the run waits and is due to resume.
    assert!(
        t("quota_paused_resume")["asks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        t("quota_unattended")["stops"]["resumeAfter"],
        "<in an hour>"
    );
    assert_eq!(
        t("quota_paused_resume")["stops"]["providerBlock"]["resetsAt"],
        "2099-01-01T00:00:00.000Z"
    );
    assert_eq!(t("quota_unattended")["status"], "paused");
    assert!(t("quota_unattended")["asks"].as_array().unwrap().is_empty());
    let ro = t("readonly_write_resume");
    assert_eq!(ro["snapshots"][0]["status"], "paused");
    assert_eq!(ro["snapshots"][0]["items"][0][1], "running");
    assert_eq!(ro["stops"]["readOnlyViolation"]["itemId"], "item one");
    assert_eq!(ro["readOnlyVerdict"], Value::Null);
    assert_eq!(ro["stops"]["readOnlyVerdict"], true);
    assert_eq!(ro["snapshots"][1]["status"], "completed");
    assert!(
        ro["calls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["readOnly"] == (c["stage"] == "QA"))
    );
    // Evidence hooks.
    let pre = |n: &str| -> Vec<(bool, String)> {
        t(n)["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e[1] == "pre_verify")
            .map(|e| {
                (
                    e[2].as_bool().unwrap(),
                    e[4]["checkScope"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let head_of = |n: &str| t(n)["summaryHead"].as_str().unwrap().to_owned();
    assert_eq!(t("hooks_pass")["status"], "completed");
    assert_eq!(
        pre("hooks_pass"),
        [
            (true, "item:item two:node:n2".to_owned()),
            (true, "run:final".to_owned())
        ]
    );
    assert!(
        qa_calls("hooks_pass")
            .iter()
            .any(|c| c["hooks"] == true && c["item"] == "item two")
    );
    assert!(
        qa_calls("hooks_pass")
            .iter()
            .all(|c| c["hooks"] == false || c["item"] == "item two")
    );
    assert_eq!(t("hooks_repair")["status"], "completed");
    assert_eq!(
        pre("hooks_repair")
            .iter()
            .map(|(p, _)| *p)
            .collect::<Vec<_>>(),
        [false, true, true]
    );
    assert!(
        t("hooks_repair")["calls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["stage"] == "Implement" && c["hookRepair"] == true)
    );
    assert_eq!(t("hooks_exhausted")["status"], "failed");
    assert!(head_of("hooks_exhausted").starts_with(
        "Pipeline \"hooks_exhausted\" FAILED at \"QA\": the project's evidence hooks still fail after 2 repair attempt(s) (limit 2)"
    ));
    assert_eq!(pre("hooks_exhausted").len(), 3);
    assert_eq!(t("hooks_final_fail")["status"], "failed");
    assert!(head_of("hooks_final_fail").contains("failed when the run was about to complete"));
    assert_eq!(pre("hooks_final_fail"), [(false, "run:final".to_owned())]);
    assert_eq!(t("hooks_no_producer")["status"], "completed");
    assert!(pre("hooks_no_producer").is_empty());
    let invalid = &t("hooks_invalid_final_resume")["snapshots"];
    for snap in invalid.as_array().unwrap() {
        assert_eq!(snap["status"], "paused");
        assert!(
            snap["summaryHead"]
                .as_str()
                .unwrap()
                .contains("End-of-run evidence check: The agent.evidenceHooks setting is invalid")
        );
    }
    assert_eq!(
        invalid[1]["calls"], invalid[0]["calls"],
        "a resume replays no stage"
    );
    assert_eq!(t("coordinator_met")["status"], "completed");
    let noted: Vec<&Value> = t("coordinator_met")["calls"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["coordinator"] == true)
        .collect();
    assert!(
        noted.len() >= 2 && noted.iter().all(|c| c["item"] == "item two"),
        "{noted:?}"
    );
    drop(pool);
}

/// The boot sweep and resume after a crash, Rust alone: a run left
/// `running` with a node mid-flight is paused and re-runs that node once.
#[tokio::test]
#[ignore = "needs Docker"]
async fn reconcile_then_resume_reruns_only_the_interrupted_node() {
    let (_pg, pool) = migrated().await;
    let fx = Fx {
        pool: pool.clone(),
        script: Mutex::new(Script::default()),
        manager: OnceLock::new(),
    };
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    manager.effects().manager.set(Arc::downgrade(&manager)).ok();
    let scenario = json!({ "name": "crash", "template": "walk-loop" });
    let specs: Vec<StageSpec> = templates()["walk-loop"]
        .as_array()
        .unwrap()
        .iter()
        .map(spec)
        .collect();
    let cfg = config(&scenario);
    let run = rust_run(&manager, &json!({ "name": "crash", "template": "walk-loop", "replies": { "QA": [QA_PASS] }, "answers": [], "stopAt": { "QA": 1 } })).await;
    let id = run["pipelineId"].as_str().unwrap();
    // Refused resumes must leave saved state and completed effects untouched.
    let stopped = persisted(&pool, id).await;
    let error = manager
        .resume(&cfg, id, &specs, Some(-1), false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("has no checkpoint"));
    assert_eq!(persisted(&pool, id).await, stopped);
    // Known issue #7 (accepted deviation): a future `resumeAfter` no longer
    // refuses a resume; the resume is the user's override
    // (`pipeline_lanes.rs::a_deferred_item_lets_others_run_and_resume_releases_it_issue7`).
    let (saved_seq, saved_state): (i64, String) = sqlx::query_as("SELECT seq, state::text FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid ORDER BY seq DESC LIMIT 1")
        .bind(id).fetch_one(&pool).await.unwrap();
    sqlx::query("UPDATE pipeline_checkpoints SET state = jsonb_set(state, '{cursor}', '\"\"') WHERE seq = $1")
        .bind(saved_seq).execute(&pool).await.unwrap();
    let error = manager
        .resume(&cfg, id, &specs, None, false)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not hold a readable walk state")
    );
    sqlx::query("UPDATE pipeline_checkpoints SET state = $2::jsonb WHERE seq = $1")
        .bind(saved_seq)
        .bind(saved_state)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(persisted(&pool, id).await, stopped);
    // Simulate a process that died inside item two's QA: status running, node running.
    sqlx::query("UPDATE pipelines SET status = 'running' WHERE id = $1::uuid")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE pipeline_nodes SET status = 'running' WHERE pipeline_id = $1::uuid AND name = 'QA'",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        manager.resume(&cfg, id, &specs, None, false).await.is_err(),
        "a running pipeline is not resumable"
    );
    assert_eq!(manager.reconcile_interrupted().await.unwrap(), 1);
    let after = persisted(&pool, id).await;
    assert_eq!(after["status"], "paused");
    assert_eq!(after["nodes"][3], json!(["QA", 2, "pending"]));
    assert_eq!(manager.reconcile_interrupted().await.unwrap(), 0);
    manager.effects().script.lock().unwrap().calls.clear();
    manager.resume(&cfg, id, &specs, None, false).await.unwrap();
    let calls: Vec<String> = manager
        .effects()
        .script
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|c| {
            format!(
                "{}:{}",
                c["stage"].as_str().unwrap(),
                c["item"].as_str().unwrap_or("-")
            )
        })
        .collect();
    assert_eq!(calls, ["QA:item two"]);
    let done = persisted(&pool, id).await;
    assert_eq!(done["status"], "completed");
    assert_eq!(
        done["items"],
        json!([["item one", "done", ""], ["item two", "done", ""]])
    );
    // Rewind: back to the checkpoint entering item two's Implement re-runs from there.
    let seq: i64 = sqlx::query_scalar(
        "SELECT seq FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid AND node_key = 'n1' ORDER BY seq DESC LIMIT 1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE pipelines SET status = 'paused' WHERE id = $1::uuid")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE plan_items SET status = 'pending' WHERE pipeline_id = $1::uuid AND title = 'item two'").bind(id).execute(&pool).await.unwrap();
    manager.effects().script.lock().unwrap().calls.clear();
    manager
        .resume(&cfg, id, &specs, Some(seq), true)
        .await
        .unwrap();
    let calls: Vec<String> = manager
        .effects()
        .script
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|c| c["stage"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(calls, ["Implement", "QA"]);
    assert_eq!(persisted(&pool, id).await["status"], "completed");
    // User-editable checkpoints can carry a large step counter. The limit
    // must fail the run before another effect, including at u32::MAX.
    for steps in [500_u32, u32::MAX] {
        sqlx::query("UPDATE pipelines SET status = 'paused' WHERE id = $1::uuid")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE pipeline_checkpoints SET state = jsonb_set(state, '{steps}', to_jsonb($2::bigint)) WHERE pipeline_id = $1::uuid AND seq = (SELECT max(seq) FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid)")
            .bind(id).bind(i64::from(steps)).execute(&pool).await.unwrap();
        manager.effects().script.lock().unwrap().calls.clear();
        let result = manager.resume(&cfg, id, &specs, None, false).await.unwrap();
        assert!(result.contains("exceeded 500 node visits"));
        assert_eq!(persisted(&pool, id).await["status"], "failed");
        assert!(manager.effects().script.lock().unwrap().calls.is_empty());
    }
}
