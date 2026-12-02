//! `parseQuickAdd` and `dueChipLabel` of src/core/tasks/quick-add.ts: a
//! capture line ("call dentist tomorrow 3pm !high #personal") read into a
//! title, due date and time, priority, star, list and repeat, with the chips
//! (tokens) it read. Pure: the caller supplies today's date and the minute
//! of the day in the user's zone.
//!
//! The patterns are Node's JavaScript regular expressions, run by `regress` (ECMAScript
//! semantics: lookbehind, `\p{L}`, `i`+`u` case folding), so every match
//! position equals Node's. Token offsets are UTF-16 like Node's.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use chrono::{Datelike, Days, NaiveDate};
use octipus_models::js::{self, js_space};
use regress::{Match, Regex};
use serde_json::{Value, json};

use crate::pipeline::Failure;

const ANY_WEEKDAY: &str = "sunday|sun|monday|mon|tuesday|tues|tue|wednesday|wed|thursday|thurs|thur|thu|friday|fri|saturday|sat";
const FULL_WEEKDAY: &str = "sunday|monday|tuesday|wednesday|thursday|friday|saturday";
const MONTH: &str = "january|jan|february|feb|march|mar|april|apr|may|june|jun|july|jul|august|aug|september|sept|sep|october|oct|november|nov|december|dec";
const LEAD: &str = r"(?:(?:on|by|due)\s+)?";
const START: &str = r"(?<=^|[\s(\[])";
const END: &str = r"(?=$|[\s,;!?)\]]|[.:](?=\s|$))";
const WEEKDAY_TITLE: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTH_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn weekday_of(word: &str) -> Option<u32> {
    Some(match word {
        "sunday" | "sun" => 0,
        "monday" | "mon" => 1,
        "tuesday" | "tues" | "tue" => 2,
        "wednesday" | "wed" => 3,
        "thursday" | "thurs" | "thur" | "thu" => 4,
        "friday" | "fri" => 5,
        "saturday" | "sat" => 6,
        _ => return None,
    })
}

fn month_of(word: &str) -> Option<u32> {
    Some(match word {
        "january" | "jan" => 1,
        "february" | "feb" => 2,
        "march" | "mar" => 3,
        "april" | "apr" => 4,
        "may" => 5,
        "june" | "jun" => 6,
        "july" | "jul" => 7,
        "august" | "aug" => 8,
        "september" | "sept" | "sep" => 9,
        "october" | "oct" => 10,
        "november" | "nov" => 11,
        "december" | "dec" => 12,
        _ => return None,
    })
}

/// Compiled patterns by `(source, flags)`.
type Compiled = HashMap<(String, String), Arc<Regex>>;

/// A compiled pattern, each compiled once per process (they are all constant).
fn re(source: &str, flags: &str) -> Result<Arc<Regex>, Failure> {
    static CACHE: LazyLock<Mutex<Compiled>> = LazyLock::new(Mutex::default);
    let key = (source.to_owned(), flags.to_owned());
    if let Some(hit) = CACHE.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return Ok(hit);
    }
    let compiled = Arc::new(
        Regex::with_flags(source, flags)
            .map_err(|e| Failure::internal(format!("quick-add pattern: {e}")))?,
    );
    if let Ok(mut c) = CACHE.lock() {
        c.insert(key, compiled.clone());
    }
    Ok(compiled)
}

/// `iso(d)`: the year as JavaScript prints it, month and day padded.
fn iso(d: NaiveDate) -> String {
    format!("{}-{:02}-{:02}", d.year(), d.month(), d.day())
}

/// `validDate` of raw parts: `Date.UTC` reads years 0–99 as 1900–1999, so
/// those never round-trip.
fn valid_date(year: i64, month: u32, day: u32) -> Option<NaiveDate> {
    if year < 100 {
        return None;
    }
    NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, day)
}

fn add_days(d: NaiveDate, n: u64) -> NaiveDate {
    d.checked_add_days(Days::new(n)).unwrap_or(d)
}

fn weekday(d: NaiveDate) -> u32 {
    d.weekday().num_days_from_sunday()
}

/// The next `target` weekday strictly after `today`.
fn next_weekday(today: NaiveDate, target: u32) -> NaiveDate {
    let diff = match (target + 7 - weekday(today)) % 7 {
        0 => 7,
        n => n,
    };
    add_days(today, u64::from(diff))
}

/// `target` weekday in next week (weeks start on Monday).
fn weekday_next_week(today: NaiveDate, target: u32) -> NaiveDate {
    let since_monday = (weekday(today) + 6) % 7;
    let next_monday = add_days(today, u64::from(7 - since_monday));
    add_days(next_monday, u64::from((target + 6) % 7))
}

/// `dueChipLabel(date, today)`.
pub(super) fn due_chip_label(date: NaiveDate, today: NaiveDate) -> String {
    let days = (date - today).num_days();
    let name = WEEKDAY_TITLE[weekday(date) as usize];
    match days {
        0 => "Today".into(),
        1 => "Tomorrow".into(),
        2..=6 => name.into(),
        _ => {
            let year = if date.year() == today.year() {
                String::new()
            } else {
                format!(" {}", date.year())
            };
            format!(
                "{}, {} {}{year}",
                &name[..3],
                MONTH_SHORT[date.month0() as usize],
                date.day()
            )
        }
    }
}

/// `listKey`: case, and "-"/"_" as spaces.
fn list_key(name: &str) -> String {
    let lower = name.to_lowercase().replace(['-', '_'], " ");
    lower
        .split(js_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `CLAUSE_GAP`: only separators.
fn clause_gap(s: &str) -> bool {
    s.chars()
        .all(|c| js_space(c) || matches!(c, ',' | ';' | ':' | '-' | '–'))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Due,
    Time,
    Repeat,
    Priority,
    Important,
    List,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Due => "due",
            Self::Time => "time",
            Self::Repeat => "repeat",
            Self::Priority => "priority",
            Self::Important => "important",
            Self::List => "list",
        }
    }
}

/// A candidate's effect, applied in text order (Node's `apply` closures).
enum Effect {
    List(String),
    Important,
    Priority(u32),
    Repeat(Value, String),
    EveryDays(Vec<u32>),
    Date(NaiveDate),
    Word(NaiveDate, bool),
    Time(u32, u32),
}

struct Candidate {
    kind: Kind,
    start: usize,
    end: usize,
    effect: Effect,
}

/// What the effects build.
#[derive(Default)]
struct State {
    date: Option<NaiveDate>,
    time: Option<(u32, u32)>,
    priority: Option<u32>,
    important: bool,
    category: Option<String>,
    repeat: Option<Value>,
    tonight: bool,
    every_days: Option<Vec<u32>>,
}

fn hhmm((h, m): (u32, u32)) -> String {
    format!("{h:02}:{m:02}")
}

impl State {
    fn set_date(&mut self, d: NaiveDate, today: NaiveDate) -> Option<String> {
        if self.date.is_some() {
            return None;
        }
        self.date = Some(d);
        Some(due_chip_label(d, today))
    }

    /// The effect's chip label, or `None` when it reads nothing.
    fn apply(&mut self, effect: Effect, today: NaiveDate, lists: &[String]) -> Option<String> {
        match effect {
            Effect::List(typed) => {
                if self.category.is_some() {
                    return None;
                }
                let key = list_key(&typed);
                let name = lists
                    .iter()
                    .find(|l| list_key(l) == key)
                    .cloned()
                    .unwrap_or(typed);
                let label = format!("#{name}");
                self.category = Some(name);
                Some(label)
            }
            Effect::Important => {
                if self.important {
                    return None;
                }
                self.important = true;
                Some("Important".into())
            }
            Effect::Priority(p) => {
                if self.priority.is_some() {
                    return None;
                }
                self.priority = Some(p);
                Some(["", "Low", "Medium", "High"][p as usize].into())
            }
            Effect::Repeat(rule, label) => {
                if self.repeat.is_some() {
                    return None;
                }
                self.repeat = Some(rule);
                Some(label)
            }
            Effect::EveryDays(days) => {
                if self.repeat.is_some() {
                    return None;
                }
                let label = days
                    .iter()
                    .map(|d| &WEEKDAY_TITLE[*d as usize][..3])
                    .collect::<Vec<_>>()
                    .join(", ");
                self.repeat = Some(json!({ "unit": "week", "interval": 1, "weekdays": days }));
                self.every_days = Some(days);
                Some(format!("Every {label}"))
            }
            Effect::Date(d) => self.set_date(d, today),
            Effect::Word(d, tonight) => {
                let label = self.set_date(d, today);
                if label.is_some() && tonight {
                    self.tonight = true;
                }
                label
            }
            Effect::Time(h, m) => {
                if self.time.is_some() {
                    return None;
                }
                self.time = Some((h, m));
                Some(hhmm((h, m)))
            }
        }
    }
}

/// Group `i` of a match as text, `""` when it did not take part.
fn group<'t>(m: &Match, text: &'t str, i: usize) -> &'t str {
    m.group(i).map_or("", |r| &text[r])
}

fn num(s: &str) -> u32 {
    s.parse().unwrap_or(0)
}

/// `parseQuickAdd(text, { timezone, lists })` with `today` and the minute of
/// the day in that zone.
///
/// # Errors
/// Only when a pattern fails to compile (a programming error).
#[allow(clippy::too_many_lines)]
pub(super) fn parse(
    text: &str,
    today: NaiveDate,
    now_minutes: u32,
    lists: &[String],
) -> Result<Value, Failure> {
    let today_iso = iso(today);

    // Spans nothing is read from: URLs, addresses, "quoted text", \escaped words.
    let mut blocked: Vec<(usize, usize)> = vec![];
    for (source, flags) in [
        (r#""[^"]*""#, ""),
        (r"\\\S+", ""),
        (r"(?:https?:\/\/|www\.)\S+", "i"),
        (r"\S+@\S+\.\S+", ""),
        (r"\S+\.(?:com|org|net|io|de|co|app|dev)\b\S*", "i"),
    ] {
        blocked.extend(
            re(source, flags)?
                .find_iter(text)
                .map(|m| (m.start(), m.end())),
        );
    }

    let mut candidates: Vec<Candidate> = vec![];
    // Every match of `source` over free text; `make` gives its effect (None: not this one).
    let mut scan = |source: String,
                    kind: Kind,
                    make: &dyn Fn(&Match) -> Option<Effect>|
     -> Result<(), Failure> {
        for m in re(&source, "iu")?.find_iter(text) {
            let (start, end) = (m.start(), m.end());
            let free = candidates.iter().all(|c| end <= c.start || start >= c.end)
                && blocked.iter().all(|(a, b)| end <= *a || start >= *b);
            if start == end || !free {
                continue;
            }
            if let Some(effect) = make(&m) {
                candidates.push(Candidate {
                    kind,
                    start,
                    end,
                    effect,
                });
            }
        }
        Ok(())
    };
    let lower = |m: &Match, i: usize| group(m, text, i).to_lowercase();
    let date_if = |d: Option<NaiveDate>| d.map(Effect::Date);

    // ── Marks: read anywhere ──
    scan(
        format!(r"{START}#(\p{{L}}[\p{{L}}\p{{N}}_\-/]*){END}"),
        Kind::List,
        &|m| Some(Effect::List(group(m, text, 1).to_owned())),
    )?;
    scan(
        format!(r"{START}(?:\*|!important|!star){END}"),
        Kind::Important,
        &|_| Some(Effect::Important),
    )?;
    scan(
        format!(r"{START}(?:!(high|hi|h|medium|med|m|low|lo|l|[123])|(!{{2,3}})){END}"),
        Kind::Priority,
        &|m| {
            let bangs = u32::try_from(group(m, text, 2).len()).unwrap_or(0);
            let p = match (bangs, lower(m, 1).as_str()) {
                (b, _) if b > 0 => b,
                (_, "high" | "hi" | "h" | "3") => 3,
                (_, "medium" | "med" | "m" | "2") => 2,
                _ => 1,
            };
            Some(Effect::Priority(p))
        },
    )?;

    // ── Repeats: only with "every" ──
    scan(
        format!(r"{START}every\s+(\d{{1,3}}|other)\s+(day|week|month|year)s?{END}"),
        Kind::Repeat,
        &|m| {
            let n = if lower(m, 1) == "other" {
                2
            } else {
                num(group(m, text, 1))
            };
            if !(1..=365).contains(&n) {
                return None;
            }
            let unit = lower(m, 2);
            let label = format!("Every {n} {unit}s");
            Some(Effect::Repeat(
                json!({ "unit": unit, "interval": n }),
                label,
            ))
        },
    )?;
    let separator = re(r"\s*(?:,|and|&)\s*", "")?;
    scan(
        format!(r"{START}every\s+((?:{ANY_WEEKDAY})(?:\s*(?:,|and|&)\s*(?:{ANY_WEEKDAY}))*){END}"),
        Kind::Repeat,
        &|m| {
            let list = lower(m, 1);
            let mut at = 0;
            let mut words = vec![];
            for sep in separator.find_iter(&list) {
                words.push(&list[at..sep.start()]);
                at = sep.end();
            }
            words.push(&list[at..]);
            let mut days: Vec<u32> = words
                .into_iter()
                .filter_map(|w| weekday_of(js::trim(w)))
                .collect();
            days.sort_unstable();
            days.dedup();
            Some(Effect::EveryDays(days))
        },
    )?;
    scan(
        format!(r"{START}every\s+(day|weekday|workday|week|month|year){END}"),
        Kind::Repeat,
        &|m| {
            let (rule, label) = match lower(m, 1).as_str() {
                "day" => (json!({ "unit": "day", "interval": 1 }), "Daily"),
                "weekday" | "workday" => (
                    json!({ "unit": "week", "interval": 1, "weekdays": [1, 2, 3, 4, 5] }),
                    "Weekdays",
                ),
                "week" => (json!({ "unit": "week", "interval": 1 }), "Weekly"),
                "month" => (json!({ "unit": "month", "interval": 1 }), "Monthly"),
                _ => (json!({ "unit": "year", "interval": 1 }), "Yearly"),
            };
            Some(Effect::Repeat(rule, label.into()))
        },
    )?;

    // ── Dates ──
    scan(
        format!(r"{START}{LEAD}(\d{{4}})-(\d{{2}})-(\d{{2}}){END}"),
        Kind::Due,
        &|m| {
            let part = |i| group(m, text, i);
            date_if(valid_date(
                i64::from(num(part(1))),
                num(part(2)),
                num(part(3)),
            ))
        },
    )?;
    let month_day = |month: Option<u32>, day: u32, year: &str| {
        let month = month?;
        let explicit = !year.is_empty();
        let y = if explicit {
            i64::from(num(year))
        } else {
            i64::from(today.year())
        };
        // `iso(d) < todayIso` on the unchecked parts, as Node compares strings.
        let past = format!("{y}-{month:02}-{day:02}") < today_iso;
        let y = if !explicit && past { y + 1 } else { y };
        date_if(valid_date(y, month, day))
    };
    scan(
        format!(r"{START}{LEAD}({MONTH})\.?\s+(\d{{1,2}})(?:st|nd|rd|th)?(?:,?\s+(\d{{4}}))?{END}"),
        Kind::Due,
        &|m| {
            month_day(
                month_of(&lower(m, 1)),
                num(group(m, text, 2)),
                group(m, text, 3),
            )
        },
    )?;
    scan(
        format!(r"{START}{LEAD}(\d{{1,2}})(?:st|nd|rd|th)?\s+({MONTH})\.?(?:\s+(\d{{4}}))?{END}"),
        Kind::Due,
        &|m| {
            month_day(
                month_of(&lower(m, 2)),
                num(group(m, text, 1)),
                group(m, text, 3),
            )
        },
    )?;
    scan(
        format!(r"{START}{LEAD}(?:the\s+)?day\s+after\s+tomorrow{END}"),
        Kind::Due,
        &|_| Some(Effect::Date(add_days(today, 2))),
    )?;
    scan(
        format!(r"{START}{LEAD}(today|tonight|tomorrow|tmrw|tmr){END}"),
        Kind::Due,
        &|m| {
            let word = lower(m, 1);
            let today_word = word == "today" || word == "tonight";
            let d = if today_word {
                today
            } else {
                add_days(today, 1)
            };
            Some(Effect::Word(d, word == "tonight"))
        },
    )?;
    scan(
        format!(r"{START}{LEAD}next\s+({ANY_WEEKDAY}){END}"),
        Kind::Due,
        &|m| weekday_of(&lower(m, 1)).map(|w| Effect::Date(weekday_next_week(today, w))),
    )?;
    scan(
        format!(r"{START}(?:on|by|due)\s+({ANY_WEEKDAY}){END}"),
        Kind::Due,
        &|m| weekday_of(&lower(m, 1)).map(|w| Effect::Date(next_weekday(today, w))),
    )?;
    scan(format!(r"{START}({FULL_WEEKDAY}){END}"), Kind::Due, &|m| {
        weekday_of(&lower(m, 1)).map(|w| Effect::Date(next_weekday(today, w)))
    })?;
    scan(
        format!(r"{START}{LEAD}next\s+week{END}"),
        Kind::Due,
        &|_| Some(Effect::Date(weekday_next_week(today, 1))),
    )?;
    scan(
        format!(r"{START}{LEAD}(?:this\s+)?weekend{END}"),
        Kind::Due,
        &|_| {
            let d = if weekday(today) == 6 {
                today
            } else {
                next_weekday(today, 6)
            };
            Some(Effect::Date(d))
        },
    )?;
    scan(
        format!(r"{START}{LEAD}next\s+month{END}"),
        Kind::Due,
        &|_| {
            let (y, m) = if today.month() == 12 {
                (today.year() + 1, 1)
            } else {
                (today.year(), today.month() + 1)
            };
            date_if(valid_date(i64::from(y), m, 1))
        },
    )?;
    scan(
        format!(r"{START}in\s+(\d{{1,3}}|a|an|one)\s+(day|week|month)s?{END}"),
        Kind::Due,
        &|m| {
            let n_text = group(m, text, 1);
            let n = if n_text.bytes().all(|b| b.is_ascii_digit()) {
                num(n_text)
            } else {
                1
            };
            match lower(m, 2).as_str() {
                "day" => Some(Effect::Date(add_days(today, u64::from(n)))),
                "week" => Some(Effect::Date(add_days(today, 7 * u64::from(n)))),
                _ => {
                    let months = today.month0() + n;
                    let year = i64::from(today.year()) + i64::from(months / 12);
                    let month = months % 12 + 1;
                    let last = (28..=31)
                        .rev()
                        .find(|d| valid_date(year, month, *d).is_some())
                        .unwrap_or(28);
                    date_if(valid_date(year, month, today.day().min(last)))
                }
            }
        },
    )?;

    // ── Times: am/pm or HH:MM; a bare number is never a time ──
    let time_if = |h: u32, min: u32| (h <= 23 && min <= 59).then_some(Effect::Time(h, min));
    scan(
        format!(r"{START}(?:at\s+)?(\d{{1,2}})(?::(\d{{2}}))?\s*(am|pm|a\.m\.|p\.m\.){END}"),
        Kind::Time,
        &|m| {
            let mut h = num(group(m, text, 1));
            if !(1..=12).contains(&h) {
                return None;
            }
            let pm = lower(m, 3).starts_with('p');
            if h == 12 {
                h = if pm { 12 } else { 0 };
            } else if pm {
                h += 12;
            }
            time_if(h, num(group(m, text, 2)))
        },
    )?;
    scan(
        format!(r"{START}(?:at\s+)?([01]?\d|2[0-3]):([0-5]\d){END}"),
        Kind::Time,
        &|m| time_if(num(group(m, text, 1)), num(group(m, text, 2))),
    )?;
    scan(
        format!(r"{START}(?:at\s+(noon|midday)|in\s+the\s+(morning|afternoon|evening)){END}"),
        Kind::Time,
        &|m| {
            let word = if m.group(1).is_some() {
                lower(m, 1)
            } else {
                lower(m, 2)
            };
            let h = match word.as_str() {
                "noon" | "midday" => 12,
                "morning" => 9,
                "afternoon" => 14,
                _ => 18,
            };
            time_if(h, 0)
        },
    )?;

    // ── The clause rule: dates, times and repeats only at the end or start ──
    candidates.sort_by_key(|c| c.start);
    let mut in_clause = vec![false; candidates.len()];
    let mut edge = text.len();
    for (i, c) in candidates.iter().enumerate().rev() {
        if !clause_gap(&text[c.end..edge]) {
            break;
        }
        in_clause[i] = true;
        edge = c.start;
    }
    edge = 0;
    for (i, c) in candidates.iter().enumerate() {
        if !clause_gap(&text[edge..c.start]) {
            break;
        }
        in_clause[i] = true;
        edge = c.end;
    }
    let mut state = State::default();
    let mut taken: Vec<(Kind, usize, usize, String)> = vec![];
    for (c, clause) in candidates.into_iter().zip(in_clause) {
        let temporal = matches!(c.kind, Kind::Due | Kind::Time | Kind::Repeat);
        if temporal && !clause {
            continue;
        }
        if let Some(label) = state.apply(c.effect, today, lists) {
            taken.push((c.kind, c.start, c.end, label));
        }
    }

    // The title: what is left, with quotes and escapes taken off.
    let quotes = re(r#""([^"]*)""#, "")?;
    let escapes = re(r"\\(\S)", "")?;
    let unquote = |s: &str| escapes.replace_all(&quotes.replace_all(s, "$1"), "$1");
    let mut out = String::new();
    let mut at = 0;
    for (_, start, end, _) in &taken {
        out.push_str(&text[at..*start]);
        out.push(' ');
        at = *end;
    }
    out.push_str(&text[at..]);
    let rest = if taken.is_empty() {
        out
    } else {
        out.trim_matches(|c| js_space(c) || matches!(c, ',' | ';' | ':' | '-' | '–'))
            .to_owned()
    };
    let title = unquote(&rest)
        .split(js_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        let literal = js::trim(&unquote(text)).to_owned();
        return Ok(json!({
            "title": literal, "due": null, "priority": null, "important": false,
            "category": null, "repeat": null, "tokens": [],
        }));
    }

    if state.tonight && state.time.is_none() {
        state.time = Some((20, 0));
    }
    let minutes = |(h, m): (u32, u32)| h * 60 + m;
    let time = state.time;
    let ahead = |d: NaiveDate| {
        let s = iso(d);
        s > today_iso || (s == today_iso && time.is_none_or(|t| minutes(t) > now_minutes))
    };
    let mut due = state.date;
    if due.is_none()
        && let Some(days) = &state.every_days
    {
        // The first of the listed days still ahead (today counts until its time has passed).
        due = (0..=7)
            .map(|i| add_days(today, i))
            .find(|d| days.contains(&weekday(*d)) && ahead(*d));
    }
    // A time alone is today while it is still ahead, else tomorrow.
    if due.is_none()
        && let Some(t) = time
    {
        due = Some(if minutes(t) > now_minutes {
            today
        } else {
            add_days(today, 1)
        });
    }
    let utf16 = |byte: usize| js::utf16_len(&text[..byte]);
    let tokens: Vec<Value> = taken
        .into_iter()
        .map(|(kind, start, end, label)| {
            json!({
                "kind": kind.name(), "text": &text[start..end],
                "start": utf16(start), "end": utf16(end), "label": label,
            })
        })
        .collect();
    Ok(json!({
        "title": title,
        "due": due.map(|d| json!({ "date": iso(d), "time": time.map(hhmm) })),
        "priority": state.priority,
        "important": state.important,
        "category": state.category,
        "repeat": state.repeat,
        "tokens": tokens,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vectors from Node's `parseQuickAdd` (`tests/tasks_quick_add_vectors.json`,
    /// made by running src/core/tasks/quick-add.ts over fixed clocks, zones
    /// and lists).
    #[test]
    fn parse_matches_node_vectors() {
        let cases: Value =
            serde_json::from_str(include_str!("../../../tests/tasks_quick_add_vectors.json"))
                .unwrap();
        let mut failed = vec![];
        for case in cases.as_array().unwrap() {
            let today =
                NaiveDate::parse_from_str(case["today"].as_str().unwrap(), "%Y-%m-%d").unwrap();
            let lists: Vec<String> = case["lists"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l.as_str().unwrap().to_owned())
                .collect();
            let minutes = u32::try_from(case["nowMinutes"].as_u64().unwrap()).unwrap();
            let got = parse(case["text"].as_str().unwrap(), today, minutes, &lists).unwrap();
            if got != case["parsed"] {
                failed.push(format!(
                    "{}\n  node: {}\n  rust: {got}",
                    case["text"], case["parsed"]
                ));
            }
        }
        assert!(
            failed.is_empty(),
            "{} differ:\n{}",
            failed.len(),
            failed.join("\n")
        );
    }

    #[test]
    fn chip_labels() {
        let d = |s| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        let today = d("2026-12-02");
        assert_eq!(due_chip_label(today, today), "Today");
        assert_eq!(due_chip_label(d("2026-12-03"), today), "Tomorrow");
        assert_eq!(due_chip_label(d("2026-12-05"), today), "Saturday");
        assert_eq!(due_chip_label(d("2026-12-09"), today), "Wed, Dec 9");
        assert_eq!(due_chip_label(d("2027-01-04"), today), "Mon, Jan 4 2027");
        assert_eq!(due_chip_label(d("2026-11-20"), today), "Fri, Nov 20");
    }

    #[test]
    fn qa_quick_add_calendar_and_utf16_boundaries() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let parsed = parse("🦞 call tomorrow", today, 720, &[]).unwrap();
        assert_eq!(parsed["title"], "🦞 call");
        assert_eq!(parsed["due"]["date"], "2027-01-01");
        assert_eq!(parsed["tokens"][0]["start"], 8);
        assert_eq!(parsed["tokens"][0]["end"], 16);
        let leap = NaiveDate::from_ymd_opt(2028, 2, 28).unwrap();
        assert_eq!(
            parse("call tomorrow", leap, 720, &[]).unwrap()["due"]["date"],
            "2028-02-29"
        );
        for text in [
            "call 2027-02-29",
            "call 2028-02-30",
            "call 2028-13-01",
            "call 0099-01-01",
        ] {
            let parsed = parse(text, today, 720, &[]).unwrap();
            assert!(parsed["due"].is_null(), "{text}: {parsed}");
            assert_eq!(parsed["title"], text);
        }
    }

    #[test]
    fn qa_quick_add_protected_text_and_calls_are_isolated() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        for text in [
            "Tomorrow",
            "Buy Sunday paper",
            "visit https://example.com/tomorrow",
            "call \\\"tomorrow\\\"",
        ] {
            let parsed = parse(text, today, 720, &[]).unwrap();
            assert!(parsed["due"].is_null(), "{text}: {parsed}");
            assert_eq!(parsed["tokens"], json!([]));
        }
        let first = parse("call tomorrow !high #work", today, 720, &["Work".into()]).unwrap();
        let plain = parse("call", today, 720, &[]).unwrap();
        assert!(plain["due"].is_null());
        assert_eq!(plain["tokens"], json!([]));
        assert_eq!(
            parse("call tomorrow !high #work", today, 720, &["Work".into()]).unwrap(),
            first
        );
    }
}
