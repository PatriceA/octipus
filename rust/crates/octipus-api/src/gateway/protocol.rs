//! `src/core/gateway/protocol.ts`: the 26 client → server message schemas and
//! `parseClientMessage`, with zod 4's first-issue wording (`INVALID_MESSAGE`).
//!
//! The schemas are declared in zod's field order: the first issue depends on
//! it (fields in shape order, then a strict object's unknown keys, then its
//! refinement; an array's size check before its items). String lengths are
//! counted in code points, as zod 4.6 does. The parsed message is zod's
//! output: shape keys in shape order, unknown keys stripped (or kept, for a
//! passthrough object), record entries in JavaScript key order.

use serde_json::{Map, Value};

/// `CHAT_MESSAGE_MAX_CHARS` (src/shared/chat-gateway.ts).
pub const CHAT_MESSAGE_MAX_CHARS: usize = 100_000;
/// `CHAT_INLINE_ATTACHMENT_MAX_CHARS`.
pub const CHAT_INLINE_ATTACHMENT_MAX_CHARS: usize = 262_144;
/// `CHAT_INBOX_RESOURCE`.
pub const CHAT_INBOX_RESOURCE: &str = "chat:inbox";

const SEND_MODES: &[&str] = &["auto", "queue", "steer", "restart"];
/// `chat.queue.edit`'s steps: start an edit, save it, or give it up.
const QUEUE_EDIT_ACTIONS: &[&str] = &["hold", "save", "release"];
/// Most messages a `chat.queue.reorder` names.
const QUEUE_REORDER_MAX: usize = 200;
const INLINE_UI_OUTCOMES: &[&str] = &[
    "script-error",
    "blank",
    "stopped-navigation",
    "stopped-flood",
    "froze",
];
const INLINE_UI_ERROR_CLASSES: &[&str] = &[
    "TypeError",
    "ReferenceError",
    "RangeError",
    "SyntaxError",
    "Error",
    "other",
];
/// `INLINE_UI_LIMITS.reportsPerMessage`.
const INLINE_UI_REPORTS_PER_MESSAGE: usize = 20;
const BASE64_MAX: usize = 64 * 1024 * 1024;
const REMOTE_FRAME_TYPES: &[&str] = &[
    "room.subscribe",
    "room.unsubscribe",
    "room.post",
    "room.typing",
    "room.read",
    "space.subscribe",
    "doc.join",
    "doc.update",
    "doc.awareness",
    "doc.leave",
    "ping",
];

/// The discriminator values of `ClientMessageSchema`, in its order.
pub const CLIENT_MESSAGE_TYPES: [&str; 32] = [
    "auth",
    "chat.send",
    "chat.interject",
    "chat.steer",
    "chat.queue.list",
    "chat.queue.edit",
    "chat.queue.cancel",
    "chat.queue.reorder",
    "chat.queue.promote",
    "chat.steer.restart",
    "command",
    "subscribe",
    "unsubscribe",
    "permission.respond",
    "approval.respond",
    "agent.stop",
    "session.stop",
    "ping",
    "voice.set",
    "replay",
    "space.subscribe",
    "room.subscribe",
    "room.unsubscribe",
    "room.post",
    "room.read",
    "room.typing",
    "room.cancel_queued",
    "doc.join",
    "doc.update",
    "doc.awareness",
    "doc.leave",
    "remote.frame",
];

/// A string format check besides length.
#[derive(Clone, Copy)]
enum Format {
    Any,
    Uuid,
    /// `ResourceSchema`: `^[a-z]+:[A-Za-z0-9_-]{1,128}$`.
    Resource,
    /// `Base64Schema`: `^[A-Za-z0-9+/]*={0,2}$`.
    Base64,
}

/// What an unknown key of an object does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unknown {
    Strip,
    Strict,
    Passthrough,
}

/// A whole-object `.refine`: the check and its message.
type Refine = (fn(&Map<String, Value>) -> bool, &'static str);

enum Ty {
    /// `z.string()` with its checks, in zod's order: `max` before the format
    /// for `Base64Schema` (`.max().regex().min()`), else `min`, `max`, format.
    Str {
        min: Option<usize>,
        max: Option<usize>,
        format: Format,
    },
    Bool,
    /// `z.number().int().min().max()`.
    Int {
        min: f64,
        max: f64,
    },
    Enum(&'static [&'static str]),
    /// `z.union([z.literal(1), …])`.
    NumLiterals(&'static [f64]),
    /// `z.literal(…)`: the discriminator, already matched.
    Literal,
    Array {
        item: Box<Ty>,
        max: usize,
    },
    Object {
        fields: Vec<(&'static str, Ty, bool)>,
        unknown: Unknown,
        /// A `.refine` on the whole object, with its message.
        refine: Option<Refine>,
    },
    /// `z.record(z.string(), value)`; `None`: `z.unknown()` values.
    Record(Option<Box<Ty>>),
}

fn s() -> Ty {
    Ty::Str {
        min: None,
        max: None,
        format: Format::Any,
    }
}
fn s_len(min: Option<usize>, max: Option<usize>) -> Ty {
    Ty::Str {
        min,
        max,
        format: Format::Any,
    }
}
fn uuid() -> Ty {
    Ty::Str {
        min: None,
        max: None,
        format: Format::Uuid,
    }
}
fn base64(min: Option<usize>) -> Ty {
    Ty::Str {
        min,
        max: Some(BASE64_MAX),
        format: Format::Base64,
    }
}
fn arr(item: Ty, max: usize) -> Ty {
    Ty::Array {
        item: Box::new(item),
        max,
    }
}
fn obj(fields: Vec<(&'static str, Ty, bool)>) -> Ty {
    Ty::Object {
        fields,
        unknown: Unknown::Strip,
        refine: None,
    }
}
fn strict(fields: Vec<(&'static str, Ty, bool)>) -> Ty {
    Ty::Object {
        fields,
        unknown: Unknown::Strict,
        refine: None,
    }
}
fn req(name: &'static str, ty: Ty) -> (&'static str, Ty, bool) {
    (name, ty, false)
}
fn opt(name: &'static str, ty: Ty) -> (&'static str, Ty, bool) {
    (name, ty, true)
}
fn unknown_record() -> Ty {
    Ty::Record(None)
}
fn protection_level() -> Ty {
    Ty::NumLiterals(&[1.0, 2.0, 3.0, 4.0])
}

fn inline_ui_action() -> Ty {
    strict(vec![
        req("blockId", uuid()),
        req("name", s_len(Some(1), Some(64))),
        req("componentId", s_len(Some(1), Some(64))),
        req("context", unknown_record()),
        opt("data", unknown_record()),
    ])
}

fn has_pattern_or_resource(m: &Map<String, Value>) -> bool {
    let len = |k: &str| m.get(k).and_then(Value::as_array).map_or(0, Vec::len);
    len("patterns") + len("resources") > 0
}

fn subscription(kind: &'static str, message: &'static str) -> Ty {
    Ty::Object {
        fields: vec![
            req(kind, Ty::Literal),
            opt("patterns", arr(s_len(Some(1), Some(100)), 50)),
            opt(
                "resources",
                arr(
                    Ty::Str {
                        min: None,
                        max: None,
                        format: Format::Resource,
                    },
                    50,
                ),
            ),
        ],
        unknown: Unknown::Strip,
        refine: Some((has_pattern_or_resource, message)),
    }
}

/// The schema of one message type (`type` is its first field).
#[allow(clippy::too_many_lines)] // one declaration per message, as protocol.ts
fn schema(kind: &str) -> Option<Ty> {
    let t = || req("type", Ty::Literal);
    Some(match kind {
        "auth" => obj(vec![
            t(),
            req(
                "method",
                Ty::Enum(&["session_token", "api_key", "artifact_token"]),
            ),
            req("credentials", unknown_record()),
            req(
                "clientType",
                Ty::Enum(&["webchat", "tui", "channel", "mobile", "acp", "agent"]),
            ),
            opt("clientVersion", s()),
        ]),
        "chat.send" => obj(vec![
            t(),
            req("sessionId", uuid()),
            req("content", s_len(Some(1), Some(CHAT_MESSAGE_MAX_CHARS))),
            opt("workspaceId", uuid()),
            opt("projectPath", s()),
            opt(
                "attachments",
                arr(
                    obj(vec![
                        req("name", s_len(Some(1), Some(255))),
                        req("mimeType", s_len(Some(1), Some(128))),
                        req(
                            "data",
                            s_len(Some(1), Some(CHAT_INLINE_ATTACHMENT_MAX_CHARS)),
                        ),
                        opt("protectionLevel", protection_level()),
                    ]),
                    10,
                ),
            ),
            opt(
                "fileRefs",
                arr(
                    obj(vec![
                        req("path", s_len(Some(1), Some(4096))),
                        opt("version", s_len(None, Some(128))),
                        opt("protectionLevel", protection_level()),
                    ]),
                    10,
                ),
            ),
            opt("spoken", Ty::Bool),
            opt("outputMode", Ty::Enum(&["inline", "file"])),
            opt("renders", arr(Ty::Enum(&["inline_ui", "skill_nudge"]), 4)),
            opt(
                "inlineUi",
                obj(vec![
                    opt(
                        "reports",
                        arr(
                            obj(vec![
                                req("id", uuid()),
                                req("outcome", Ty::Enum(INLINE_UI_OUTCOMES)),
                                opt("errorClass", Ty::Enum(INLINE_UI_ERROR_CLASSES)),
                                opt(
                                    "line",
                                    Ty::Int {
                                        min: 0.0,
                                        max: 1_000_000.0,
                                    },
                                ),
                            ]),
                            INLINE_UI_REPORTS_PER_MESSAGE,
                        ),
                    ),
                    opt("provenance", obj(vec![req("inlineUiId", uuid())])),
                    opt("action", inline_ui_action()),
                ]),
            ),
            opt("mode", Ty::Enum(SEND_MODES)),
            opt("turnId", s_len(Some(1), Some(64))),
            opt("replaces", uuid()),
            opt("notify", Ty::Bool),
        ]),
        "command" => obj(vec![
            t(),
            req("name", s_len(Some(1), Some(50))),
            opt("args", Ty::Record(Some(Box::new(s())))),
            opt("sessionId", uuid()),
        ]),
        "subscribe" => subscription("type", "subscribe needs at least one pattern or resource"),
        "unsubscribe" => subscription("type", "unsubscribe needs at least one pattern or resource"),
        "permission.respond" => obj(vec![
            t(),
            req("requestId", s()),
            req("approved", Ty::Bool),
            opt("resolution", s()),
        ]),
        "approval.respond" => obj(vec![
            t(),
            req("requestId", s()),
            req("response", s()),
            req("approved", Ty::Bool),
        ]),
        "agent.stop" => obj(vec![t(), req("agentId", s())]),
        "session.stop" => obj(vec![t(), req("sessionId", uuid())]),
        "chat.interject" => obj(vec![
            t(),
            req("sessionId", uuid()),
            req("content", s_len(Some(1), Some(20_000))),
            opt("aside", Ty::Bool),
        ]),
        "chat.steer" => obj(vec![
            t(),
            req("sessionId", uuid()),
            req("content", s_len(Some(1), Some(20_000))),
            opt("mode", Ty::Enum(SEND_MODES)),
        ]),
        // Steering v2 (S6): the caller's own queued messages of a session.
        "chat.queue.list" => obj(vec![
            t(),
            req("sessionId", uuid()),
            opt("requestId", s_len(Some(1), Some(64))),
        ]),
        "chat.queue.edit" => obj(vec![
            t(),
            req("sessionId", uuid()),
            req("id", uuid()),
            req("action", Ty::Enum(QUEUE_EDIT_ACTIONS)),
            opt("content", s_len(Some(1), Some(CHAT_MESSAGE_MAX_CHARS))),
            opt("requestId", s_len(Some(1), Some(64))),
        ]),
        "chat.queue.cancel" => obj(vec![
            t(),
            req("sessionId", uuid()),
            req("id", uuid()),
            opt("requestId", s_len(Some(1), Some(64))),
        ]),
        // `restart`: Stop & send (S7), for a turn that takes no steer.
        "chat.queue.promote" => obj(vec![
            t(),
            req("sessionId", uuid()),
            req("id", uuid()),
            opt("restart", Ty::Bool),
            opt("requestId", s_len(Some(1), Some(64))),
        ]),
        "chat.queue.reorder" => obj(vec![
            t(),
            req("sessionId", uuid()),
            req("ids", arr(uuid(), QUEUE_REORDER_MAX)),
            opt("requestId", s_len(Some(1), Some(64))),
        ]),
        // Stop & send for a steer still unread (S4 step 4): `turnId` is the
        // one its `chat.send` carried.
        "chat.steer.restart" => obj(vec![
            t(),
            req("sessionId", uuid()),
            req("turnId", s_len(Some(1), Some(64))),
            opt("requestId", s_len(Some(1), Some(64))),
        ]),
        "ping" => obj(vec![t(), opt("viewing", uuid())]),
        "space.subscribe" => obj(vec![t(), req("spaceId", uuid())]),
        "room.subscribe" => obj(vec![
            t(),
            req("roomId", uuid()),
            opt("afterMessageId", uuid()),
        ]),
        "room.unsubscribe" | "room.typing" => obj(vec![t(), req("roomId", uuid())]),
        "room.post" => obj(vec![
            t(),
            req("roomId", uuid()),
            req("content", s_len(Some(1), Some(CHAT_MESSAGE_MAX_CHARS))),
            opt("addressed", Ty::Bool),
            opt("clientId", s_len(Some(1), Some(64))),
            opt("inlineUi", strict(vec![req("action", inline_ui_action())])),
        ]),
        "room.read" | "room.cancel_queued" => {
            obj(vec![t(), req("roomId", uuid()), req("messageId", uuid())])
        }
        "voice.set" => obj(vec![t(), req("sessionId", uuid()), req("on", Ty::Bool)]),
        "replay" => obj(vec![
            t(),
            req("sessionId", uuid()),
            opt("afterEventId", s_len(Some(1), Some(64))),
        ]),
        "doc.join" => obj(vec![
            t(),
            req("noteId", uuid()),
            opt("epoch", s_len(Some(1), Some(64))),
            opt("stateVector", base64(None)),
        ]),
        "doc.update" => obj(vec![
            t(),
            req("noteId", uuid()),
            req("epoch", s_len(Some(1), Some(64))),
            req("update", base64(Some(1))),
        ]),
        "doc.awareness" => obj(vec![
            t(),
            req("noteId", uuid()),
            req("update", base64(Some(1))),
        ]),
        "doc.leave" => obj(vec![t(), req("noteId", uuid())]),
        "remote.frame" => obj(vec![
            t(),
            req("remoteSpaceId", uuid()),
            req(
                "frame",
                Ty::Object {
                    fields: vec![req("type", Ty::Enum(REMOTE_FRAME_TYPES))],
                    unknown: Unknown::Passthrough,
                    refine: None,
                },
            ),
        ]),
        _ => return None,
    })
}

struct Issue {
    path: Vec<String>,
    message: String,
}

/// zod's `parsedType` name of a JSON value.
fn received(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn invalid_type(expected: &str, v: Option<&Value>) -> String {
    format!(
        "Invalid input: expected {expected}, received {}",
        received(v)
    )
}

/// RFC 9562 UUID or nil/max, as zod 4's `uuid()` regex.
fn is_zod_uuid(s: &str) -> bool {
    if s == "00000000-0000-0000-0000-000000000000" || s == "ffffffff-ffff-ffff-ffff-ffffffffffff" {
        return true;
    }
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b.iter().enumerate().all(|(i, &c)| match i {
        8 | 13 | 18 | 23 => c == b'-',
        14 => (b'1'..=b'8').contains(&c),
        19 => matches!(c, b'8' | b'9' | b'a' | b'b' | b'A' | b'B'),
        _ => c.is_ascii_hexdigit(),
    })
}

fn is_resource(s: &str) -> bool {
    let Some((kind, id)) = s.split_once(':') else {
        return false;
    };
    !kind.is_empty()
        && kind.bytes().all(|c| c.is_ascii_lowercase())
        && (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn is_base64(s: &str) -> bool {
    let body = s.trim_end_matches('=');
    s.len() - body.len() <= 2
        && body
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/')
}

/// JavaScript's own-key order: array-index keys ascending, then the rest in
/// insertion order.
fn js_key_order(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let index = |k: &str| -> Option<u32> {
        let n: u32 = k.parse().ok()?;
        (n != u32::MAX && n.to_string() == k).then_some(n)
    };
    let mut indexed: Vec<_> = map
        .iter()
        .filter_map(|(k, v)| index(k).map(|n| (n, k, v)))
        .collect();
    indexed.sort_by_key(|(n, _, _)| *n);
    indexed
        .into_iter()
        .map(|(_, k, v)| (k, v))
        .chain(map.iter().filter(|(k, _)| index(k).is_none()))
        .collect()
}

#[allow(clippy::too_many_lines)] // one arm per zod type
fn check(ty: &Ty, v: &Value, path: &mut Vec<String>, issues: &mut Vec<Issue>) -> Value {
    let mut fail = |path: &Vec<String>, message: String| {
        issues.push(Issue {
            path: path.clone(),
            message,
        });
    };
    match ty {
        Ty::Literal => v.clone(),
        Ty::Str { min, max, format } => {
            let Value::String(text) = v else {
                fail(path, invalid_type("string", Some(v)));
                return Value::Null;
            };
            // zod 4.6 measures in code points (one per Rust `char`).
            let len = text.chars().count();
            let too_small =
                |n: usize| format!("Too small: expected string to have >={n} characters");
            let too_big = |n: usize| format!("Too big: expected string to have <={n} characters");
            if matches!(format, Format::Base64) {
                if let Some(n) = max.filter(|n| len > *n) {
                    fail(path, too_big(n));
                }
                if !is_base64(text) {
                    fail(path, "must be base64".into());
                }
                if let Some(n) = min.filter(|n| len < *n) {
                    fail(path, too_small(n));
                }
            } else {
                if let Some(n) = min.filter(|n| len < *n) {
                    fail(path, too_small(n));
                }
                if let Some(n) = max.filter(|n| len > *n) {
                    fail(path, too_big(n));
                }
                match format {
                    Format::Uuid if !is_zod_uuid(text) => fail(path, "Invalid UUID".into()),
                    Format::Resource if !is_resource(text) => {
                        fail(path, "resource must look like <kind>:<id>".into());
                    }
                    _ => {}
                }
            }
            v.clone()
        }
        Ty::Bool => {
            if !v.is_boolean() {
                fail(path, invalid_type("boolean", Some(v)));
            }
            v.clone()
        }
        Ty::Int { min, max } => {
            let Some(n) = v.as_f64() else {
                fail(path, invalid_type("number", Some(v)));
                return Value::Null;
            };
            if n.fract() != 0.0 {
                fail(path, "Invalid input: expected int, received number".into());
            }
            if n < *min {
                fail(path, format!("Too small: expected number to be >={min}"));
            }
            if n > *max {
                fail(path, format!("Too big: expected number to be <={max}"));
            }
            v.clone()
        }
        Ty::Enum(values) => {
            if !v.as_str().is_some_and(|s| values.contains(&s)) {
                let options: Vec<String> = values.iter().map(|o| format!("\"{o}\"")).collect();
                fail(
                    path,
                    format!("Invalid option: expected one of {}", options.join("|")),
                );
            }
            v.clone()
        }
        Ty::NumLiterals(values) => {
            if !v.as_f64().is_some_and(|n| values.contains(&n)) {
                fail(path, "Invalid input".into());
            }
            v.clone()
        }
        Ty::Array { item, max } => {
            let Value::Array(items) = v else {
                fail(path, invalid_type("array", Some(v)));
                return Value::Null;
            };
            if items.len() > *max {
                fail(
                    path,
                    format!("Too big: expected array to have <={max} items"),
                );
            }
            let out = items
                .iter()
                .enumerate()
                .map(|(i, x)| {
                    path.push(i.to_string());
                    let r = check(item, x, path, issues);
                    path.pop();
                    r
                })
                .collect();
            Value::Array(out)
        }
        Ty::Record(value) => {
            let Value::Object(map) = v else {
                fail(path, invalid_type("record", Some(v)));
                return Value::Null;
            };
            let mut out = Map::new();
            for (k, x) in js_key_order(map) {
                let r = match value {
                    Some(t) => {
                        path.push(k.clone());
                        let r = check(t, x, path, issues);
                        path.pop();
                        r
                    }
                    None => x.clone(),
                };
                out.insert(k.clone(), r);
            }
            Value::Object(out)
        }
        Ty::Object {
            fields,
            unknown,
            refine,
        } => {
            let Value::Object(map) = v else {
                fail(path, invalid_type("object", Some(v)));
                return Value::Null;
            };
            let before = issues.len();
            let mut out = Map::new();
            for (name, t, optional) in fields {
                let x = map.get(*name);
                match x {
                    None if *optional => {}
                    None => {
                        let expected = match t {
                            Ty::Str { .. } => "string",
                            Ty::Bool => "boolean",
                            Ty::Int { .. } | Ty::NumLiterals(_) => "number",
                            Ty::Array { .. } => "array",
                            Ty::Object { .. } => "object",
                            Ty::Record(_) => "record",
                            Ty::Enum(_) | Ty::Literal => "",
                        };
                        path.push((*name).to_owned());
                        if expected.is_empty() {
                            // An enum names its options even for a missing key.
                            check(t, &Value::Null, path, issues);
                            if let Some(last) = issues.last_mut() {
                                last.path.clone_from(path);
                            }
                        } else {
                            issues.push(Issue {
                                path: path.clone(),
                                message: invalid_type(expected, None),
                            });
                        }
                        path.pop();
                    }
                    Some(x) => {
                        path.push((*name).to_owned());
                        let r = check(t, x, path, issues);
                        path.pop();
                        out.insert((*name).to_owned(), r);
                    }
                }
            }
            let extra: Vec<(&String, &Value)> = js_key_order(map)
                .into_iter()
                .filter(|(k, _)| !fields.iter().any(|(n, _, _)| n == k))
                .collect();
            match unknown {
                Unknown::Passthrough => {
                    for (k, x) in extra {
                        out.insert(k.clone(), x.clone());
                    }
                }
                Unknown::Strict if !extra.is_empty() => {
                    let keys: Vec<String> = extra.iter().map(|(k, _)| format!("\"{k}\"")).collect();
                    let plural = if keys.len() > 1 { "s" } else { "" };
                    issues.push(Issue {
                        path: path.clone(),
                        message: format!("Unrecognized key{plural}: {}", keys.join(", ")),
                    });
                }
                Unknown::Strip | Unknown::Strict => {}
            }
            if let Some((ok, message)) = refine
                && issues.len() == before
                && !ok(&out)
            {
                issues.push(Issue {
                    path: path.clone(),
                    message: (*message).to_owned(),
                });
            }
            Value::Object(out)
        }
    }
}

/// `parseClientMessage`: the validated message (zod's output), or the
/// `INVALID_MESSAGE` text of the first issue.
///
/// # Errors
/// `Invalid JSON`, or `Invalid message: <path> — <message>`.
pub fn parse_client_message(raw: &str) -> Result<Value, String> {
    let Ok(json) = serde_json::from_str::<Value>(raw) else {
        return Err("Invalid JSON".into());
    };
    parse_value(&json)
}

/// [`parse_client_message`] on an already parsed frame.
///
/// # Errors
/// As [`parse_client_message`], without the JSON step.
pub fn parse_value(json: &Value) -> Result<Value, String> {
    let first = |path: &[String], message: &str| -> String {
        format!("Invalid message: {} — {message}", path.join("."))
    };
    let Value::Object(map) = json else {
        return Err(first(&[], &invalid_type("object", Some(json))));
    };
    let Some(ty) = map.get("type").and_then(Value::as_str).and_then(schema) else {
        let options: Vec<String> = CLIENT_MESSAGE_TYPES
            .iter()
            .map(|t| format!("'{t}'"))
            .collect();
        return Err(first(
            &["type".to_owned()],
            &format!(
                "Invalid discriminator value. Expected {}",
                options.join(" | ")
            ),
        ));
    };
    let mut issues = Vec::new();
    let mut out = check(&ty, json, &mut Vec::new(), &mut issues);
    if let Some(issue) = issues.first() {
        return Err(first(&issue.path, &issue.message));
    }
    js_numbers(&mut out);
    Ok(out)
}

/// JavaScript has one number type: `4.0` is `4`. Integral floats in the
/// safe-integer range become integers, so the message prints as Node's.
fn js_numbers(v: &mut Value) {
    match v {
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            #[allow(clippy::cast_possible_truncation)] // integral and below 2^53
            if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
                *v = Value::from(f as i64);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(js_numbers),
        Value::Object(map) => map.values_mut().for_each(js_numbers),
        _ => {}
    }
}

/// `chatSendEcho`: a refused `chat.send` names its session and turn.
#[must_use]
pub fn chat_send_echo(frame: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(Value::Object(m)) = frame else {
        return out;
    };
    if m.get("type").and_then(Value::as_str) != Some("chat.send") {
        return out;
    }
    for key in ["sessionId", "turnId"] {
        if let Some(v @ Value::String(_)) = m.get(key) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const U: &str = "123e4567-e89b-12d3-a456-426614174000";

    fn err(v: &Value) -> String {
        parse_value(v).unwrap_err()
    }

    #[test]
    fn first_issue_wording_matches_zod() {
        assert_eq!(parse_client_message("{x").unwrap_err(), "Invalid JSON");
        assert_eq!(
            err(&json!(null)),
            "Invalid message:  — Invalid input: expected object, received null"
        );
        assert_eq!(
            err(&json!({"type": "chat.send", "sessionId": "x", "content": ""})),
            "Invalid message: sessionId — Invalid UUID"
        );
        assert_eq!(
            err(&json!({"type": "subscribe", "patterns": []})),
            "Invalid message:  — subscribe needs at least one pattern or resource"
        );
        assert_eq!(
            err(
                &json!({"type": "chat.send", "sessionId": U, "content": "a", "renders": ["inline_ui","inline_ui","inline_ui","inline_ui","x"]})
            ),
            "Invalid message: renders — Too big: expected array to have <=4 items"
        );
        assert_eq!(
            err(
                &json!({"type": "room.post", "roomId": U, "content": "a", "inlineUi": {"zz": 1, "action": {"blockId": "x"}}})
            ),
            "Invalid message: inlineUi.action.blockId — Invalid UUID"
        );
        assert!(err(&json!({})).starts_with(
            "Invalid message: type — Invalid discriminator value. Expected 'auth' | 'chat.send'"
        ));
    }

    #[test]
    fn output_strips_unknown_keys_in_shape_order() {
        let out =
            parse_value(&json!({"content": "hi", "zz": 1, "sessionId": U, "type": "chat.send"}))
                .unwrap();
        assert_eq!(
            out.to_string(),
            format!(r#"{{"type":"chat.send","sessionId":"{U}","content":"hi"}}"#)
        );
        let out = parse_value(
            &json!({"type": "remote.frame", "remoteSpaceId": U, "frame": {"x": 1, "type": "ping"}}),
        )
        .unwrap();
        assert_eq!(out["frame"].to_string(), r#"{"type":"ping","x":1}"#);
    }

    #[test]
    fn lengths_count_code_points() {
        let ok = json!({"type": "chat.send", "sessionId": U, "content": "😀".repeat(CHAT_MESSAGE_MAX_CHARS)});
        assert!(parse_value(&ok).is_ok());
    }
}
