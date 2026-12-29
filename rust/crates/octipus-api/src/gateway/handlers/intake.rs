//! `/intake` (src/core/commands/plan.ts): the project intake questionnaire.
//!
//! State is Node's: `context.activeCommand = "intake"` while it runs and
//! `context.planningState` for the answers, so it survives a restart and
//! `/clear` drops it. The turn service reads it before the turn lane (as it
//! does for every command), so an answer is never a model turn. At the end a
//! brief is compiled by the `everyday` lane's model (a fixed one when none can
//! answer) and left in `planningState.brief`; "go" then runs it as the next turn.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use octipus_agent::ChatModel;
use octipus_agent::service::commands::COMMANDS;
use octipus_models::registry::{ModelRegistry, UsageCall};
use octipus_models::resolve::{Requester, resolve_by_topic};
use octipus_models::workspace::ResolveError;
use octipus_models::{Message, Request};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::agent_host::chosen_row;
use crate::pipeline::js_trim;

#[derive(Deserialize)]
struct Data {
    areas: Vec<String>,
    questions: HashMap<String, Vec<String>>,
}

/// `AREAS` and `AREA_QUESTIONS`, verbatim from plan.ts.
static DATA: LazyLock<Data> = LazyLock::new(|| {
    serde_json::from_str(include_str!("intake.json")).unwrap_or_else(|_| unreachable!())
});

#[derive(Serialize, Deserialize)]
struct Answer {
    question: String,
    #[serde(rename = "answer")]
    reply: String,
    step: usize,
}

/// `PlanningState`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
    active: bool,
    step: usize,
    area: Option<String>,
    answers: Vec<Answer>,
    brief: Option<String>,
    created_at: String,
}

enum Next {
    Reply(String),
    Compile,
}

fn questions(area: Option<&str>) -> &'static [String] {
    let q = &DATA.questions;
    area.and_then(|a| q.get(a))
        .or_else(|| q.get("Other"))
        .map_or(&[], Vec::as_slice)
}

/// JS `parseInt(s, 10)` for the digits an area number is made of.
fn parse_int(s: &str) -> Option<usize> {
    let d: String = s
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    d.parse().ok()
}

impl State {
    /// One answer (`execute` of plan.ts after the first call).
    fn advance(&mut self, input: &str) -> Next {
        static NO: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(no|nope|nah|nothing|that'?s? ?(all|it)|done|finish|finalize)$")
                .unwrap_or_else(|_| unreachable!())
        });
        let areas = &DATA.areas;
        if self.step == 0 {
            let low = input.to_lowercase();
            let area = parse_int(input)
                .filter(|n| (1..=areas.len()).contains(n))
                .map(|n| &areas[n - 1])
                .or_else(|| areas.iter().find(|a| a.to_lowercase() == low))
                .or_else(|| areas.iter().find(|a| a.to_lowercase().contains(&low)));
            let Some(area) = area else {
                return Next::Reply(format!(
                    "I didn't recognize that area. Please pick a number (1-{}) or type the area name.",
                    areas.len()
                ));
            };
            self.area = Some(area.clone());
            self.step = 1;
            let qs = questions(self.area.as_deref());
            return Next::Reply(format!(
                "**Area: {area}**\n\n_Question 1 of {}_ — Send `/cancel` at any time to abort.\n\n{}",
                qs.len(),
                qs[0]
            ));
        }
        let qs = questions(self.area.as_deref());
        if self.step - 1 < qs.len() {
            self.answers.push(Answer {
                question: qs[self.step - 1].clone(),
                reply: input.to_owned(),
                step: self.step,
            });
            self.step += 1;
            return Next::Reply(match qs.get(self.step - 1) {
                Some(q) => format!("_Question {} of {}_\n\n{q}", self.step, qs.len()),
                None => "Anything else you'd like to add? (Type your details, or say **no** to finalize)".into(),
            });
        }
        if NO.is_match(input) {
            return Next::Compile;
        }
        self.answers.push(Answer {
            question: "Additional details".into(),
            reply: input.to_owned(),
            step: self.step,
        });
        self.step += 1;
        Next::Reply("Got it. Anything else? (say **no** to finalize)".into())
    }

    /// The first line of each question, with its answer.
    fn pairs(&self) -> Vec<(&str, &str)> {
        self.answers
            .iter()
            .map(|a| {
                (
                    a.question.split('\n').next().unwrap_or_default(),
                    a.reply.as_str(),
                )
            })
            .collect()
    }

    /// `fallbackBrief`: an object keyed by question, so a repeat keeps its
    /// first place and its last answer.
    fn fallback_brief(&self) -> String {
        let mut rows: Vec<(&str, &str)> = Vec::new();
        for (q, a) in self.pairs() {
            match rows.iter_mut().find(|r| r.0 == q) {
                Some(r) => r.1 = a,
                None => rows.push((q, a)),
            }
        }
        let mut out = vec![
            format!(
                "## Project Brief — {}",
                self.area.as_deref().unwrap_or("null")
            ),
            String::new(),
            "### Summary".into(),
        ];
        out.extend(rows.iter().map(|(q, a)| format!("- **{q}**: {a}")));
        out.join("\n")
    }
}

const BRIEF_SYSTEM: &str = "You are a professional project planner. Compile the user's answers into a clear, structured project brief in markdown.

Use these sections:
## Goal
One paragraph summarizing what the project aims to achieve and why.

## Scope
Bullet list of what's included (and notable exclusions if any).

## Target Audience
Who this is for and their key characteristics.

## Key Requirements
Numbered list of the most important features, deliverables, or outcomes.

## Technical Approach
Recommended technologies, tools, or methods based on the answers. If the user didn't specify preferences, recommend appropriate options with brief justification.

## Integrations & Dependencies
External services, systems, or resources needed. Write \"None identified\" if not applicable.

## Success Criteria
How to measure if the project is complete and successful.

## Estimated Phases
Break the project into 3-5 high-level phases with brief descriptions.

Rules:
- Be specific and actionable, not vague
- Base everything on the user's actual answers — do NOT invent requirements
- If the user was vague on something, note it as \"To be determined\" rather than guessing
- Use professional but accessible language
- Keep it concise — each section should be 2-5 bullet points or 1-3 sentences";

/// `compileBrief`: the chat's `/model`, else the `everyday` lane's model, else
/// the fixed brief.
async fn compile_brief(
    app: &Arc<AppState>,
    db: &PgPool,
    session: &str,
    user: &str,
    s: &State,
) -> String {
    let workspace = match crate::workspace_project::of_session(db, session).await {
        Ok(w) => w,
        Err(err) => return format!("The brief could not be written: {err}"),
    };
    let who = Requester {
        user_id: Some(user),
        workspace: workspace.as_deref(),
        role: Some("general"),
        ..Requester::default()
    };
    let registry = ModelRegistry::new(db.clone());
    // A CLI row answers through KeyedProvider's tool-less one-shot; a vendor
    // with no tool-less mode errors and falls back below.
    let routed = match chosen_row(app, &registry, who, user, session).await {
        Ok(Some(row)) => Ok(Some(row)),
        Err(err) => {
            tracing::warn!(%err, "Failed to compile brief with LLM, using fallback");
            return s.fallback_brief();
        }
        Ok(None) => resolve_by_topic(&registry, &|_| false, who, "everyday", false, true).await,
    };
    let row = match routed {
        Ok(Some(r)) => r,
        Ok(_) => return s.fallback_brief(),
        // The owner chose a model: say that it did not write this.
        Err(ResolveError::Workspace(why)) => return format!("{why}\n\n{}", s.fallback_brief()),
        Err(err) => {
            tracing::warn!(%err, "Failed to compile brief with LLM, using fallback");
            return s.fallback_brief();
        }
    };
    let qa = s
        .pairs()
        .iter()
        .map(|(q, a)| format!("**Q:** {q}\n**A:** {a}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let req = Request {
        model: row.model_id.clone(),
        messages: vec![
            Message::system(BRIEF_SYSTEM.to_owned()),
            Message::user(format!(
                "Project area: {}\n\nPlanning answers:\n{qa}\n\nCompile this into a structured project brief.",
                s.area.as_deref().unwrap_or("null")
            )),
        ],
        temperature: Some(0.3),
        max_tokens: Some(2048),
        user_id: Some(user.to_owned()),
        ..Request::default()
    };
    let done = match crate::agent_host::KeyedProvider::new(app, row.clone())
        .in_session(session)
        .complete(&req)
        .await
    {
        Ok(d) => d,
        Err(err) => {
            tracing::warn!(err = %err.message, "Failed to compile brief with LLM, using fallback");
            return s.fallback_brief();
        }
    };
    let u = &done.usage;
    let logged = registry
        .log_usage_with_cost(
            &UsageCall {
                user_id: user,
                model_name: &row.name,
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                provider: Some(&row.provider),
                lookup_by_model_id: false,
            },
            octipus_models::UsageOptions {
                cached_input_tokens: u.cache_read_tokens,
                cache_creation_tokens: Some(u.cache_creation_tokens),
                reported_cost: u.reported_cost.map(|c| json!(c)),
                usage_available: Some(u.available),
                ..Default::default()
            },
        )
        .await;
    if let Err(err) = logged {
        tracing::error!(%err, "Usage persistence failed");
    }
    let brief = js_trim(&done.content);
    if brief.is_empty() {
        tracing::warn!("LLM returned empty brief, using fallback");
        return s.fallback_brief();
    }
    brief.to_owned()
}

/// `context = (context - drop) || patch`.
async fn save(
    db: &PgPool,
    session: &str,
    user: &str,
    drop: &[&str],
    patch: &Value,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE sessions SET context = (coalesce(context, '{}'::jsonb) - $2::text[]) || $3::jsonb, updated_at = now()
          WHERE id = $1::uuid AND user_id = $4::uuid",
    )
    .bind(session)
    .bind(drop)
    .bind(patch.to_string())
    .bind(user)
    .execute(db)
    .await
    .map(|_| ())
    .map_err(|e| format!("Error executing /intake: {e}"))
}

/// The first call: arm the command and list the areas.
pub(super) async fn start(db: &PgPool, session: &str, user: &str) -> String {
    let s = State {
        active: true,
        step: 0,
        area: None,
        answers: Vec::new(),
        brief: None,
        created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    };
    if let Err(e) = save(
        db,
        session,
        user,
        &[],
        &json!({"activeCommand": "intake", "planningState": s}),
    )
    .await
    {
        return e;
    }
    let areas: Vec<String> = DATA
        .areas
        .iter()
        .enumerate()
        .map(|(i, a)| format!("{}. {a}", i + 1))
        .collect();
    format!(
        "**Let's plan your project!**\n\nWhat area is your project in?\n\n{}\n\nReply with a number or type the area name. Send `/cancel` to abort.",
        areas.join("\n")
    )
}

/// [`step_locked`] under the session's conversation lock, so two quick answers
/// (or an answer and `/cancel`) never read the same state. A running turn
/// holds that lock: without an active `/intake`, and for `/stop` and the other
/// session controls, nothing waits for it. They are how that turn is stopped.
pub(super) async fn step(
    app: &Arc<AppState>,
    db: &PgPool,
    session: &str,
    user: &str,
    input: &str,
) -> Option<String> {
    // A running turn holds the conversation: only a message for the
    // questionnaire may wait for it, or `/stop` would run after the answer.
    if context(db, session, user).await?["activeCommand"] != "intake" || other_command(input) {
        return None;
    }
    octipus_agent::session_compaction::with_session_conversation(
        session,
        step_locked(app, db, session, user, input),
    )
    .await
}

/// The session's stored context.
async fn context(db: &PgPool, session: &str, user: &str) -> Option<Value> {
    let text: Option<String> = sqlx::query_scalar(
        "SELECT coalesce(context, '{}'::jsonb)::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(session)
    .bind(user)
    .fetch_optional(db)
    .await
    .ok()?;
    serde_json::from_str(&text?).ok()
}

/// A known slash command that is not the questionnaire's: it runs as usual.
fn other_command(input: &str) -> bool {
    js_trim(input)
        .strip_prefix('/')
        .and_then(|t| t.split_whitespace().next())
        .map(str::to_lowercase)
        .is_some_and(|name| name != "intake" && COMMANDS.iter().any(|(n, _)| *n == name))
}

/// `handleCommand`'s branch for an active `/intake`: `None` when it is no
/// longer active.
async fn step_locked(
    app: &Arc<AppState>,
    db: &PgPool,
    session: &str,
    user: &str,
    input: &str,
) -> Option<String> {
    let ctx = context(db, session, user).await?;
    if ctx["activeCommand"] != "intake" {
        return None;
    }
    let t = js_trim(input);
    if t.eq_ignore_ascii_case("/cancel") {
        let done = save(
            db,
            session,
            user,
            &["activeCommand", "planningState"],
            &json!({}),
        )
        .await;
        return Some(done.map_or_else(|e| e, |()| "Command cancelled.".into()));
    }
    if t.starts_with('/') {
        let cmd = t.split_whitespace().next().unwrap_or(t);
        let name = cmd[1..].to_lowercase();
        if name != "intake" {
            return Some(format!(
                "Unknown command: `{cmd}`. Type `/help` to see available commands.\n\n_Note: `/intake` is still active. Send `/cancel` to abort it._"
            ));
        }
    }
    let mut s: State = serde_json::from_value(ctx["planningState"].clone()).ok()?;
    let reply = match s.advance(t) {
        Next::Reply(r) => {
            let done = save(db, session, user, &[], &json!({"planningState": s})).await;
            return Some(done.map_or_else(|e| e, |()| r));
        }
        // ponytail: no "working on the brief" notice (no notify channel here); it arrives with the brief.
        Next::Compile => compile_brief(app, db, session, user, &s).await,
    };
    let patch = json!({"planningState": {"brief": reply, "active": false, "executed": false}});
    if let Err(e) = save(db, session, user, &["activeCommand"], &patch).await {
        return Some(e);
    }
    Some(format!(
        "**Project Brief**\n\n{reply}\n\n---\nReply **go** to start executing this plan, or continue chatting to refine it."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(n: Next) -> String {
        match n {
            Next::Reply(r) => r,
            Next::Compile => "compile".into(),
        }
    }

    #[test]
    fn questionnaire_runs_to_the_brief() {
        let mut s = State {
            active: true,
            step: 0,
            area: None,
            answers: vec![],
            brief: None,
            created_at: String::new(),
        };
        assert!(reply(s.advance("zzz")).starts_with("I didn't recognize that area"));
        assert!(reply(s.advance("11")).starts_with("**Area: Other**"));
        for i in 2..=5 {
            assert!(
                reply(s.advance(&format!("a{i}"))).starts_with(&format!("_Question {i} of 5_"))
            );
        }
        assert!(reply(s.advance("last")).starts_with("Anything else"));
        assert!(reply(s.advance("one more")).starts_with("Got it"));
        assert_eq!(reply(s.advance("No")), "compile");
        assert_eq!(s.answers.len(), 6);
        let brief = s.fallback_brief();
        assert!(brief.starts_with("## Project Brief — Other"));
        assert!(brief.contains("- **Additional details**: one more"));
        // a name picks an area too
        let mut t = State {
            active: true,
            step: 0,
            area: None,
            answers: vec![],
            brief: None,
            created_at: String::new(),
        };
        assert!(reply(t.advance("dev")).starts_with("**Area: Development**"));
    }
}

#[cfg(test)]
mod protected_run_tests {
    use super::*;
    use crate::run_protection_tests::{USER, rig};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_brief_of_a_protected_chat_does_not_reach_a_remote_model() {
        let rig = rig(false).await;
        let session = rig.session(4).await;
        let state = State {
            active: true,
            step: 1,
            area: None,
            answers: Vec::new(),
            brief: None,
            created_at: String::new(),
        };
        let brief = compile_brief(&rig.state, &rig.db, &session, USER, &state).await;
        assert_eq!(rig.hits(), 0, "{brief}");
    }
}
