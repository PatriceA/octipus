//! The two query engines behind the `data` group (`src/core/data/query.ts`).
//!
//! `run_postgres_query` opens a one-shot connection to a database the user
//! stored in the vault and runs one statement in a read-only transaction.
//! `run_tabular_query` loads a workspace file into temporary tables of an
//! isolated scratch Postgres (Node: a throwaway in-process `PGlite`) and runs
//! the statement there, rolled back afterwards.
//!
//! Values are read as text (simple protocol) and converted as Node's driver
//! converts them: postgres.js v4 for `sql_query`, `PGlite` for `csv_query`.
//! Parameters are inlined as untyped literals, which Postgres types exactly
//! as postgres.js' untyped (`oid 0`, `infer: false`) parameters.

use std::str::FromStr as _;
use std::time::{Duration, Instant};

use chrono::{Local, Offset as _, TimeZone as _};
use serde_json::{Map, Value, json};
use sqlx::postgres::{PgConnectOptions, PgRow, PgTypeInfo, PgTypeKind};
use sqlx::{
    AssertSqlSafe, Column as _, ConnectOptions as _, Connection as _, Executor as _, Row as _,
    SqlSafeStr as _, Statement as _, ValueRef as _,
};

use super::sql_guard::{assert_read_only_query, blank_sql_literals};
use super::tabular::{Cell, ColumnType, LoadedTable, iso};
use octipus_models::js;

/// Result rows past this are never returned, whatever `limit` asks for.
pub const MAX_RESULT_ROWS: f64 = 5000.0;
pub const DEFAULT_RESULT_ROWS: f64 = 200.0;
pub const MAX_TIMEOUT_MS: f64 = 120_000.0;
pub const DEFAULT_TIMEOUT_MS: f64 = 30_000.0;

/// `QueryResult`, in Node's key order.
#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Value>,
    pub row_count: usize,
    pub truncated: bool,
    pub elapsed_ms: u128,
}

impl QueryResult {
    /// `{ columns, rows, rowCount, truncated, elapsedMs }`.
    #[must_use]
    pub fn into_map(self) -> Map<String, Value> {
        let Value::Object(m) = json!({
            "columns": self.columns,
            "rows": self.rows,
            "rowCount": self.row_count,
            "truncated": self.truncated,
            "elapsedMs": u64::try_from(self.elapsed_ms).unwrap_or(u64::MAX),
        }) else {
            return Map::new();
        };
        m
    }
}

/// `assertPostgresDsn`.
///
/// # Errors
/// `DataQueryError`'s message.
pub fn assert_postgres_dsn(dsn: &str) -> Result<(), String> {
    let t = js::trim(dsn);
    if t.is_empty() {
        return Err("The stored connection string is empty".into());
    }
    let lower = t.to_ascii_lowercase();
    if !(lower.starts_with("postgres://") || lower.starts_with("postgresql://")) {
        return Err(
            "Only PostgreSQL connections are supported — the stored value is not a postgres:// URL"
                .into(),
        );
    }
    Ok(())
}

fn clamp_limit(limit: Option<f64>) -> usize {
    match limit {
        Some(l) if l.is_finite() => {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let n = l.floor().clamp(1.0, MAX_RESULT_ROWS) as usize;
            n
        }
        _ => 200,
    }
}

fn clamp_timeout(timeout: Option<f64>) -> u64 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    match timeout {
        Some(t) if t.is_finite() => t.floor().clamp(1000.0, MAX_TIMEOUT_MS) as u64,
        _ => 30_000,
    }
}

/// `resultColumns`: names, refusing duplicates.
fn result_columns(names: Vec<String>) -> Result<Vec<String>, String> {
    for (i, name) in names.iter().enumerate() {
        if names[..i].contains(name) {
            return Err(format!(
                "Two output columns are both named \"{name}\" — alias one of them (e.g. SELECT a.id AS a_id)"
            ));
        }
    }
    Ok(names)
}

// ─── Parameters ─────────────────────────────────────────────────────────────

/// A postgres.js parameter (`infer: false`: every one untyped, serialised
/// with `'' + x`) as an untyped literal (`E'…'`).
fn literal(v: &Value) -> String {
    let quote = |s: &str| format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "''"));
    match v {
        Value::Null => "NULL".into(),
        Value::Array(a) => quote(&serialize_array(a)),
        Value::Object(_) => quote(&js::stringify(v)),
        other => quote(&crate::git::js_string(other)),
    }
}

/// postgres.js `serializeArray` (`{"a","b"}`).
fn serialize_array(xs: &[Value]) -> String {
    let items: Vec<String> = xs
        .iter()
        .map(|x| match x {
            Value::Null => "NULL".into(),
            Value::Array(a) => serialize_array(a),
            other => {
                let s = match other {
                    Value::Object(_) => js::stringify(other),
                    _ => crate::git::js_string(other),
                };
                format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
            }
        })
        .collect();
    format!("{{{}}}", items.join(","))
}

/// The statement with each `$n` replaced by its parameter, or the error
/// Postgres gives the extended-protocol call postgres.js / `PGlite` make.
///
/// # Errors
/// A missing parameter, or an extra untyped one Postgres cannot type.
pub fn inline_params(statement: &str, params: &[Value]) -> Result<String, String> {
    let chars: Vec<char> = statement.chars().collect();
    let scan = blank_sql_literals(&chars);
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut spots: Vec<(usize, usize, usize)> = Vec::new();
    let mut i = 0;
    while i < scan.len() {
        if scan[i] == '$' && (i == 0 || !ident(scan[i - 1])) {
            let end = (i + 1..scan.len())
                .find(|&k| !scan[k].is_ascii_digit())
                .unwrap_or(scan.len());
            if end > i + 1 {
                let n: usize = scan[i + 1..end]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .unwrap_or(usize::MAX);
                spots.push((i, end, n));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    // Postgres' paramref hooks reject `$0` before typing or binding.
    if spots.iter().any(|s| s.2 == 0) {
        return Err("there is no parameter $0".into());
    }
    let needed = spots.iter().map(|s| s.2).max().unwrap_or(0);
    // Parse: a declared (untyped) or skipped parameter nothing references
    // cannot be typed. Bind: too few values.
    if let Some(k) = (1..=needed.max(params.len())).find(|k| !spots.iter().any(|s| s.2 == *k)) {
        return Err(format!("could not determine data type of parameter ${k}"));
    }
    if needed > params.len() {
        return Err(format!(
            "bind message supplies {} parameters, but prepared statement \"\" requires {needed}",
            params.len()
        ));
    }
    let mut out = String::new();
    let mut last = 0;
    for (start, end, n) in spots {
        out.extend(&chars[last..start]);
        out.push_str(&literal(&params[n - 1]));
        last = end;
    }
    out.extend(&chars[last..]);
    Ok(out)
}

// ─── Values ─────────────────────────────────────────────────────────────────

/// Which driver's parsers a value goes through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// postgres.js v4 (`sql_query`).
    PostgresJs,
    /// `PGlite` (`csv_query`).
    Pglite,
}

/// A parsed JavaScript value, before `normalizeCell` / `JSON.stringify`.
#[derive(Debug, Clone)]
enum Js {
    Null,
    Num(f64),
    Bool(bool),
    Str(String),
    Json(Value),
    /// Epoch milliseconds; NaN is an invalid `Date`.
    Date(f64),
    Bytes(Vec<u8>),
    Arr(Vec<Js>),
}

impl Js {
    /// `normalizeCell` at the top of a row.
    fn top(self, flavor: Flavor) -> Result<Value, String> {
        Ok(match self {
            Self::Date(ms) => Value::String(iso(ms).ok_or("Invalid time value")?),
            Self::Bytes(b) => Value::String(format!("<binary {} bytes>", b.len())),
            other => other.nested(flavor),
        })
    }

    /// `JSON.stringify` of a value inside an array.
    fn nested(self, flavor: Flavor) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Num(n) => js::number(n),
            Self::Bool(b) => Value::Bool(b),
            Self::Str(s) => Value::String(s),
            Self::Json(v) => v,
            Self::Date(ms) => iso(ms).map_or(Value::Null, Value::String),
            // A Buffer serialises as `{type, data}`, a Uint8Array as an index map.
            Self::Bytes(b) => match flavor {
                Flavor::PostgresJs => json!({ "type": "Buffer", "data": b }),
                Flavor::Pglite => Value::Object(
                    b.iter()
                        .enumerate()
                        .map(|(i, x)| (i.to_string(), json!(x)))
                        .collect(),
                ),
            },
            Self::Arr(a) => Value::Array(a.into_iter().map(|x| x.nested(flavor)).collect()),
        }
    }
}

/// `+x`.
fn number(x: &str) -> Js {
    Js::Num(js::string_to_number(x).unwrap_or(f64::NAN))
}

fn hex(x: &str) -> Js {
    let h = x.get(2..).unwrap_or_default().as_bytes();
    Js::Bytes(
        h.chunks(2)
            .map(|p| {
                std::str::from_utf8(p)
                    .ok()
                    .and_then(|s| u8::from_str_radix(s, 16).ok())
                    .unwrap_or(0)
            })
            .collect(),
    )
}

/// postgres.js `parts` of a date/time text: (year, month0, day, h, m, s, ms,
/// offset ms).
/// (year, month0, day, hour, minute, second, ms, offset ms).
type Parts = (f64, f64, f64, f64, f64, f64, f64, f64);

#[allow(clippy::many_single_char_names)] // postgres.js' names
fn parts(x: &str) -> Option<Parts> {
    let (x, bc) = x.strip_suffix(" BC").map_or((x, false), |r| (r, true));
    let (date, rest) = x.split_at_checked(x.find(' ').unwrap_or(x.len()))?;
    let ymd: Vec<&str> = date.splitn(3, '-').collect();
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if ymd.len() != 3
        || ymd[0].len() < 4
        || !ymd.iter().all(|p| all_digits(p))
        || ymd[1].len() != 2
        || ymd[2].len() != 2
    {
        return None;
    }
    let f = |s: &str| s.parse::<f64>().unwrap_or(f64::NAN);
    let (mut h, mut mi, mut s, mut ms, mut off) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let rest = rest.strip_prefix(' ').unwrap_or(rest);
    let mut zone = rest;
    if !rest.is_empty() && rest.as_bytes().get(2) == Some(&b':') {
        let clock = rest.get(..8)?;
        let hms: Vec<&str> = clock.split(':').collect();
        if hms.len() != 3 || !hms.iter().all(|p| p.len() == 2 && all_digits(p)) {
            return None;
        }
        (h, mi, s) = (f(hms[0]), f(hms[1]), f(hms[2]));
        zone = &rest[8..];
        if let Some(fr) = zone.strip_prefix('.') {
            let n = fr.bytes().take_while(u8::is_ascii_digit).count();
            if n == 0 {
                return None;
            }
            ms = f(&format!("{}00", &fr[..n])[..3]);
            zone = &fr[n..];
        }
    }
    if let Some(sign) = zone.chars().next().filter(|c| matches!(c, '+' | '-')) {
        let z: Vec<&str> = zone[1..].split(':').collect();
        if z.len() > 3 || !z.iter().all(|p| p.len() == 2 && all_digits(p)) {
            return None;
        }
        let secs = (f(z[0]) * 60.0 + z.get(1).map_or(0.0, |m| f(m))) * 60.0
            + z.get(2).map_or(0.0, |x| f(x));
        off = if sign == '-' { -secs } else { secs } * 1000.0;
    } else if !zone.is_empty() {
        return None;
    }
    let year = if bc { 1.0 - f(ymd[0]) } else { f(ymd[0]) };
    Some((year, f(ymd[1]) - 1.0, f(ymd[2]), h, mi, s, ms, off))
}

fn wall(p: Parts) -> f64 {
    super::tabular::make_wall(p.0, p.1, p.2, p.3, p.4, p.5, p.6)
}

/// A date/time column as the driver parses it.
fn date(x: &str, oid: u32, flavor: Flavor) -> Js {
    let infinite = match x {
        "infinity" => Some(f64::INFINITY),
        "-infinity" => Some(f64::NEG_INFINITY),
        _ => None,
    };
    let p = parts(x);
    match flavor {
        // `new Date(text)`: V8 has no BC, no infinity, four-digit years only.
        Flavor::Pglite => match p {
            Some(p)
                if infinite.is_none() && !x.ends_with(" BC") && (0.0..=9999.0).contains(&p.0) =>
            {
                Js::Date(if oid == 1082 {
                    wall(p)
                } else if oid == 1114 {
                    super::tabular::local_instant(wall(p))
                } else {
                    wall(p) - p.7
                })
            }
            _ => Js::Date(f64::NAN),
        },
        Flavor::PostgresJs => match (infinite, p) {
            (Some(i), _) => Js::Num(i),
            // `infer: false` parses `timestamp` with `parseDate`: as UTC.
            (None, Some(p)) => Js::Date(if oid == 1184 { wall(p) - p.7 } else { wall(p) }),
            (None, None) => Js::Date(f64::NAN),
        },
    }
}

/// postgres.js `parseArray`.
fn parse_array(x: &[char], i: &mut usize, delim: char, parse: &dyn Fn(&str) -> Js) -> Vec<Js> {
    let mut xs = Vec::new();
    *i += 1;
    while *i < x.len() && x[*i] != '}' {
        if x[*i] == '{' {
            xs.push(Js::Arr(parse_array(x, i, delim, parse)));
        } else if x[*i] == '"' {
            let mut s = String::new();
            *i += 1;
            while *i < x.len() && x[*i] != '"' {
                if x[*i] == '\\' {
                    *i += 1;
                }
                if let Some(c) = x.get(*i) {
                    s.push(*c);
                }
                *i += 1;
            }
            *i += 1;
            xs.push(parse(&s));
        } else {
            let start = *i;
            while *i < x.len() && x[*i] != delim && x[*i] != '}' {
                *i += 1;
            }
            let s: String = x[start..*i].iter().collect();
            xs.push(if s == "NULL" { Js::Null } else { parse(&s) });
        }
        if x.get(*i) == Some(&delim) {
            *i += 1;
        }
    }
    *i += 1;
    xs
}

/// One non-null text value as `flavor` parses a column of type `ty`.
fn parse(x: &str, ty: &PgTypeInfo, flavor: Flavor) -> Js {
    let oid = ty.oid().map_or(0, |o| o.0);
    match (oid, flavor) {
        (16, _) => Js::Bool(x == "t"),
        (21 | 23 | 26 | 700 | 701, _) => number(x),
        (20, Flavor::Pglite) => match x.parse::<i64>() {
            #[allow(clippy::cast_precision_loss)]
            Ok(n) if n.unsigned_abs() <= 9_007_199_254_740_991 => Js::Num(n as f64),
            _ => Js::Str(x.to_owned()),
        },
        (114 | 3802, _) => serde_json::from_str::<Value>(x)
            .map_or_else(|_| Js::Str(x.to_owned()), |v| Js::Json(js::normalize(v))),
        (17, _) => hex(x),
        (1082 | 1114 | 1184, _) => date(x, oid, flavor),
        _ => match ty.kind() {
            PgTypeKind::Array(elem) => {
                let delim = if elem.oid().is_some_and(|o| o.0 == 603) {
                    ';'
                } else {
                    ','
                };
                let chars: Vec<char> = x.chars().collect();
                // `[1:2]={…}` carries explicit bounds before the `=`.
                let mut i = if chars.first() == Some(&'[') {
                    chars.iter().position(|c| *c == '=').map_or(0, |p| p + 1)
                } else {
                    0
                };
                let elem = elem.clone();
                Js::Arr(parse_array(&chars, &mut i, delim, &|s| {
                    parse(s, &elem, flavor)
                }))
            }
            PgTypeKind::Domain(base) if flavor == Flavor::PostgresJs => parse(x, base, flavor),
            _ => Js::Str(x.to_owned()),
        },
    }
}

/// The result grid: column names from the statement, rows as JSON arrays.
fn grid(
    names: Vec<String>,
    types: &[PgTypeInfo],
    rows: &[PgRow],
    limit: usize,
    flavor: Flavor,
) -> Result<(Vec<String>, Vec<Value>, usize, bool), String> {
    let columns = result_columns(names)?;
    let mut out = Vec::new();
    for row in rows.iter().take(limit) {
        let mut cells = Vec::with_capacity(types.len());
        for (i, ty) in types.iter().enumerate() {
            let raw = row.try_get_raw(i).map_err(|e| e.to_string())?;
            cells.push(if raw.is_null() {
                Value::Null
            } else {
                let text = raw.as_str().map_err(|e| e.to_string())?;
                parse(text, ty, flavor).top(flavor)?
            });
        }
        out.push(Value::Array(cells));
    }
    Ok((columns, out, rows.len(), rows.len() > limit))
}

/// The server's own message for a database error, the driver's otherwise.
fn db_error(e: &sqlx::Error, opts: &PgConnectOptions) -> String {
    match e {
        sqlx::Error::Database(d) => d.message().to_owned(),
        sqlx::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
            format!(
                "connect ECONNREFUSED {}:{}",
                opts.get_host(),
                opts.get_port()
            )
        }
        other => other.to_string(),
    }
}

/// Undo sqlx's `TimeZone=UTC` startup parameter (postgres.js sends none):
/// the database/role setting, else the server's `log_timezone`, which
/// initdb writes with the same value as `timezone`.
// ponytail: a postgresql.conf whose `timezone` differs from `log_timezone`
// is missed (pg_file_settings is superuser-only); DateStyle stays sqlx's
// `ISO, MDY`.
async fn server_time_zone(conn: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "SELECT set_config('TimeZone', coalesce(
           (SELECT substr(cfg, strpos(cfg, '=') + 1) FROM pg_db_role_setting s, unnest(s.setconfig) cfg
             WHERE lower(split_part(cfg, '=', 1)) = 'timezone'
               AND s.setrole IN (0, (SELECT oid FROM pg_roles WHERE rolname = current_user))
               AND s.setdatabase IN (0, (SELECT oid FROM pg_database WHERE datname = current_database()))
             ORDER BY (s.setrole <> 0 AND s.setdatabase <> 0) DESC, s.setrole <> 0 DESC LIMIT 1),
           current_setting('log_timezone')), false)",
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Run `statement` (already inlined) on `conn`: prepared for its columns
/// (an empty result has no row to read them from), executed as text.
async fn fetch(
    conn: &mut sqlx::PgConnection,
    sql: &str,
) -> Result<(Vec<String>, Vec<PgTypeInfo>, Vec<PgRow>), sqlx::Error> {
    let stmt = (&mut *conn)
        .prepare(AssertSqlSafe(sql.to_owned()).into_sql_str())
        .await?;
    let names = stmt.columns().iter().map(|c| c.name().to_owned()).collect();
    let types = stmt
        .columns()
        .iter()
        .map(|c| c.type_info().clone())
        .collect();
    let rows = sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .fetch_all(&mut *conn)
        .await?;
    Ok((names, types, rows))
}

/// `runPostgresQuery`.
///
/// # Errors
/// The guard's, the DSN check's, the connection's or the database's message.
pub async fn run_postgres_query(
    dsn: &str,
    query: &str,
    params: &[Value],
    limit: Option<f64>,
    timeout_ms: Option<f64>,
) -> Result<QueryResult, String> {
    assert_postgres_dsn(dsn)?;
    let statement = assert_read_only_query(query)?;
    let limit = clamp_limit(limit);
    let timeout_ms = clamp_timeout(timeout_ms);

    let opts = PgConnectOptions::from_str(js::trim(dsn))
        .map_err(|e| e.to_string())?
        .statement_cache_capacity(0);
    let mut conn = tokio::time::timeout(Duration::from_secs(15), opts.connect())
        .await
        .map_err(|_| {
            format!(
                "write CONNECT_TIMEOUT {}:{}",
                opts.get_host(),
                opts.get_port()
            )
        })?
        .map_err(|e| db_error(&e, &opts))?;

    let started = Instant::now();
    let outcome = async {
        server_time_zone(&mut conn).await?;
        let mut tx = conn.begin().await?;
        sqlx::raw_sql("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        // Clamped to an integer above; SET LOCAL takes no bind parameter.
        sqlx::raw_sql(AssertSqlSafe(format!(
            "SET LOCAL statement_timeout = {timeout_ms}"
        )))
        .execute(&mut *tx)
        .await?;
        let sql = match inline_params(&statement, params) {
            Ok(sql) => sql,
            Err(e) => return Ok(Err(e)),
        };
        let fetched = fetch(&mut tx, &sql).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(Ok(fetched))
    }
    .await;
    // Never let a hung teardown mask the query's own outcome.
    let _ = tokio::time::timeout(Duration::from_secs(5), conn.close()).await;

    let (names, types, rows) = outcome.map_err(|e| db_error(&e, &opts))??;
    let (columns, rows, row_count, truncated) =
        grid(names, &types, &rows, limit, Flavor::PostgresJs)?;
    Ok(QueryResult {
        columns,
        rows,
        row_count,
        truncated,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

/// `quoteIdent`.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn pg_type(ty: ColumnType) -> &'static str {
    match ty {
        ColumnType::Numeric => "double precision",
        ColumnType::Boolean => "boolean",
        ColumnType::Timestamp => "timestamptz",
        ColumnType::Text => "text",
    }
}

/// `bindValue`: the text the inferred column type accepts, `None` = NULL.
fn bind_value(value: &Cell, ty: ColumnType) -> Option<String> {
    if matches!(value, Cell::Null) || matches!(value, Cell::Text(t) if t.is_empty()) {
        return None;
    }
    match ty {
        ColumnType::Numeric => {
            let n = match value {
                Cell::Date(ms) => *ms,
                Cell::Num(n) => *n,
                Cell::Bool(b) => f64::from(u8::from(*b)),
                Cell::Text(t) => js::string_to_number(t).unwrap_or(f64::NAN),
                Cell::Null => f64::NAN,
            };
            n.is_finite().then(|| js::number_to_string(n))
        }
        ColumnType::Boolean => Some(
            match value {
                Cell::Bool(b) => *b,
                other => {
                    let t = super::tabular::cell_string(other);
                    let t = js::trim(&t);
                    t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes")
                }
            }
            .to_string(),
        ),
        ColumnType::Timestamp => match value {
            Cell::Date(ms) => iso(*ms),
            // ponytail: inference only narrows a column of dates to timestamp.
            _ => None,
        },
        ColumnType::Text => Some(super::tabular::cell_string(value)),
    }
}

/// The `TimeZone` `PGlite` starts with: the host's standard offset as an
/// `Etc/GMT` zone (sign inverted).
// ponytail: whole-hour offsets only; others fall back to UTC.
fn pglite_zone() -> String {
    let year = chrono::Datelike::year(&Local::now());
    let offset = |m| {
        Local
            .with_ymd_and_hms(year, m, 1, 0, 0, 0)
            .earliest()
            .map_or(0, |d| d.offset().fix().local_minus_utc())
    };
    let std = offset(1).min(offset(7));
    if std % 3600 == 0 {
        format!("Etc/GMT{:+}", -std / 3600)
    } else {
        "UTC".into()
    }
}

/// `runTabularQuery` on the scratch server at `scratch_dsn`.
///
/// # Errors
/// The guard's or the database's message.
pub async fn run_tabular_query(
    scratch_dsn: &str,
    tables: &[LoadedTable],
    query: &str,
    limit: Option<f64>,
) -> Result<QueryResult, String> {
    if tables.is_empty() {
        return Err("No table was loaded".into());
    }
    let statement = assert_read_only_query(query)?;
    let limit = clamp_limit(limit);
    let sql = inline_params(&statement, &[])?;

    let opts = PgConnectOptions::from_str(scratch_dsn).map_err(|e| e.to_string())?;
    let mut conn = opts.connect().await.map_err(|e| db_error(&e, &opts))?;
    let started = Instant::now();
    let outcome = async {
        // Rolled back below: no table, row or large object outlives the call.
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(AssertSqlSafe(format!(
            "SET LOCAL TimeZone = '{}'",
            pglite_zone()
        )))
        .execute(&mut *tx)
        .await?;
        for table in tables {
            let columns: Vec<String> = table
                .columns
                .iter()
                .map(|c| format!("{} {}", quote_ident(&c.name), pg_type(c.ty)))
                .collect();
            sqlx::raw_sql(AssertSqlSafe(format!(
                "CREATE TEMP TABLE {} ({});",
                quote_ident(&table.name),
                columns.join(", ")
            )))
            .execute(&mut *tx)
            .await?;
            if table.rows.is_empty() {
                continue;
            }
            let col_list: Vec<String> =
                table.columns.iter().map(|c| quote_ident(&c.name)).collect();
            // Batched multi-row INSERTs, kept under the protocol's 65535 binds.
            let batch = (65_535 / table.columns.len().max(1)).clamp(1, 500);
            for chunk in table.rows.chunks(batch) {
                let mut n = 0;
                let tuples: Vec<String> = chunk
                    .iter()
                    .map(|_| {
                        let ph: Vec<String> = table
                            .columns
                            .iter()
                            .map(|c| {
                                n += 1;
                                format!("${n}::{}", pg_type(c.ty))
                            })
                            .collect();
                        format!("({})", ph.join(", "))
                    })
                    .collect();
                let text = format!(
                    "INSERT INTO {} ({}) VALUES {}",
                    quote_ident(&table.name),
                    col_list.join(", "),
                    tuples.join(", ")
                );
                let mut q = sqlx::query(AssertSqlSafe(text));
                for row in chunk {
                    for (cell, column) in row.iter().zip(&table.columns) {
                        q = q.bind(bind_value(cell, column.ty));
                    }
                }
                q.execute(&mut *tx).await?;
            }
        }
        // `PGlite` has no read-only guard; here it keeps a stray write (a large
        // object, a sequence) from reaching the shared scratch server.
        sqlx::raw_sql("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        let fetched = fetch(&mut tx, &sql).await?;
        tx.rollback().await?;
        Ok::<_, sqlx::Error>(fetched)
    }
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(5), conn.close()).await;

    let (names, types, rows) = outcome.map_err(|e| db_error(&e, &opts))?;
    let (columns, rows, row_count, truncated) = grid(names, &types, &rows, limit, Flavor::Pglite)?;
    Ok(QueryResult {
        columns,
        rows,
        row_count,
        truncated,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact values by construction
mod tests {
    use super::*;

    #[test]
    fn parameters_inline_as_untyped_literals() {
        assert_eq!(
            inline_params("select $1, '$2', $3, a$1, $2", &[json!("it's"), json!(2.5)])
                .unwrap_err(),
            "bind message supplies 2 parameters, but prepared statement \"\" requires 3"
        );
        assert_eq!(
            inline_params(
                "select $1 where x = $2 -- $3",
                &[json!("it's \\"), json!(true)]
            )
            .unwrap(),
            "select E'it''s \\\\' where x = E'true' -- $3"
        );
        // An id names its own row, not the one next to it.
        assert_eq!(
            inline_params(
                "delete from t where id = $1 or id = any($2)",
                &[
                    json!(9_007_199_254_740_993_i64),
                    json!([9_007_199_254_740_995_i64, 1.0])
                ]
            )
            .unwrap(),
            r#"delete from t where id = E'9007199254740993' or id = any(E'{"9007199254740995","1"}')"#
        );
        assert_eq!(
            inline_params("select $1", &[json!(1), json!(false)]).unwrap_err(),
            "could not determine data type of parameter $2"
        );
        for params in [&[][..], &[json!(1)][..]] {
            assert_eq!(
                inline_params("select $1, $0", params).unwrap_err(),
                "there is no parameter $0"
            );
        }
        assert_eq!(
            inline_params("select '$0', a$0", &[]).unwrap(),
            "select '$0', a$0"
        );
        assert_eq!(
            inline_params("select $2", &[json!(1)]).unwrap_err(),
            "could not determine data type of parameter $1"
        );
        assert_eq!(
            inline_params("select $1", &[json!(["a", null])]).unwrap(),
            "select E'{\"a\",NULL}'"
        );
    }

    #[test]
    fn dates_parse_as_postgres_js_parts() {
        let p = parts("2020-01-02 10:00:00.1234+05:30").unwrap();
        assert_eq!(
            (p.0, p.1, p.2, p.3, p.6, p.7),
            (2020.0, 0.0, 2.0, 10.0, 123.0, 19_800_000.0)
        );
        assert_eq!(parts("0044-03-15 BC").unwrap().0, -43.0);
        assert!(parts("12:00:00").is_none());
        assert!(
            matches!(date("infinity", 1184, Flavor::PostgresJs), Js::Num(n) if n.is_infinite())
        );
        assert!(matches!(date("infinity", 1184, Flavor::Pglite), Js::Date(n) if n.is_nan()));
        assert_eq!(
            date("2020-01-02 10:00:00+01", 1184, Flavor::PostgresJs)
                .top(Flavor::PostgresJs)
                .unwrap(),
            json!("2020-01-02T09:00:00.000Z")
        );
    }

    #[test]
    fn arrays_parse_with_element_parsers() {
        let mut i = 0;
        let chars: Vec<char> = r#"{1,NULL,"a \"b\"",{2}}"#.chars().collect();
        let got = Js::Arr(parse_array(&chars, &mut i, ',', &|s| Js::Str(s.into())))
            .nested(Flavor::PostgresJs);
        assert_eq!(got, json!(["1", null, "a \"b\"", ["2"]]));
    }
}
