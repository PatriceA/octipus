//! `getNextCronDate` (src/core/cron-runner.ts): the next run of a schedule
//! hook's cron expression, as Node's `Date` arithmetic computes it on the
//! local wall clock. Used by the cron loop, `/api/recurring-tasks` and the
//! `scheduling` tool group.

use chrono::{DateTime, Local, Utc};
use octipus_models::js;

/// JavaScript `Date` arithmetic on a local wall clock, in ms (`NaN` = an
/// invalid date). Every setter keeps the other fields, overflow carries.
#[derive(Clone, Copy)]
struct LocalMs(f64);

const DAY: f64 = 86_400_000.0;
const HOUR: f64 = 3_600_000.0;
const MINUTE: f64 = 60_000.0;

impl LocalMs {
    fn day(self) -> f64 {
        (self.0 / DAY).floor()
    }
    fn tod(self) -> f64 {
        self.0 - self.day() * DAY
    }
    fn hours(self) -> f64 {
        (self.tod() / HOUR).floor()
    }
    fn minutes(self) -> f64 {
        (self.tod() % HOUR / MINUTE).floor()
    }
    fn sub_minute(self) -> f64 {
        self.tod() % MINUTE
    }
    /// `TimeClip`, as far as the local offset goes.
    fn clip(v: f64) -> Self {
        Self(if v.is_finite() && v.abs() <= 8.64e15 {
            v
        } else {
            f64::NAN
        })
    }
    fn set_minutes(self, m: f64) -> Self {
        Self::clip(self.day() * DAY + self.hours() * HOUR + m.trunc() * MINUTE + self.sub_minute())
    }
    fn set_hours(self, h: f64) -> Self {
        Self::clip(
            self.day() * DAY + h.trunc() * HOUR + self.minutes() * MINUTE + self.sub_minute(),
        )
    }
    fn next_day(self) -> Self {
        Self::clip(self.0 + DAY)
    }
    /// `setSeconds(0); setMilliseconds(0)`.
    fn whole_minute(self) -> Self {
        Self::clip(self.day() * DAY + self.hours() * HOUR + self.minutes() * MINUTE)
    }
}

/// `parseInt(text, 10)` as a number (`NaN` for none).
fn parse_int(text: &str) -> f64 {
    js::parse_int(text).unwrap_or(f64::NAN)
}

/// `^\*\/(\d+)$`.
fn every(part: &str) -> Option<f64> {
    let n = part.strip_prefix("*/")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| parse_int(n))
}

/// `getNextCronDate(expr)` on the local wall clock `now` (ms); `NaN` where
/// Node's `Date` would be invalid.
fn next_cron_local(expr: &str, now: LocalMs) -> LocalMs {
    let parts: Vec<&str> = js::trim(expr)
        .split(js::js_space)
        .filter(|p| !p.is_empty())
        .collect();
    let [min_part, hour_part, _, _, _, ..] = parts[..] else {
        // Fallback: an interval in minutes (`parseInt(digits) || 60`).
        let digits: String = expr.chars().filter(char::is_ascii_digit).collect();
        let n = parse_int(&digits);
        let n = if n.is_nan() || n == 0.0 { 60.0 } else { n };
        return LocalMs::clip(now.0 + n * MINUTE);
    };
    if let Some(interval) = every(min_part) {
        let next_min = ((now.minutes() + 1.0) / interval).ceil() * interval;
        let next = if next_min >= 60.0 {
            now.set_hours(now.hours() + 1.0)
                .set_minutes(next_min - 60.0)
        } else {
            now.set_minutes(next_min)
        };
        return next.whole_minute();
    }
    if let Some(interval) = every(hour_part) {
        let next_hour = ((now.hours() + 1.0) / interval).ceil() * interval;
        let next = if next_hour >= 24.0 {
            now.next_day().set_hours(next_hour - 24.0)
        } else {
            now.set_hours(next_hour)
        };
        let m = if min_part == "*" {
            0.0
        } else {
            parse_int(min_part)
        };
        return next
            .set_minutes(if m.is_nan() { 0.0 } else { m })
            .whole_minute();
    }
    let target_min = if min_part == "*" {
        0.0
    } else {
        parse_int(min_part)
    };
    let next = now.set_minutes(target_min).whole_minute();
    if hour_part == "*" {
        if now.minutes() >= target_min {
            return next.set_hours(next.hours() + 1.0);
        }
        return next;
    }
    let next = next.set_hours(parse_int(hour_part));
    if next.0 <= now.0 {
        next.next_day()
    } else {
        next
    }
}

/// `getNextCronDate(expr)` now, as `toISOString`; `None` where Node's date
/// is invalid (or past what chrono holds).
// ponytail: one local offset (now's) for the whole computation; a run across
// a DST change lands an hour off where Node re-reads the offset per setter.
#[must_use]
pub fn next_cron(expr: &str) -> Option<String> {
    let at = next_cron_after(expr, Utc::now())?;
    Some(at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// The run the scheduler sets after one claimed at `after`: [`next_cron`]
/// from that moment, for callers that list runs ahead of time.
#[must_use]
pub fn next_cron_after(expr: &str, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let offset = after.with_timezone(&Local).offset().local_minus_utc();
    let offset = f64::from(offset) * 1000.0;
    #[allow(clippy::cast_precision_loss)]
    let local = LocalMs(after.timestamp_millis() as f64 + offset);
    let next = next_cron_local(expr, local).0 - offset;
    if !next.is_finite() {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    DateTime::<Utc>::from_timestamp_millis(next as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-25T10:20:30.400 on the local clock.
    const NOW: f64 = 1_795_602_030_400.0;

    fn at(expr: &str) -> String {
        let v = next_cron_local(expr, LocalMs(NOW)).0;
        if v.is_nan() {
            return "NaN".into();
        }
        #[allow(clippy::cast_possible_truncation)]
        DateTime::<Utc>::from_timestamp_millis(v as i64)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S%.3f")
            .to_string()
    }

    #[test]
    fn next_cron_matches_node() {
        // Expected values: src/core/cron-runner.ts run under TZ=UTC with this clock.
        for (expr, want) in [
            ("0 9 * * *", "2026-11-26T09:00:00.000"),
            ("30 11 * * *", "2026-11-25T11:30:00.000"),
            ("20 10 * * *", "2026-11-26T10:20:00.000"),
            ("*/15 * * * *", "2026-11-25T10:30:00.000"),
            ("*/7 * * * *", "2026-11-25T10:21:00.000"),
            ("*/50 * * * *", "2026-11-25T10:50:00.000"),
            ("*/90 * * * *", "2026-11-25T11:30:00.000"),
            ("30 */2 * * *", "2026-11-25T12:30:00.000"),
            ("x */5 * * *", "2026-11-25T15:00:00.000"),
            ("0 */30 * * *", "2026-11-26T06:00:00.000"),
            ("45 * * * *", "2026-11-25T10:45:00.000"),
            ("10 * * * *", "2026-11-25T11:10:00.000"),
            ("75 23 * * *", "2026-11-25T23:15:00.000"),
            ("every 5", "2026-11-25T10:25:30.400"),
            ("nothing", "2026-11-25T11:20:30.400"),
            ("", "2026-11-25T11:20:30.400"),
            ("*/0 * * * *", "NaN"),
            ("abc 9 * * *", "NaN"),
            ("5 abc * * *", "NaN"),
        ] {
            assert_eq!(at(expr), want, "{expr}");
        }
    }

    #[test]
    #[allow(clippy::float_cmp)] // Integer milliseconds below 2^53 are exact.
    fn minute_steps_roll_over_calendar_boundaries() {
        for (now, want) in [
            ("2026-12-31T23:59:59.999Z", "2027-01-01T00:00:00.000Z"),
            ("2028-02-28T23:59:59.999Z", "2028-02-29T00:00:00.000Z"),
            ("2028-02-29T23:59:59.999Z", "2028-03-01T00:00:00.000Z"),
            ("2027-02-28T23:59:59.999Z", "2027-03-01T00:00:00.000Z"),
            ("2026-11-25T10:30:00.000Z", "2026-11-25T10:45:00.000Z"),
        ] {
            #[allow(clippy::cast_precision_loss)]
            let clock = LocalMs(
                DateTime::parse_from_rfc3339(now)
                    .unwrap()
                    .timestamp_millis() as f64,
            );
            #[allow(clippy::cast_precision_loss)]
            let expected = DateTime::parse_from_rfc3339(want)
                .unwrap()
                .timestamp_millis() as f64;
            assert_eq!(next_cron_local("*/15 * * * *", clock).0, expected, "{now}");
        }
    }

    #[test]
    #[allow(clippy::float_cmp)] // Integer milliseconds below 2^53 are exact.
    fn invalid_steps_and_timeclip_overflow_stay_invalid() {
        for expr in [
            "*/0 * * * *",
            "0 */0 * * *",
            "x x * * *",
            "every 999999999999999999999",
        ] {
            assert!(next_cron_local(expr, LocalMs(NOW)).0.is_nan(), "{expr}");
        }
        // Malformed short expressions use Node's documented 60-minute fallback.
        assert_eq!(next_cron_local("every 0", LocalMs(NOW)).0, NOW + HOUR);
        assert_eq!(
            next_cron_local("\u{feff}*/15\t*  * * *\u{a0}", LocalMs(NOW)).0,
            next_cron_local("*/15 * * * *", LocalMs(NOW)).0
        );
    }
}
