//! `GET /api/digest/away` (src/api/routes/digest.ts) over
//! `collectAwayDigest` / `renderAwayDigest` (src/core/digest/away.ts): what
//! finished, failed or waits on the caller since their last look, read
//! through the personal door (`scopedRepos`, a 500 for a space principal).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use octipus_models::js;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;

use super::notes::rows;
use super::notifications::query_map;
use super::spaces::parse_js_date;
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

/// `MAX_LOOKBACK_MS`: 30 days.
const MAX_LOOKBACK_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const DEFAULT_MS: i64 = 24 * 60 * 60 * 1000;
const SECTION_CAP: i64 = 50;
const WAITING: [&str; 3] = ["paused", "stopped", "awaiting_approval"];

fn ts(col: &str) -> String {
    format!("to_char({col} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')")
}

fn iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `clampSince`: into `[now - 30d, now]`.
fn clamp_since(since: i64, now: i64) -> i64 {
    now.min(since.max(now - MAX_LOOKBACK_MS))
}

/// The personal owner filter (`personalScope().own`) on table `t`: `$1`
/// user, `$2` workspace or null.
fn own(t: &str) -> String {
    format!(
        "{t}.user_id::text = $1
         AND (($2::uuid IS NULL OR {t}.workspace_id = $2::uuid OR {t}.workspace_id IS NULL)
         AND ({t}.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = {t}.workspace_id AND pw.kind = 'personal')))"
    )
}

/// `GET /api/digest/away?since`.
pub(crate) async fn away(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ));
    };
    let q = query_map(raw.as_deref());
    let since_raw = q.get("since").filter(|s| !s.is_empty());
    if since_raw.is_some_and(|s| js::utf16_len(s) > 40) {
        return Err(Failure::Validation("query".into()));
    }
    let now = Utc::now().timestamp_millis();
    let since = match since_raw {
        Some(s) => match parse_js_date(s) {
            #[allow(clippy::cast_possible_truncation)]
            Some(ms) => clamp_since(ms as i64, now),
            None => {
                return Ok(Reply::status(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("Invalid since \"{s}\" — expected an ISO 8601 timestamp") }),
                ));
            }
        },
        None => now - DEFAULT_MS,
    };
    let ws = match &p.workspace {
        Some(Workspace::Shared { .. }) => {
            return Ok(Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Personal repositories reached with a space principal; use contentRepos(principal)" }),
            ));
        }
        Some(Workspace::Personal { id }) => Some(id.clone()),
        None => None,
    };
    let db = state.db()?;
    let (agents, pipelines, jobs, tasks) = collect(db, &user.id, ws.as_deref(), since).await?;
    let at = "timestamptz 'epoch' + $3::bigint * interval '1 millisecond'";
    let unread: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM notifications n WHERE {} AND n.read = false AND n.created_at >= {at}",
        own("n")
    )))
    .bind(&user.id)
    .bind(&ws)
    .bind(since)
    .fetch_one(db)
    .await?;
    let (completed, failed): (Vec<Value>, Vec<Value>) = rows(&agents)?
        .into_iter()
        .partition(|a| a["status"] == "completed");
    let pipelines: Vec<Value> = rows(&pipelines)?
        .into_iter()
        .map(|mut p| {
            let waiting = WAITING.contains(&p["status"].as_str().unwrap_or_default());
            p["waitingOnYou"] = json!(waiting);
            p
        })
        .collect();
    let jobs: Vec<Value> = rows(&jobs)?
        .into_iter()
        .map(|j| {
            let mut o = json!({ "id": j["id"], "kind": j["kind"] });
            if j["kind"] == "agent" && js::truthy(&j["plugin"]) {
                o["plugin"] = j["plugin"].clone();
            }
            for k in ["title", "status", "error", "resultRef", "finishedAt"] {
                o[k] = j[k].clone();
            }
            o
        })
        .collect();
    let tasks = rows(&tasks)?;
    // ponytail: in-process approvals live in the agent service; this process
    // has none pending (as `GET /api/chat/approvals/pending` answers).
    let approvals: Vec<Value> = vec![];
    let empty = completed.len()
        + failed.len()
        + pipelines.len()
        + approvals.len()
        + jobs.len()
        + tasks.len()
        == 0
        && unread == 0;
    let mut d = json!({
        "since": iso(since),
        "until": iso(now),
        "agents": { "completed": completed, "failed": failed },
        "pipelines": pipelines,
        "approvals": approvals,
        "jobs": jobs,
        "tasks": tasks,
        "unreadNotifications": unread,
        "empty": empty,
    });
    d["text"] = json!(render(&d, 5));
    if let Some(saved) = saved(db, &user.id, ws.as_deref(), since).await? {
        d["saved"] = saved;
    }
    Ok(Reply::ok(d))
}

/// Rough minutes a person would have spent on one of each. A guess, and the
/// app says so wherever it shows the total.
const MINUTES_PER_MAIL: i64 = 2;
const MINUTES_PER_DRAFT: i64 = 5;
const MINUTES_PER_DOCUMENT: i64 = 20;

/// What agents did in the window that would have taken the caller time: mail
/// they triaged, drafts they saved and documents they made. `None` when there
/// is nothing to count.
async fn saved(
    db: &sqlx::PgPool,
    uid: &str,
    ws: Option<&str>,
    since: i64,
) -> Result<Option<Value>, Failure> {
    let at = "timestamptz 'epoch' + $3::bigint * interval '1 millisecond'";
    let (mail, drafts, documents): (i64, i64, i64) = sqlx::query_as(AssertSqlSafe(format!(
        "WITH done AS (
           SELECT a.tool_name FROM tool_actions a
            WHERE a.user_id = $1 AND a.status = 'completed' AND a.finished_at >= {at}
              AND EXISTS (SELECT 1 FROM sessions s WHERE s.id::text = a.session_id AND {}))
         SELECT
           (SELECT count(*) FROM email_handled e
             WHERE e.user_id::text = $1 AND e.status = 'handled' AND e.handled_at >= {at}),
           (SELECT count(*) FROM done
             WHERE tool_name IN ('mail__save_mail_draft', 'email-processor__save_reply_draft')),
           (SELECT count(*) FROM done
             WHERE tool_name IN ('documents__export_document', 'artifacts__create_live_artifact',
                                 'notes__write_meeting_note'))",
        own("s")
    )))
    .bind(uid)
    .bind(ws)
    .bind(since)
    .fetch_one(db)
    .await?;
    let minutes =
        mail * MINUTES_PER_MAIL + drafts * MINUTES_PER_DRAFT + documents * MINUTES_PER_DOCUMENT;
    Ok((minutes > 0).then(
        || json!({ "minutes": minutes, "mail": mail, "drafts": drafts, "documents": documents }),
    ))
}

/// The four windowed section reads: agents, pipelines, jobs, tasks (jsonb texts).
async fn collect(
    db: &sqlx::PgPool,
    uid: &str,
    ws: Option<&str>,
    since: i64,
) -> Result<(Vec<String>, Vec<String>, Vec<String>, Vec<String>), Failure> {
    let at = "timestamptz 'epoch' + $3::bigint * interval '1 millisecond'";
    let q = |sql: String| {
        let ws = ws.map(str::to_owned);
        let uid = uid.to_owned();
        async move {
            sqlx::query_scalar::<_, String>(AssertSqlSafe(sql))
                .bind(uid)
                .bind(ws)
                .bind(since)
                .bind(SECTION_CAP)
                .fetch_all(db)
                .await
        }
    };
    Ok(tokio::try_join!(
        q(format!(
            "SELECT json_build_object('id', a.id, 'role', a.role, 'status', a.status, 'error', a.error,
               'durationMs', a.duration_ms, 'finishedAt', {})::text
             FROM agents a WHERE {} AND a.status IN ('completed','failed','stopped') AND a.completed_at >= {at}
             ORDER BY a.completed_at DESC LIMIT $4",
            ts("coalesce(a.completed_at, a.created_at)"),
            own("a")
        )),
        q(format!(
            "SELECT json_build_object('id', p.id, 'title', p.title, 'status', p.status, 'summary', p.summary,
               'changedAt', {})::text
             FROM pipelines p WHERE {} AND p.status IN ('paused','stopped','awaiting_approval','completed','failed')
               AND p.updated_at >= {at}
             ORDER BY p.updated_at DESC LIMIT $4",
            ts("p.updated_at"),
            own("p")
        )),
        q(format!(
            "SELECT json_build_object('id', j.id, 'kind', j.kind, 'plugin', j.payload->>'plugin', 'title', j.title,
               'status', j.status, 'error', j.error, 'resultRef', j.result_ref, 'finishedAt', {})::text
             FROM background_jobs j WHERE {} AND j.status IN ('done','error','interrupted') AND j.updated_at >= {at}
             ORDER BY j.updated_at DESC LIMIT $4",
            ts("coalesce(j.finished_at, j.updated_at)"),
            own("j")
        )),
        q(format!(
            "SELECT json_build_object('id', t.id, 'title', t.title, 'source', t.source, 'createdAt', {})::text
             FROM tasks t WHERE {} AND t.created_at >= {at} AND t.source <> 'user'
             ORDER BY t.created_at DESC LIMIT $4",
            ts("t.created_at"),
            own("t")
        )),
    )?)
}

fn st<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}

/// `s.slice(0, n)` in UTF-16 units.
fn slice(s: &str, n: usize) -> &str {
    &s[..js::utf16_to_byte(s, n)]
}

/// `countBy`: `key ×n`, most first, then by key.
// ponytail: `localeCompare` ordered as plain code points; equal counts of
// keys that differ only in case or accents may order differently.
fn count_by<'a>(items: impl Iterator<Item = &'a Value>, key: impl Fn(&Value) -> String) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for it in items {
        *counts.entry(key(it)).or_default() += 1;
    }
    let mut v: Vec<_> = counts.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.into_iter()
        .map(|(k, n)| if n > 1 { format!("{k} ×{n}") } else { k })
        .collect::<Vec<_>>()
        .join(", ")
}

fn human_duration(ms: Option<f64>) -> String {
    let Some(ms) = ms.filter(|m| *m >= 1000.0) else {
        return String::new();
    };
    #[allow(clippy::cast_possible_truncation)]
    let s = (ms / 1000.0 + 0.5).floor() as i64;
    if s < 60 {
        return format!(" in {s}s");
    }
    let m = s / 60;
    if m < 60 {
        let rest = if s % 60 > 0 {
            format!(" {}s", s % 60)
        } else {
            String::new()
        };
        format!(" in {m}m{rest}")
    } else {
        format!(" in {}h {}m", m / 60, m % 60)
    }
}

/// One section: blank line, heading, the first `cap` items, "…and n more".
fn section(
    lines: &mut Vec<String>,
    cap: usize,
    head: String,
    items: &[Value],
    f: &dyn Fn(&Value) -> String,
) {
    lines.push(String::new());
    lines.push(head);
    for it in items.iter().take(cap) {
        lines.push(f(it));
    }
    if items.len() > cap {
        lines.push(format!("- …and {} more", items.len() - cap));
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// `renderAwayDigest`.
fn render(d: &Value, cap: usize) -> String {
    let arr = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut lines: Vec<String> = vec![];
    let since = st(d, "since").replacen('T', " ", 1);
    lines.push(format!(
        "## While you were away (since {} UTC)",
        slice(&since, 16)
    ));
    if d["empty"] == true {
        lines.push(String::new());
        lines.push("Nothing happened: no runs finished, nothing is waiting on you.".into());
        return lines.join("\n");
    }
    let approvals = arr(&d["approvals"]);
    if !approvals.is_empty() {
        let n = approvals.len();
        section(
            &mut lines,
            cap,
            format!("**Waiting on you — {n} approval{}**", plural(n)),
            &approvals,
            &|a| format!("- {}: {}", st(a, "summary"), st(a, "question")),
        );
    }
    let (waiting, finished): (Vec<Value>, Vec<Value>) = arr(&d["pipelines"])
        .into_iter()
        .partition(|p| p["waitingOnYou"] == true);
    if !waiting.is_empty() {
        section(
            &mut lines,
            cap,
            format!("**Pipelines waiting on you — {}**", waiting.len()),
            &waiting,
            &|p| {
                format!(
                    "- {} ({})",
                    st(p, "title"),
                    st(p, "status").replacen('_', " ", 1)
                )
            },
        );
    }
    let failed = arr(&d["agents"]["failed"]);
    if !failed.is_empty() {
        let n = failed.len();
        section(
            &mut lines,
            cap,
            format!(
                "**Failed — {n} agent{}** ({})",
                plural(n),
                count_by(failed.iter(), |a| st(a, "role").to_owned())
            ),
            &failed,
            &|a| {
                let stopped = if a["status"] == "stopped" {
                    " (stopped)"
                } else {
                    ""
                };
                let err = match a["error"].as_str() {
                    Some(e) if !e.is_empty() => format!(": {}", slice(e, 160)),
                    _ => String::new(),
                };
                format!("- {}{stopped}{err}", st(a, "role"))
            },
        );
    }
    render_rest(d, cap, &arr, &finished, &mut lines);
    lines.join("\n")
}

/// `renderAwayDigest` after the failed agents: failed work, finished
/// pipelines and agents, done work, new to-dos, unread notifications.
fn render_rest(
    d: &Value,
    cap: usize,
    arr: &dyn Fn(&Value) -> Vec<Value>,
    finished: &[Value],
    lines: &mut Vec<String>,
) {
    let (jobs_done, jobs_failed): (Vec<Value>, Vec<Value>) = arr(&d["jobs"])
        .into_iter()
        .partition(|j| j["status"] == "done");
    if !jobs_failed.is_empty() {
        section(
            lines,
            cap,
            format!(
                "**Background work failed — {}** ({})",
                jobs_failed.len(),
                count_by(jobs_failed.iter(), |j| st(j, "kind").to_owned())
            ),
            &jobs_failed,
            &|j| {
                let tail = if j["status"] == "interrupted" {
                    " (interrupted by a restart)".to_owned()
                } else {
                    match j["error"].as_str() {
                        Some(e) if !e.is_empty() => format!(": {}", slice(e, 160)),
                        _ => String::new(),
                    }
                };
                format!("- {}: {}{tail}", st(j, "kind"), slice(st(j, "title"), 80))
            },
        );
    }
    if !finished.is_empty() {
        section(
            lines,
            cap,
            format!("**Pipelines — {}**", finished.len()),
            finished,
            &|p| {
                let sum = match p["summary"].as_str() {
                    Some(s) if !s.is_empty() => format!(" — {}", slice(s, 160)),
                    _ => String::new(),
                };
                format!("- {}: {}{sum}", st(p, "title"), st(p, "status"))
            },
        );
    }
    let completed = arr(&d["agents"]["completed"]);
    if !completed.is_empty() {
        let n = completed.len();
        section(
            lines,
            cap,
            format!(
                "**Finished — {n} agent{}** ({})",
                plural(n),
                count_by(completed.iter(), |a| st(a, "role").to_owned())
            ),
            &completed,
            &|a| {
                format!(
                    "- {}{}",
                    st(a, "role"),
                    human_duration(a["durationMs"].as_f64())
                )
            },
        );
    }
    if !jobs_done.is_empty() {
        section(
            lines,
            cap,
            format!(
                "**Background work — {}** ({})",
                jobs_done.len(),
                count_by(jobs_done.iter(), |j| st(j, "kind").to_owned())
            ),
            &jobs_done,
            &|j| format!("- {}: {}", st(j, "kind"), slice(st(j, "title"), 80)),
        );
    }
    let tasks = arr(&d["tasks"]);
    if !tasks.is_empty() {
        section(
            lines,
            cap,
            format!(
                "**New to-dos for you — {}** ({})",
                tasks.len(),
                count_by(tasks.iter(), |t| format!("from {}", st(t, "source")))
            ),
            &tasks,
            &|t| format!("- {}", st(t, "title")),
        );
    }
    let unread = d["unreadNotifications"].as_u64().unwrap_or(0);
    if unread > 0 {
        lines.push(String::new());
        lines.push(format!(
            "{unread} new unread notification{} in the inbox.",
            if unread == 1 { "" } else { "s" }
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_and_renders_like_node() {
        let now = 100 * MAX_LOOKBACK_MS;
        assert_eq!(clamp_since(0, now), now - MAX_LOOKBACK_MS);
        assert_eq!(clamp_since(now + 5, now), now);
        assert_eq!(human_duration(Some(999.0)), "");
        assert_eq!(human_duration(Some(1500.0)), " in 2s");
        assert_eq!(human_duration(Some(125_000.0)), " in 2m 5s");
        assert_eq!(human_duration(Some(120_000.0)), " in 2m");
        assert_eq!(human_duration(Some(3_720_000.0)), " in 1h 2m");
        let empty = json!({"since": "2026-12-01T10:20:30.000Z", "empty": true});
        assert_eq!(
            render(&empty, 5),
            "## While you were away (since 2026-12-01 10:20 UTC)\n\nNothing happened: no runs finished, nothing is waiting on you."
        );
        let agents: Vec<Value> = (0..7)
            .map(|i| json!({"role": if i % 2 == 0 { "coder" } else { "qa" }, "status": "completed", "durationMs": 61_000}))
            .collect();
        let d = json!({
            "since": "2026-12-01T10:20:30.000Z", "empty": false,
            "agents": {"completed": agents, "failed": [{"role": "x", "status": "stopped", "error": null}]},
            "pipelines": [{"title": "P", "status": "awaiting_approval", "waitingOnYou": true}],
            "jobs": [{"kind": "agent", "title": "J", "status": "interrupted"}],
            "tasks": [], "approvals": [], "unreadNotifications": 1,
        });
        let text = render(&d, 5);
        assert!(text.contains("**Pipelines waiting on you — 1**\n- P (awaiting approval)"));
        assert!(text.contains("**Failed — 1 agent** (x)\n- x (stopped)"));
        assert!(text.contains("- agent: J (interrupted by a restart)"));
        assert!(text.contains("**Finished — 7 agents** (coder ×4, qa ×3)\n- coder in 1m 1s"));
        assert!(text.contains("- …and 2 more"));
        assert!(text.ends_with("1 new unread notification in the inbox."));
    }
}
