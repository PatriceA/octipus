//! The user's day and the next-action ranking: `resolveUserTimezone` and
//! `rememberDeviceTimezone` (src/core/tasks/timezone.ts), the day arithmetic
//! and `rankTasks` of src/core/tasks/rank.ts, `waitingOn` of structure.ts.
//!
//! Zone arithmetic (Node: `Intl`) is Postgres's, as in [`crate::reminders`]:
//! the wall clock of an instant is `AT TIME ZONE`, and a zone is valid when
//! `pg_timezone_names` knows it, case-insensitively. Both read the IANA
//! database, so they agree but for tzdata version skew.

use std::collections::{HashMap, HashSet};

use chrono::{Days, NaiveDate};
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::OnceCell;

use crate::pipeline::{Failure, js_trim};

pub(super) const DAY_MS: i64 = 86_400_000;

// ponytail: zone list and validity duplicate `reminders.rs` (private there);
// share one module when a third caller needs them.
/// Lower-cased names of every zone Postgres knows, read once.
async fn zones(db: &PgPool) -> Result<&'static HashSet<String>, sqlx::Error> {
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

/// `isValidTimezone` against a zone list: an IANA name, never a bare offset.
fn valid_in(zones: &HashSet<String>, tz: &str) -> bool {
    let t = tz.trim_start().to_ascii_lowercase();
    let offset = t.starts_with(['+', '-'])
        || ["utc", "gmt"].iter().any(|p| {
            t.strip_prefix(p)
                .is_some_and(|rest| rest.trim_start().starts_with(['+', '-']))
        });
    !tz.is_empty() && !offset && zones.contains(&tz.to_ascii_lowercase())
}

/// `isValidTimezone`.
pub(super) async fn is_valid_tz(db: &PgPool, tz: &str) -> Result<bool, Failure> {
    Ok(valid_in(zones(db).await?, tz))
}

/// `isFixedOffsetZone`: a zone that is only an offset.
pub(super) fn is_fixed_offset(tz: &str) -> bool {
    let t = js_trim(tz).to_lowercase();
    // `.*` of the JS pattern stops at a line terminator.
    t.strip_prefix("etc/")
        .is_some_and(|rest| !rest.contains(['\n', '\r', '\u{2028}', '\u{2029}']))
        || matches!(
            t.as_str(),
            "utc" | "gmt" | "z" | "zulu" | "universal" | "uct" | "greenwich"
        )
}

/// `resolveUserTimezone`: a valid reported zone, else the saved one, else `UTC`.
pub(super) async fn resolve_tz(
    db: &PgPool,
    user: &str,
    reported: Option<&str>,
) -> Result<String, Failure> {
    let zones = zones(db).await?;
    if let Some(tz) = reported.filter(|tz| valid_in(zones, tz)) {
        return Ok(tz.to_owned());
    }
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT preferences->>'timezone' FROM users
          WHERE id = $1::uuid AND jsonb_typeof(preferences->'timezone') = 'string'",
    )
    .bind(user)
    .fetch_optional(db)
    .await?
    .flatten();
    Ok(stored
        .filter(|z| valid_in(zones, z))
        .unwrap_or_else(|| "UTC".to_owned()))
}

/// `noteZone` → `rememberDeviceTimezone` → `userRepository.setDeviceTimezone`:
/// the reported zone becomes the user's when the UPDATE's rules allow it
/// (never over a zone chosen in Settings, never a fixed offset over a named
/// zone, only when it differs). Node writes no settings row and sends no
/// NOTIFY for it. A failure is logged, never the request's.
pub(super) async fn note_zone(db: &PgPool, user: &str, reported: Option<&str>) {
    let Some(tz) = reported.filter(|tz| !tz.is_empty()) else {
        return;
    };
    let written = async {
        if !is_valid_tz(db, tz).await? {
            return Ok::<_, Failure>(());
        }
        let value = serde_json::json!({ "timezone": tz, "timezoneSource": "device" });
        sqlx::query(
            "UPDATE users SET preferences = COALESCE(preferences, '{}'::jsonb) || $2::jsonb,
                    updated_at = date_trunc('milliseconds', clock_timestamp())
              WHERE id = $1::uuid
                AND ((preferences->>'timezone') IS NULL OR preferences->>'timezoneSource' IS DISTINCT FROM 'user')
                AND (preferences->>'timezone') IS DISTINCT FROM $3
                AND (NOT $4 OR (preferences->>'timezone') IS NULL
                     OR (preferences->>'timezone') ~* '^(etc/.*|utc|gmt|z|zulu|universal|uct|greenwich)$')",
        )
        .bind(user)
        .bind(value.to_string())
        .bind(tz)
        .bind(is_fixed_offset(tz))
        .execute(db)
        .await?;
        Ok(())
    };
    if let Err(err) = written.await {
        tracing::error!(
            ?err,
            user_id = user,
            "tasks: could not remember the reported time zone"
        );
    }
}

// ── wall clocks ──────────────────────────────────────────────────────────

/// A calendar wall-clock reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Wall {
    pub date: NaiveDate,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl Wall {
    /// `Date.UTC` of the reading.
    fn utc_ms(&self) -> i64 {
        utc_ms(self.date, self.hour, self.minute) + i64::from(self.second) * 1000
    }
}

/// `Date.UTC(y, m - 1, d, h, min)`.
pub(super) fn utc_ms(date: NaiveDate, hour: u32, minute: u32) -> i64 {
    date.and_hms_opt(hour, minute, 0)
        .map_or(0, |t| t.and_utc().timestamp_millis())
}

/// The day after `date` (`Date.UTC` with `d + 1`).
pub(super) fn next_day(date: NaiveDate) -> NaiveDate {
    date.checked_add_days(Days::new(1)).unwrap_or(date)
}

/// A valid zone and the database that reads it.
#[derive(Clone, Copy)]
pub(super) struct Zone<'a> {
    pub db: &'a PgPool,
    pub tz: &'a str,
}

impl Zone<'_> {
    /// `wallClockIn(ms, tz)` of each instant, in order.
    pub async fn walls(&self, ms: &[i64]) -> Result<Vec<Wall>, Failure> {
        let texts: Vec<String> = sqlx::query_scalar(
            "SELECT to_char((timestamptz 'epoch' + u.m * interval '1 millisecond') AT TIME ZONE $2,
                            'YYYY-MM-DD HH24 MI SS')
               FROM unnest($1::bigint[]) WITH ORDINALITY AS u(m, o) ORDER BY u.o",
        )
        .bind(ms)
        .bind(self.tz)
        .fetch_all(self.db)
        .await?;
        texts
            .iter()
            .map(|text| {
                let bad = || Failure::internal(format!("wall clock {text:?}"));
                let (date, time) = text.split_once(' ').ok_or_else(bad)?;
                let mut hms = time.split(' ').map(str::parse::<u32>);
                let mut next = || hms.next().and_then(Result::ok).ok_or_else(bad);
                Ok(Wall {
                    date: NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| bad())?,
                    hour: next()?,
                    minute: next()?,
                    second: next()?,
                })
            })
            .collect()
    }

    /// `offsetAt` of each instant.
    async fn offsets(&self, ms: &[i64]) -> Result<Vec<i64>, Failure> {
        let walls = self.walls(ms).await?;
        Ok(walls
            .iter()
            .zip(ms)
            .map(|(w, m)| w.utc_ms() - m.div_euclid(1000) * 1000)
            .collect())
    }

    /// `localMidnightIn` / `localDateTimeIn` for each naive `Date.UTC`
    /// reading: two passes, the offset at the guess, then at the corrected
    /// instant (a DST day's noon offset is not its midnight's).
    pub async fn instants(&self, naive: &[i64]) -> Result<Vec<i64>, Failure> {
        let first = self.offsets(naive).await?;
        let candidates: Vec<i64> = naive.iter().zip(&first).map(|(n, o)| n - o).collect();
        let second = self.offsets(&candidates).await?;
        Ok(naive.iter().zip(&second).map(|(n, o)| n - o).collect())
    }

    /// The ranking's day bounds at `now_ms`.
    pub async fn day_bounds(&self, now_ms: i64) -> Result<(Wall, DayBounds), Failure> {
        let walls = self
            .walls(&[now_ms, now_ms + UPCOMING_WINDOW_DAYS * DAY_MS])
            .await?;
        let [today, window] = walls[..] else {
            return Err(Failure::internal("wall clocks"));
        };
        let at = self
            .instants(&[
                utc_ms(today.date, 0, 0),
                utc_ms(next_day(today.date), 0, 0),
                utc_ms(next_day(window.date), 0, 0),
            ])
            .await?;
        let [start, end, window_end] = at[..] else {
            return Err(Failure::internal("local midnights"));
        };
        Ok((
            today,
            DayBounds {
                start_of_today: start,
                end_of_today: end - 1,
                end_of_window: window_end - 1,
            },
        ))
    }
}

// ── ranking ──────────────────────────────────────────────────────────────

const UPCOMING_WINDOW_DAYS: i64 = 7;
const INBOUND_WINDOW_MS: f64 = 48.0 * 3_600_000.0;
/// `NEXT_BUCKET_ORDER`.
const BUCKETS: [&str; 8] = [
    "doing", "overdue", "today", "high", "inbound", "upcoming", "backlog", "waiting",
];

/// Day boundaries in the user's zone, as epochs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DayBounds {
    pub start_of_today: i64,
    pub end_of_today: i64,
    pub end_of_window: i64,
}

/// A ranked row: its index in the input, bucket and reason.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Ranked {
    pub index: usize,
    pub bucket: &'static str,
    pub reason: String,
}

fn str_of<'a>(t: &'a Value, key: &str) -> Option<&'a str> {
    t.get(key).and_then(Value::as_str)
}

/// `toMs` of an ISO member.
fn ms_of(t: &Value, key: &str) -> Option<f64> {
    #[allow(clippy::cast_precision_loss)]
    str_of(t, key)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp_millis() as f64)
}

fn active(t: &Value) -> bool {
    matches!(str_of(t, "status"), Some("open" | "in_progress"))
}

/// `waitingReason(waitingOn(task, lookup))`.
fn waiting_reason(task: &Value, lookup: &HashMap<&str, &Value>) -> Option<String> {
    let id = str_of(task, "id").unwrap_or_default();
    let blockers: Vec<&str> = task
        .get("blockedBy")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|b| *b != id)
        .filter_map(|b| lookup.get(b).filter(|t| active(t)))
        .map(|t| str_of(t, "title").unwrap_or_default())
        .collect();
    if let Some(first) = blockers.first() {
        let more = blockers.len() - 1;
        return Some(if more > 0 {
            format!("blocked by \"{first}\" and {more} more")
        } else {
            format!("blocked by \"{first}\"")
        });
    }
    let open = lookup
        .values()
        .filter(|o| str_of(o, "parentId") == Some(id) && str_of(o, "id") != Some(id) && active(o))
        .count();
    (open > 0).then(|| format!("{open} sub-task{} open", if open == 1 { "" } else { "s" }))
}

fn describe_source(source: Option<&str>) -> &'static str {
    match source {
        Some("email") => "an email",
        Some("research") => "a research report",
        Some("reader") => "an article",
        Some("channel") => "a group channel",
        _ => "elsewhere",
    }
}

/// `classify`: bucket, reason, sort key.
#[allow(clippy::cast_precision_loss)]
fn classify(
    task: &Value,
    now: f64,
    days: DayBounds,
    lookup: &HashMap<&str, &Value>,
) -> (&'static str, String, f64) {
    let due = ms_of(task, "dueAt");
    let created = ms_of(task, "createdAt").unwrap_or(now);
    let priority = task.get("priority").and_then(Value::as_f64).unwrap_or(0.0);
    let (start, end, window) = (
        days.start_of_today as f64,
        days.end_of_today as f64,
        days.end_of_window as f64,
    );
    let by_priority = -priority * 1e15 - created;
    if let Some(reason) = waiting_reason(task, lookup) {
        return ("waiting", reason, due.unwrap_or(by_priority));
    }
    if str_of(task, "status") == Some("in_progress") {
        return (
            "doing",
            "in progress".into(),
            due.unwrap_or(9_007_199_254_740_991.0),
        );
    }
    if let Some(due) = due.filter(|d| *d < now) {
        let late = if due >= start {
            "today".to_owned()
        } else {
            let days = ((start - due) / DAY_MS as f64).ceil().max(1.0);
            if days <= 1.0 {
                "yesterday".to_owned()
            } else {
                format!("{days} days ago")
            }
        };
        return ("overdue", format!("was due {late}"), due);
    }
    if let Some(due) = due.filter(|d| *d <= end) {
        return ("today", "due today".into(), due);
    }
    if priority >= 3.0 {
        return ("high", "high priority".into(), -created);
    }
    let source = str_of(task, "source");
    if matches!(source, Some("email" | "research" | "reader" | "channel"))
        && now - created <= INBOUND_WINDOW_MS
    {
        let reason = format!("came in from {}", describe_source(source));
        return ("inbound", reason, by_priority);
    }
    if let Some(due) = due.filter(|d| *d <= window) {
        let days = ((due - end) / DAY_MS as f64).ceil().max(1.0);
        let s = if days <= 1.0 { "" } else { "s" };
        return ("upcoming", format!("due in {days} day{s}"), due);
    }
    let reason = if priority > 0.0 {
        format!("priority {priority}")
    } else {
        "no date, no priority".to_owned()
    };
    ("backlog", reason, by_priority)
}

/// `rankTasks`: the active rows in next-action order, stable within a key.
pub(super) fn rank(tasks: &[Value], now_ms: i64, days: DayBounds) -> Vec<Ranked> {
    #[allow(clippy::cast_precision_loss)]
    let now = now_ms as f64;
    let active_rows: Vec<(usize, &Value)> = tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| active(t))
        .collect();
    let lookup: HashMap<&str, &Value> = active_rows
        .iter()
        .filter_map(|(_, t)| str_of(t, "id").map(|id| (id, *t)))
        .collect();
    let mut ranked: Vec<(usize, &'static str, String, f64)> = active_rows
        .iter()
        .map(|(i, t)| {
            let (bucket, reason, key) = classify(t, now, days, &lookup);
            (*i, bucket, reason, key)
        })
        .collect();
    let order = |b: &str| {
        BUCKETS
            .iter()
            .position(|x| *x == b)
            .unwrap_or(BUCKETS.len())
    };
    ranked.sort_by(|a, b| {
        order(a.1).cmp(&order(b.1)).then(
            (a.3 - b.3)
                .partial_cmp(&0.0)
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    ranked
        .into_iter()
        .map(|(index, bucket, reason, _)| Ranked {
            index,
            bucket,
            reason,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fixed_offset_zones_follow_the_node_pattern() {
        for tz in [
            "UTC",
            " gmt ",
            "Etc/GMT-1",
            "etc/x",
            "Zulu",
            "UCT",
            "Greenwich",
        ] {
            assert!(is_fixed_offset(tz), "{tz}");
        }
        for tz in ["Europe/Berlin", "Etc/GMT-1\nX", "utc1", "America/New_York"] {
            assert!(!is_fixed_offset(tz), "{tz}");
        }
    }

    #[test]
    fn offsets_are_not_zones() {
        let zones: HashSet<String> = ["utc", "europe/berlin", "+05:30"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(valid_in(&zones, "UTC"));
        assert!(valid_in(&zones, "europe/BERLIN"));
        assert!(!valid_in(&zones, "+05:30"));
        assert!(!valid_in(&zones, ""));
        assert!(!valid_in(&zones, "Mars/Base"));
    }

    /// Vectors from Node's `rankTasks` (`tests/tasks_rank_vectors.json`, made
    /// by running src/core/tasks/rank.ts over fixed clocks and zones).
    #[test]
    fn rank_matches_node_vectors() {
        let cases: Value =
            serde_json::from_str(include_str!("../../../tests/tasks_rank_vectors.json")).unwrap();
        let tasks = cases["tasks"].as_array().unwrap();
        for case in cases["cases"].as_array().unwrap() {
            let days = DayBounds {
                start_of_today: case["startOfToday"].as_i64().unwrap(),
                end_of_today: case["endOfToday"].as_i64().unwrap(),
                end_of_window: case["endOfWindow"].as_i64().unwrap(),
            };
            let got: Vec<Value> = rank(tasks, case["now"].as_i64().unwrap(), days)
                .into_iter()
                .map(|r| json!([tasks[r.index]["id"], r.bucket, r.reason]))
                .collect();
            assert_eq!(Value::Array(got), case["ranked"], "{}", case["name"]);
        }
    }

    #[test]
    fn qa_rank_cutoffs_include_the_last_millisecond() {
        let now = 1_798_545_600_000;
        let days = DayBounds {
            start_of_today: now - 12 * 3_600_000,
            end_of_today: now + 12 * 3_600_000 - 1,
            end_of_window: now + 12 * 3_600_000 - 1 + 7 * DAY_MS,
        };
        let at = |ms| {
            chrono::DateTime::from_timestamp_millis(ms)
                .unwrap()
                .to_rfc3339()
        };
        for (due, expected) in [
            (now - 1, "overdue"),
            (now, "today"),
            (days.end_of_today, "today"),
            (days.end_of_today + 1, "upcoming"),
            (days.end_of_window, "upcoming"),
            (days.end_of_window + 1, "backlog"),
        ] {
            let tasks = [json!({"id":"t", "status":"open", "priority":0, "dueAt":at(due)})];
            assert_eq!(rank(&tasks, now, days)[0].bucket, expected, "{due}");
        }
        for (age, expected) in [(48 * 3_600_000, "inbound"), (48 * 3_600_000 + 1, "backlog")] {
            let tasks = [json!({"id":"t", "status":"open", "priority":0,
                "source":"email", "createdAt":at(now - age)})];
            assert_eq!(rank(&tasks, now, days)[0].bucket, expected, "{age}");
        }
    }

    #[test]
    fn qa_rank_ties_keep_input_order_and_ignore_inactive_blockers() {
        let tasks = [
            json!({"id":"b", "status":"open", "priority":1, "createdAt":"invalid",
                "dueAt":"invalid", "blockedBy":["b", "done", "absent"]}),
            json!({"id":"a", "status":"open", "priority":1}),
            json!({"id":"done", "status":"done", "priority":3}),
            json!({"id":"archived", "status":"archived", "parentId":"b"}),
        ];
        let days = DayBounds {
            start_of_today: 0,
            end_of_today: DAY_MS - 1,
            end_of_window: 8 * DAY_MS - 1,
        };
        let before = tasks.clone();
        let ranked = rank(&tasks, 1000, days);
        assert_eq!(
            ranked
                .iter()
                .map(|r| (r.index, r.bucket))
                .collect::<Vec<_>>(),
            [(0, "backlog"), (1, "backlog")]
        );
        assert_eq!(tasks, before, "ranking must not change caller data");
        assert!(rank(&[], 1000, days).is_empty());
    }

    #[test]
    fn qa_rank_benchmark_has_no_timing_threshold() {
        let tasks: Vec<Value> = (0..1000)
            .map(|i| {
                json!({
                    "id":i.to_string(), "status":"open", "priority":i%4,
                    "createdAt":"2026-01-01T00:00:00Z"
                })
            })
            .collect();
        let days = DayBounds {
            start_of_today: 0,
            end_of_today: DAY_MS - 1,
            end_of_window: 8 * DAY_MS - 1,
        };
        let started = std::time::Instant::now();
        for _ in 0..10 {
            assert_eq!(std::hint::black_box(rank(&tasks, 1000, days)).len(), 1000);
        }
        eprintln!(
            "10 rankings of 1000 isolated tasks: {:?}",
            started.elapsed()
        );
    }
}
