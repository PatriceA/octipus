//! The calendar feed (plan item C7): an iCalendar file of the user's dated
//! to-dos, goals and scheduled runs that a calendar app subscribes to, at
//! `GET /api/feeds/calendar/{token}.ics`, and `/api/me/calendar-feed`, where
//! the user makes and removes that link.
//!
//! The link is the only credential: whoever has it can read the titles and
//! times in the feed. Only the token's hash is stored, so the link is shown
//! once; making a new one ends the old one.
//!
//! The feed covers the owner's personal workspaces. Spaces are left out: a
//! link would keep giving a space's content to someone who has since left it.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;

use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Days, NaiveDate, TimeDelta, Utc};
use octipus_agent::session_workspace::OPENABLE;
use octipus_models::js;
use octipus_security::crypto::{base64url, random_bytes, sha256_hex};
use octipus_tools::cron_date::next_cron_after;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};

const PATH: &str = "/api/feeds/calendar/";
/// Goals at this protection level or higher, or labelled secret, keep their
/// titles out of the feed (`external_chats_allowed`, the rule for sending a
/// goal's words to another service).
const PROTECTED: i32 = 3;
/// A schedule's runs are listed this far ahead, while there are at most
/// [`MAX_RUNS`] of them; one that runs more often shows its next run only.
const RUN_DAYS: i64 = 31;
const MAX_RUNS: usize = 32;

fn signed_in(p: &Principal) -> Result<&str, Reply> {
    p.user.as_ref().map(|u| u.id.as_str()).ok_or_else(|| {
        Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        )
    })
}

/// The link reads the user's data with no sign-in, so only the user in person
/// makes or removes it: not an API token, an agent or an admin acting as them.
fn in_person(p: &Principal) -> Result<&str, Reply> {
    let user = signed_in(p)?;
    if p.is_in_person_write() {
        return Ok(user);
    }
    Err(Reply::status(
        StatusCode::FORBIDDEN,
        json!({ "error": "Sign in to the app to change the calendar link" }),
    ))
}

/// `GET /api/me/calendar-feed`: whether a link exists, and when it was made
/// and last read. The link itself cannot be read back.
pub(crate) async fn status(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = match signed_in(&p) {
        Ok(user) => user,
        Err(reply) => return Ok(reply),
    };
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        r#"SELECT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
                  to_char(last_read_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
             FROM calendar_feeds WHERE user_id = $1::uuid"#,
    )
    .bind(user)
    .fetch_optional(state.db()?)
    .await?;
    let (created, read) = row.map_or((None, None), |(c, r)| (Some(c), r));
    Ok(Reply::ok(json!({
        "active": created.is_some(),
        "createdAt": created,
        "lastReadAt": read,
    })))
}

/// `POST /api/me/calendar-feed`: a new link, ending any earlier one.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = match in_person(&p) {
        Ok(user) => user,
        Err(reply) => return Ok(reply),
    };
    let token = base64url(&random_bytes::<32>().map_err(|e| Failure::internal(e.to_string()))?);
    sqlx::query(
        "INSERT INTO calendar_feeds (user_id, token_hash) VALUES ($1::uuid, $2)
         ON CONFLICT (user_id) DO UPDATE
           SET token_hash = excluded.token_hash, created_at = now(), last_read_at = NULL",
    )
    .bind(user)
    .bind(sha256_hex(token.as_bytes()))
    .execute(state.db()?)
    .await?;
    let path = format!("{PATH}{token}.ics");
    // The install's public address when it has one; else the app builds the
    // link from the address it reaches the API at.
    let url = public_url(&state)
        .await
        .map(|base| format!("{}{path}", base.trim_end_matches('/')));
    Ok(Reply::ok(json!({ "path": path, "url": url })))
}

/// The address the app is reached at from outside, when one is set.
pub(crate) async fn public_url(state: &AppState) -> Option<String> {
    let native = state.native.as_ref()?;
    let settings = native.settings().current().await;
    settings
        .and_then(|s| s.service.get("oauth.publicUrl").cloned())
        .filter(js::truthy)
        .and_then(|v| v.as_str().map(str::to_owned))
        .or_else(|| native.settings().env().get("PUBLIC_URL").cloned())
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
}

/// `DELETE /api/me/calendar-feed`: the link stops working.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = match in_person(&p) {
        Ok(user) => user,
        Err(reply) => return Ok(reply),
    };
    sqlx::query("DELETE FROM calendar_feeds WHERE user_id = $1::uuid")
        .bind(user)
        .execute(state.db()?)
        .await?;
    Ok(Reply::ok(json!({ "success": true })))
}

/// `GET /api/feeds/calendar/{token}.ics`. A link that was never made, was
/// removed or belongs to a disabled account is the same 404.
pub(crate) async fn feed(
    State(state): State<Arc<AppState>>,
    Path(file): Path<String>,
) -> Result<Response, Failure> {
    let not_found =
        || Reply::status(StatusCode::NOT_FOUND, json!({ "error": "Not found" })).into_response();
    let token = file.strip_suffix(".ics").unwrap_or(&file);
    if token.len() != 43
        || !token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Ok(not_found());
    }
    let db = state.db()?;
    let user: Option<String> = sqlx::query_scalar(
        "UPDATE calendar_feeds f SET last_read_at = now() FROM users u
          WHERE f.token_hash = $1 AND u.id = f.user_id AND u.is_active AND u.kind = 'local'
          RETURNING f.user_id::text",
    )
    .bind(sha256_hex(token.as_bytes()))
    .fetch_optional(db)
    .await?;
    let Some(user) = user else {
        return Ok(not_found());
    };
    let now = Utc::now();
    let body = calendar(&entries(db, &user, now).await?, now);
    let mut res = Response::new(Body::from(body));
    for (name, value) in [
        (header::CONTENT_TYPE, "text/calendar; charset=utf-8"),
        (
            header::CONTENT_DISPOSITION,
            "inline; filename=\"octipus.ics\"",
        ),
        (header::CACHE_CONTROL, "private, no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        res.headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    Ok(res)
}

#[derive(Debug, PartialEq, Eq)]
enum When {
    /// An instant, in epoch milliseconds.
    At(i64),
    /// A whole day.
    Day(NaiveDate),
}

#[derive(Debug)]
struct Entry {
    uid: String,
    summary: String,
    description: Option<&'static str>,
    when: When,
}

/// A due date saved as the last millisecond of a minute means "that day"
/// (`isAllDayDue`).
fn due(ms: i64, day: &str) -> When {
    match NaiveDate::parse_from_str(day, "%Y-%m-%d") {
        Ok(day) if ms.rem_euclid(60_000) == 59_999 => When::Day(day),
        _ => When::At(ms),
    }
}

/// Whether the flow label in `column` says secret.
fn secret(column: &str) -> String {
    format!("coalesce({column} ->> 'secret', '') NOT IN ('', 'false', '0')")
}

/// `workspace_id` is none, or a personal workspace of the user `$1`.
fn personal(column: &str) -> String {
    format!(
        "({column} IS NULL OR EXISTS (SELECT 1 FROM workspaces w WHERE w.id = {column}
           AND w.archived_at IS NULL AND w.kind = 'personal' AND {OPENABLE}))"
    )
}

#[derive(sqlx::FromRow)]
struct Goal {
    id: String,
    title: String,
    state: String,
    hidden: bool,
    task_id: Option<String>,
    due_ms: Option<i64>,
    due_day: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Todo {
    id: String,
    title: String,
    due_ms: Option<i64>,
    due_day: Option<String>,
    in_my_day: bool,
}

#[derive(sqlx::FromRow)]
struct Schedule {
    id: String,
    name: String,
    next_ms: i64,
    trigger_config: String,
    max_executions: Option<i32>,
    execution_count: i32,
}

async fn entries(db: &PgPool, user: &str, now: DateTime<Utc>) -> Result<Vec<Entry>, sqlx::Error> {
    let tz = octipus_memory::timezone::owner_timezone(db, user).await;
    let today: String = sqlx::query_scalar("SELECT ($1::timestamptz AT TIME ZONE $2)::date::text")
        .bind(now.to_rfc3339())
        .bind(&tz)
        .fetch_one(db)
        .await?;
    let today =
        NaiveDate::parse_from_str(&today, "%Y-%m-%d").map_err(|e| sqlx::Error::Decode(e.into()))?;
    let mut entries = vec![];
    let goals = goal_entries(db, user, &tz, today, &mut entries).await?;
    todo_entries(db, user, &tz, today, now, &goals, &mut entries).await?;
    schedule_entries(db, user, &mut entries).await?;
    Ok(entries)
}

/// What the goals say about their own to-dos.
#[derive(Default)]
struct GoalTasks {
    /// To-dos of protected goals: they carry the goal's title.
    protected: HashSet<String>,
    /// To-dos already listed as their goal, on their due date.
    listed: HashSet<String>,
}

async fn goal_entries(
    db: &PgPool,
    user: &str,
    tz: &str,
    today: NaiveDate,
    entries: &mut Vec<Entry>,
) -> Result<GoalTasks, sqlx::Error> {
    // A goal's stored level and label are raised to its conversations' only
    // when the goal is next opened (`protect`), so both are read here.
    let goals: Vec<Goal> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT g.id::text AS id, g.title, g.state, g.task_id::text AS task_id,
                (greatest(g.protection_level, src.level) >= {PROTECTED} OR src.secret OR {}) AS hidden,
                floor(extract(epoch FROM t.due_at) * 1000)::bigint AS due_ms,
                (t.due_at AT TIME ZONE $2)::date::text AS due_day
           FROM companion_goals g
          CROSS JOIN LATERAL (
                SELECT coalesce(max(se.protection_level), 1) AS level,
                       coalesce(bool_or({}), false) AS secret
                  FROM sessions se
                 WHERE se.user_id = g.user_id
                   AND (se.id = g.work_plan_session_id OR se.id = g.source_session_id
                     OR se.id IN (SELECT l.session_id FROM companion_session_links l
                                   WHERE l.goal_id = g.id))) src
           LEFT JOIN tasks t ON t.id = g.task_id AND t.user_id = g.user_id
            AND t.status IN ('open', 'in_progress')
          WHERE g.user_id = $1::uuid AND {}
          ORDER BY g.created_at, g.id",
        secret("g.flow_label"),
        secret("se.flow_label"),
        personal("g.workspace_id")
    )))
    .bind(user)
    .bind(tz)
    .fetch_all(db)
    .await?;
    let mut tasks = GoalTasks::default();
    for g in goals {
        if g.hidden
            && let Some(task) = &g.task_id
        {
            tasks.protected.insert(task.clone());
        }
        if matches!(g.state.as_str(), "completed" | "cancelled") {
            continue;
        }
        let title = if g.hidden { "Protected goal" } else { &g.title };
        if let (Some(ms), Some(day)) = (g.due_ms, &g.due_day) {
            entries.push(Entry {
                uid: format!("goal-{}", g.id),
                summary: format!("Goal: {title}"),
                description: None,
                when: due(ms, day),
            });
            tasks.listed.extend(g.task_id.clone());
        }
        if g.state == "needs_decision" {
            entries.push(Entry {
                uid: format!("goal-{}-needs-you", g.id),
                summary: format!("Needs you: {title}"),
                description: Some("This goal waits for your decision."),
                when: When::Day(today),
            });
        }
    }
    Ok(tasks)
}

async fn todo_entries(
    db: &PgPool,
    user: &str,
    tz: &str,
    today: NaiveDate,
    now: DateTime<Utc>,
    goals: &GoalTasks,
    entries: &mut Vec<Entry>,
) -> Result<(), sqlx::Error> {
    let todos: Vec<Todo> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT t.id::text AS id, t.title,
                floor(extract(epoch FROM t.due_at) * 1000)::bigint AS due_ms,
                (t.due_at AT TIME ZONE $2)::date::text AS due_day,
                coalesce(s.my_day_on = $3::date, false) AS in_my_day
           FROM tasks t
           LEFT JOIN task_user_state s ON s.task_id = t.id AND s.user_id = t.user_id
          WHERE t.user_id = $1::uuid AND t.status IN ('open', 'in_progress') AND {}
            AND (t.due_at BETWEEN $4::timestamptz - interval '90 days'
                              AND $4::timestamptz + interval '366 days'
                 OR s.my_day_on = $3::date)
          ORDER BY t.due_at NULLS FIRST, t.id
          LIMIT 1000",
        personal("t.workspace_id")
    )))
    .bind(user)
    .bind(tz)
    .bind(today.to_string())
    .bind(now.to_rfc3339())
    .fetch_all(db)
    .await?;
    for t in todos {
        let title = if goals.protected.contains(&t.id) {
            "Protected goal".to_owned()
        } else {
            t.title
        };
        let dated = t.due_ms.zip(t.due_day.as_deref());
        // In My Day and not on today or earlier by its date: shown today too,
        // as the Today page shows it.
        if t.in_my_day && dated.is_none_or(|(_, day)| day > today.to_string().as_str()) {
            entries.push(Entry {
                uid: format!("task-{}-my-day-{today}", t.id),
                summary: title.clone(),
                description: Some("In My Day."),
                when: When::Day(today),
            });
        }
        if let Some((ms, day)) = dated
            && !goals.listed.contains(&t.id)
        {
            entries.push(Entry {
                uid: format!("task-{}", t.id),
                summary: title,
                description: None,
                when: due(ms, day),
            });
        }
    }
    Ok(())
}

async fn schedule_entries(
    db: &PgPool,
    user: &str,
    entries: &mut Vec<Entry>,
) -> Result<(), sqlx::Error> {
    let schedules: Vec<Schedule> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT h.id::text AS id, h.name,
                floor(extract(epoch FROM h.next_run_at) * 1000)::bigint AS next_ms,
                coalesce(h.trigger_config, '{{}}')::text AS trigger_config,
                h.max_executions, h.execution_count
           FROM hooks h
          WHERE h.user_id = $1::uuid AND h.trigger = 'schedule' AND h.is_enabled
            AND h.next_run_at IS NOT NULL AND {}
            -- One that has used its runs keeps a next_run_at but never fires.
            AND (h.max_executions IS NULL OR h.max_executions <= 0
              OR h.execution_count < h.max_executions)
          ORDER BY h.next_run_at, h.id
          LIMIT 200",
        personal("h.workspace_id")
    )))
    .bind(user)
    .fetch_all(db)
    .await?;
    for s in schedules {
        let (runs, often) = runs(&s);
        for at in runs {
            entries.push(Entry {
                uid: format!("run-{}-{}", s.id, at.timestamp()),
                summary: format!("Scheduled: {}", s.name),
                description: often.then_some("Runs often: only the next run is shown."),
                when: When::At(at.timestamp_millis()),
            });
        }
    }
    Ok(())
}

/// The runs to list for a schedule, by the scheduler's own next-run rule, and
/// whether they were cut to the next one because there are too many.
fn runs(s: &Schedule) -> (Vec<DateTime<Utc>>, bool) {
    let Some(first) = DateTime::from_timestamp_millis(s.next_ms) else {
        return (vec![], false);
    };
    let config: Value = serde_json::from_str(&s.trigger_config).unwrap_or(Value::Null);
    let cron = config.get("cronExpression").and_then(Value::as_str);
    let left = s
        .max_executions
        .filter(|max| *max > 0)
        .map(|max| usize::try_from(max - s.execution_count).unwrap_or(0));
    let mut runs = vec![first];
    if let Some(cron) = cron {
        let until = first + TimeDelta::days(RUN_DAYS);
        let mut at = first;
        while left.is_none_or(|left| runs.len() < left) {
            let Some(next) = next_cron_after(cron, at).filter(|n| *n > at && *n < until) else {
                break;
            };
            if runs.len() == MAX_RUNS {
                return (vec![first], true);
            }
            runs.push(next);
            at = next;
        }
    }
    (runs, false)
}

/// The `VCALENDAR` (RFC 5545).
fn calendar(entries: &[Entry], now: DateTime<Utc>) -> String {
    let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let mut out = String::new();
    for l in [
        "BEGIN:VCALENDAR",
        "VERSION:2.0",
        "PRODID:-//Octipus//Calendar feed//EN",
        "CALSCALE:GREGORIAN",
        "METHOD:PUBLISH",
        "X-WR-CALNAME:Octipus",
        "REFRESH-INTERVAL;VALUE=DURATION:PT1H",
        "X-PUBLISHED-TTL:PT1H",
    ] {
        line(&mut out, l);
    }
    // A calendar needs at least one component (RFC 5545 §3.6).
    if entries.is_empty() {
        for l in [
            "BEGIN:VTIMEZONE",
            "TZID:UTC",
            "BEGIN:STANDARD",
            "DTSTART:19700101T000000",
            "TZOFFSETFROM:+0000",
            "TZOFFSETTO:+0000",
            "END:STANDARD",
            "END:VTIMEZONE",
        ] {
            line(&mut out, l);
        }
    }
    for e in entries {
        let (start, end) = match e.when {
            When::At(ms) => {
                let Some(at) = DateTime::from_timestamp_millis(ms) else {
                    continue;
                };
                let format = |d: DateTime<Utc>| d.format(":%Y%m%dT%H%M%SZ").to_string();
                (format(at), format(at + TimeDelta::minutes(30)))
            }
            When::Day(day) => {
                let format = |d: NaiveDate| d.format(";VALUE=DATE:%Y%m%d").to_string();
                (format(day), format(day + Days::new(1)))
            }
        };
        line(&mut out, "BEGIN:VEVENT");
        line(&mut out, &format!("UID:{}@octipus", e.uid));
        line(&mut out, &format!("DTSTAMP:{stamp}"));
        line(&mut out, &format!("DTSTART{start}"));
        line(&mut out, &format!("DTEND{end}"));
        line(&mut out, &format!("SUMMARY:{}", escape(&e.summary)));
        if let Some(d) = e.description {
            line(&mut out, &format!("DESCRIPTION:{}", escape(d)));
        }
        // These are reminders of work, not meetings: they leave you free.
        line(&mut out, "TRANSP:TRANSPARENT");
        line(&mut out, "END:VEVENT");
    }
    line(&mut out, "END:VCALENDAR");
    out
}

/// A `TEXT` value: the four escapes, and no other control characters, so a
/// title cannot add a line of its own.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' | ';' | ',' => {
                out.push('\\');
                out.push(c);
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            '\r' | '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// One content line, folded at 75 octets without splitting a character.
fn line(out: &mut String, text: &str) {
    let mut width = 0;
    for c in text.chars() {
        if width + c.len_utf8() > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        let _ = out.write_char(c);
        width += c.len_utf8();
    }
    out.push_str("\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn schedule(cron: Option<&str>, max: Option<i32>, done: i32) -> Schedule {
        Schedule {
            id: "h".into(),
            name: "n".into(),
            next_ms: at("2026-03-02T09:00:00Z").timestamp_millis(),
            trigger_config: cron
                .map_or_else(|| json!({}), |c| json!({ "cronExpression": c }))
                .to_string(),
            max_executions: max,
            execution_count: done,
        }
    }

    #[test]
    fn a_title_stays_on_its_own_line_and_long_lines_fold() {
        assert_eq!(
            escape("a, b; c\\d\r\nEND:VEVENT\u{7}"),
            "a\\, b\\; c\\\\d\\nEND:VEVENT "
        );
        let mut out = String::new();
        line(&mut out, &format!("SUMMARY:{}", "é".repeat(60)));
        let parts: Vec<&str> = out.trim_end().split("\r\n").collect();
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|p| p.len() <= 75), "{parts:?}");
        assert!(parts[1].starts_with(' '));
        assert_eq!(
            parts.concat().replacen(' ', "", 1),
            format!("SUMMARY:{}", "é".repeat(60))
        );
    }

    #[test]
    fn timed_and_whole_day_entries() {
        let entry = |when| Entry {
            uid: "u".into(),
            summary: "S".into(),
            description: None,
            when,
        };
        let ics = calendar(
            &[
                entry(When::At(at("2026-03-02T09:00:00Z").timestamp_millis())),
                entry(due(
                    at("2026-03-02T22:59:59.999Z").timestamp_millis(),
                    "2026-03-02",
                )),
            ],
            at("2026-03-01T00:00:00Z"),
        );
        assert!(ics.contains("DTSTART:20260302T090000Z\r\nDTEND:20260302T093000Z\r\n"));
        assert!(
            ics.contains("DTSTART;VALUE=DATE:20260302\r\nDTEND;VALUE=DATE:20260303\r\n"),
            "{ics}"
        );
        assert!(ics.starts_with("BEGIN:VCALENDAR\r\n") && ics.ends_with("END:VCALENDAR\r\n"));
    }

    #[test]
    fn an_empty_calendar_still_has_a_component() {
        let ics = calendar(&[], at("2026-03-01T00:00:00Z"));
        assert!(ics.contains("BEGIN:VTIMEZONE\r\n"), "{ics}");
    }

    #[test]
    fn runs_follow_the_scheduler_and_are_bounded() {
        // Once: a schedule without a cron expression.
        assert_eq!(runs(&schedule(None, None, 0)).0.len(), 1);
        // Daily: a month of runs.
        let (daily, often) = runs(&schedule(Some("0 9 * * *"), None, 0));
        assert!(
            !often && (30..=32).contains(&daily.len()),
            "{}",
            daily.len()
        );
        // Only as many as the schedule has left.
        assert_eq!(runs(&schedule(Some("0 9 * * *"), Some(5), 3)).0.len(), 2);
        // Too often to list: the next one.
        let (hourly, often) = runs(&schedule(Some("0 * * * *"), None, 0));
        assert!(often);
        assert_eq!(hourly, vec![at("2026-03-02T09:00:00Z")]);
        // An expression the scheduler cannot read lists the next run alone.
        assert_eq!(runs(&schedule(Some("x y * * *"), None, 0)).0.len(), 1);
    }
}
