//! A workspace data file read into one positional table
//! (`src/core/data/tabular.ts` over `SheetJS` `XLSX.read(buf, { cellDates })`
//! and `sheet_to_json(ws, { header: 1, blankrows: false, defval: null })`).
//!
//! Spreadsheets (zip or OLE container) go through calamine. Everything else
//! is `SheetJS`'s delimited-text reader, ported here because its cell typing is
//! what the model sees: bytes are Latin-1 unless the file has a UTF-8 BOM,
//! `TRUE`/`FALSE` (exactly) are booleans, `1,000`, `50%` and `(12)` are
//! numbers, and date-like text becomes a local date.
//!
//! Deliberate gaps (plan handoff of item 3f-3): `SheetJS`'s other sniffed
//! formats (XML/HTML, SYLK, DIF, DBF, UTF-16, RTF) are read as delimited
//! text, and the V8 date parser behind `new Date(s + " UTC")` is covered for
//! the numeric forms `SheetJS` lets through (digits with `-/, :`).

use std::io::Cursor;

use chrono::{Local, NaiveDateTime, TimeDelta, TimeZone as _};
use octipus_models::js;

/// Row and column ceilings (`MAX_TABLE_ROWS`, `MAX_TABLE_COLUMNS`).
pub const MAX_TABLE_ROWS: usize = 100_000;
pub const MAX_TABLE_COLUMNS: usize = 200;

const SUPPORTED_EXTENSIONS: [&str; 6] = [".csv", ".tsv", ".txt", ".xlsx", ".xlsm", ".xls"];

/// `isTabularFile`.
#[must_use]
pub fn is_tabular_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    SUPPORTED_EXTENSIONS.iter().any(|e| lower.ends_with(e))
}

/// One cell as `SheetJS` hands it over.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Num(f64),
    Bool(bool),
    Text(String),
    /// A JavaScript `Date`: epoch milliseconds (NaN = invalid).
    Date(f64),
}

/// `ColumnType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnType {
    Numeric,
    Boolean,
    Timestamp,
    Text,
}

impl ColumnType {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Numeric => "numeric",
            Self::Boolean => "boolean",
            Self::Timestamp => "timestamp",
            Self::Text => "text",
        }
    }
}

/// `TableColumn`.
#[derive(Debug, Clone, PartialEq)]
pub struct TableColumn {
    pub name: String,
    pub original_name: Option<String>,
    pub ty: ColumnType,
}

/// `LoadedTable`.
#[derive(Debug, Clone)]
pub struct LoadedTable {
    pub name: String,
    pub columns: Vec<TableColumn>,
    pub rows: Vec<Vec<Cell>>,
    pub total_rows: usize,
    pub truncated: bool,
    pub sheet: String,
    /// Every sheet name, only when there is more than one.
    pub sheets: Option<Vec<String>>,
}

// ─── JavaScript helpers ─────────────────────────────────────────────────────

/// `Date.prototype.toISOString`, `None` for an invalid date.
#[must_use]
pub fn iso(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)] // bounded above
    let at = chrono::DateTime::from_timestamp_millis(ms as i64)?;
    let year = chrono::Datelike::year(&at);
    let rest = at.format("-%m-%dT%H:%M:%S%.3fZ");
    Some(if (0..=9999).contains(&year) {
        format!("{year:04}{rest}")
    } else {
        format!(
            "{}{:06}{rest}",
            if year < 0 { '-' } else { '+' },
            year.abs()
        )
    })
}

/// `String(date)` (`Date.prototype.toString`) on the local clock.
// ponytail: no zone name in parentheses (ICU's, not in tzdata). Only reached
// for a date cell in a text column.
fn date_text(ms: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    match chrono::DateTime::from_timestamp_millis(ms as i64) {
        Some(at) if ms.is_finite() => at
            .with_timezone(&Local)
            .format("%a %b %d %Y %H:%M:%S GMT%z")
            .to_string(),
        _ => "Invalid Date".into(),
    }
}

/// `String(value)` of a cell.
#[must_use]
pub fn cell_string(cell: &Cell) -> String {
    match cell {
        Cell::Null => "null".into(),
        Cell::Num(n) => js::number_to_string(*n),
        Cell::Bool(b) => b.to_string(),
        Cell::Text(s) => s.clone(),
        Cell::Date(ms) => date_text(*ms),
    }
}

/// ES `MakeDay` + `MakeTime` over (possibly overflowing) fields: the
/// milliseconds of that wall time read as UTC.
#[allow(clippy::many_single_char_names)] // JavaScript's names
pub(super) fn make_wall(y: f64, mon: f64, d: f64, h: f64, mi: f64, s: f64, ms: f64) -> f64 {
    let ym = y + (mon / 12.0).floor();
    let mn = mon.rem_euclid(12.0);
    // days_from_civil (Howard Hinnant), for the first of the month.
    let (yy, m) = if mn < 2.0 {
        (ym - 1.0, mn + 13.0)
    } else {
        (ym, mn + 1.0)
    };
    let era = (yy / 400.0).floor();
    let yoe = yy - era * 400.0;
    let doy = ((153.0 * (m - 3.0) + 2.0) / 5.0).floor();
    let doe = yoe * 365.0 + (yoe / 4.0).floor() - (yoe / 100.0).floor() + doy;
    let days = era * 146_097.0 + doe - 719_468.0 + d - 1.0;
    days * 86_400_000.0 + h * 3_600_000.0 + mi * 60_000.0 + s * 1000.0 + ms.trunc()
}

/// `new Date(y, m, d, h, mi, s, ms)` from wall milliseconds: the local
/// instant, a skipped (DST gap) time read with the offset before the gap,
/// an ambiguous one as the earlier instant (V8).
pub(super) fn local_instant(wall_ms: f64) -> f64 {
    #[allow(clippy::cast_possible_truncation)]
    let Some(naive) =
        chrono::DateTime::from_timestamp_millis(wall_ms as i64).map(|d| d.naive_utc())
    else {
        return f64::NAN;
    };
    let offset = |n: NaiveDateTime| Local.offset_from_local_datetime(&n).earliest();
    let off = offset(naive).or_else(|| offset(naive - TimeDelta::hours(3)));
    #[allow(clippy::cast_precision_loss)]
    off.map_or(f64::NAN, |o| {
        wall_ms - f64::from(chrono::Offset::fix(&o).local_minus_utc()) * 1000.0
    })
}

// ─── `SheetJS` delimited text ─────────────────────────────────────────────────

/// `fuzzynum`: `None` is NaN.
#[allow(clippy::many_single_char_names)] // JavaScript's names
fn fuzzynum(s: &str) -> Option<f64> {
    let finite = |v: f64| v.is_finite().then_some(v);
    if let Some(v) = js::string_to_number(s) {
        return finite(v);
    }
    if !s.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut wt = 1.0;
    // `/([\d]),([\d])/g` (non-overlapping), then `$` and `%` removed.
    let c: Vec<char> = s.chars().collect();
    let mut ss = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_digit()
            && c.get(i + 1) == Some(&',')
            && c.get(i + 2).is_some_and(char::is_ascii_digit)
        {
            ss.push(c[i]);
            ss.push(c[i + 2]);
            i += 3;
        } else {
            ss.push(c[i]);
            i += 1;
        }
    }
    let ss: String = ss
        .chars()
        .filter(|&ch| match ch {
            '$' => false,
            '%' => {
                wt *= 100.0;
                false
            }
            _ => true,
        })
        .collect();
    if let Some(v) = js::string_to_number(&ss) {
        return Some(v / wt);
    }
    // The first `(…)` without nested parentheses is a negative number.
    let ss = match (ss.find('('), ss.find(')')) {
        (Some(o), Some(_)) => {
            let close = ss[o + 1..].find(['(', ')']).map(|k| o + 1 + k);
            match close {
                Some(k) if ss[k..].starts_with(')') => {
                    wt = -wt;
                    format!("{}{}{}", &ss[..o], &ss[o + 1..k], &ss[k + 1..])
                }
                _ => ss,
            }
        }
        _ => ss,
    };
    js::string_to_number(&ss).map(|v| v / wt)
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn num(s: &str) -> f64 {
    s.parse::<f64>().unwrap_or(f64::NAN)
}

/// The V8 legacy date parse of `s + " UTC"` for the strings `fuzzydate`
/// accepts there (digits and `-/,:` and spaces): the wall time it names.
/// Dates are M/D/Y unless the first number is above 31 (Y/M/D); two-digit
/// years are 19xx/20xx; a missing year is 2001, a missing day the 1st.
// ponytail: numeric forms only (fuzzydate refuses letters anyway); a time
// is `h:m[:s]`. Port V8's DateParser if other forms ever reach here.
#[allow(clippy::many_single_char_names)] // JavaScript's names
fn v8_numeric_date(s: &str) -> Option<f64> {
    let mut date: Vec<&str> = Vec::new();
    let mut time: Option<Vec<&str>> = None;
    for token in s.split([' ', ',', '/', '-', 'T']).filter(|t| !t.is_empty()) {
        if token.contains(':') {
            if time.is_some() {
                return None;
            }
            let parts: Vec<&str> = token.split(':').collect();
            if parts.len() > 3 || !parts.iter().all(|p| digits(p)) {
                return None;
            }
            time = Some(parts);
        } else if digits(token) && time.is_none() {
            date.push(token);
        } else {
            return None;
        }
    }
    let n: Vec<f64> = date.iter().map(|t| num(t)).collect();
    let (mut y, m, d) = match n.as_slice() {
        [a, b, c] if *a > 31.0 => (*a, *b, *c),
        [a, b, c] => (*c, *a, *b),
        [a, b] if *a > 31.0 => (*a, *b, 1.0),
        [a, b] => (2001.0, *a, *b),
        _ => return None,
    };
    if (0.0..=49.0).contains(&y) {
        y += 2000.0;
    } else if (50.0..=99.0).contains(&y) {
        y += 1900.0;
    }
    if !(1.0..=12.0).contains(&m) || !(1.0..=31.0).contains(&d) {
        return None;
    }
    let t: Vec<f64> = time.unwrap_or_default().iter().map(|p| num(p)).collect();
    let (h, mi, sec) = (
        t.first().copied().unwrap_or(0.0),
        t.get(1).copied().unwrap_or(0.0),
        t.get(2).copied().unwrap_or(0.0),
    );
    if h > 24.0 || mi > 59.0 || sec > 59.0 {
        return None;
    }
    Some(make_wall(y, m - 1.0, d, h, mi, sec, 0.0))
}

/// `FDISO`: `(\d+)-(\d+)-(\d+)[T ](\d+):(\d+)(:\d+)(\.\d+)?Z?`, read by V8
/// (`new Date(s)`): the wall time, milliseconds truncated.
#[allow(clippy::option_option)] // outer: the pattern matched; inner: V8 read it
fn fdiso(s: &str) -> Option<Option<f64>> {
    let body = s.strip_suffix('Z').unwrap_or(s);
    let (date, time) = body.split_once(['T', ' '])?;
    let ymd: Vec<&str> = date.split('-').collect();
    let (clock, frac) = match time.split_once('.') {
        Some((c, f)) if digits(f) => (c, Some(f)),
        Some(_) => return None,
        None => (time, None),
    };
    let hms: Vec<&str> = clock.split(':').collect();
    if ymd.len() != 3 || hms.len() != 3 || !ymd.iter().chain(hms.iter()).all(|p| digits(p)) {
        return None;
    }
    // Matched: V8 parses it like any numeric date, plus the fraction.
    let wall = v8_numeric_date(&format!("{date} {clock}"));
    let ms = frac.map_or(0.0, |f| num(&format!("{f:0<3}")[..3]));
    Some(wall.map(|w| w + ms))
}

/// `FDRE1` (12-hour) and `FDRE2` (24-hour) clock times on 1899-12-31.
fn clock_time(lnos: &str) -> Option<f64> {
    let (clock, pm) = match lnos.rsplit_once(' ') {
        Some((c, ap)) if matches!(ap, "a" | "am" | "p" | "pm") => (c, Some(ap.starts_with('p'))),
        _ => (lnos, None),
    };
    // h[:m[.f[:s]] | :m:s[.f]]
    let (h, rest) = clock
        .split_once(':')
        .map_or((clock, None), |(h, r)| (h, Some(r)));
    let hour_ok = digits(h)
        && h.len() <= 2
        && match pm {
            Some(_) => num(h) <= 12.0 && (h.len() == 1 || h.starts_with('0') || h.starts_with('1')),
            None => num(h) <= 23.0,
        };
    if !hour_ok {
        return None;
    }
    let two = |p: &str| digits(p) && p.len() <= 2 && num(p) <= 59.0;
    let hv = match pm {
        Some(p) => num(h) % 12.0 + if p { 12.0 } else { 0.0 },
        None => num(h),
    };
    let wall = |h, m, s, ms| make_wall(1899.0, 11.0, 31.0, h, m, s, ms);
    let Some(rest) = rest else {
        return Some(wall(hv, 0.0, 0.0, 0.0));
    };
    let frac_ms = |f: &str| num(&format!("0.{f}")) * 1000.0;
    if let Some((m, tail)) = rest.split_once('.') {
        // m.f or m.f:s
        let (f, s) = tail
            .split_once(':')
            .map_or((tail, None), |(f, s)| (f, Some(s)));
        if !two(m) || !digits(f) {
            return None;
        }
        return match s {
            Some(s) if two(s) => Some(wall(hv, num(m), num(s), frac_ms(f))),
            Some(_) => None,
            // `h:m.f` is minutes:seconds.fraction (`SheetJS`'s reading).
            None => Some(wall(
                if pm == Some(true) { 12.0 } else { 0.0 },
                num(h),
                num(m),
                frac_ms(f),
            )),
        };
    }
    match rest.split_once(':') {
        None if two(rest) => Some(wall(hv, num(rest), 0.0, 0.0)),
        Some((m, s)) => {
            let (s, f) = s.split_once('.').map_or((s, None), |(s, f)| (s, Some(f)));
            if !two(m) || !two(s) || f.is_some_and(|f| !digits(f)) {
                return None;
            }
            Some(wall(hv, num(m), num(s), f.map_or(0.0, frac_ms)))
        }
        None => None,
    }
}

/// `pdre3` over the lowercased text: `YYYY-mm-dd HH:MM[:SS[.UUU]]` (space
/// only: `T` was lowercased), fields rolled over as `Date.UTC` does.
fn pdre3(lnos: &str) -> Option<f64> {
    let (date, time) = lnos.split_once(' ')?;
    let ymd: Vec<&str> = date.split('-').collect();
    let (clock, frac) = match time.split_once('.') {
        Some((c, f)) if digits(f) => (c, Some(f)),
        Some(_) => return None,
        None => (time, None),
    };
    let hms: Vec<&str> = clock.split(':').collect();
    if ymd.len() != 3
        || !(2..=3).contains(&hms.len())
        || !ymd.iter().chain(hms.iter()).all(|p| digits(p))
    {
        return None;
    }
    let mut y = num(ymd[0]);
    if (0.0..=99.0).contains(&y) {
        y += 1900.0; // Date.UTC's two-digit years
    }
    let ms = frac.map_or(0.0, |f| num(&format!("{f}0000")[..3]));
    Some(make_wall(
        y,
        num(ymd[1]) - 1.0,
        num(ymd[2]),
        num(hms[0]),
        num(hms[1]),
        hms.get(2).map_or(0.0, |s| num(s)),
        ms,
    ))
}

/// `fuzzydate` then `sheet_to_json`'s `utc_to_local`: the local instant of
/// the wall time the text names, or `None`.
fn fuzzydate(s: &str) -> Option<f64> {
    let wall = if let Some(iso_wall) = fdiso(s) {
        iso_wall?
    } else {
        let lower = s.to_lowercase();
        let lnos = js::trim(&lower.split_whitespace().collect::<Vec<_>>().join(" ")).to_owned();
        if let Some(w) = clock_time(&lnos).or_else(|| pdre3(&lnos)) {
            w
        } else {
            if s.chars()
                .any(|c| !matches!(c, '-' | '0'..='9' | ':' | ',' | '/' | '\\' | ' '))
            {
                return None;
            }
            let w = v8_numeric_date(s)?;
            // `getYear()` of the UTC-read instant, on the local clock, in 0..=8099.
            #[allow(clippy::cast_possible_truncation)]
            let year = chrono::DateTime::from_timestamp_millis(w as i64)
                .map(|d| chrono::Datelike::year(&d.with_timezone(&Local)))?;
            if !(1900..=9999).contains(&year) {
                return None;
            }
            w
        }
    };
    let at = local_instant(wall);
    at.is_finite().then_some(at)
}

const ERRORS: [&str; 9] = [
    "#NULL!",
    "#DIV/0!",
    "#VALUE!",
    "#REF!",
    "#NAME?",
    "#NUM!",
    "#N/A",
    "#GETTING_DATA",
    "#WTF?",
];

/// `finish_cell`'s typing: `None` is an empty cell (`t: 'z'`).
fn dsv_cell(raw: &[char]) -> Option<Cell> {
    let mut s: String = raw.iter().collect();
    if s.ends_with('\r') {
        s.pop();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.first() == Some(&'"') && chars.last() == Some(&'"') {
        let inner: String = chars
            .get(1..chars.len().saturating_sub(1))
            .unwrap_or_default()
            .iter()
            .collect();
        s = inner.replace("\"\"", "\"");
    }
    if s.is_empty() {
        return None;
    }
    if js::trim(&s).is_empty() {
        return Some(Cell::Text(s));
    }
    let c: Vec<char> = s.chars().collect();
    if c[0] == '=' {
        if c.get(1) == Some(&'"') && c.last() == Some(&'"') && c.len() >= 3 {
            let inner: String = c[2..c.len() - 1].iter().collect();
            return Some(Cell::Text(inner.replace("\"\"", "\"")));
        }
        return Some(Cell::Text(s));
    }
    Some(match s.as_str() {
        "TRUE" => Cell::Bool(true),
        "FALSE" => Cell::Bool(false),
        _ => {
            if let Some(v) = fuzzynum(&s) {
                Cell::Num(v)
            } else if let Some(at) = fuzzydate(&s) {
                Cell::Date(at)
            } else if ERRORS.contains(&s.as_str()) {
                // `sheet_to_json` turns every error cell into null.
                Cell::Null
            } else {
                Cell::Text(s)
            }
        }
    })
}

/// `guess_sep` over the first 1024 characters.
fn guess_sep(head: &[char]) -> char {
    const SEPS: [(char, u32); 4] = [(',', 3), ('\t', 2), (';', 1), ('|', 0)];
    let mut counts = [0u32; 4];
    let mut instr = false;
    for c in head {
        if *c == '"' {
            instr = !instr;
        } else if !instr && let Some(i) = SEPS.iter().position(|(s, _)| s == c) {
            counts[i] += 1;
        }
    }
    if counts.iter().all(|c| *c == 0) {
        return ',';
    }
    SEPS.iter()
        .zip(counts)
        .max_by_key(|((_, weight), count)| (*count, *weight))
        .map_or(',', |((sep, _), _)| *sep)
}

/// `dsv_to_sheet_str` + `sheet_to_json(header: 1, blankrows: false, defval:
/// null)`: the non-blank rows, each as wide as the widest.
fn dsv_rows(text: &[char]) -> Vec<Vec<Cell>> {
    let mut str_: &[char] = text;
    let starts = |s: &[char], p: &str| s.iter().take(p.len()).copied().eq(p.chars());
    let sep = if starts(str_, "sep=") {
        match (str_.get(5), str_.get(6)) {
            (Some('\r'), Some('\n')) => {
                let s = str_[4];
                str_ = &str_[7..];
                s
            }
            (Some('\r' | '\n'), _) => {
                let s = str_[4];
                str_ = &str_[6..];
                s
            }
            _ => guess_sep(&str_[..str_.len().min(1024)]),
        }
    } else {
        guess_sep(&str_[..str_.len().min(1024)])
    };

    let mut cells: Vec<(usize, usize, Cell)> = Vec::new();
    let (mut max_r, mut max_c) = (0usize, 0usize);
    let (mut r, mut c) = (0usize, 0usize);
    let mut start = 0usize;
    let mut instr = false;
    let mut startcc = str_.first().copied();
    let mut cc = '\0';
    let mut finish = |start: &mut usize,
                      end: usize,
                      cc: char,
                      startcc: &mut Option<char>,
                      r: &mut usize,
                      c: &mut usize| {
        if let Some(cell) = dsv_cell(&str_[*start..end.min(str_.len())]) {
            cells.push((*r, *c, cell));
        }
        *start = end + 1;
        *startcc = str_.get(*start).copied();
        max_c = max_c.max(*c);
        max_r = max_r.max(*r);
        if cc == sep {
            *c += 1;
        } else {
            *c = 0;
            *r += 1;
        }
    };
    let mut end = 0usize;
    while end < str_.len() {
        cc = str_[end];
        match cc {
            '"' => {
                if startcc == Some('"') {
                    instr = !instr;
                }
            }
            '\r' if !instr => {
                if str_.get(end + 1) == Some(&'\n') {
                    end += 1;
                }
                finish(&mut start, end, '\r', &mut startcc, &mut r, &mut c);
            }
            '\n' if !instr => finish(&mut start, end, cc, &mut startcc, &mut r, &mut c),
            x if x == sep && !instr => finish(&mut start, end, cc, &mut startcc, &mut r, &mut c),
            _ => {}
        }
        end += 1;
    }
    if end > start {
        finish(&mut start, end, cc, &mut startcc, &mut r, &mut c);
    }

    let mut grid: Vec<Vec<Cell>> = vec![vec![Cell::Null; max_c + 1]; max_r + 1];
    let mut used = vec![false; max_r + 1];
    for (r, c, cell) in cells {
        if cell != Cell::Null {
            used[r] = true;
        }
        grid[r][c] = cell;
    }
    grid.into_iter()
        .zip(used)
        .filter_map(|(row, u)| u.then_some(row))
        .collect()
}

/// `SheetJS`'s text decoding: UTF-8 after a BOM, else Latin-1 bytes.
fn decode_text(bytes: &[u8]) -> Vec<char> {
    match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(rest) => String::from_utf8_lossy(rest).chars().collect(),
        None => bytes.iter().map(|b| char::from(*b)).collect(),
    }
}

// ─── Spreadsheets ───────────────────────────────────────────────────────────

/// A zip (xlsx/xlsm) or OLE (xls) container, as `readSync` sniffs it.
fn is_spreadsheet(b: &[u8]) -> bool {
    matches!(b, [0x50, 0x4B, x, y, ..] if *x < 9 && *y < 9)
        || b.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1])
}

fn sheet_cell(v: &calamine::Data) -> Option<Cell> {
    use calamine::Data;
    #[allow(clippy::cast_precision_loss)]
    Some(match v {
        Data::Empty => return None,
        Data::Int(i) => Cell::Num(*i as f64),
        Data::Float(f) => Cell::Num(*f),
        Data::Bool(b) => Cell::Bool(*b),
        Data::Error(_) => Cell::Null,
        // A date-formatted number: its wall time on the local clock.
        Data::DateTime(dt) => dt.as_datetime().map_or(Cell::Num(dt.as_f64()), |n| {
            #[allow(clippy::cast_precision_loss)]
            Cell::Date(local_instant(n.and_utc().timestamp_millis() as f64))
        }),
        Data::String(s) | Data::DateTimeIso(s) | Data::DurationIso(s) => Cell::Text(s.clone()),
    })
}

type Workbook = calamine::Sheets<Cursor<Vec<u8>>>;

fn sheet_rows(wb: &mut Workbook, name: &str) -> Result<Vec<Vec<Cell>>, String> {
    use calamine::Reader as _;
    let range = wb.worksheet_range(name).map_err(|e| e.to_string())?;
    let Some((r0, c0)) = range.start() else {
        return Ok(Vec::new());
    };
    let (r1, c1) = range.end().unwrap_or((r0, c0));
    let mut out = Vec::new();
    for r in r0..=r1 {
        let mut used = false;
        let row: Vec<Cell> = (c0..=c1)
            .map(|c| match range.get_value((r, c)).and_then(sheet_cell) {
                Some(cell) => {
                    used |= cell != Cell::Null;
                    cell
                }
                None => Cell::Null,
            })
            .collect();
        if used {
            out.push(row);
        }
    }
    Ok(out)
}

// ─── The table ──────────────────────────────────────────────────────────────

/// `normalizeColumnNames`.
#[must_use]
pub fn normalize_column_names(headers: &[Cell]) -> Vec<TableColumn> {
    let mut used: Vec<(String, usize)> = Vec::new();
    headers
        .iter()
        .enumerate()
        .map(|(index, raw)| {
            let original = match raw {
                Cell::Null => String::new(),
                c => js::trim(&cell_string(c)).to_owned(),
            };
            let mut name = String::new();
            for ch in original.to_lowercase().chars() {
                if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
                    name.push(ch);
                } else if !name.ends_with('_') {
                    name.push('_');
                }
            }
            let mut name = name.trim_matches('_').to_owned();
            if name.is_empty() {
                name = format!("column_{}", index + 1);
            }
            if name.starts_with(|c: char| c.is_ascii_digit()) {
                name = format!("c_{name}");
            }
            name.truncate(63);
            match used.iter_mut().find(|(n, _)| *n == name) {
                None => used.push((name.clone(), 1)),
                Some((_, seen)) => {
                    *seen += 1;
                    name = format!("{name}_{seen}");
                }
            }
            let original_name = (!original.is_empty() && original != name).then_some(original);
            TableColumn {
                name,
                original_name,
                ty: ColumnType::Text,
            }
        })
        .collect()
}

/// `inferColumnType`.
#[must_use]
pub fn infer_column_type<'a>(values: impl Iterator<Item = &'a Cell>) -> ColumnType {
    let (mut seen, mut numeric, mut boolish, mut dates) = (0, 0, 0, 0);
    for value in values {
        match value {
            Cell::Null => {}
            Cell::Text(t) if t.is_empty() => {}
            Cell::Date(_) => {
                seen += 1;
                dates += 1;
                numeric += 1;
            }
            Cell::Num(n) => {
                seen += 1;
                if n.is_finite() {
                    numeric += 1;
                }
            }
            Cell::Bool(_) => {
                seen += 1;
                boolish += 1;
            }
            Cell::Text(t) => {
                seen += 1;
                let text = js::trim(t);
                if ["true", "false", "yes", "no"]
                    .iter()
                    .any(|w| text.eq_ignore_ascii_case(w))
                {
                    boolish += 1;
                } else if is_decimal(text) {
                    numeric += 1;
                }
            }
        }
    }
    if seen == 0 {
        ColumnType::Text
    } else if dates == seen {
        ColumnType::Timestamp
    } else if boolish == seen {
        ColumnType::Boolean
    } else if numeric == seen {
        ColumnType::Numeric
    } else {
        ColumnType::Text
    }
}

/// `/^[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?$/`.
fn is_decimal(t: &str) -> bool {
    let t = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (mantissa, exp) = match t.find(['e', 'E']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    };
    let mantissa_ok = match mantissa.split_once('.') {
        Some((a, b)) => (digits(a) && (b.is_empty() || digits(b))) || (a.is_empty() && digits(b)),
        None => digits(mantissa),
    };
    mantissa_ok && exp.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)))
}

/// `loadTabularFile(filePath, { sheet, table })`.
///
/// # Errors
/// `TabularError`'s message, or Node's fs error for an unreadable file.
pub fn load_tabular_file(
    path: &str,
    sheet: Option<&str>,
    table: &str,
) -> Result<LoadedTable, String> {
    let bytes = std::fs::read(path).map_err(|e| {
        // `readFile` of a directory opens it and fails in `read`.
        let syscall = if e.raw_os_error() == Some(libc::EISDIR) {
            "read"
        } else {
            "open"
        };
        crate::filesystem::fs_error(&e, syscall, path, None)
            .message()
            .to_owned()
    })?;

    let (sheets, grid) = if is_spreadsheet(&bytes) {
        use calamine::Reader as _;
        let mut wb =
            calamine::open_workbook_auto_from_rs(Cursor::new(bytes)).map_err(|e| e.to_string())?;
        let sheets = wb.sheet_names();
        let name = sheet.map_or_else(|| sheets.first().cloned(), |s| Some(s.to_owned()));
        let grid = match name {
            Some(n) if sheets.contains(&n) => sheet_rows(&mut wb, &n)?,
            _ => Vec::new(),
        };
        (sheets, grid)
    } else {
        (vec!["Sheet1".to_owned()], dsv_rows(&decode_text(&bytes)))
    };

    if sheets.is_empty() {
        return Err(format!("{path} has no sheets or rows"));
    }
    let sheet_name = sheet.map_or_else(|| sheets[0].clone(), str::to_owned);
    if let Some(s) = sheet.filter(|s| !s.is_empty() && !sheets.iter().any(|n| n == s)) {
        return Err(format!(
            "Sheet \"{s}\" not found. Available sheets: {}",
            sheets.join(", ")
        ));
    }
    if !sheets.contains(&sheet_name) {
        return Err(format!("Sheet \"{sheet_name}\" is empty"));
    }
    let Some((header, body)) = grid.split_first() else {
        return Err(format!("{path} (sheet \"{sheet_name}\") has no rows"));
    };
    if header.len() > MAX_TABLE_COLUMNS {
        return Err(format!(
            "Too many columns: {} (limit {MAX_TABLE_COLUMNS})",
            header.len()
        ));
    }

    let mut columns = normalize_column_names(header);
    let total_rows = body.len();
    let rows: Vec<Vec<Cell>> = body
        .iter()
        .take(MAX_TABLE_ROWS)
        .map(|row| {
            (0..columns.len())
                .map(|i| row.get(i).cloned().unwrap_or(Cell::Null))
                .collect()
        })
        .collect();
    for (i, column) in columns.iter_mut().enumerate() {
        column.ty = infer_column_type(rows.iter().map(|r| &r[i]));
    }
    Ok(LoadedTable {
        name: table.to_owned(),
        columns,
        truncated: total_rows > rows.len(),
        rows,
        total_rows,
        sheet: sheet_name,
        sheets: (sheets.len() > 1).then_some(sheets),
    })
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact values by construction
mod tests {
    use super::*;

    #[test]
    fn numbers_read_as_sheetjs_reads_them() {
        assert_eq!(fuzzynum("1,000"), Some(1000.0));
        assert_eq!(fuzzynum("1,2,3"), None);
        assert_eq!(fuzzynum("50%"), Some(0.5));
        assert_eq!(fuzzynum("$3"), Some(3.0));
        assert_eq!(fuzzynum("(12)"), Some(-12.0));
        assert_eq!(fuzzynum("0x1A"), Some(26.0));
        assert_eq!(fuzzynum("Infinity"), None);
        assert_eq!(fuzzynum("n/a"), None);
    }

    #[test]
    fn separators_and_quotes() {
        let rows = dsv_rows(
            &"a;b\n1;\"x;y\"\n\n#N/A;#NULL!\n"
                .chars()
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            rows,
            vec![
                vec![Cell::Text("a".into()), Cell::Text("b".into())],
                vec![Cell::Num(1.0), Cell::Text("x;y".into())],
            ]
        );
        assert_eq!(
            decode_text("caf\u{e9}".as_bytes())
                .iter()
                .collect::<String>(),
            "cafÃ©"
        );
    }

    #[test]
    fn column_names_and_types() {
        let cols = normalize_column_names(&[
            Cell::Text("Total (USD)".into()),
            Cell::Text("Amount".into()),
            Cell::Text("amount".into()),
            Cell::Null,
            Cell::Num(12.0),
        ]);
        let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            ["total_usd", "amount", "amount_2", "column_4", "c_12"]
        );
        assert_eq!(cols[0].original_name.as_deref(), Some("Total (USD)"));
        assert_eq!(cols[2].original_name.as_deref(), Some("amount"));
        let t = |v: Vec<Cell>| infer_column_type(v.iter());
        assert_eq!(
            t(vec![Cell::Num(1.0), Cell::Text(" 2.5 ".into()), Cell::Null]),
            ColumnType::Numeric
        );
        assert_eq!(
            t(vec![Cell::Num(1.0), Cell::Text("n/a".into())]),
            ColumnType::Text
        );
        assert_eq!(
            t(vec![Cell::Bool(true), Cell::Text("No".into())]),
            ColumnType::Boolean
        );
        assert_eq!(t(vec![Cell::Date(0.0)]), ColumnType::Timestamp);
        assert_eq!(t(vec![]), ColumnType::Text);
    }

    #[test]
    fn iso_matches_to_iso_string() {
        assert_eq!(iso(0.0).as_deref(), Some("1970-01-01T00:00:00.000Z"));
        assert_eq!(
            iso(-62_198_755_200_000.0).as_deref(),
            Some("-000001-01-01T00:00:00.000Z")
        );
        assert_eq!(iso(f64::NAN), None);
        assert_eq!(
            make_wall(2020.0, 1.0, 31.0, 0.0, 0.0, 0.0, 0.0),
            make_wall(2020.0, 2.0, 2.0, 0.0, 0.0, 0.0, 0.0)
        );
    }
}
