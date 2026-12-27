//! The next run of a schedule hook's cron expression on the local wall
//! clock. Used by the cron loop, `/api/recurring-tasks` and the `scheduling`
//! tool group.
//!
//! A standard five-field expression is read as cron reads it ([`Cron`]).
//! Anything else keeps what `getNextCronDate` (src/core/cron-runner.ts) did
//! with it, so a schedule saved under Node still runs.

use chrono::{DateTime, Datelike as _, Local, NaiveDate, NaiveDateTime, Utc};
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

const MONTH_NAMES: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAY_NAMES: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// One cron field as a bit set: `*`, `a`, `a-b`, each with an optional
/// `/step` of at most `widest`, in a comma list. `names[0]` stands for `min`.
/// `None` where the text is none of that or a number is out of range.
fn field(text: &str, min: u32, max: u32, names: &[&str], widest: u32) -> Option<u64> {
    let number = |v: &str| {
        (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
            .then(|| v.parse::<u32>().ok())
            .flatten()
    };
    let value = |v: &str| {
        (min..)
            .zip(names)
            .find_map(|(n, name)| v.eq_ignore_ascii_case(name).then_some(n))
            .or_else(|| number(v))
            .filter(|n| (min..=max).contains(n))
    };
    let mut set = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (
                range,
                Some(number(step).filter(|n| (1..=widest).contains(n))?),
            ),
            None => (part, None),
        };
        let (from, to) = if range == "*" {
            (min, max)
        } else if let Some((from, to)) = range.split_once('-') {
            let (from, mut to) = (value(from)?, value(to)?);
            // `sat-sun`: at the end of a range of weekdays, `sun` is 7.
            if to == 0 && from > 0 && names.len() == DAY_NAMES.len() {
                to = max;
            }
            (from, to)
        } else {
            let from = value(range)?;
            // `5/10` runs from 5 to the end.
            (from, if step.is_some() { max } else { from })
        };
        if from > to {
            return None;
        }
        for n in (from..=to).step_by(step.unwrap_or(1) as usize) {
            set |= 1 << n;
        }
    }
    Some(set)
}

/// A standard five-field expression: the minutes, hours, days of the month,
/// months and weekdays (0 is Sunday) it allows.
struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// Both day fields restricted: a day that fits either one runs.
    either_day: bool,
}

impl Cron {
    fn parse(parts: [&str; 5]) -> Option<Self> {
        let [minute, hour, day, month, weekday] = parts;
        // `?` is Quartz for "no value" in a day field.
        let unset = |part| if part == "?" { "*" } else { part };
        let (day, weekday) = (unset(day), unset(weekday));
        // A step wider than its field leaves one value. Without a day
        // restriction such an expression keeps the older reading.
        let by_day = [day, month, weekday] != ["*"; 3];
        let widest = |max| if by_day { u32::MAX } else { max };
        let mut weekdays = field(weekday, 0, 7, &DAY_NAMES, widest(7))?;
        // 7 is Sunday too.
        weekdays |= weekdays >> 7;
        Some(Self {
            // A bare `*` minute has always meant :00 here: every minute would
            // turn a saved `* 9 * * *` into sixty runs.
            minutes: if minute == "*" {
                1
            } else {
                field(minute, 0, 59, &[], widest(59))?
            },
            hours: field(hour, 0, 23, &[], widest(23))?,
            days: field(day, 1, 31, &[], widest(31))?,
            months: field(month, 1, 12, &MONTH_NAMES, widest(12))?,
            weekdays,
            either_day: !day.starts_with('*') && !weekday.starts_with('*'),
        })
    }

    fn runs_on(&self, date: NaiveDate) -> bool {
        let day = self.days & (1 << date.day()) != 0;
        let weekday = self.weekdays & (1 << date.weekday().num_days_from_sunday()) != 0;
        self.months & (1 << date.month()) != 0
            && if self.either_day {
                day || weekday
            } else {
                day && weekday
            }
    }

    /// The first minute after `after` that it allows; `None` for a date that
    /// never comes (30 February).
    fn next_after(&self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let mut date = after.date();
        // The rarest date, 29 February, comes within eight years.
        for _ in 0..=8 * 366 {
            if self.runs_on(date) {
                for hour in (0..24).filter(|h| self.hours & (1 << h) != 0) {
                    for minute in (0..60).filter(|m| self.minutes & (1 << m) != 0) {
                        let at = date.and_hms_opt(hour, minute, 0)?;
                        if at > after {
                            return Some(at);
                        }
                    }
                }
            }
            date = date.succ_opt()?;
        }
        None
    }
}

/// The next run after the local wall clock `now` (ms); `NaN` where there is
/// none.
fn next_cron_local(expr: &str, now: LocalMs) -> LocalMs {
    let parts: Vec<&str> = js::trim(expr)
        .split(js::js_space)
        .filter(|p| !p.is_empty())
        .collect();
    if let Ok(five) = <[&str; 5]>::try_from(parts.as_slice())
        && let Some(cron) = Cron::parse(five)
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        let next = DateTime::from_timestamp_millis(now.0 as i64)
            .and_then(|at| cron.next_after(at.naive_utc()))
            .map_or(f64::NAN, |at| at.and_utc().timestamp_millis() as f64);
        return LocalMs::clip(next);
    }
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
    fn day_month_and_weekday_fields_are_read() {
        // NOW is Wednesday 25 November 2026, 10:20:30.
        for (expr, want) in [
            ("0 9 * * 1-5", "2026-11-26T09:00:00.000"),
            ("0 9 * * 1", "2026-11-30T09:00:00.000"),
            ("0 9 * * MON", "2026-11-30T09:00:00.000"),
            ("0 9 * * 0", "2026-11-29T09:00:00.000"),
            ("0 9 * * 7", "2026-11-29T09:00:00.000"),
            ("0 11 * * sat,sun", "2026-11-28T11:00:00.000"),
            ("0 9 1 * *", "2026-12-01T09:00:00.000"),
            ("0 9 * 1 *", "2027-01-01T09:00:00.000"),
            // Both day fields: either one.
            ("0 9 1 * 1", "2026-11-30T09:00:00.000"),
            // A `*` in one of them: both.
            ("0 9 */2 * 1", "2026-12-07T09:00:00.000"),
            ("0 9,17 * * *", "2026-11-25T17:00:00.000"),
            ("*/15 9-17 * * *", "2026-11-25T10:30:00.000"),
            ("5/20 * * * *", "2026-11-25T10:25:00.000"),
            // This hour still counts; Node skipped to 12:30.
            ("30 */2 * * *", "2026-11-25T10:30:00.000"),
            ("0 0 29 2 *", "2028-02-29T00:00:00.000"),
            ("0 0 30 2 *", "NaN"),
            // A `*` minute is :00, as it always was; `*/1` is every minute.
            ("* 9 * * *", "2026-11-26T09:00:00.000"),
            ("* * * * *", "2026-11-25T11:00:00.000"),
            ("*/1 * * * *", "2026-11-25T10:21:00.000"),
            ("0 9 * * sat-sun", "2026-11-28T09:00:00.000"),
            ("0 9 ? * MON", "2026-11-30T09:00:00.000"),
            ("0 */24 * * 1", "2026-11-30T00:00:00.000"),
            ("*/60 9 * * 1", "2026-11-30T09:00:00.000"),
        ] {
            assert_eq!(at(expr), want, "{expr}");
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
