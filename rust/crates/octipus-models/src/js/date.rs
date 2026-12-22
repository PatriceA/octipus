//! `new Date(string)` as V8 parses it: the ECMAScript date-time string format
//! first, then V8's legacy fallback for the free forms (`Dec 5 2026`,
//! `Tue, 01 Dec 2026 10:00:00 GMT`, `12/05/2026 10:00 PM`).
//!
//! A form without an offset is local time (date-only ISO forms are UTC), as
//! in Node; the server's zone is chrono's `Local`.

use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};

/// `Date.parse(text)`: epoch milliseconds, `None` for an Invalid Date.
#[must_use]
pub fn parse(text: &str) -> Option<f64> {
    iso(text).or_else(|| legacy(text))
}

/// `new Date(ms).toISOString()`; `None` where it throws (out of range).
#[must_use]
pub fn iso_string(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let d = chrono::DateTime::from_timestamp_millis(ms as i64)?;
    let y = chrono::Datelike::year(&d);
    let rest = d.format("-%m-%dT%H:%M:%S%.3fZ");
    Some(if (0..=9999).contains(&y) {
        format!("{y:04}{rest}")
    } else {
        format!("{}{:06}{rest}", if y < 0 { '-' } else { '+' }, y.abs())
    })
}

/// `MakeDay`/`MakeTime`: a calendar date-time with JavaScript's roll-over
/// (Feb 30 is Mar 2), as UTC milliseconds.
#[allow(clippy::cast_precision_loss, clippy::many_single_char_names)]
fn utc_ms(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64, ms: i64) -> Option<f64> {
    // Checked: a parsed number may hold up to 19 digits; overflow is Invalid.
    let months = y.checked_mul(12)?.checked_add(mo - 1)?;
    let first = NaiveDate::from_ymd_opt(
        i32::try_from(months.div_euclid(12)).ok()?,
        u32::try_from(months.rem_euclid(12)).ok()? + 1,
        1,
    )?;
    let day = first.checked_add_signed(chrono::TimeDelta::try_days(d - 1)?)?;
    let base = day.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis();
    let clock = h
        .checked_mul(60)?
        .checked_add(mi)?
        .checked_mul(60)?
        .checked_add(s)?
        .checked_mul(1000)?
        .checked_add(ms)?;
    Some(base.checked_add(clock)? as f64)
}

/// UTC milliseconds of a local wall-clock time (`LocalTime` → UTC).
fn local_ms(utc_wall: f64) -> Option<f64> {
    #[allow(clippy::cast_possible_truncation)]
    let naive = chrono::DateTime::from_timestamp_millis(utc_wall as i64)?.naive_utc();
    let local = Local.from_local_datetime(&naive).earliest()?;
    #[allow(clippy::cast_precision_loss)]
    Some(local.timestamp_millis() as f64)
}

fn digits(s: &str, n: usize) -> Option<(i64, &str)> {
    let head = s.get(..n)?;
    head.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| (head.parse().ok(), &s[n..]))
        .and_then(|(v, r)| Some((v?, r)))
}

/// The ECMAScript date-time string format (`YYYY-MM-DDTHH:mm:ss.sssZ` and its
/// shortenings, `±YYYYYY` years).
#[allow(clippy::many_single_char_names)] // calendar fields
fn iso(s: &str) -> Option<f64> {
    let (year, mut r) = match s.as_bytes().first()? {
        b'+' | b'-' => {
            let (y, r) = digits(&s[1..], 6)?;
            if s.starts_with('-') && y == 0 {
                return None;
            }
            (if s.starts_with('-') { -y } else { y }, r)
        }
        _ => digits(s, 4)?,
    };
    let (mut month, mut day) = (1, 1);
    if let Some(x) = r.strip_prefix('-') {
        (month, r) = digits(x, 2)?;
        if let Some(x) = r.strip_prefix('-') {
            (day, r) = digits(x, 2)?;
        }
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if r.is_empty() {
        return utc_ms(year, month, day, 0, 0, 0, 0);
    }
    let x = r.strip_prefix(['T', 't'])?;
    let (h, x) = digits(x, 2)?;
    let (mi, mut x) = digits(x.strip_prefix(':')?, 2)?;
    let (mut sec, mut ms) = (0, 0);
    if let Some(y) = x.strip_prefix(':') {
        (sec, x) = digits(y, 2)?;
        if let Some(y) = x.strip_prefix('.') {
            let n = y.bytes().take_while(u8::is_ascii_digit).count();
            if n == 0 {
                return None;
            }
            let frac = &y[..n];
            if h == 24 && frac.bytes().any(|b| b != b'0') {
                return None;
            }
            ms = format!("{frac:0<3}")[..3].parse().ok()?;
            x = &y[n..];
        }
    }
    if h > 24 || mi > 59 || sec > 59 || (h == 24 && (mi | sec) != 0) {
        return None;
    }
    let wall = utc_ms(year, month, day, h, mi, sec, ms)?;
    match x {
        "" => local_ms(wall),
        "Z" | "z" => Some(wall),
        _ => {
            let sign = match x.as_bytes()[0] {
                b'+' => 1.0,
                b'-' => -1.0,
                _ => return None,
            };
            let (oh, y) = digits(&x[1..], 2)?;
            let (om, y) = digits(y.strip_prefix(':').unwrap_or(y), 2)?;
            if !y.is_empty() || oh > 23 || om > 59 {
                return None;
            }
            #[allow(clippy::cast_precision_loss)]
            Some(wall - sign * ((oh * 60 + om) * 60_000) as f64)
        }
    }
}

/// V8's legacy date parser, for the forms people and providers write.
// ponytail: V8's `DateParser` keyword tables and composer rules for the
// common forms (named months, US m/d/y, y/m/d, 12-hour clocks, GMT/UTC/Z and
// US zone names, ±hhmm offsets, parenthesised comments, weekday names).
// Exotic inputs V8 also accepts may read as Invalid Date here.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
fn legacy(s: &str) -> Option<f64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    #[derive(Clone, Copy, PartialEq)]
    enum Tok {
        Num(i64, usize),
        Word(usize, usize),
        Sym(u8),
    }
    let b = s.as_bytes();
    let mut toks = vec![];
    let mut i = 0;
    let mut depth = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'(' {
            depth += 1;
            i += 1;
        } else if c == b')' && depth > 0 {
            depth -= 1;
            i += 1;
        } else if depth > 0 || c.is_ascii_whitespace() || c == b',' {
            i += 1;
        } else if c.is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            toks.push(Tok::Num(s[start..i].parse().ok()?, i - start));
        } else if c.is_ascii_alphabetic() {
            let start = i;
            while i < b.len() && b[i].is_ascii_alphabetic() {
                i += 1;
            }
            toks.push(Tok::Word(start, i));
        } else {
            toks.push(Tok::Sym(c));
            i += 1;
        }
    }
    let mut nums: Vec<(i64, usize)> = vec![];
    let mut month: Option<i64> = None;
    let mut time: Vec<i64> = vec![];
    let mut ms = 0;
    let mut pm: Option<bool> = None;
    let mut tz: Option<i64> = None;
    let mut seen_number = false;
    let mut k = 0;
    while k < toks.len() {
        match toks[k] {
            Tok::Num(n, len) => {
                seen_number = true;
                if toks.get(k + 1) == Some(&Tok::Sym(b':')) && time.is_empty() {
                    // h:m[:s[.ms]]
                    time.push(n);
                    k += 2;
                    while let Some(Tok::Num(v, _)) = toks.get(k) {
                        time.push(*v);
                        k += 1;
                        if toks.get(k) == Some(&Tok::Sym(b':')) && time.len() < 3 {
                            k += 1;
                        } else {
                            break;
                        }
                    }
                    if time.len() == 3
                        && toks.get(k) == Some(&Tok::Sym(b'.'))
                        && let Some(Tok::Num(v, l)) = toks.get(k + 1)
                    {
                        let digits = format!("{v:0>w$}", w = *l);
                        ms = format!("{digits:0<3}")[..3].parse().ok()?;
                        k += 2;
                    }
                    continue;
                }
                nums.push((n, len));
            }
            Tok::Word(a, e) => {
                let w = s[a..e].to_ascii_lowercase();
                if w.len() >= 3
                    && let Some(m) = MONTHS.iter().position(|m| w.starts_with(m))
                {
                    month = Some(i64::try_from(m).ok()? + 1);
                } else if w == "am" || w == "pm" {
                    pm = Some(w == "pm");
                } else if matches!(w.as_str(), "ut" | "utc" | "gmt" | "z") {
                    tz = Some(0);
                } else if let Some(off) = match w.as_str() {
                    "est" => Some(-5),
                    "edt" | "cst" => Some(if w == "edt" { -4 } else { -6 }),
                    "cdt" | "mst" => Some(if w == "cdt" { -5 } else { -7 }),
                    "mdt" | "pst" => Some(if w == "mdt" { -6 } else { -8 }),
                    "pdt" => Some(-7),
                    _ => None,
                } {
                    tz = Some(off * 60);
                } else if !seen_number {
                    // A weekday or other word before the date: ignored.
                } else {
                    return None;
                }
            }
            Tok::Sym(c @ (b'+' | b'-')) if !time.is_empty() || tz.is_some() => {
                let Some(Tok::Num(n, len)) = toks.get(k + 1) else {
                    return None;
                };
                let mut minutes = if *len <= 2 {
                    n * 60
                } else {
                    (n / 100) * 60 + n % 100
                };
                k += 2;
                if *len <= 2
                    && toks.get(k) == Some(&Tok::Sym(b':'))
                    && let Some(Tok::Num(m, _)) = toks.get(k + 1)
                {
                    minutes = minutes.checked_add(*m)?;
                    k += 2;
                }
                let sign = if c == b'-' { -1 } else { 1 };
                tz = Some(tz.unwrap_or(0).checked_add(sign * minutes)?);
                continue;
            }
            // A sign before any number is no date V8 reads.
            Tok::Sym(b'+' | b'-') if k == 0 => return None,
            Tok::Sym(b'/' | b'-' | b'.') => {}
            Tok::Sym(_) => return None,
        }
        k += 1;
    }
    let year_of = |(n, len): (i64, usize)| {
        if len <= 2 && n < 50 {
            2000 + n
        } else if len <= 2 && n < 100 {
            1900 + n
        } else {
            n
        }
    };
    let (y, mo, d) = match (month, nums.as_slice()) {
        (Some(m), [d]) => (2001, m, d.0),
        (Some(m), [a, b]) if a.0 > 31 || a.1 > 2 => (year_of(*a), m, b.0),
        (Some(m), [a, b]) => (year_of(*b), m, a.0),
        (None, [a, b, c]) if a.0 > 31 || a.1 > 2 => (year_of(*a), b.0, c.0),
        (None, [a, b, c]) => (year_of(*c), a.0, b.0),
        (None, [a, b]) => (2001, a.0, b.0),
        _ => return None,
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let mut h = time.first().copied().unwrap_or(0);
    let mi = time.get(1).copied().unwrap_or(0);
    let sec = time.get(2).copied().unwrap_or(0);
    if let Some(p) = pm {
        if !(1..=12).contains(&h) {
            return None;
        }
        h = h % 12 + if p { 12 } else { 0 };
    }
    if h > 24 || mi > 59 || sec > 59 || (h == 24 && (mi | sec | ms) != 0) {
        return None;
    }
    let wall = utc_ms(y, mo, d, h, mi, sec, ms)?;
    #[allow(clippy::cast_precision_loss)]
    match tz {
        Some(t) => Some(wall - t.checked_mul(60_000)? as f64),
        None => local_ms(wall),
    }
}

/// `NaiveDateTime` of [`parse`], for callers that store a timestamp.
#[must_use]
pub fn parse_naive_utc(text: &str) -> Option<NaiveDateTime> {
    #[allow(clippy::cast_possible_truncation)]
    parse(text)
        .and_then(|ms| chrono::DateTime::from_timestamp_millis(ms as i64))
        .map(|d| d.naive_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> String {
        parse(s)
            .and_then(iso_string)
            .unwrap_or_else(|| "Invalid".into())
    }

    #[test]
    fn iso_forms() {
        assert_eq!(at("2026-12-05"), "2026-12-05T00:00:00.000Z");
        assert_eq!(at("2026-12"), "2026-12-01T00:00:00.000Z");
        assert_eq!(at("2026"), "2026-01-01T00:00:00.000Z");
        assert_eq!(at("2026-12-05T10:20:30.1234Z"), "2026-12-05T10:20:30.123Z");
        assert_eq!(at("2026-12-05T10:20+02:00"), "2026-12-05T08:20:00.000Z");
        assert_eq!(at("2026-02-30"), "2026-03-02T00:00:00.000Z");
        assert_eq!(at("+010000-01-01T00:00:00Z"), "+010000-01-01T00:00:00.000Z");
        assert_eq!(at("2026-13-01"), "Invalid");
        assert_eq!(at("-000000-01-01"), "Invalid");
        assert_eq!(at("2026-12-05T24:00:00Z"), "2026-12-06T00:00:00.000Z");
        assert_eq!(at("garbage"), "Invalid");
        assert_eq!(at(""), "Invalid");
    }

    #[test]
    fn iso_midnight_requires_zero_time_components() {
        assert_eq!(at("2026-12-05t24:00:00.0000z"), "2026-12-06T00:00:00.000Z");
        assert_eq!(at("2026-12-05T24:00:00.0001Z"), "Invalid");
        assert_eq!(at("2026-12-05T24:01Z"), "Invalid");
    }

    #[test]
    fn iso_offsets_allow_both_spellings_and_validate_the_range() {
        assert_eq!(at("2026-12-05T10:20+0200"), "2026-12-05T08:20:00.000Z");
        assert_eq!(at("2026-12-05T10:20+2400"), "Invalid");
        assert_eq!(at("2026-12-05T10:20+02"), "Invalid");
        assert_eq!(at("2026-12-5T10:20Z"), "Invalid");
    }

    #[test]
    fn legacy_forms_with_zones() {
        assert_eq!(
            at("Tue, 01 Dec 2026 10:00:00 GMT"),
            "2026-12-01T10:00:00.000Z"
        );
        assert_eq!(at("Dec 5 2026 10:00 PM UTC"), "2026-12-05T22:00:00.000Z");
        assert_eq!(at("12/05/2026 10:00 GMT+0100"), "2026-12-05T09:00:00.000Z");
        assert_eq!(at("2026/12/05 10:00:00 Z"), "2026-12-05T10:00:00.000Z");
        assert_eq!(at("5 December 2026 00:00 EST"), "2026-12-05T05:00:00.000Z");
        assert_eq!(
            at("Monday (comment) Dec 7 2026 GMT"),
            "2026-12-07T00:00:00.000Z"
        );
        assert_eq!(at("Dec 7 2026 nonsense"), "Invalid");
        assert_eq!(iso_string(f64::NAN), None);
    }

    #[test]
    fn huge_numbers_are_invalid_not_overflow() {
        assert_eq!(at("Dec 5 9223372036854775807"), "Invalid");
        assert_eq!(at("Dec 5 2026 10:00 GMT+01:9223372036854775807"), "Invalid");
        assert_eq!(
            at("1/2/999999999999999999 10:00 GMT+9223372036854775807"),
            "Invalid"
        );
    }
}
