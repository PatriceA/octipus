//! `/api/record-types` and `/api/records` (src/api/routes/records.ts) over
//! `RecordTypeRepo`, `RecordRepo` and `FormLinkRepo`
//! (src/db/repositories/records.ts) with the field checks of
//! src/core/records/fields.ts, through `contentRepos(principal)`
//! ([`Scope`]): personally the owner's rows, in a space the space's
//! (members read, a role with `write` writes while the space is open, a
//! guest reaches none). No admin by-id bypass: a record's type must be of
//! the record's scope.
//!
//! Native-safe (consistency audit): no Node cache reads these tables. Path
//! parameters are decoded as Hono decodes them ([`NodePath`]); repeated
//! query keys keep the last value (`Object.fromEntries(url.searchParams)`);
//! a body is read as Node's `parseBody` reads it ([`node_object`]); one
//! that is no object, or record data that is an array, is the route
//! schema's 422 (`t.Record` refuses arrays).

use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode};
use octipus_models::js;
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::cases::{CASE_JSON, Scope, node_object, scope, write_or_refuse};
use super::notes::{body_object, rows, utf16_len};
use crate::AppState;
use crate::host_schema::{self, Field, Parsed, S};
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, js_trim};

mod forms;
pub(crate) use forms::{public_form, submit_form};

const FIELD_TYPES: [&str; 10] = [
    "text", "textarea", "number", "money", "date", "boolean", "select", "email", "phone", "url",
];
const MAX_FIELDS: usize = 50;
const KEY_PATTERN: &str = "/^[a-z][a-z0-9_]{0,49}$/";
const KEY_MESSAGE: &str =
    "A field key is lower-case letters, digits and _, starting with a letter (at most 50)";

static KEY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^[a-z][a-z0-9_]{0,49}$").ok());
/// JavaScript's `\s`.
const JS_WS: &str =
    r"\t\n\x0B\f\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";
static EMAIL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(&format!("^[^{JS_WS}@]+@[^{JS_WS}@]+\\.[^{JS_WS}@]+$")).ok());
static PHONE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[+0-9 ()/.-]{3,40}$").ok());
static DATE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(\d{4})-(\d{2})-(\d{2})$").ok());

const TS: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'";

fn type_json(a: &str) -> String {
    format!(
        "json_build_object('id', {a}.id, 'userId', {a}.user_id, 'workspaceId', {a}.workspace_id,
         'key', {a}.key, 'name', {a}.name, 'description', {a}.description, 'fields', {a}.fields,
         'titleField', {a}.title_field, 'defaultProtectionLevel', {a}.default_protection_level,
         'createdAt', to_char({a}.created_at AT TIME ZONE 'UTC', {TS}),
         'updatedAt', to_char({a}.updated_at AT TIME ZONE 'UTC', {TS}))"
    )
}

fn record_json(a: &str) -> String {
    format!(
        "json_build_object('id', {a}.id, 'userId', {a}.user_id, 'workspaceId', {a}.workspace_id,
         'typeId', {a}.type_id, 'title', {a}.title, 'data', {a}.data,
         'protectionLevel', {a}.protection_level, 'source', {a}.source, 'sourceRef', {a}.source_ref,
         'externalKey', {a}.external_key,
         'createdAt', to_char({a}.created_at AT TIME ZONE 'UTC', {TS}),
         'updatedAt', to_char({a}.updated_at AT TIME ZONE 'UTC', {TS}))"
    )
}

/// A form link as its owners see it (`view`: never the token hash).
fn link_json(a: &str) -> String {
    format!(
        "json_build_object('id', {a}.id, 'recordTypeId', {a}.record_type_id,
         'createdByUserId', {a}.created_by_user_id, 'title', {a}.title, 'intro', {a}.intro,
         'caseKind', {a}.case_kind, 'expiresAt', to_char({a}.expires_at AT TIME ZONE 'UTC', {TS}),
         'maxSubmissions', {a}.max_submissions, 'submissionCount', {a}.submission_count,
         'revokedAt', to_char({a}.revoked_at AT TIME ZONE 'UTC', {TS}),
         'createdAt', to_char({a}.created_at AT TIME ZONE 'UTC', {TS}))"
    )
}

// ── request ──────────────────────────────────────────────────────────────

/// Requests whose body the route reads; `rest` keeps its prefix
/// (`/record-types…` or `/records…`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    let segs: Vec<&str> = rest.split('/').skip(1).collect();
    matches!(
        (method.as_str(), segs.as_slice()),
        ("POST" | "PATCH", ["record-types" | "records", ..])
    ) && !(segs.len() == 3 && segs[2] != "form-links")
}

/// A route's path parameters, decoded as Hono decodes them
/// (`tryDecodeURIComponent` of the raw segment): a run of escapes that is
/// not UTF-8 stays as written, where axum's `Path` would answer 400.
// ponytail: the parameters are the segments at 3, 5, … (`/api/<group>/{a}/<lit>/{b}`),
// the shape of every records route; read `MatchedPath` (axum feature
// `matched-path`) when another shape needs this.
pub(crate) struct NodePath(pub Vec<String>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for NodePath {
    type Rejection = Failure;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Failure> {
        Ok(Self(
            parts
                .uri
                .path()
                .split('/')
                .skip(3)
                .step_by(2)
                .map(hono_decode)
                .collect(),
        ))
    }
}

/// Hono's `tryDecode(str, decodeURIComponent)`: the whole string if it
/// decodes, else each run of `%XX` that decodes on its own.
pub(crate) fn hono_decode(raw: &str) -> String {
    fn hex(b: &[u8], at: usize) -> Option<u8> {
        let h = std::str::from_utf8(b.get(at + 1..at + 3)?).ok()?;
        u8::from_str_radix(h, 16).ok()
    }
    let b = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let mut run = Vec::new();
        while b.get(i) == Some(&b'%') {
            let Some(v) = hex(b, i) else { break };
            run.push(v);
            i += 3;
        }
        if run.is_empty() {
            let next = b[i + 1..]
                .iter()
                .position(|&c| c == b'%')
                .map_or(b.len(), |n| i + 1 + n);
            out.push_str(&raw[i..next]);
            i = next;
        } else {
            match String::from_utf8(run) {
                Ok(text) => out.push_str(&text),
                Err(_) => out.push_str(&raw[start..i]),
            }
        }
    }
    out
}

// ── field definitions (`fieldListSchema`) ─────────────────────────────────

fn field_key(v: Option<&Value>) -> Parsed {
    host_schema::string(v, &[S::RegexMessage(&KEY_RE, KEY_PATTERN, KEY_MESSAGE)])
}

fn field_label(v: Option<&Value>) -> Parsed {
    host_schema::string(v, &[S::Trim, S::Min(1), S::Max(100)])
}

fn field_type(v: Option<&Value>) -> Parsed {
    host_schema::enumeration(v, &FIELD_TYPES)
}

fn field_options(v: Option<&Value>) -> Parsed {
    host_schema::array(
        v,
        Some(1),
        Some(100),
        |o| host_schema::string(o, &[S::Trim, S::Min(1), S::Max(100)]),
        host_schema::no_refine,
    )
}

fn field_help(v: Option<&Value>) -> Parsed {
    host_schema::string(v, &[S::Max(500)])
}

/// `fieldDefSchema`: strict, then its `superRefine`.
fn field_def(v: Option<&Value>) -> Parsed {
    host_schema::object(
        v,
        &[
            ("key", Field::Required(field_key)),
            ("label", Field::Required(field_label)),
            ("type", Field::Required(field_type)),
            ("required", Field::Optional(host_schema::boolean)),
            ("options", Field::Optional(field_options)),
            ("help", Field::Optional(field_help)),
        ],
        |f| {
            let key = f.get("key").and_then(Value::as_str).unwrap_or_default();
            let select = f.get("type").and_then(Value::as_str) == Some("select");
            let options = f.get("options").and_then(Value::as_array);
            let mut out = vec![];
            if select && options.is_none() {
                out.push(host_schema::custom(&format!(
                    "Field \"{key}\" is a select and needs options"
                )));
            }
            if !select && options.is_some() {
                out.push(host_schema::custom(&format!(
                    "Field \"{key}\" has options but is not a select"
                )));
            }
            if let Some(o) = options
                && o.iter().enumerate().any(|(i, x)| o[..i].contains(x))
            {
                out.push(host_schema::custom(&format!(
                    "Field \"{key}\" lists an option twice"
                )));
            }
            out
        },
    )
}

/// `parseFields`: the parsed list, or every issue's message.
fn parse_fields(v: &Value) -> Result<Value, Vec<String>> {
    host_schema::array(Some(v), None, Some(MAX_FIELDS), field_def, |fields| {
        let mut seen: Vec<&str> = vec![];
        let mut out = vec![];
        for f in fields {
            let key = f.get("key").and_then(Value::as_str).unwrap_or_default();
            if seen.contains(&key) {
                out.push(host_schema::custom(&format!(
                    "Field key \"{key}\" is used twice"
                )));
            }
            seen.push(key);
        }
        out
    })
    .result()
    .map_err(|issues| host_schema::messages(&issues))
}

// ── record data (`validateRecordData`) ───────────────────────────────────

fn is_blank(raw: &Value) -> bool {
    raw.is_null() || raw.as_str().is_some_and(|s| js_trim(s).is_empty())
}

fn matches(re: &LazyLock<Option<Regex>>, s: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(s))
}

/// `Date.UTC(y, m - 1, d)` round-trips: a real date of a year from 100 on
/// (JavaScript maps years 0–99 to 1900–1999).
fn real_date(s: &str) -> bool {
    let Some(c) = DATE_RE.as_ref().and_then(|r| r.captures(s)) else {
        return false;
    };
    let n = |i: usize| c[i].parse::<u32>().unwrap_or(0);
    let year = i32::try_from(n(1)).unwrap_or(0);
    year >= 100 && chrono::NaiveDate::from_ymd_opt(year, n(2), n(3)).is_some()
}

/// `checkValue`: the stored value, or the problem.
fn check_value(field: &Value, raw: &Value) -> Result<Value, String> {
    let label = field["label"].as_str().unwrap_or_default();
    let bad = |what: &str| Err(format!("{label}: {what}"));
    let kind = field["type"].as_str().unwrap_or_default();
    match kind {
        "text" | "textarea" => {
            let Some(s) = raw.as_str() else {
                return bad("must be text");
            };
            let max = if kind == "text" { 2_000 } else { 20_000 };
            if utf16_len(s) > max {
                return bad(&format!("at most {max} characters"));
            }
            Ok(Value::from(js_trim(s)))
        }
        "email" => match raw.as_str() {
            Some(s) if matches(&EMAIL_RE, js_trim(s)) && utf16_len(s) <= 320 => {
                Ok(Value::from(js_trim(s)))
            }
            _ => bad("must be an email address"),
        },
        "phone" => match raw.as_str() {
            Some(s) if matches(&PHONE_RE, js_trim(s)) => Ok(Value::from(js_trim(s))),
            _ => bad("must be a phone number"),
        },
        "url" => {
            let Some(s) = raw.as_str().filter(|s| utf16_len(s) <= 2_000) else {
                return bad("must be a web address");
            };
            match url::Url::parse(js_trim(s)) {
                Ok(u) if matches!(u.scheme(), "http" | "https") => Ok(Value::from(js_trim(s))),
                Ok(_) => bad("must start with http:// or https://"),
                Err(_) => bad("must be a web address"),
            }
        }
        "number" | "money" => {
            let n = match raw {
                Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
                Value::String(s) if !js_trim(s).is_empty() => {
                    js::string_to_number(&js_trim(s).replacen(',', ".", 1)).unwrap_or(f64::NAN)
                }
                _ => f64::NAN,
            };
            if !n.is_finite() {
                return bad("must be a number");
            }
            let n = if kind == "money" {
                (n * 100.0 + 0.5).floor() / 100.0
            } else {
                n
            };
            Ok(js::number(n))
        }
        "date" => match raw.as_str() {
            Some(s) if DATE_RE.as_ref().is_some_and(|r| r.is_match(js_trim(s))) => {
                if real_date(js_trim(s)) {
                    Ok(Value::from(js_trim(s)))
                } else {
                    bad("is not a real date")
                }
            }
            _ => bad("must be a date (YYYY-MM-DD)"),
        },
        "boolean" => match raw {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::String(s) if s == "true" || s == "false" => Ok(Value::Bool(s == "true")),
            _ => bad("must be yes or no"),
        },
        _ => {
            let options = field["options"].as_array();
            match raw.as_str() {
                Some(s) if options.is_some_and(|o| o.iter().any(|x| x == s)) => Ok(Value::from(s)),
                _ => {
                    let listed = options.map_or_else(
                        || "undefined".to_owned(),
                        |o| {
                            o.iter()
                                .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned))
                                .collect::<Vec<_>>()
                                .join(", ")
                        },
                    );
                    bad(&format!("must be one of: {listed}"))
                }
            }
        }
    }
}

/// `validateRecordData`: the data to store, or every problem.
fn validate_data(fields: &[Value], input: &Map<String, Value>) -> Result<Value, Vec<String>> {
    let key = |f: &Value| f["key"].as_str().unwrap_or_default().to_owned();
    let mut problems: Vec<String> = input
        .keys()
        .filter(|k| !fields.iter().any(|f| key(f) == **k))
        .map(|k| format!("Unknown field \"{k}\""))
        .collect();
    let mut out = Map::new();
    for field in fields {
        let k = key(field);
        let Some(raw) = input.get(&k) else { continue };
        if is_blank(raw) {
            out.remove(&k);
            continue;
        }
        match check_value(field, raw) {
            Ok(v) => {
                out.insert(k, v);
            }
            Err(p) => problems.push(p),
        }
    }
    for field in fields {
        if field["required"] == Value::Bool(true) && !out.contains_key(&key(field)) {
            problems.push(format!(
                "{}: required",
                field["label"].as_str().unwrap_or_default()
            ));
        }
    }
    if problems.is_empty() {
        Ok(Value::Object(out))
    } else {
        Err(problems)
    }
}

/// `recordTitle`.
fn record_title(fields: &[Value], data: &Value, title_field: Option<&str>) -> Option<String> {
    let pick = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(js_trim)
            .filter(|v| !v.is_empty())
            .map(|v| String::from_utf16_lossy(&v.encode_utf16().take(300).collect::<Vec<_>>()))
    };
    title_field.and_then(pick).or_else(|| {
        fields
            .iter()
            .filter(|f| f["type"] == "text")
            .find_map(|f| pick(f["key"].as_str().unwrap_or_default()))
    })
}

// ── scope, replies ───────────────────────────────────────────────────────

macro_rules! scope_or_401 {
    ($p:expr) => {
        match scope(&$p) {
            Some(s) => s,
            None => {
                return Ok(Reply::status(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "Not authenticated" }),
                ));
            }
        }
    };
}

fn not_found(message: &str) -> Reply {
    Reply::status(StatusCode::NOT_FOUND, json!({ "error": message }))
}

/// A `RecordValidationError`: 400 with every problem.
fn problems(list: &[String]) -> Reply {
    Reply::status(
        StatusCode::BAD_REQUEST,
        json!({ "error": list.join("; "), "problems": list }),
    )
}

/// `refused` for a failed write: a lost race (23505, 23503) is a 409,
/// anything else a 500 that does not echo database text.
fn write_failed(err: &sqlx::Error) -> Reply {
    let code = err
        .as_database_error()
        .and_then(|e| e.code().map(std::borrow::Cow::into_owned));
    if matches!(code.as_deref(), Some("23505" | "23503")) {
        return Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": "This changed at the same time elsewhere; reload and try again" }),
        );
    }
    tracing::error!(%err, "records: write failed");
    Reply::status(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "The change could not be saved" }),
    )
}

macro_rules! write_or_reply {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(err) => return Ok(write_failed(&err)),
        }
    };
}

fn one(text: Option<String>) -> Result<Option<Value>, Failure> {
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

/// An optional string member within `min..=max` UTF-16 units; `nullable`
/// admits `null` (as `Value::Null`).
fn opt(
    b: &Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
    nullable: bool,
) -> Result<Option<Value>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Null) if nullable => Ok(Some(Value::Null)),
        Some(Value::String(s)) if (min..=max).contains(&utf16_len(s)) => {
            Ok(Some(Value::from(s.as_str())))
        }
        Some(_) => Err(invalid()),
    }
}

/// `t.Optional(t.Union([t.Integer({ minimum: 1, maximum: 4 }), t.Null()]))`.
fn opt_level(b: &Map<String, Value>, key: &str) -> Result<Option<Value>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(Value::Null)),
        Some(v) => match v.as_f64() {
            Some(n) if n.fract() == 0.0 && (1.0..=4.0).contains(&n) => Ok(Some(js::number(n))),
            _ => Err(invalid()),
        },
    }
}

// ── types ────────────────────────────────────────────────────────────────

/// `RecordTypeRepo.findById` / `findByKey` / `resolve`.
async fn find_type(db: &PgPool, s: &Scope<'_>, id_or_key: &str) -> Result<Option<Value>, Failure> {
    let by = if is_uuid(id_or_key) {
        "t.id = $4::uuid"
    } else {
        "t.key = $4"
    };
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {}::text FROM record_types t WHERE {by} AND {} LIMIT 1",
        type_json("t"),
        s.rows("t")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(id_or_key)
    .fetch_optional(db)
    .await?;
    one(text)
}

async fn find_type_by_id(db: &PgPool, s: &Scope<'_>, id: &str) -> Result<Option<Value>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    find_type(db, s, id).await
}

async fn key_taken(db: &PgPool, s: &Scope<'_>, key: &str) -> Result<bool, Failure> {
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT t.id::text FROM record_types t WHERE t.key = $4 AND {} LIMIT 1",
        s.rows("t")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(key)
    .fetch_optional(db)
    .await?;
    Ok(text.is_some())
}

/// The checked shape of a type write (`RecordTypeRepo.shape`).
struct Shape {
    key: String,
    name: String,
    fields: Value,
    title_field: Option<String>,
    level: Value,
}

fn shape(b: &Map<String, Value>, current: Option<&Value>) -> Result<Shape, Vec<String>> {
    let cur = |k: &str| current.map_or(Value::Null, |c| c[k].clone());
    let mut list = vec![];
    let key = match b.get("key").and_then(Value::as_str) {
        Some(k) => js_trim(k).to_owned(),
        None => cur("key").as_str().unwrap_or_default().to_owned(),
    };
    if !matches(&KEY_RE, &key) {
        list.push(
            "A type key is lower-case letters, digits and _, starting with a letter (at most 50)"
                .to_owned(),
        );
    }
    let name = match b.get("name").and_then(Value::as_str) {
        Some(n) => js_trim(n).to_owned(),
        None => cur("name").as_str().unwrap_or_default().to_owned(),
    };
    if name.is_empty() {
        list.push("A type needs a name".to_owned());
    }
    let fields = match b.get("fields") {
        Some(f) => parse_fields(f)?,
        None => match cur("fields") {
            Value::Null => json!([]),
            f => f,
        },
    };
    let title_field = match b.get("titleField") {
        Some(t) => t.as_str().filter(|t| !t.is_empty()).map(str::to_owned),
        None => cur("titleField").as_str().map(str::to_owned),
    };
    if let Some(t) = &title_field {
        let ok = fields
            .as_array()
            .into_iter()
            .flatten()
            .any(|f| f["key"] == t.as_str() && f["type"] == "text");
        if !ok {
            list.push(format!(
                "titleField \"{t}\" is not a text field of this type"
            ));
        }
    }
    if !list.is_empty() {
        return Err(list);
    }
    let level = b
        .get("defaultProtectionLevel")
        .cloned()
        .unwrap_or_else(|| cur("defaultProtectionLevel"));
    Ok(Shape {
        key,
        name: String::from_utf16_lossy(&name.encode_utf16().take(200).collect::<Vec<_>>()),
        fields,
        title_field,
        level,
    })
}

/// `GET /api/record-types`.
pub(crate) async fn list_types(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let s = scope_or_401!(principal);
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {}::text FROM record_types t WHERE {} ORDER BY t.name LIMIT 500",
        type_json("t"),
        s.rows("t")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(Value::Array(rows(&texts)?)))
}

/// The route schema of a type write (`create`: every required member).
fn type_body(
    headers: &HeaderMap,
    bytes: &Bytes,
    create: bool,
) -> Result<Map<String, Value>, Failure> {
    let b = node_object(headers, bytes)?;
    match b.get("key") {
        None if !create => {}
        Some(Value::String(k)) if utf16_len(k) <= 50 => {}
        _ => return Err(invalid()),
    }
    match b.get("name") {
        None if !create => {}
        Some(Value::String(n)) if (1..=200).contains(&utf16_len(n)) => {}
        _ => return Err(invalid()),
    }
    opt(&b, "description", 0, 2_000, !create)?;
    match b.get("fields") {
        None if !create => {}
        Some(Value::Array(f)) if f.len() <= MAX_FIELDS => {}
        _ => return Err(invalid()),
    }
    opt(&b, "titleField", 0, 50, !create)?;
    opt_level(&b, "defaultProtectionLevel")?;
    Ok(b)
}

/// `POST /api/record-types`.
pub(crate) async fn create_type(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = type_body(&headers, &bytes, true)?;
    let s = scope_or_401!(principal);
    write_or_refuse!(s);
    let shape = match shape(&b, None) {
        Ok(sh) => sh,
        Err(list) => return Ok(problems(&list)),
    };
    let db = state.db()?;
    if key_taken(db, &s, &shape.key).await? {
        return Ok(problems(&[format!(
            "A record type \"{}\" already exists here",
            shape.key
        )]));
    }
    let text: String = write_or_reply!(
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "INSERT INTO record_types AS t (key, name, fields, title_field, default_protection_level,
               description, user_id, workspace_id)
             VALUES ($1, $2, $3::jsonb, $4, $5::smallint, $6, $7::uuid, $8::uuid)
             RETURNING {}::text",
            type_json("t")
        )))
        .bind(&shape.key)
        .bind(&shape.name)
        .bind(shape.fields.to_string())
        .bind(&shape.title_field)
        .bind(shape.level.as_f64())
        .bind(b.get("description").and_then(Value::as_str))
        .bind(s.user)
        .bind(s.ws)
        .fetch_one(db)
        .await
    );
    Ok(Reply::ok(one(Some(text))?.unwrap_or(Value::Null)))
}

/// `GET /api/record-types/{id}`: by id or key.
pub(crate) async fn get_type(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    Ok(match find_type(state.db()?, &s, &id).await? {
        Some(t) => Reply::ok(t),
        None => not_found("Record type not found"),
    })
}

/// `PATCH /api/record-types/{id}`.
pub(crate) async fn update_type(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let b = type_body(&headers, &bytes, false)?;
    let s = scope_or_401!(principal);
    write_or_refuse!(s);
    let db = state.db()?;
    let Some(current) = find_type_by_id(db, &s, &id).await? else {
        return Ok(not_found("Record type not found"));
    };
    let shape = match shape(&b, Some(&current)) {
        Ok(sh) => sh,
        Err(list) => return Ok(problems(&list)),
    };
    if Some(shape.key.as_str()) != current["key"].as_str() && key_taken(db, &s, &shape.key).await? {
        return Ok(problems(&[format!(
            "A record type \"{}\" already exists here",
            shape.key
        )]));
    }
    let text: Option<String> = write_or_reply!(
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "UPDATE record_types t SET key = $5, name = $6, fields = $7::jsonb, title_field = $8,
               default_protection_level = $9::smallint,
               description = CASE WHEN $10 THEN $11 ELSE t.description END, updated_at = now()
             WHERE t.id = $4::uuid AND {} RETURNING {}::text",
            s.rows("t"),
            type_json("t")
        )))
        .bind(s.user)
        .bind(s.ws)
        .bind(false)
        .bind(&id)
        .bind(&shape.key)
        .bind(&shape.name)
        .bind(shape.fields.to_string())
        .bind(&shape.title_field)
        .bind(shape.level.as_f64())
        .bind(b.contains_key("description"))
        .bind(b.get("description").and_then(Value::as_str))
        .fetch_optional(db)
        .await
    );
    Ok(match one(text)? {
        Some(t) => Reply::ok(t),
        None => not_found("Record type not found"),
    })
}

/// `DELETE /api/record-types/{id}`: a type in use is refused.
pub(crate) async fn delete_type(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    write_or_refuse!(s);
    let db = state.db()?;
    let Some(current) = find_type_by_id(db, &s, &id).await? else {
        return Ok(not_found("Record type not found"));
    };
    let used: i64 = sqlx::query_scalar("SELECT count(*) FROM records WHERE type_id = $1::uuid")
        .bind(&id)
        .fetch_one(db)
        .await?;
    if used > 0 {
        return Ok(problems(&[format!(
            "\"{}\" still has {used} record(s); delete them first",
            current["name"].as_str().unwrap_or_default()
        )]));
    }
    let gone = write_or_reply!(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM record_types t WHERE t.id = $4::uuid AND {}",
            s.rows("t")
        )))
        .bind(s.user)
        .bind(s.ws)
        .bind(false)
        .bind(&id)
        .execute(db)
        .await
    )
    .rows_affected();
    Ok(if gone > 0 {
        Reply::ok(json!({ "deleted": true }))
    } else {
        not_found("Record type not found")
    })
}

// ── form links ───────────────────────────────────────────────────────────

/// `GET /api/record-types/{id}/form-links`.
pub(crate) async fn list_links(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    let db = state.db()?;
    if find_type_by_id(db, &s, &id).await?.is_none() {
        return Ok(not_found("Record type not found"));
    }
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {}::text FROM form_links f WHERE f.record_type_id = $1::uuid ORDER BY f.created_at DESC",
        link_json("f")
    )))
    .bind(&id)
    .fetch_all(db)
    .await?;
    Ok(Reply::ok(Value::Array(rows(&texts)?)))
}

/// `POST /api/record-types/{id}/form-links`; `expiresAt` goes through
/// `new Date` ([`js::date::parse`]).
pub(crate) async fn create_link(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let b = node_object(&headers, &bytes)?;
    let Some(Value::String(title)) = opt(&b, "title", 1, 200, false)? else {
        return Err(invalid());
    };
    let intro = opt(&b, "intro", 0, 5_000, false)?;
    let case_kind = opt(&b, "caseKind", 0, 100, false)?;
    let expires = opt(&b, "expiresAt", 0, usize::MAX, false)?;
    let max = match b.get("maxSubmissions") {
        None => None,
        Some(v) => match v.as_f64() {
            Some(n) if n.fract() == 0.0 && (1.0..=100_000.0).contains(&n) =>
            {
                #[allow(clippy::cast_possible_truncation)]
                Some(n as i32)
            }
            _ => return Err(invalid()),
        },
    };
    let s = scope_or_401!(principal);
    let title = js_trim(&title).to_owned();
    if title.is_empty() {
        return Ok(problems(&["title cannot be empty".into()]));
    }
    let expires_ms = match expires.as_ref().and_then(Value::as_str) {
        Some(e) if !e.is_empty() => match js::date::parse(e) {
            Some(ms) => Some(ms),
            None => return Ok(problems(&[format!("Invalid expiresAt \"{e}\"")])),
        },
        _ => None,
    };
    write_or_refuse!(s);
    let db = state.db()?;
    if find_type_by_id(db, &s, &id).await?.is_none() {
        return Ok(not_found("Record type not found"));
    }
    let bytes = octipus_security::crypto::random_bytes::<24>()
        .map_err(|e| Failure::internal(e.to_string()))?;
    let token = octipus_security::crypto::base64url(&bytes);
    let case_kind = case_kind
        .as_ref()
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|k| !k.is_empty())
        .map(|k| String::from_utf16_lossy(&k.encode_utf16().take(100).collect::<Vec<_>>()));
    let text: String = write_or_reply!(
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "INSERT INTO form_links AS f (record_type_id, token_hash, created_by_user_id, title, intro,
               case_kind, expires_at, max_submissions)
             VALUES ($1::uuid, $2, $3::uuid, $4, $5, $6, to_timestamp($8::float8 / 1000), $7) RETURNING {}::text",
            link_json("f")
        )))
        .bind(&id)
        .bind(octipus_security::crypto::sha256_hex(token.as_bytes()))
        .bind(s.user)
        .bind(&title)
        .bind(intro.as_ref().and_then(Value::as_str))
        .bind(case_kind)
        .bind(max)
        .bind(expires_ms)
        .fetch_one(db)
        .await
    );
    // `{ ...link, token, path }`.
    let mut link = one(Some(text))?.unwrap_or(Value::Null);
    link["path"] = Value::from(format!("/forms/{token}"));
    link["token"] = Value::from(token);
    if let Some(m) = link.as_object_mut()
        && let Some(path) = m.shift_remove("path")
    {
        m.insert("path".into(), path);
    }
    Ok(Reply::ok(link))
}

/// `DELETE /api/record-types/{id}/form-links/{linkId}`.
pub(crate) async fn revoke_link(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
) -> Result<Reply, Failure> {
    let mut params = params.into_iter();
    let (id, link_id) = (
        params.next().unwrap_or_default(),
        params.next().unwrap_or_default(),
    );
    let s = scope_or_401!(principal);
    write_or_refuse!(s);
    let db = state.db()?;
    let missing = || Ok(not_found("Form link not found"));
    if !is_uuid(&link_id) || find_type_by_id(db, &s, &id).await?.is_none() {
        return missing();
    }
    let revoked = write_or_reply!(
        sqlx::query(
            "UPDATE form_links SET revoked_at = now()
             WHERE id = $1::uuid AND record_type_id = $2::uuid AND revoked_at IS NULL",
        )
        .bind(&link_id)
        .bind(&id)
        .execute(db)
        .await
    )
    .rows_affected();
    if revoked == 0 {
        return missing();
    }
    Ok(Reply::ok(json!({ "revoked": true })))
}

// ── records ──────────────────────────────────────────────────────────────

async fn find_record(db: &PgPool, s: &Scope<'_>, id: &str) -> Result<Option<Value>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {}::text FROM records r WHERE r.id = $4::uuid AND {} LIMIT 1",
        record_json("r"),
        s.rows("r")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(id)
    .fetch_optional(db)
    .await?;
    one(text)
}

/// `GET /api/records?type&q&limit`.
pub(crate) async fn list_records(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = super::notifications::query_map(raw.as_deref());
    if q.get("type").is_some_and(|t| utf16_len(t) > 100)
        || q.get("q").is_some_and(|t| utf16_len(t) > 200)
    {
        return Err(Failure::Validation("query".into()));
    }
    let s = scope_or_401!(principal);
    let db = state.db()?;
    let mut type_id: Option<String> = None;
    if let Some(t) = q.get("type").filter(|t| !t.is_empty()) {
        let Some(found) = find_type(db, &s, t).await? else {
            return Ok(Reply::ok(json!([])));
        };
        type_id = found["id"].as_str().map(str::to_owned);
    }
    let limit = q
        .get("limit")
        .filter(|l| !l.is_empty())
        .and_then(|l| js::parse_int(l))
        .filter(|n| *n != 0.0)
        .unwrap_or(200.0)
        .clamp(1.0, 500.0);
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit as i64;
    let pattern = q
        .get("q")
        .map(|t| js_trim(t))
        .filter(|t| !t.is_empty())
        .map(|t| {
            let escaped: String = t
                .chars()
                .flat_map(|c| match c {
                    '\\' | '%' | '_' => vec!['\\', c],
                    c => vec![c],
                })
                .collect();
            format!("%{escaped}%")
        });
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {}::text FROM records r WHERE {}
           AND ($4::uuid IS NULL OR r.type_id = $4::uuid)
           AND ($5::text IS NULL OR r.title ILIKE $5)
         ORDER BY r.updated_at DESC LIMIT $6",
        record_json("r"),
        s.rows("r")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(type_id)
    .bind(pattern)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(Reply::ok(Value::Array(rows(&texts)?)))
}

/// `DATA`: `t.Record(t.String(), t.Unknown())`.
fn data_member(b: &Map<String, Value>) -> Result<Map<String, Value>, Failure> {
    match b.get("data") {
        Some(Value::Object(d)) => Ok(d.clone()),
        _ => Err(invalid()),
    }
}

fn type_fields(t: &Value) -> Vec<Value> {
    t["fields"].as_array().cloned().unwrap_or_default()
}

/// `POST /api/records`.
pub(crate) async fn create_record(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = node_object(&headers, &bytes)?;
    let Some(Value::String(type_ref)) = opt(&b, "type", 1, 100, false)? else {
        return Err(invalid());
    };
    let data = data_member(&b)?;
    let level = opt_level(&b, "protectionLevel")?;
    let s = scope_or_401!(principal);
    write_or_refuse!(s);
    let db = state.db()?;
    let Some(t) = find_type(db, &s, &type_ref).await? else {
        return Ok(problems(&[format!("Record type not found: {type_ref}")]));
    };
    let fields = type_fields(&t);
    let data = match validate_data(&fields, &data) {
        Ok(d) => d,
        Err(list) => return Ok(problems(&list)),
    };
    let title = record_title(&fields, &data, t["titleField"].as_str());
    let level = level.unwrap_or_else(|| t["defaultProtectionLevel"].clone());
    let text: String = write_or_reply!(
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "INSERT INTO records AS r (type_id, data, title, source, source_ref, external_key,
               protection_level, user_id, workspace_id)
             VALUES ($1::uuid, $2::jsonb, $3, 'user', NULL, NULL, $4::smallint, $5::uuid, $6::uuid)
             RETURNING {}::text",
            record_json("r")
        )))
        .bind(t["id"].as_str())
        .bind(data.to_string())
        .bind(title)
        .bind(level.as_f64())
        .bind(s.user)
        .bind(s.ws)
        .fetch_one(db)
        .await
    );
    Ok(Reply::ok(one(Some(text))?.unwrap_or(Value::Null)))
}

/// `GET /api/records/{id}`: the record with the cases it is linked to.
pub(crate) async fn get_record(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    let db = state.db()?;
    let Some(mut record) = find_record(db, &s, &id).await? else {
        return Ok(not_found("Record not found"));
    };
    // `casesLinkedTo('record', id)`, each `{ ...case, role }`.
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT json_build_object('case', {CASE_JSON}, 'role', l.role)::text
         FROM case_links l JOIN cases c ON c.id = l.case_id
         WHERE l.entity_type = 'record' AND l.entity_id = $4::uuid AND {}
         ORDER BY c.updated_at DESC LIMIT 200",
        s.rows("c")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(&id)
    .fetch_all(db)
    .await?;
    let cases = rows(&texts)?
        .into_iter()
        .map(|mut l| {
            let mut case = l["case"].take();
            case["role"] = l["role"].take();
            case
        })
        .collect();
    record["cases"] = Value::Array(cases);
    Ok(Reply::ok(record))
}

/// `PATCH /api/records/{id}`: the stored values merged with the change,
/// checked again against the type's current fields.
pub(crate) async fn update_record(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let b = node_object(&headers, &bytes)?;
    let data = data_member(&b)?;
    let s = scope_or_401!(principal);
    write_or_refuse!(s);
    let db = state.db()?;
    let Some(current) = find_record(db, &s, &id).await? else {
        return Ok(not_found("Record not found"));
    };
    let type_id = current["typeId"].as_str().unwrap_or_default().to_owned();
    let Some(t) = find_type(db, &s, &type_id).await? else {
        return Ok(problems(&[format!("Record type not found: {type_id}")]));
    };
    let fields = type_fields(&t);
    let mut merged: Map<String, Value> = current["data"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| fields.iter().any(|f| f["key"] == k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (k, v) in data {
        merged.insert(k, v);
    }
    let Value::Object(merged) = js::normalize(Value::Object(merged)) else {
        return Err(Failure::internal("merged record data is not an object"));
    };
    let data = match validate_data(&fields, &merged) {
        Ok(d) => d,
        Err(list) => return Ok(problems(&list)),
    };
    let title = record_title(&fields, &data, t["titleField"].as_str());
    let text: Option<String> = write_or_reply!(
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "UPDATE records r SET data = $5::jsonb, title = $6, updated_at = now()
             WHERE r.id = $4::uuid AND {} RETURNING {}::text",
            s.rows("r"),
            record_json("r")
        )))
        .bind(s.user)
        .bind(s.ws)
        .bind(false)
        .bind(&id)
        .bind(data.to_string())
        .bind(title)
        .fetch_optional(db)
        .await
    );
    Ok(match one(text)? {
        Some(r) => Reply::ok(r),
        None => not_found("Record not found"),
    })
}

/// `DELETE /api/records/{id}`: the links of cases to it go with it.
pub(crate) async fn delete_record(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    if !is_uuid(&id) {
        return Ok(not_found("Record not found"));
    }
    write_or_refuse!(s);
    let mut tx = state.db()?.begin().await?;
    let gone = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM records r WHERE r.id = $4::uuid AND {}",
        s.rows("r")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(&id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if gone == 0 {
        return Ok(not_found("Record not found"));
    }
    sqlx::query("DELETE FROM case_links WHERE entity_type = 'record' AND entity_id = $1::uuid")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Reply::ok(json!({ "deleted": true })))
}

#[cfg(test)]
mod tests {
    use super::{NodePath, hono_decode, parse_fields, real_date, record_title, validate_data};
    use serde_json::json;

    #[test]
    fn path_params_decode_as_hono() {
        for (raw, want) in [
            ("plain", "plain"),
            ("a%2Fb%20c", "a/b c"),
            ("%C3%A9t%C3%A9", "été"),
            // `%25` decodes once (Hono preserves it in the path).
            ("%2541", "%41"),
            // A run that is not UTF-8 stays as written; other runs decode.
            ("%41%FF", "%41%FF"),
            ("%41x%FF", "Ax%FF"),
            ("é%zz%41", "é%zzA"),
            ("%", "%"),
        ] {
            assert_eq!(hono_decode(raw), want, "{raw}");
        }
    }

    #[tokio::test]
    async fn node_path_keeps_undecodable_params() {
        use axum::{Router, body::Body, http::Request, routing::get};
        use tower::ServiceExt;
        let app = Router::new().route(
            "/api/record-types/{id}/form-links/{linkId}",
            get(|NodePath(p): NodePath| async move { p.join("|") }),
        );
        let res = app
            .oneshot(
                Request::get("/api/record-types/%FFx/form-links/a%2Fb")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"%FFx|a/b");
    }

    #[test]
    fn field_lists_report_zod_messages() {
        let bad = parse_fields(&json!([{ "key": "X", "label": "", "type": "nope" }])).unwrap_err();
        assert_eq!(
            bad,
            vec![
                "A field key is lower-case letters, digits and _, starting with a letter (at most 50)",
                "Too small: expected string to have >=1 characters",
                "Invalid option: expected one of \"text\"|\"textarea\"|\"number\"|\"money\"|\"date\"|\"boolean\"|\"select\"|\"email\"|\"phone\"|\"url\"",
            ]
        );
        assert_eq!(
            parse_fields(&json!([{ "key": "a", "label": "A", "type": "select" }])).unwrap_err(),
            vec!["Field \"a\" is a select and needs options"]
        );
        assert_eq!(
            parse_fields(&json!([
                { "key": "a", "label": "A", "type": "text" },
                { "key": "a", "label": "B", "type": "text" }
            ]))
            .unwrap_err(),
            vec!["Field key \"a\" is used twice"]
        );
        assert_eq!(
            parse_fields(&json!([{ "key": "a", "label": " A ", "type": "text" }])).unwrap(),
            json!([{ "key": "a", "label": "A", "type": "text" }])
        );
    }

    #[test]
    fn record_data_checks_follow_node() {
        let fields = vec![
            json!({ "key": "customer", "label": "Customer", "type": "text", "required": true }),
            json!({ "key": "amount", "label": "Amount", "type": "money" }),
            json!({ "key": "state", "label": "State", "type": "select", "options": ["new", "paid"] }),
            json!({ "key": "due", "label": "Due", "type": "date" }),
        ];
        let input = json!({ "customer": " ACME ", "amount": "12,345", "due": "2026-02-28" });
        assert_eq!(
            validate_data(&fields, input.as_object().unwrap()).unwrap(),
            json!({ "customer": "ACME", "amount": 12.35, "due": "2026-02-28" })
        );
        let input = json!({ "nope": 1, "amount": "x", "state": "gone", "due": "2026-02-30" });
        assert_eq!(
            validate_data(&fields, input.as_object().unwrap()).unwrap_err(),
            vec![
                "Unknown field \"nope\"",
                "Amount: must be a number",
                "State: must be one of: new, paid",
                "Due: is not a real date",
                "Customer: required",
            ]
        );
        assert!(!real_date("0099-01-01"));
        assert_eq!(
            record_title(&fields, &json!({ "customer": "ACME" }), None).as_deref(),
            Some("ACME")
        );
    }
}
