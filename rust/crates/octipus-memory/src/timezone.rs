//! The owner's calendar for memory dates: `resolveUserTimezone` without a
//! reported zone (src/core/tasks/timezone.ts), `isValidTimezone` and
//! `dateOnlyToEndOfDay` (src/core/tasks/rank.ts), and the extractor's
//! `ownerTimezone`, `localDate` and `expiryOf`.
//!
//! Zone arithmetic (Node: `Intl`) is Postgres's, as in octipus-api's
//! reminders and task ranking: the wall clock of an instant is `AT TIME
//! ZONE`, and a zone is valid when `pg_timezone_names` knows it,
//! case-insensitively. Both read the IANA database, so they agree but for
//! tzdata version skew.

use std::collections::HashSet;

use chrono::{Datelike, Days, NaiveDate};
use sqlx::PgPool;
use tokio::sync::OnceCell;

use crate::text::{is_js_space, js_trim};

// ponytail: third copy of the zone list and validity rule (octipus-api
// reminders.rs and routes/tasks/rank.rs keep theirs private); move all three
// into one shared crate when a fourth caller needs them.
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

/// `isValidTimezone` against a zone list: an IANA name, never a bare offset
/// (`/^\s*[+-]/`, `/^\s*(?:utc|gmt)\s*[+-]/i`).
fn valid_in(zones: &HashSet<String>, tz: &str) -> bool {
    let t = tz.trim_start_matches(is_js_space).to_ascii_lowercase();
    let signed = |s: &str| s.trim_start_matches(is_js_space).starts_with(['+', '-']);
    let offset = signed(&t)
        || ["utc", "gmt"]
            .iter()
            .any(|p| t.strip_prefix(p).is_some_and(signed));
    !tz.is_empty() && !offset && zones.contains(&tz.to_ascii_lowercase())
}

/// `isValidTimezone`.
///
/// # Errors
/// The zone list could not be read.
pub async fn is_valid_timezone(db: &PgPool, tz: &str) -> Result<bool, sqlx::Error> {
    Ok(valid_in(zones(db).await?, tz))
}

/// `tz` when valid, else `UTC` (what `localDate` and `dateOnlyToEndOfDay` use).
async fn zone_or_utc<'a>(db: &PgPool, tz: &'a str) -> Result<&'a str, sqlx::Error> {
    Ok(if is_valid_timezone(db, tz).await? {
        tz
    } else {
        "UTC"
    })
}

/// `ownerTimezone`: the zone saved in the owner's preferences when valid,
/// else `UTC`; a failed read is logged and reads as `UTC`.
pub async fn owner_timezone(db: &PgPool, user_id: &str) -> String {
    let resolved = async {
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT preferences->>'timezone' FROM users
              WHERE id = $1::uuid AND jsonb_typeof(preferences->'timezone') = 'string'",
        )
        .bind(user_id)
        .fetch_optional(db)
        .await?
        .flatten();
        let zones = zones(db).await?;
        Ok::<_, sqlx::Error>(stored.filter(|z| valid_in(zones, z)))
    };
    match resolved.await {
        Ok(zone) => zone.unwrap_or_else(|| "UTC".to_owned()),
        Err(err) => {
            tracing::warn!(%err, user_id, "memory: could not read the owner's timezone — dates read as UTC");
            "UTC".to_owned()
        }
    }
}

/// A wall-clock reading (`wallClockIn`).
struct Wall {
    date: NaiveDate,
    hour: u32,
    minute: u32,
    second: u32,
}

/// The wall clock of epoch-ms `ms` in the valid zone `zone`.
async fn wall_clock(db: &PgPool, ms: i64, zone: &str) -> Result<Wall, sqlx::Error> {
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
    Ok(Wall {
        date: NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| bad())?,
        hour: next()?,
        minute: next()?,
        second: next()?,
    })
}

/// `Date.UTC(year, month0, day)` in ms, months and days running past their
/// range as in JavaScript (day 0 is the last day of the month before; a year
/// 0–99 is 1900–1999). `None` past chrono's range.
fn date_utc(year: i32, month0: i32, day: i32) -> Option<i64> {
    let year = if (0..=99).contains(&year) {
        year + 1900
    } else {
        year
    };
    let total = i64::from(year) * 12 + i64::from(month0);
    let first = NaiveDate::from_ymd_opt(
        i32::try_from(total.div_euclid(12)).ok()?,
        u32::try_from(total.rem_euclid(12)).ok()? + 1,
        1,
    )?;
    let shift = i64::from(day) - 1;
    let date = if shift >= 0 {
        first.checked_add_days(Days::new(shift.unsigned_abs()))?
    } else {
        first.checked_sub_days(Days::new(shift.unsigned_abs()))?
    };
    Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
}

/// `offsetAt`: the zone's UTC offset (ms) in force at `ms`.
async fn offset_at(db: &PgPool, ms: i64, zone: &str) -> Result<i64, sqlx::Error> {
    let w = wall_clock(db, ms, zone).await?;
    let wall = w
        .date
        .and_hms_opt(w.hour, w.minute, w.second)
        .map_or(0, |t| t.and_utc().timestamp_millis());
    Ok(wall - ms.div_euclid(1000) * 1000)
}

/// `localMidnightIn`: two passes, because on a DST day the offset at the
/// guessed instant is not the offset at midnight.
async fn local_midnight(
    db: &PgPool,
    year: i32,
    month: i32,
    day: i32,
    zone: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let Some(naive) = date_utc(year, month - 1, day) else {
        return Ok(None);
    };
    let candidate = naive - offset_at(db, naive, zone).await?;
    Ok(Some(naive - offset_at(db, candidate, zone).await?))
}

/// `dateOnlyToEndOfDay` (= `expiryOf` for a string): a bare `YYYY-MM-DD` as
/// the last millisecond of that day in `tz` (a valid zone, else UTC), as
/// epoch ms. `None` for anything that is not a bare date.
///
/// # Errors
/// A failed zone query.
pub async fn date_only_to_end_of_day(
    db: &PgPool,
    value: &str,
    tz: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let Some((y, m, d)) = date_only(js_trim(value)) else {
        return Ok(None);
    };
    let zone = zone_or_utc(db, tz).await?;
    Ok(local_midnight(db, y, m, d + 1, zone)
        .await?
        .map(|ms| ms - 1))
}

/// `/^(\d{4})-(\d{2})-(\d{2})$/`.
fn date_only(s: &str) -> Option<(i32, i32, i32)> {
    let b = s.as_bytes();
    let shape = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9]
            .iter()
            .all(|&i| b[i].is_ascii_digit());
    if !shape {
        return None;
    }
    Some((
        s[..4].parse().ok()?,
        s[5..7].parse().ok()?,
        s[8..].parse().ok()?,
    ))
}

/// `localDate`: the owner's calendar date (`YYYY-MM-DD`) at `now_ms` in `tz`
/// (a valid zone, else UTC).
///
/// # Errors
/// A failed zone query.
pub async fn local_date(db: &PgPool, now_ms: i64, tz: &str) -> Result<String, sqlx::Error> {
    let zone = zone_or_utc(db, tz).await?;
    let d = wall_clock(db, now_ms, zone).await?.date;
    Ok(format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_utc_runs_past_ranges_like_javascript() {
        // Date.UTC(2026, 1, 31) = 2026-03-03; Date.UTC(2026, 12, 1) = 2027-01-01.
        assert_eq!(date_utc(2026, 1, 31), Some(1_772_496_000_000));
        assert_eq!(date_utc(2026, 12, 1), Some(1_798_761_600_000));
        // Day 0 is the day before the 1st; month -1 is December of the year before.
        assert_eq!(date_utc(2026, 2, 0), date_utc(2026, 1, 28));
        assert_eq!(date_utc(2026, -1, 1), date_utc(2025, 11, 1));
        // Two-digit years are 19xx.
        assert_eq!(date_utc(99, 0, 1), date_utc(1999, 0, 1));
    }

    #[test]
    fn bare_dates_only() {
        assert_eq!(date_only("2026-11-16"), Some((2026, 11, 16)));
        assert_eq!(date_only("2026-13-40"), Some((2026, 13, 40)));
        assert_eq!(date_only("2026-1-16"), None);
        assert_eq!(date_only("2026-11-16T00:00"), None);
        assert_eq!(date_only("２０２６-11-16"), None);
    }

    #[test]
    fn offsets_are_no_zones() {
        let zones: HashSet<String> = ["utc", "europe/berlin", "etc/gmt-1"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert!(valid_in(&zones, "Europe/Berlin"));
        assert!(valid_in(&zones, "UTC"));
        assert!(valid_in(&zones, "Etc/GMT-1"));
        assert!(!valid_in(&zones, "+05:30"));
        assert!(!valid_in(&zones, " UTC +1"));
        assert!(!valid_in(&zones, ""));
        assert!(!valid_in(&zones, "Mars/Olympus"));
    }
}
