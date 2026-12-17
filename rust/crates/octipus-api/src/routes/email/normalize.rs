//! Provider payloads as the provider-agnostic list rows and messages
//! (src/core/email/normalize.ts). Pure.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::sanitize::{MAIL, sanitize};
use super::{Obj, iso, parse_ms};
use octipus_models::js;

static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*"?([^"<]*?)"?\s*<([^>]+)>\s*$"#).unwrap_or_else(|_| unreachable!())
});
static TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap_or_else(|_| unreachable!()));
static SPACES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").unwrap_or_else(|_| unreachable!()));

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// `htmlToText`.
pub(crate) fn html_to_text(html: &str) -> String {
    let t = TAG.replace_all(html, " ").replace("&nbsp;", " ");
    js::trim(&SPACES.replace_all(&t, " ")).to_owned()
}

/// `{ name?, email }` in Node's key order.
fn addr(name: Option<&str>, email: &str) -> Value {
    let mut o = Obj::new();
    if let Some(n) = name.filter(|n| !n.is_empty()) {
        o.insert("name".into(), n.into());
    }
    o.insert("email".into(), email.into());
    Value::Object(o)
}

/// `parseAddress`.
pub(crate) fn parse_address(raw: Option<&str>) -> Value {
    let v = js::trim(raw.unwrap_or_default());
    if v.is_empty() {
        return json!({ "email": "" });
    }
    if let Some(c) = ADDRESS.captures(v) {
        return addr(Some(js::trim(&c[1])), js::trim(&c[2]));
    }
    json!({ "email": v })
}

/// `parseAddressList`: commas between addresses, not inside a quoted name.
pub(crate) fn parse_address_list(raw: Option<&str>) -> Vec<Value> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return vec![];
    };
    let mut out = vec![];
    let mut current = String::new();
    let (mut quoted, mut angle) = (false, false);
    for ch in raw.chars() {
        if ch == '"' {
            quoted = !quoted;
        } else if !quoted && ch == '<' {
            angle = true;
        } else if !quoted && ch == '>' {
            angle = false;
        }
        if ch == ',' && !quoted && !angle {
            out.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    out.push(current);
    out.iter()
        .map(|p| parse_address(Some(p)))
        .filter(|a| a["email"].as_str().is_some_and(|e| !e.is_empty()))
        .collect()
}

fn header<'a>(msg: &'a Value, name: &str) -> Option<&'a str> {
    msg.pointer("/payload/headers")?
        .as_array()?
        .iter()
        .find(|h| s(h, "name").is_some_and(|n| n.eq_ignore_ascii_case(name)))
        .and_then(|h| s(h, "value"))
}

/// A header of a Gmail message (`payload.headers`).
pub(crate) fn gmail_header<'a>(msg: &'a Value, name: &str) -> Option<&'a str> {
    header(msg, name)
}

fn labels(msg: &Value) -> Option<Vec<&str>> {
    msg.get("labelIds")?
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
}

fn gmail_received_at(msg: &Value) -> String {
    if let Some(d) = s(msg, "internalDate").filter(|d| !d.is_empty())
        && let Some(n) = js::string_to_number(d).filter(|n| n.is_finite())
    {
        #[allow(clippy::cast_possible_truncation)]
        return iso(n as i64);
    }
    header(msg, "date")
        .and_then(parse_ms)
        .map(iso)
        .unwrap_or_default()
}

/// `normalizeGmail`.
pub(crate) fn normalize_gmail(msg: &Value) -> Value {
    let to = parse_address_list(header(msg, "to"));
    let labels = labels(msg);
    let mut o = Obj::new();
    o.insert("id".into(), msg.get("id").cloned().unwrap_or(Value::Null));
    if let Some(t) = msg.get("threadId").filter(|t| !t.is_null()) {
        o.insert("threadId".into(), t.clone());
    }
    o.insert("provider".into(), "google".into());
    o.insert("from".into(), parse_address(header(msg, "from")));
    if !to.is_empty() {
        o.insert("to".into(), to.into());
    }
    if let Some(l) = &labels {
        o.insert("starred".into(), l.contains(&"STARRED").into());
    }
    o.insert(
        "subject".into(),
        header(msg, "subject").unwrap_or("(no subject)").into(),
    );
    o.insert(
        "snippet".into(),
        s(msg, "snippet").unwrap_or_default().into(),
    );
    o.insert("receivedAt".into(), gmail_received_at(msg).into());
    o.insert(
        "unread".into(),
        labels.is_some_and(|l| l.contains(&"UNREAD")).into(),
    );
    Value::Object(o)
}

/// `Buffer.from(base64url, 'base64').toString('utf8')`.
pub(crate) fn decode_b64url(data: &str) -> Vec<u8> {
    js::buffer_from_base64(&data.replace('-', "+").replace('_', "/"))
}

fn find_body(part: &Value, mime: &str, depth: usize) -> Option<String> {
    if depth > 10 {
        return None;
    }
    if s(part, "mimeType") == Some(mime)
        && s(part, "filename").is_none_or(str::is_empty)
        && let Some(d) = part
            .pointer("/body/data")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
    {
        return Some(d.to_owned());
    }
    part.get("parts")?
        .as_array()?
        .iter()
        .find_map(|c| find_body(c, mime, depth + 1))
}

/// `findGmailPart`.
pub(crate) fn find_gmail_part<'a>(part: &'a Value, id: &str, depth: usize) -> Option<&'a Value> {
    if depth > 10 || !part.is_object() {
        return None;
    }
    if s(part, "partId") == Some(id) {
        return Some(part);
    }
    part.get("parts")?
        .as_array()?
        .iter()
        .find_map(|c| find_gmail_part(c, id, depth + 1))
}

/// `gmailAttachments`.
fn gmail_attachments(msg: &Value) -> Vec<Value> {
    let mut out = vec![];
    let mut stack: Vec<(&Value, usize)> = msg.get("payload").map(|p| (p, 0)).into_iter().collect();
    while let Some((part, depth)) = stack.pop() {
        if depth > 10 {
            continue;
        }
        let has_data = part
            .pointer("/body/attachmentId")
            .and_then(Value::as_str)
            .is_some_and(|x| !x.is_empty())
            || part
                .pointer("/body/data")
                .and_then(Value::as_str)
                .is_some_and(|x| !x.is_empty());
        if let (Some(name), Some(id)) = (
            s(part, "filename").filter(|f| !f.is_empty()),
            s(part, "partId"),
        ) && has_data
        {
            let h = |n: &str| {
                part.get("headers")
                    .and_then(Value::as_array)
                    .and_then(|hs| {
                        hs.iter()
                            .find(|x| s(x, "name").is_some_and(|k| k.to_lowercase() == n))
                    })
                    .and_then(|x| s(x, "value"))
                    .unwrap_or_default()
            };
            let inline = js::trim(h("content-disposition"))
                .to_lowercase()
                .starts_with("inline")
                && !h("content-id").is_empty();
            if !inline {
                out.push(json!({
                    "id": id, "name": name,
                    "size": part.pointer("/body/size").cloned().unwrap_or(json!(0)),
                    "contentType": s(part, "mimeType").filter(|m| !m.is_empty()).unwrap_or("application/octet-stream").to_lowercase(),
                }));
            }
        }
        if let Some(children) = part.get("parts").and_then(Value::as_array) {
            stack.extend(children.iter().rev().map(|c| (c, depth + 1)));
        }
    }
    out
}

/// `gmailToMessage`.
pub(crate) fn gmail_to_message(msg: &Value) -> Value {
    let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
    let raw_html = find_body(&payload, "text/html", 0)
        .map(|d| String::from_utf8_lossy(&decode_b64url(&d)).into_owned());
    let html = raw_html.as_deref().map(|h| sanitize(h, MAIL));
    let untyped =
        if s(&payload, "mimeType").is_none_or(str::is_empty) && payload.get("parts").is_none() {
            payload
                .pointer("/body/data")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
    let plain = find_body(&payload, "text/plain", 0)
        .or(untyped)
        .filter(|d| !d.is_empty())
        .map(|d| String::from_utf8_lossy(&decode_b64url(&d)).into_owned())
        .unwrap_or_default();
    let plain = js::trim(&plain).to_owned();
    let attachments = gmail_attachments(msg);
    let Value::Object(mut o) = normalize_gmail(msg) else {
        unreachable!()
    };
    o.insert("to".into(), parse_address_list(header(msg, "to")).into());
    let cc = parse_address_list(header(msg, "cc"));
    if !cc.is_empty() {
        o.insert("cc".into(), cc.into());
    }
    o.insert("hasAttachments".into(), (!attachments.is_empty()).into());
    if !attachments.is_empty() {
        o.insert("attachments".into(), attachments.into());
    }
    let body = if !plain.is_empty() {
        plain
    } else if let Some(h) = &raw_html {
        html_to_text(h)
    } else {
        s(msg, "snippet").unwrap_or_default().to_owned()
    };
    o.insert("body".into(), body.into());
    if let Some(h) = html.filter(|h| !h.is_empty()) {
        o.insert("html".into(), h.into());
    }
    Value::Object(o)
}

fn graph_address(a: Option<&Value>) -> Value {
    let name = a.and_then(|a| s(a, "name"));
    let email = a.and_then(|a| s(a, "address")).unwrap_or_default();
    addr(name, email)
}

fn safe_iso(v: Option<&str>) -> String {
    v.filter(|v| !v.is_empty())
        .and_then(parse_ms)
        .map(iso)
        .unwrap_or_default()
}

fn graph_list(v: Option<&Value>) -> Vec<Value> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|r| graph_address(r.get("emailAddress")))
                .filter(|a| a["email"].as_str().is_some_and(|e| !e.is_empty()))
                .collect()
        })
        .unwrap_or_default()
}

/// `normalizeM365`.
pub(crate) fn normalize_m365(msg: &Value) -> Value {
    let to = graph_list(msg.get("toRecipients"));
    let mut o = Obj::new();
    o.insert("id".into(), msg.get("id").cloned().unwrap_or(Value::Null));
    if let Some(t) = msg.get("conversationId").filter(|t| !t.is_null()) {
        o.insert("threadId".into(), t.clone());
    }
    o.insert("provider".into(), "microsoft".into());
    o.insert(
        "from".into(),
        graph_address(msg.pointer("/from/emailAddress")),
    );
    o.insert(
        "subject".into(),
        s(msg, "subject").unwrap_or("(no subject)").into(),
    );
    o.insert(
        "snippet".into(),
        s(msg, "bodyPreview").unwrap_or_default().into(),
    );
    o.insert(
        "receivedAt".into(),
        safe_iso(s(msg, "receivedDateTime")).into(),
    );
    o.insert(
        "unread".into(),
        (msg.get("isRead") == Some(&Value::Bool(false))).into(),
    );
    if !to.is_empty() {
        o.insert("to".into(), to.into());
    }
    if let Some(flag) = msg.get("flag").filter(|f| !f.is_null()) {
        o.insert(
            "starred".into(),
            (s(flag, "flagStatus") == Some("flagged")).into(),
        );
    }
    if let Some(Value::Bool(b)) = msg.get("hasAttachments") {
        o.insert("hasAttachments".into(), (*b).into());
    }
    Value::Object(o)
}

/// `m365ToMessage`.
pub(crate) fn m365_to_message(msg: &Value) -> Value {
    let raw = msg
        .pointer("/body/content")
        .and_then(Value::as_str)
        .or_else(|| s(msg, "bodyPreview"))
        .unwrap_or_default();
    let is_html = msg.pointer("/body/contentType").and_then(Value::as_str) == Some("html");
    let Value::Object(mut o) = normalize_m365(msg) else {
        unreachable!()
    };
    o.insert("to".into(), graph_list(msg.get("toRecipients")).into());
    let cc = graph_list(msg.get("ccRecipients"));
    if !cc.is_empty() {
        o.insert("cc".into(), cc.into());
    }
    o.insert(
        "body".into(),
        if is_html {
            html_to_text(raw)
        } else {
            js::trim(raw).to_owned()
        }
        .into(),
    );
    if is_html {
        let h = sanitize(raw, MAIL);
        if !h.is_empty() {
            o.insert("html".into(), h.into());
        }
    }
    Value::Object(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gmail_and_graph_shapes() {
        let b64 = |t: &str| {
            use base64::Engine as _;
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(t)
        };
        let msg = json!({
            "id": "m1", "threadId": "t1", "snippet": "hi", "labelIds": ["INBOX", "UNREAD"],
            "internalDate": "1700000000000",
            "payload": { "mimeType": "multipart/mixed", "headers": [
                {"name": "From", "value": "\"Doe, Jane\" <jane@x.org>"},
                {"name": "To", "value": "\"A, B\" <a@x.org>, c@y.org"},
                {"name": "Subject", "value": "Hello"}],
              "parts": [
                {"partId": "0", "mimeType": "text/plain", "body": {"data": b64("  plain body ")}},
                {"partId": "1", "mimeType": "application/pdf", "filename": "a.pdf", "body": {"attachmentId": "x", "size": 3}}
              ]}
        });
        let m = gmail_to_message(&msg);
        assert_eq!(
            js::stringify(&m),
            r#"{"id":"m1","threadId":"t1","provider":"google","from":{"name":"Doe, Jane","email":"jane@x.org"},"to":[{"name":"A, B","email":"a@x.org"},{"email":"c@y.org"}],"starred":false,"subject":"Hello","snippet":"hi","receivedAt":"2023-11-14T22:13:20.000Z","unread":true,"hasAttachments":true,"attachments":[{"id":"1","name":"a.pdf","size":3,"contentType":"application/pdf"}],"body":"plain body"}"#
        );
        let g = m365_to_message(&json!({
            "id": "g1", "conversationId": "c", "subject": "S", "isRead": true,
            "from": {"emailAddress": {"name": "", "address": "f@x.org"}},
            "receivedDateTime": "2024-01-01T00:00:00Z",
            "body": {"contentType": "html", "content": "<p>Hi&nbsp;<b>there</b></p>"}
        }));
        assert_eq!(
            js::stringify(&g),
            r#"{"id":"g1","threadId":"c","provider":"microsoft","from":{"email":"f@x.org"},"subject":"S","snippet":"","receivedAt":"2024-01-01T00:00:00.000Z","unread":false,"to":[],"body":"Hi there","html":"<p>Hi\u{a0}<b>there</b></p>"}"#.replace("\\u{a0}", "\u{a0}")
        );
    }
}
