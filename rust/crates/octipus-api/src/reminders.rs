//! The cron tick's follow-up sweep (src/core/cron-runner.ts): due task
//! reminders (`fireDueReminders`, src/core/tasks/reminders.ts), then the
//! repeating to-dos whose next occurrence was never made (`healSeries` →
//! `healRepeatSeries` / `spawnNextOccurrence`, src/db/repositories/
//! task-series.ts, rule maths of src/core/tasks/repeat.ts).
//!
//! Both are race-safe across processes like Node's: one guarded UPDATE with
//! `FOR UPDATE SKIP LOCKED` claims the due reminders, and a series' next id
//! is claimed on the finished row in the transaction that inserts it. The
//! sweep runs under `OCTIPUS_CRON_OWNER=rust` ([`crate::cron::run_loop`]).
//!
//! Zone arithmetic (Node: `Intl`) is Postgres's: the wall clock of an
//! instant is `AT TIME ZONE`, and a zone is valid when `pg_timezone_names`
//! knows it (case-insensitively, as `Intl` does). The repository carries no
//! tz crate; both read the IANA database, so they agree but for tzdata
//! version skew.
//!
//! Not ported: the live WebSocket push of the stored notification and of
//! the new occurrence (`publishPersonalTaskChanged` / `publishTaskChanged`):
//! Node's in-process gateway, plan item 3j, like [`crate::task_wakeups`].

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Datelike, Days, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::OnceCell;

use crate::pipeline::workspace::is_uuid;

/// `REMINDERS_PER_TICK`.
pub const REMINDERS_PER_TICK: i64 = 100;
/// `healRepeatSeries`' bound per sweep.
pub const HEAL_PER_SWEEP: i64 = 50;

/// ISO `toISOString` of a timestamptz column, in SQL.
macro_rules! iso {
    ($col:literal) => {
        concat!(
            "to_char(",
            $col,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')"
        )
    };
}

// ---------------------------------------------------------------- reminders

/// A claimed reminder row (`DueReminder`).
#[derive(Debug)]
struct DueReminder {
    id: String,
    title: String,
    status: String,
    user_id: String,
    workspace_id: Option<String>,
    workspace_kind: Option<String>,
    assignee_kind: Option<String>,
    assignee_ref: Option<String>,
    remind_at: String,
    due_at: Option<String>,
}

/// `fireDueReminders`: claim every task whose follow-up date passed by
/// `now` (up to `limit`) and file a `task_reminder` notification for each
/// active one. Returns how many were filed; a failed one is logged.
///
/// # Errors
/// The database error of the claim or the case-link read.
pub async fn fire_due_reminders(
    db: &PgPool,
    now: DateTime<Utc>,
    limit: i64,
) -> Result<usize, sqlx::Error> {
    type Row = (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "UPDATE tasks t SET reminded_at = now()
           FROM (
             SELECT id FROM tasks
              WHERE remind_at IS NOT NULL AND remind_at <= timestamptz 'epoch' + $1::bigint * interval '1 millisecond'
                AND reminded_at IS NULL
              ORDER BY remind_at
              LIMIT $2
              FOR UPDATE SKIP LOCKED
           ) due
          WHERE t.id = due.id
         RETURNING t.id::text AS id, t.title, t.status, t.user_id::text AS user_id,
           t.workspace_id::text AS workspace_id,
           (SELECT w.kind::text FROM workspaces w WHERE w.id = t.workspace_id) AS workspace_kind,
           t.assignee_kind, t.assignee_ref, ",
        iso!("t.remind_at"),
        " AS remind_at, ",
        iso!("t.due_at"),
        " AS due_at"
    ))
    .bind(now.timestamp_millis())
    .bind(limit)
    .fetch_all(db)
    .await?;
    let rows = rows.into_iter().map(|r| DueReminder {
        id: r.0,
        title: r.1,
        status: r.2,
        user_id: r.3,
        workspace_id: r.4,
        workspace_kind: r.5,
        assignee_kind: r.6,
        assignee_ref: r.7,
        remind_at: r.8,
        due_at: r.9,
    });
    // A closed task's follow-up is stamped too, so it leaves the due set, but tells nobody.
    let due: Vec<DueReminder> = rows
        .into_iter()
        .filter(|r| matches!(r.status.as_str(), "open" | "in_progress"))
        .collect();
    if due.is_empty() {
        return Ok(0);
    }
    let cases = linked_cases(db, &due).await?;
    let mut sent = 0;
    for task in &due {
        match remind(db, task, cases.get(&task.id)).await {
            Ok(true) => sent += 1,
            Ok(false) => {
                tracing::info!(task_id = %task.id, "Follow-up due, but nobody in the space to tell");
            }
            Err(err) => tracing::error!(task_id = %task.id, %err, "Follow-up reminder failed"),
        }
    }
    Ok(sent)
}

/// One reminder's notification; `false` when nobody may hear of it.
async fn remind(
    db: &PgPool,
    task: &DueReminder,
    cases: Option<&Vec<String>>,
) -> Result<bool, sqlx::Error> {
    let Some(recipient) = recipient_of(db, task).await? else {
        return Ok(false);
    };
    let shared = task.workspace_kind.as_deref() == Some("shared");
    sqlx::query(
        "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         VALUES ($1::uuid, $2::uuid, 'task_reminder', $3, $4, $5::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(&recipient)
    .bind(task.workspace_id.as_deref().filter(|_| shared))
    .bind(format!("Follow-up: {}", task.title))
    .bind(task.due_at.as_ref().map(|d| format!("Due {d}")))
    .bind(
        json!({ "taskId": task.id, "remindAt": task.remind_at, "caseIds": cases.cloned().unwrap_or_default() })
            .to_string(),
    )
    .execute(db)
    .await?;
    Ok(true)
}

/// `recipientOf`: the assigned user, else the author; in a space, the first
/// of them still a non-guest member. ponytail: members of an active local
/// account only, as [`crate::task_wakeups`]; federated members join when
/// federation is ported.
async fn recipient_of(db: &PgPool, task: &DueReminder) -> Result<Option<String>, sqlx::Error> {
    let assignee = task
        .assignee_ref
        .as_ref()
        .filter(|r| task.assignee_kind.as_deref() == Some("user") && !r.is_empty());
    let (Some(ws), Some("shared")) = (&task.workspace_id, task.workspace_kind.as_deref()) else {
        return Ok(Some(assignee.unwrap_or(&task.user_id).clone()));
    };
    for candidate in assignee.into_iter().chain([&task.user_id]) {
        if !is_uuid(candidate) || !is_uuid(ws) {
            continue;
        }
        let role: Option<String> = sqlx::query_scalar(
            "SELECT m.role::text FROM workspace_members m
               JOIN workspaces w ON w.id = m.workspace_id
               JOIN users u ON u.id = m.user_id
              WHERE m.workspace_id = $1::uuid AND m.user_id = $2::uuid AND w.kind = 'shared'
                AND u.is_active AND u.kind = 'local'
              LIMIT 1",
        )
        .bind(ws)
        .bind(candidate)
        .fetch_optional(db)
        .await?;
        if role.is_some_and(|r| r != "guest") {
            return Ok(Some(candidate.clone()));
        }
    }
    Ok(None)
}

/// `linkedCases`: case ids each task is linked to, in the order read.
async fn linked_cases(
    db: &PgPool,
    due: &[DueReminder],
) -> Result<HashMap<String, Vec<String>>, sqlx::Error> {
    let ids: Vec<&str> = due.iter().map(|r| r.id.as_str()).collect();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT entity_id::text, case_id::text FROM case_links
          WHERE entity_type = 'task' AND entity_id = ANY($1::uuid[])",
    )
    .bind(&ids)
    .fetch_all(db)
    .await?;
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for (task, case) in rows {
        out.entry(task).or_default().push(case);
    }
    Ok(out)
}

// ------------------------------------------------------------- time zones

/// Lower-cased names of every zone Postgres knows, read once.
pub(crate) async fn zones(db: &PgPool) -> Result<&'static HashSet<String>, sqlx::Error> {
    static ZONES: OnceCell<HashSet<String>> = OnceCell::const_new();
    ZONES
        .get_or_try_init(|| async {
            let names: Vec<String> =
                sqlx::query_scalar("SELECT lower(name) FROM pg_timezone_names")
                    .fetch_all(db)
                    .await?;
            Ok(names.into_iter().collect())
        })
        .await
}

/// `isValidTimezone`: an IANA zone name, never a bare offset.
pub(crate) fn is_valid_tz(zones: &HashSet<String>, tz: &str) -> bool {
    let t = tz.trim_start().to_ascii_lowercase();
    let offset = t.starts_with(['+', '-'])
        || ["utc", "gmt"].iter().any(|p| {
            t.strip_prefix(p)
                .is_some_and(|rest| rest.trim_start().starts_with(['+', '-']))
        });
    !tz.is_empty() && !offset && zones.contains(&tz.to_ascii_lowercase())
}

/// `resolveSeriesTimezone` without a requested zone: the user's stored zone
/// when valid (named or a fixed offset alike, there being one candidate),
/// else `UTC`.
pub(crate) async fn series_tz(
    db: &PgPool,
    zones: &HashSet<String>,
    user_id: &str,
) -> Result<String, sqlx::Error> {
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT preferences->>'timezone' FROM users
          WHERE id = $1::uuid AND jsonb_typeof(preferences->'timezone') = 'string'",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await?
    .flatten();
    Ok(stored
        .filter(|z| is_valid_tz(zones, z))
        .unwrap_or_else(|| "UTC".to_owned()))
}

/// Calendar wall clock of an instant in a zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WallClock {
    pub(crate) date: NaiveDate,
    pub(crate) hour: u32,
    pub(crate) minute: u32,
    pub(crate) second: u32,
}

/// `localWallClock(ms, zone)`; `zone` is valid.
pub(crate) async fn wall_clock(db: &PgPool, ms: i64, zone: &str) -> Result<WallClock, sqlx::Error> {
    let text: String = sqlx::query_scalar(
        "SELECT to_char((timestamptz 'epoch' + $1::bigint * interval '1 millisecond') AT TIME ZONE $2,
                        'YYYY-MM-DD HH24 MI SS')",
    )
    .bind(ms)
    .bind(zone)
    .fetch_one(db)
    .await?;
    let bad = || sqlx::Error::Decode(format!("wall clock {text:?}").into());
    let (date, time) = text.split_once(' ').ok_or_else(bad)?;
    let mut hms = time.split(' ').map(str::parse::<u32>);
    let mut next = || hms.next().and_then(Result::ok).ok_or_else(bad);
    Ok(WallClock {
        date: NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| bad())?,
        hour: next()?,
        minute: next()?,
        second: next()?,
    })
}

/// `Date.UTC` of a calendar date and time, in ms.
fn utc_ms(date: NaiveDate, hour: u32, minute: u32, second: u32) -> i64 {
    date.and_hms_opt(hour, minute, second)
        .map_or(0, |t| t.and_utc().timestamp_millis())
}

/// `offsetAt`: the zone's UTC offset in force at `ms`.
async fn offset_at(db: &PgPool, ms: i64, zone: &str) -> Result<i64, sqlx::Error> {
    let w = wall_clock(db, ms, zone).await?;
    Ok(utc_ms(w.date, w.hour, w.minute, w.second) - ms.div_euclid(1000) * 1000)
}

/// `localDateTimeIn`: the instant at wall clock (date, h, min) in `zone`,
/// two passes like Node's.
async fn local_date_time_in(
    db: &PgPool,
    date: NaiveDate,
    hour: u32,
    minute: u32,
    zone: &str,
) -> Result<i64, sqlx::Error> {
    let naive = utc_ms(date, hour, minute, 0);
    let candidate = naive - offset_at(db, naive, zone).await?;
    Ok(naive - offset_at(db, candidate, zone).await?)
}

// ----------------------------------------------------------- repeat rules

/// `TaskRepeat` as `normalizeRepeat` returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repeat {
    pub(crate) unit: &'static str,
    pub(crate) interval: u32,
    pub(crate) weekdays: Option<Vec<u32>>,
    pub(crate) tz: Option<String>,
    pub(crate) anchor_day: Option<u32>,
}

impl Repeat {
    pub(crate) fn to_json(&self) -> Value {
        let mut o = json!({ "unit": self.unit, "interval": self.interval });
        if let Some(d) = &self.weekdays {
            o["weekdays"] = json!(d);
        }
        if let Some(tz) = &self.tz {
            o["tz"] = json!(tz);
        }
        if let Some(a) = self.anchor_day {
            o["anchorDay"] = json!(a);
        }
        o
    }
}

/// A JSON number that is a JavaScript integer in `lo..=hi`.
fn js_int(v: &Value, lo: u32, hi: u32) -> Option<u32> {
    let f = v.as_f64()?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    (f.fract() == 0.0 && f >= f64::from(lo) && f <= f64::from(hi)).then_some(f as u32)
}

/// `normalizeRepeat`: `None` for no rule; `Err` with Node's message.
///
/// # Errors
/// A rule Node would refuse.
pub(crate) fn normalize_repeat(
    value: &Value,
    zones: &HashSet<String>,
) -> Result<Option<Repeat>, String> {
    const UNITS: [&str; 4] = ["day", "week", "month", "year"];
    let preset = |unit, weekdays: Option<Vec<u32>>| Repeat {
        unit,
        interval: 1,
        weekdays,
        tz: None,
        anchor_day: None,
    };
    let raw = match value {
        Value::Null => return Ok(None),
        Value::String(s) => {
            return match s.trim().to_lowercase().as_str() {
                "daily" => Ok(Some(preset("day", None))),
                "weekdays" => Ok(Some(preset("week", Some(vec![1, 2, 3, 4, 5])))),
                "weekly" => Ok(Some(preset("week", None))),
                "monthly" => Ok(Some(preset("month", None))),
                "yearly" => Ok(Some(preset("year", None))),
                _ => Err(format!(
                    "Invalid repeat \"{s}\" — expected one of daily, weekdays, weekly, monthly, yearly or {{ unit, interval, weekdays? }}"
                )),
            };
        }
        Value::Object(o) => o,
        _ => return Err("repeat must be an object { unit, interval, weekdays? }".to_owned()),
    };
    let unit = raw
        .get("unit")
        .and_then(Value::as_str)
        .and_then(|u| UNITS.iter().find(|x| **x == u).copied())
        .ok_or_else(|| {
            format!(
                "Invalid repeat unit \"{}\" — expected day | week | month | year",
                raw.get("unit").map_or("undefined".to_owned(), |u| u
                    .as_str()
                    .map_or_else(|| u.to_string(), str::to_owned))
            )
        })?;
    let interval = match raw.get("interval") {
        None => 1,
        Some(v) => {
            js_int(v, 1, 365).ok_or("repeat interval must be a whole number from 1 to 365")?
        }
    };
    let mut rule = preset(unit, None);
    rule.interval = interval;
    if let Some(days) = raw.get("weekdays").filter(|v| !v.is_null()) {
        if unit != "week" {
            return Err("repeat weekdays go with unit \"week\" only".to_owned());
        }
        let bad = "repeat weekdays must be numbers 0 (Sunday) to 6 (Saturday)";
        let mut list: Vec<u32> = days
            .as_array()
            .ok_or(bad)?
            .iter()
            .map(|d| js_int(d, 0, 6).ok_or(bad))
            .collect::<Result<_, _>>()?;
        list.sort_unstable();
        list.dedup();
        if !list.is_empty() {
            rule.weekdays = Some(list);
        }
    }
    if let Some(tz) = raw
        .get("tz")
        .and_then(Value::as_str)
        .filter(|t| is_valid_tz(zones, t))
    {
        rule.tz = Some(tz.to_owned());
    }
    if matches!(unit, "month" | "year") {
        rule.anchor_day = raw.get("anchorDay").and_then(|a| js_int(a, 1, 31));
    }
    Ok(Some(rule))
}

pub(crate) fn days_in_month(year: i32, month: u32) -> u32 {
    let (y, m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(y, m, 1)
        .and_then(|d| d.pred_opt())
        .map_or(28, |d| d.day())
}

/// Monday-based week index (`weekIndex`).
fn week_index(date: NaiveDate) -> i64 {
    let days = date.signed_duration_since(NaiveDate::default()).num_days();
    (days + 3).div_euclid(7)
}

fn add_days(date: NaiveDate, n: u64) -> NaiveDate {
    date.checked_add_days(Days::new(n)).unwrap_or(date)
}

/// `step`: one step of the rule from `date`.
#[must_use]
fn step(rule: &Repeat, date: NaiveDate) -> NaiveDate {
    let anchor = rule.anchor_day.unwrap_or_else(|| date.day());
    let interval = u64::from(rule.interval);
    let ymd = |y: i32, m: u32| {
        NaiveDate::from_ymd_opt(y, m, anchor.min(days_in_month(y, m))).unwrap_or(date)
    };
    match rule.unit {
        "day" => add_days(date, interval),
        "week" => {
            let Some(days) = rule.weekdays.as_ref().filter(|d| !d.is_empty()) else {
                return add_days(date, 7 * interval);
            };
            let start = week_index(date);
            for i in 1..=7 * interval + 7 {
                let c = add_days(date, i);
                if (week_index(c) - start) % i64::from(rule.interval) != 0 {
                    continue;
                }
                if days.contains(&c.weekday().num_days_from_sunday()) {
                    return c;
                }
            }
            add_days(date, 7 * interval)
        }
        "month" => {
            let months = date.month0() + rule.interval;
            #[allow(clippy::cast_possible_wrap)]
            ymd(date.year() + (months / 12) as i32, months % 12 + 1)
        }
        #[allow(clippy::cast_possible_wrap)]
        _ => ymd(date.year() + rule.interval as i32, date.month()),
    }
}

/// `nextOccurrence`: when the next occurrence of a to-do completed at
/// `now_ms` is due, as epoch ms. `tz` is the fallback for a rule without a
/// zone of its own.
///
/// # Errors
/// The database error of a zone lookup.
async fn next_occurrence(
    db: &PgPool,
    zones: &HashSet<String>,
    rule: &Repeat,
    due_ms: Option<i64>,
    now_ms: i64,
    tz: &str,
) -> Result<i64, sqlx::Error> {
    let zone = rule
        .tz
        .as_deref()
        .filter(|z| is_valid_tz(zones, z))
        .or_else(|| Some(tz).filter(|z| is_valid_tz(zones, z)))
        .unwrap_or("UTC");
    let today = wall_clock(db, now_ms, zone).await?.date;
    let (base, hour, minute, within) = match due_ms {
        Some(due) => {
            let w = wall_clock(db, due, zone).await?;
            (
                w.date,
                w.hour,
                w.minute,
                i64::from(w.second) * 1000 + due.rem_euclid(1000),
            )
        }
        None => (today, 23, 59, 59_999),
    };
    let mut next = step(rule, base);
    // Bounded: a decade of daily steps covers any realistic backlog.
    for _ in 0..4000 {
        if next >= today {
            break;
        }
        next = step(rule, next);
    }
    Ok(local_date_time_in(db, next, hour, minute, zone).await? + within)
}

// -------------------------------------------------------------- heal series

/// A finished repeating to-do without a next occurrence.
#[derive(Debug)]
pub(crate) struct Orphan {
    pub(crate) id: String,
    pub(crate) user_id: String,
    pub(crate) repeat: String,
    pub(crate) due_ms: Option<i64>,
    pub(crate) remind_ms: Option<i64>,
}

/// What a next occurrence copies from `$1` to `$2`: its open steps (deleted
/// steps stay deleted; done ones come back open), each user's star and
/// order, and its attached notes (`moveAttachmentsSql`: the note line stays
/// with its occurrence).
const SERIES_COPIES: [&str; 4] = [
    "INSERT INTO tasks (user_id, workspace_id, title, category, parent_id, sort_order, source)
     SELECT user_id, workspace_id, title, category, $2::uuid, sort_order, source
       FROM tasks WHERE parent_id = $1::uuid AND status <> 'archived'",
    "INSERT INTO task_user_state (task_id, user_id, important, sort_order)
     SELECT $2::uuid, user_id, important, sort_order FROM task_user_state WHERE task_id = $1::uuid",
    "UPDATE task_note_links SET task_id = $2::uuid
      WHERE task_id = $1::uuid AND anchor IS NULL
        AND NOT EXISTS (SELECT 1 FROM task_note_links o WHERE o.task_id = $2::uuid AND o.note_id = task_note_links.note_id)",
    "INSERT INTO task_note_links (task_id, note_id, anchor, created_by)
     SELECT $2::uuid, note_id, NULL, created_by FROM task_note_links WHERE task_id = $1::uuid AND anchor IS NOT NULL
     ON CONFLICT DO NOTHING",
];

/// `spawnNextOccurrence` with `claim`: make the next occurrence of `finished`
/// if it is still finished and has none. The new id, or `None`.
pub(crate) async fn spawn_next(
    db: &PgPool,
    zones: &HashSet<String>,
    finished: &Orphan,
    fallback_tz: &str,
) -> Result<Option<String>, sqlx::Error> {
    let raw: Value =
        serde_json::from_str(&finished.repeat).map_err(|e| sqlx::Error::Decode(e.into()))?;
    let rule = match normalize_repeat(&raw, zones) {
        Ok(Some(rule)) => rule,
        Ok(None) => return Ok(None),
        Err(err) => {
            tracing::error!(task_id = %finished.id, %err, "Repeating to-do has an invalid rule; no next occurrence");
            return Ok(None);
        }
    };
    let now = Utc::now().timestamp_millis();
    let due = next_occurrence(db, zones, &rule, finished.due_ms, now, fallback_tz).await?;
    let remind = match (finished.remind_ms, finished.due_ms) {
        (None, _) => None,
        (Some(r), Some(d)) => Some(r + (due - d)),
        (Some(r), None) => {
            Some(next_occurrence(db, zones, &rule, Some(r), now, fallback_tz).await?)
        }
    };
    let mut tx = db.begin().await?;
    let Some(next_id): Option<String> = sqlx::query_scalar(
        "UPDATE tasks SET repeat_next_id = gen_random_uuid()
          WHERE id = $1::uuid AND repeat_next_id IS NULL AND status IN ('done', 'archived')
         RETURNING repeat_next_id::text",
    )
    .bind(&finished.id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    sqlx::query(
        "INSERT INTO tasks (id, user_id, workspace_id, title, notes, priority, category, repeat,
                sort_order, due_at, remind_at, estimate, parent_id, assignee_kind, assignee_ref,
                source, source_ref)
         SELECT $2::uuid, user_id, workspace_id, title, notes, priority, category, $3::jsonb,
                sort_order, timestamptz 'epoch' + $4::bigint * interval '1 millisecond',
                timestamptz 'epoch' + $5::bigint * interval '1 millisecond', estimate, parent_id,
                assignee_kind, assignee_ref, source, source_ref
           FROM tasks WHERE id = $1::uuid",
    )
    .bind(&finished.id)
    .bind(&next_id)
    .bind(rule.to_json().to_string())
    .bind(due)
    .bind(remind)
    .execute(&mut *tx)
    .await?;
    for statement in SERIES_COPIES {
        sqlx::query(statement)
            .bind(&finished.id)
            .bind(&next_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Some(next_id))
}

/// A note link of a deleted occurrence (`TaskNoteLink`): note, anchor, maker.
pub(crate) type Carry = (String, Option<String>, Option<String>);

/// `spawnNextOccurrence` without `claim`, for an occurrence just deleted
/// (`gone`, its row as returned by the DELETE): the next one is made
/// unconditionally and takes over `carry`, the deleted row's note links
/// (its line included). The new id, or `None` when the rule makes none.
pub(crate) async fn spawn_after_delete(
    db: &PgPool,
    zones: &HashSet<String>,
    gone: &Value,
    fallback_tz: &str,
    carry: &[Carry],
) -> Result<Option<String>, sqlx::Error> {
    let id = gone["id"].as_str().unwrap_or_default();
    let rule = match normalize_repeat(&gone["repeat"], zones) {
        Ok(Some(rule)) => rule,
        Ok(None) => return Ok(None),
        Err(err) => {
            tracing::error!(task_id = %id, %err, "Repeating to-do has an invalid rule; no next occurrence");
            return Ok(None);
        }
    };
    let ms = |k: &str| {
        gone[k]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis())
    };
    let (due_ms, remind_ms) = (ms("dueAt"), ms("remindAt"));
    let now = Utc::now().timestamp_millis();
    let due = next_occurrence(db, zones, &rule, due_ms, now, fallback_tz).await?;
    let remind = match (remind_ms, due_ms) {
        (None, _) => None,
        (Some(r), Some(d)) => Some(r + (due - d)),
        (Some(r), None) => {
            Some(next_occurrence(db, zones, &rule, Some(r), now, fallback_tz).await?)
        }
    };
    let mut tx = db.begin().await?;
    let next_id: String = sqlx::query_scalar(
        "INSERT INTO tasks (id, user_id, workspace_id, title, notes, priority, category, repeat,
                sort_order, due_at, remind_at, estimate, parent_id, assignee_kind, assignee_ref,
                source, source_ref)
         SELECT gen_random_uuid(), (g->>'userId')::uuid, (g->>'workspaceId')::uuid, g->>'title', g->>'notes',
                (g->>'priority')::integer, g->>'category', $2::jsonb, (g->>'sortOrder')::double precision,
                timestamptz 'epoch' + $3::bigint * interval '1 millisecond',
                timestamptz 'epoch' + $4::bigint * interval '1 millisecond', g->>'estimate',
                (g->>'parentId')::uuid, g->>'assigneeKind', g->>'assigneeRef', g->>'source',
                NULLIF(g->'sourceRef', 'null'::jsonb)
           FROM (SELECT $1::jsonb AS g) v
         RETURNING id::text",
    )
    .bind(gone.to_string())
    .bind(rule.to_json().to_string())
    .bind(due)
    .bind(remind)
    .fetch_one(&mut *tx)
    .await?;
    for statement in SERIES_COPIES {
        sqlx::query(statement)
            .bind(id)
            .bind(&next_id)
            .execute(&mut *tx)
            .await?;
    }
    for (note, anchor, by) in carry {
        sqlx::query(
            "INSERT INTO task_note_links (task_id, note_id, anchor, created_by)
             VALUES ($1::uuid, $2::uuid, $3, $4::uuid) ON CONFLICT DO NOTHING",
        )
        .bind(&next_id)
        .bind(note)
        .bind(anchor)
        .bind(by)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Some(next_id))
}

/// `healSeries`: finished repeating to-dos of the last week with no next
/// occurrence (a spawn that failed after its completion committed) get one.
/// Returns how many were made; a failed one is logged.
///
/// # Errors
/// The database error of the orphan read or the zone list.
pub async fn heal_series(db: &PgPool) -> Result<usize, sqlx::Error> {
    type Row = (String, String, String, Option<i64>, Option<i64>);
    let zones = zones(db).await?;
    let orphans: Vec<Row> = sqlx::query_as(
        "SELECT id::text AS id, user_id::text AS user_id, repeat::text AS repeat,
                floor(extract(epoch FROM due_at) * 1000)::bigint AS due_ms,
                floor(extract(epoch FROM remind_at) * 1000)::bigint AS remind_ms
           FROM tasks
          WHERE repeat IS NOT NULL AND repeat_next_id IS NULL AND status IN ('done', 'archived')
            AND updated_at > now() - interval '7 days'
          LIMIT $1",
    )
    .bind(HEAL_PER_SWEEP)
    .fetch_all(db)
    .await?;
    let orphans: Vec<Orphan> = orphans
        .into_iter()
        .map(|r| Orphan {
            id: r.0,
            user_id: r.1,
            repeat: r.2,
            due_ms: r.3,
            remind_ms: r.4,
        })
        .collect();
    let mut made = 0;
    for finished in &orphans {
        let spawned = match series_tz(db, zones, &finished.user_id).await {
            Ok(tz) => spawn_next(db, zones, finished, &tz).await,
            Err(err) => Err(err),
        };
        match spawned {
            Ok(Some(_)) => made += 1,
            Ok(None) => {}
            Err(err) => {
                tracing::error!(task_id = %finished.id, %err, "Repeating to-do: next occurrence still could not be made");
            }
        }
    }
    if made > 0 {
        tracing::info!(made, "Repeating to-dos: next occurrences made by the sweep");
    }
    Ok(made)
}

// ------------------------------------------------------------------- sweep

static RUNNING: AtomicBool = AtomicBool::new(false);

/// The tick's sweep: reminders, then series, each failure logged. Awaited
/// here; the cron loop spawns it, and a sweep still running makes the next
/// tick's a no-op (`reminderSweepRunning`). `false` when skipped.
pub async fn sweep(db: &PgPool, now: DateTime<Utc>) -> bool {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return false;
    }
    match fire_due_reminders(db, now, REMINDERS_PER_TICK).await {
        Ok(0) => {}
        Ok(sent) => tracing::info!(sent, "Follow-up reminders handed to notifications"),
        Err(err) => tracing::error!(%err, "Follow-up reminder sweep failed"),
    }
    if let Err(err) = heal_series(db).await {
        tracing::error!(%err, "Repeating to-do sweep failed");
    }
    RUNNING.store(false, Ordering::Release);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zones() -> HashSet<String> {
        ["europe/berlin", "utc", "etc/gmt-1"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn normalize_follows_node() {
        let z = zones();
        let r = normalize_repeat(&json!({"unit": "week", "weekdays": [5, 1, 1.0], "tz": "Europe/Berlin", "anchorDay": 3}), &z)
            .unwrap()
            .unwrap();
        assert_eq!(
            r.to_json(),
            json!({"unit": "week", "interval": 1, "weekdays": [1, 5], "tz": "Europe/Berlin"})
        );
        assert_eq!(
            normalize_repeat(&json!(" Weekdays "), &z)
                .unwrap()
                .unwrap()
                .weekdays,
            Some(vec![1, 2, 3, 4, 5])
        );
        assert_eq!(normalize_repeat(&Value::Null, &z), Ok(None));
        assert!(normalize_repeat(&json!({"unit": "day", "interval": 1.5}), &z).is_err());
        assert!(normalize_repeat(&json!({"unit": "day", "weekdays": [1]}), &z).is_err());
        assert!(normalize_repeat(&json!({"unit": "hour"}), &z).is_err());
        assert!(normalize_repeat(&json!([1]), &z).is_err());
        let m = normalize_repeat(
            &json!({"unit": "month", "anchorDay": 31, "tz": "+01:00"}),
            &z,
        )
        .unwrap()
        .unwrap();
        assert_eq!((m.anchor_day, m.tz), (Some(31), None));
    }

    #[test]
    fn zone_checks() {
        let z = zones();
        assert!(is_valid_tz(&z, "europe/BERLIN"));
        assert!(!is_valid_tz(&z, "+01:00"));
        assert!(!is_valid_tz(&z, "UTC+1"));
        assert!(!is_valid_tz(&z, "Mars/Base"));
    }

    #[test]
    fn normalize_repeat_boundaries_and_invalid_inputs() {
        let z = zones();
        for interval in [1, 365] {
            let rule = normalize_repeat(&json!({"unit": "day", "interval": interval}), &z)
                .unwrap()
                .unwrap();
            assert_eq!(rule.interval, interval);
        }
        for interval in [
            json!(0),
            json!(366),
            json!(-1),
            json!(1.5),
            json!("1"),
            Value::Null,
        ] {
            assert_eq!(
                normalize_repeat(&json!({"unit": "day", "interval": interval}), &z),
                Err("repeat interval must be a whole number from 1 to 365".to_owned()),
                "{interval}"
            );
        }
        for days in [
            json!([-1]),
            json!([7]),
            json!([1.5]),
            json!(["1"]),
            json!(false),
        ] {
            assert_eq!(
                normalize_repeat(&json!({"unit": "week", "weekdays": days}), &z),
                Err("repeat weekdays must be numbers 0 (Sunday) to 6 (Saturday)".to_owned()),
                "{days}"
            );
        }
        for days in [json!([]), Value::Null] {
            assert_eq!(
                normalize_repeat(&json!({"unit": "week", "weekdays": days}), &z)
                    .unwrap()
                    .unwrap()
                    .weekdays,
                None
            );
        }
        for anchor in [json!(0), json!(32), json!(1.5), json!("31"), Value::Null] {
            assert_eq!(
                normalize_repeat(&json!({"unit": "month", "anchorDay": anchor}), &z)
                    .unwrap()
                    .unwrap()
                    .anchor_day,
                None
            );
        }
    }

    #[test]
    fn steps_follow_node() {
        let rule = |unit, interval, weekdays: Option<Vec<u32>>, anchor_day| Repeat {
            unit,
            interval,
            weekdays,
            tz: None,
            anchor_day,
        };
        assert_eq!(
            step(&rule("day", 3, None, None), d(2026, 12, 30)),
            d(2027, 1, 2)
        );
        assert_eq!(
            step(&rule("week", 1, None, None), d(2026, 12, 1)),
            d(2026, 12, 8)
        );
        // Tue 2026-12-01, every 2 weeks on Tue/Thu: Thu this week.
        let tt = rule("week", 2, Some(vec![2, 4]), None);
        assert_eq!(step(&tt, d(2026, 12, 1)), d(2026, 12, 3));
        assert_eq!(step(&tt, d(2026, 12, 3)), d(2026, 12, 15));
        // Fri → next Monday for weekdays.
        assert_eq!(
            step(
                &rule("week", 1, Some(vec![1, 2, 3, 4, 5]), None),
                d(2026, 12, 4)
            ),
            d(2026, 12, 7)
        );
        assert_eq!(
            step(&rule("month", 1, None, Some(31)), d(2027, 1, 31)),
            d(2027, 2, 28)
        );
        assert_eq!(
            step(&rule("month", 1, None, Some(31)), d(2027, 2, 28)),
            d(2027, 3, 31)
        );
        assert_eq!(
            step(&rule("month", 13, None, None), d(2026, 12, 15)),
            d(2028, 1, 15)
        );
        assert_eq!(
            step(&rule("year", 1, None, Some(29)), d(2028, 2, 29)),
            d(2029, 2, 28)
        );
    }
}
