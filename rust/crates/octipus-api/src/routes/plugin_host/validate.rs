//! The Elysia schemas of src/api/routes/plugin-host.ts: checked before the
//! token, so an invalid request is a 422 `Invalid request data` whoever sends it.

use serde_json::{Map, Value};

type Obj = Map<String, Value>;

fn len16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `t.String({minLength, maxLength})`.
pub(crate) fn string(v: &Value, min: usize, max: usize) -> bool {
    v.as_str().is_some_and(|s| (min..=max).contains(&len16(s)))
}

/// A required member.
pub(crate) fn req(o: &Obj, k: &str, check: impl Fn(&Value) -> bool) -> bool {
    o.get(k).is_some_and(check)
}

/// A `t.Optional` member: absent, or valid (`null` is not absent).
pub(crate) fn opt(o: &Obj, k: &str, check: impl Fn(&Value) -> bool) -> bool {
    o.get(k).is_none_or(check)
}

pub(crate) fn literal(v: &Value, allowed: &[&str]) -> bool {
    v.as_str().is_some_and(|s| allowed.contains(&s))
}

/// `t.Integer({minimum, maximum})`.
pub(crate) fn integer(v: &Value, min: f64, max: f64) -> bool {
    v.as_f64()
        .is_some_and(|n| n.fract() == 0.0 && n >= min && n <= max)
}

fn number(v: &Value, min: f64, max: f64) -> bool {
    v.as_f64().is_some_and(|n| n >= min && n <= max)
}

fn string_array(v: &Value, max_len: usize, max_items: usize) -> bool {
    v.as_array()
        .is_some_and(|a| a.len() <= max_items && a.iter().all(|x| string(x, 0, max_len)))
}

/// `recipients`: a string or a list of addresses.
fn recipients(v: &Value) -> bool {
    string(v, 0, 10_000) || string_array(v, 400, 50)
}

/// The body as JSON, or `None` (no body, or not JSON: Elysia's object schema fails).
pub(crate) fn body(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice(bytes).ok()
}

/// The query as a map; `None` when a key repeats (Elysia makes it an array).
pub(crate) fn query(raw: Option<&str>) -> Option<Obj> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(raw.unwrap_or_default()).ok()?;
    let mut out = Obj::new();
    for (k, v) in pairs {
        if out.insert(k, Value::String(v)).is_some() {
            return None;
        }
    }
    Some(out)
}

pub(crate) fn connections_get(o: &Obj) -> bool {
    o.keys()
        .all(|k| ["connection", "path", "expectedOrigin"].contains(&k.as_str()))
        && req(o, "connection", |v| string(v, 1, 80))
        && req(o, "path", |v| string(v, 1, 2000))
        && opt(o, "expectedOrigin", |v| string(v, 0, 300))
}

pub(crate) fn notes_query(q: &Obj) -> bool {
    opt(q, "tag", |v| string(v, 0, 100))
}

pub(crate) fn notes_create(o: &Obj) -> bool {
    req(o, "title", |v| string(v, 1, 300))
        && opt(o, "body", |v| string(v, 0, 200_000))
        && opt(o, "tags", |v| string_array(v, 100, 20))
}

pub(crate) fn tasks_query(q: &Obj) -> bool {
    opt(q, "status", |v| {
        literal(v, &["open", "in_progress", "done", "archived"])
    })
}

pub(crate) fn tasks_create(o: &Obj) -> bool {
    req(o, "title", |v| string(v, 1, 500))
        && opt(o, "notes", |v| string(v, 0, 10_000))
        && opt(o, "priority", |v| integer(v, 0.0, 3.0))
        && opt(o, "dueAt", |v| string(v, 0, 40))
        && opt(o, "category", |v| string(v, 1, 100))
        && opt(o, "link", |v| {
            v.as_object().is_some_and(|l| {
                req(l, "url", |u| string(u, 1, 2048)) && opt(l, "label", |x| string(x, 0, 500))
            })
        })
}

pub(crate) fn documents_create(o: &Obj) -> bool {
    req(o, "name", |v| string(v, 1, 200))
        && req(o, "content", |v| string(v, 1, 500_000))
        && opt(o, "mimeType", |v| {
            literal(v, &["text/markdown", "text/plain"])
        })
        && opt(o, "category", |v| string(v, 1, 100))
        && opt(o, "summary", |v| string(v, 0, 2000))
        && opt(o, "protectionLevel", |v| integer(v, 1.0, 4.0))
}

pub(crate) fn documents_update(o: &Obj) -> bool {
    req(o, "content", |v| string(v, 1, 500_000))
        && opt(o, "name", |v| string(v, 1, 200))
        && opt(o, "summary", |v| string(v, 0, 2000))
}

pub(crate) fn agent_start(o: &Obj) -> bool {
    req(o, "prompt", |v| string(v, 1, 20_000))
        && opt(o, "role", |v| {
            string(v, 1, 50)
                && v.as_str().is_some_and(|s| {
                    s.starts_with(|c: char| c.is_ascii_lowercase())
                        && s.bytes().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-'
                        })
                })
        })
        && opt(o, "title", |v| string(v, 0, 200))
}

pub(crate) fn web_read(o: &Obj) -> bool {
    req(o, "url", |v| {
        string(v, 1, 2048)
            && v.as_str()
                .is_some_and(|s| s.starts_with("http://") || s.starts_with("https://"))
    })
}

pub(crate) fn model_complete(o: &Obj) -> bool {
    opt(o, "system", |v| string(v, 0, 4000))
        && req(o, "prompt", |v| string(v, 1, 40_000))
        && opt(o, "maxTokens", |v| integer(v, 1.0, 4000.0))
        && opt(o, "temperature", |v| number(v, 0.0, 1.0))
}

pub(crate) fn store_query(q: &Obj) -> bool {
    opt(q, "prefix", |v| string(v, 0, 200)) && opt(q, "limit", |v| string(v, 0, 5))
}

pub(crate) fn store_put(o: &Obj) -> bool {
    opt(o, "ifVersion", |v| integer(v, 0.0, f64::INFINITY))
}

const MAIL_SOURCE: &[&str] = &["mail", "inbox"];

pub(crate) fn mail_query(q: &Obj) -> bool {
    opt(q, "source", |v| literal(v, MAIL_SOURCE))
        && opt(q, "accountId", |v| string(v, 0, 64))
        && opt(q, "status", |v| literal(v, &["received", "sent", "draft"]))
        && opt(q, "unread", |v| literal(v, &["true", "false"]))
        && opt(q, "q", |v| string(v, 0, 200))
        && opt(q, "limit", |v| string(v, 0, 4))
        && opt(q, "cursor", |v| string(v, 0, 2048))
}

pub(crate) fn mail_source_query(q: &Obj) -> bool {
    opt(q, "source", |v| literal(v, MAIL_SOURCE))
}

pub(crate) fn mail_compose(o: &Obj) -> bool {
    req(o, "source", |v| literal(v, MAIL_SOURCE))
        && opt(o, "accountId", |v| string(v, 0, 64))
        && opt(o, "to", recipients)
        && opt(o, "cc", recipients)
        && opt(o, "subject", |v| string(v, 0, 500))
        && req(o, "body", |v| string(v, 1, 100_000))
        && opt(o, "replyTo", |v| string(v, 1, 1024))
        && opt(o, "replyAll", Value::is_boolean)
}

pub(crate) fn mail_draft_update(o: &Obj) -> bool {
    opt(o, "to", recipients)
        && opt(o, "cc", recipients)
        && opt(o, "subject", |v| string(v, 0, 500))
        && opt(o, "body", |v| string(v, 0, 100_000))
}

pub(crate) fn calendar_query(q: &Obj) -> bool {
    req(q, "from", |v| string(v, 0, 40))
        && req(q, "to", |v| string(v, 0, 40))
        && opt(q, "limit", |v| string(v, 0, 4))
}

pub(crate) fn calendar_event(o: &Obj) -> bool {
    req(o, "provider", |v| literal(v, &["google", "microsoft"]))
        && req(o, "title", |v| string(v, 1, 500))
        && req(o, "start", |v| string(v, 0, 40))
        && req(o, "end", |v| string(v, 0, 40))
        && req(o, "allDay", Value::is_boolean)
        && opt(o, "location", |v| string(v, 0, 2000))
        && opt(o, "description", |v| string(v, 0, 20_000))
}

pub(crate) fn notify(o: &Obj) -> bool {
    req(o, "title", |v| string(v, 1, 200)) && opt(o, "body", |v| string(v, 0, 2000))
}

/// `params.id`: `t.String({ minLength, maxLength })`.
pub(crate) fn id(id: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&len16(id))
}
