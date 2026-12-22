//! Sending from the Email page: recipients and MIME (send-mime.ts), the
//! plain and the full send (service.ts `sendReply`, send-full.ts), the
//! compose box's light formatting (compose-format.ts), reply drafts saved in
//! the mailbox (drafts.ts) and files held for a send (outgoing.ts).

// Patterns sit next to the code that uses them, as in send-mime.ts.
#![allow(clippy::items_after_statements)]

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, header};
use base64::Engine as _;
use regex::Regex;
use serde_json::{Value, json};

use super::normalize::{gmail_header, parse_address};
use super::sanitize::{Opts, sanitize};
use super::{MErr, Mail, cut, enc, lock, now_ms};

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|_| unreachable!())
}

fn js_re(p: &str) -> regress::Regex {
    regress::Regex::new(p).unwrap_or_else(|_| unreachable!())
}

fn input(m: impl Into<String>) -> MErr {
    MErr::Input(m.into())
}

// ── recipients and MIME (send-mime.ts) ───────────────────────────────────

pub(crate) const MAX_RECIPIENTS: usize = 50;
pub(crate) const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
pub(crate) const MAX_ATTACHMENTS: usize = 20;

static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"^[^\s@<>,;:"'()\[\]\\]+@[A-Za-z0-9](?:[A-Za-z0-9.-]*[A-Za-z0-9])?\.[A-Za-z]{2,}$"#)
});

/// `parseRecipientList`.
pub(crate) fn parse_recipient_list(raw: Option<&str>, field: &str) -> Result<Vec<String>, MErr> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return Ok(vec![]);
    };
    if raw.contains(['\r', '\n']) {
        return Err(input(format!(
            "{field}: line breaks are not allowed in addresses"
        )));
    }
    static PIECE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?:"[^"]*"|[^,;])+"#));
    static NAMED: LazyLock<Regex> = LazyLock::new(|| re(r#"^"?[^"<]*"?\s*<([^<>]+)>$"#));
    let mut out: Vec<String> = vec![];
    for piece in PIECE.find_iter(raw) {
        let v = octipus_models::js::trim(piece.as_str());
        if v.is_empty() {
            continue;
        }
        let address = octipus_models::js::trim(
            NAMED
                .captures(v)
                .and_then(|c| c.get(1))
                .map_or(v, |g| g.as_str()),
        );
        if octipus_models::js::utf16_len(address) > 320 || !ADDRESS.is_match(address) {
            return Err(input(format!(
                "{field}: \"{}\" is not an email address",
                cut(address, 60)
            )));
        }
        if !out
            .iter()
            .any(|a| a.to_lowercase() == address.to_lowercase())
        {
            out.push(address.to_owned());
        }
    }
    Ok(out)
}

pub(crate) struct Recipients {
    pub(crate) to: Vec<String>,
    pub(crate) cc: Vec<String>,
    pub(crate) bcc: Vec<String>,
}

/// `parseRecipients`.
pub(crate) fn parse_recipients(
    to: &str,
    cc: Option<&str>,
    bcc: Option<&str>,
) -> Result<Recipients, MErr> {
    let r = Recipients {
        to: parse_recipient_list(Some(to), "To")?,
        cc: parse_recipient_list(cc, "Cc")?,
        bcc: parse_recipient_list(bcc, "Bcc")?,
    };
    if r.to.is_empty() {
        return Err(input("Add at least one recipient."));
    }
    if r.to.len() + r.cc.len() + r.bcc.len() > MAX_RECIPIENTS {
        return Err(input(format!(
            "At most {MAX_RECIPIENTS} recipients per message."
        )));
    }
    Ok(r)
}

fn flat(v: &str) -> String {
    static BREAKS: LazyLock<Regex> = LazyLock::new(|| re(r"[\r\n]+"));
    octipus_models::js::trim(&BREAKS.replace_all(v, " ")).to_owned()
}

fn printable(s: &str) -> bool {
    s.chars().all(|c| (' '..='~').contains(&c))
}

/// `headerText`: RFC 2047 words of at most 45 UTF-8 bytes when not plain ASCII.
pub(crate) fn header_text(value: &str) -> String {
    let flat = flat(value);
    if printable(&flat) {
        return flat;
    }
    let mut words: Vec<String> = vec![];
    let mut chunk = String::new();
    for ch in flat.chars() {
        if chunk.len() + ch.len_utf8() > 45 {
            words.push(std::mem::take(&mut chunk));
        }
        chunk.push(ch);
    }
    if !chunk.is_empty() {
        words.push(chunk);
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    words
        .iter()
        .map(|w| format!("=?UTF-8?B?{}?=", b64.encode(w)))
        .collect::<Vec<_>>()
        .join("\r\n ")
}

fn message_ids(value: Option<&str>) -> String {
    static ID: LazyLock<Regex> = LazyLock::new(|| re(r"<[^<>\s]+>"));
    ID.find_iter(value.unwrap_or_default())
        .map(|m| m.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `replySubject`.
pub(crate) fn reply_subject(subject: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^re\s*:"));
    let f = flat(subject);
    let s = if f.is_empty() {
        "(no subject)".to_owned()
    } else {
        f
    };
    if RE.is_match(&s) {
        s
    } else {
        format!("Re: {s}")
    }
}

/// A file that goes out with a mail.
#[derive(Clone)]
pub(crate) struct OutgoingFile {
    pub(crate) name: String,
    pub(crate) content_type: String,
    pub(crate) content: Vec<u8>,
}

/// `safeFileName`.
pub(crate) fn safe_file_name(raw: &str) -> String {
    let unified = raw.replace('\\', "/");
    let base = unified.rsplit('/').next().unwrap_or_default();
    let kept: String = base
        .chars()
        .filter(|c| (*c as u32) >= 0x20 && *c != '\u{7f}' && !"\"<>:|?*;".contains(*c))
        .collect();
    static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));
    let spaced = SPACES.replace_all(&kept, " ");
    let clean = octipus_models::js::trim(&spaced).trim_start_matches('.');
    if clean.is_empty() {
        return "attachment".into();
    }
    let len = octipus_models::js::utf16_len(clean);
    if len <= 120 {
        return clean.to_owned();
    }
    let ext = clean
        .rfind('.')
        .filter(|d| *d > 0 && octipus_models::js::utf16_len(&clean[*d..]) <= 12)
        .map_or("", |d| &clean[d..]);
    format!(
        "{}{ext}",
        cut(clean, 120 - octipus_models::js::utf16_len(ext))
    )
}

/// `safeContentType`.
pub(crate) fn safe_content_type(raw: Option<&str>) -> String {
    static TYPE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z0-9][\w.+-]*/[a-z0-9][\w.+-]*$"));
    let lower = raw.unwrap_or_default().to_lowercase();
    let t = octipus_models::js::trim(lower.split(';').next().unwrap_or_default());
    if TYPE.is_match(t) {
        t.to_owned()
    } else {
        "application/octet-stream".into()
    }
}

/// `checkAttachments`.
pub(crate) fn check_attachments(files: &[OutgoingFile]) -> Result<(), MErr> {
    if files.len() > MAX_ATTACHMENTS {
        return Err(input(format!(
            "At most {MAX_ATTACHMENTS} attachments per message."
        )));
    }
    if files.iter().map(|f| f.content.len()).sum::<usize>() > MAX_ATTACHMENT_BYTES {
        return Err(input("Attachments may add up to 25 MB per message."));
    }
    Ok(())
}

fn base64_lines(content: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(content);
    b64.as_bytes()
        .chunks(76)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn file_name_param(param: &str, name: &str) -> String {
    let fallback: String = name
        .chars()
        .map(|c| {
            if (' '..='~').contains(&c) && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if printable(name) {
        format!("{param}=\"{fallback}\"")
    } else {
        format!("{param}=\"{fallback}\"; {param}*=UTF-8''{}", enc(name))
    }
}

fn boundary() -> String {
    format!(
        "=_octipus_{}_{}",
        now_ms(),
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    )
}

fn body_part(text: &str, html: Option<&str>) -> Vec<String> {
    let plain = vec![
        "Content-Type: text/plain; charset=utf-8".to_owned(),
        "Content-Transfer-Encoding: base64".into(),
        String::new(),
        base64_lines(text.as_bytes()),
    ];
    let Some(html) = html else { return plain };
    let b = boundary();
    let mut out = vec![
        format!("Content-Type: multipart/alternative; boundary=\"{b}\""),
        String::new(),
        format!("--{b}"),
    ];
    out.extend(plain);
    out.extend([
        format!("--{b}"),
        "Content-Type: text/html; charset=utf-8".into(),
        "Content-Transfer-Encoding: base64".into(),
        String::new(),
        base64_lines(html.as_bytes()),
        format!("--{b}--"),
    ]);
    out
}

pub(crate) struct MimeInput<'a> {
    pub(crate) r: &'a Recipients,
    pub(crate) subject: &'a str,
    pub(crate) body: &'a str,
    pub(crate) html: Option<&'a str>,
    pub(crate) attachments: &'a [OutgoingFile],
    pub(crate) in_reply_to: Option<&'a str>,
    pub(crate) references: Option<&'a str>,
}

/// `buildSendMime`.
pub(crate) fn build_send_mime(i: &MimeInput<'_>) -> Result<String, MErr> {
    let mut lines = vec![format!("To: {}", i.r.to.join(", "))];
    if !i.r.cc.is_empty() {
        lines.push(format!("Cc: {}", i.r.cc.join(", ")));
    }
    if !i.r.bcc.is_empty() {
        lines.push(format!("Bcc: {}", i.r.bcc.join(", ")));
    }
    lines.push(format!("Subject: {}", header_text(i.subject)));
    let in_reply_to = message_ids(i.in_reply_to);
    if !in_reply_to.is_empty() {
        lines.push(format!("In-Reply-To: {in_reply_to}"));
        let refs: Vec<String> = [message_ids(i.references), in_reply_to]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        lines.push(format!("References: {}", refs.join(" ")));
    }
    lines.push("MIME-Version: 1.0".into());
    if i.html.is_none() && i.attachments.is_empty() {
        lines.extend([
            "Content-Type: text/plain; charset=utf-8".into(),
            "Content-Transfer-Encoding: 8bit".into(),
            String::new(),
            i.body.to_owned(),
        ]);
        return Ok(lines.join("\r\n"));
    }
    if i.attachments.is_empty() {
        lines.extend(body_part(i.body, i.html));
        return Ok(lines.join("\r\n"));
    }
    check_attachments(i.attachments)?;
    let b = boundary();
    lines.extend([
        format!("Content-Type: multipart/mixed; boundary=\"{b}\""),
        String::new(),
        format!("--{b}"),
    ]);
    lines.extend(body_part(i.body, i.html));
    for f in i.attachments {
        let name = safe_file_name(&f.name);
        lines.extend([
            format!("--{b}"),
            format!(
                "Content-Type: {}; {}",
                safe_content_type(Some(&f.content_type)),
                file_name_param("name", &name)
            ),
            format!(
                "Content-Disposition: attachment; {}",
                file_name_param("filename", &name)
            ),
            "Content-Transfer-Encoding: base64".into(),
            String::new(),
            base64_lines(&f.content),
        ]);
    }
    lines.extend([format!("--{b}--"), String::new()]);
    Ok(lines.join("\r\n"))
}

fn b64url(s: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s)
}

// ── compose formatting (compose-format.ts) ───────────────────────────────

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `text.replace(re, f)` for a global JS regex.
fn replace_js(
    re: &regress::Regex,
    text: &str,
    f: impl Fn(&regress::Match, &str) -> String,
) -> String {
    let mut out = String::new();
    let mut last = 0;
    for m in re.find_iter(text) {
        let r = m.range();
        out.push_str(&text[last..r.start]);
        out.push_str(&f(&m, text));
        last = r.end;
    }
    out.push_str(&text[last..]);
    out
}

fn g<'a>(m: &regress::Match, text: &'a str, i: usize) -> &'a str {
    m.group(i).map_or("", |r| &text[r])
}

static LINK: LazyLock<regress::Regex> =
    LazyLock::new(|| js_re(r"\[([^\]\n]{1,500})\]\((https?:\/\/[^\s)]{1,2000})\)"));
static BOLD: LazyLock<regress::Regex> = LazyLock::new(|| js_re(r"\*\*(?=\S)([^*\n]*?\S)\*\*"));
static ITALIC_STAR: LazyLock<regress::Regex> =
    LazyLock::new(|| js_re(r"(^|[^\w*])\*(?=\S)([^*\n]*?\S)\*(?![\w*])"));
static ITALIC_UNDERSCORE: LazyLock<regress::Regex> =
    LazyLock::new(|| js_re(r"(^|[^\w_])_(?=\S)([^_\n]*?\S)_(?![\w_])"));

fn inline(line: &str) -> String {
    let links = std::cell::RefCell::new(Vec::<String>::new());
    let marked = replace_js(&LINK, line, |m, t| {
        let mut l = links.borrow_mut();
        l.push(format!(
            "<a href=\"{}\">{}</a>",
            escape(g(m, t, 2)),
            escape(g(m, t, 1))
        ));
        format!("\u{0}{}\u{0}", l.len() - 1)
    });
    let s = escape(&marked);
    let s = replace_js(&BOLD, &s, |m, t| format!("<strong>{}</strong>", g(m, t, 1)));
    let s = replace_js(&ITALIC_STAR, &s, |m, t| {
        format!("{}<em>{}</em>", g(m, t, 1), g(m, t, 2))
    });
    let s = replace_js(&ITALIC_UNDERSCORE, &s, |m, t| {
        format!("{}<em>{}</em>", g(m, t, 1), g(m, t, 2))
    });
    static SLOT: LazyLock<Regex> = LazyLock::new(|| re("\u{0}([0-9]+)\u{0}"));
    let links = links.into_inner();
    SLOT.replace_all(&s, |c: &regex::Captures| {
        c[1].parse::<usize>()
            .ok()
            .and_then(|i| links.get(i).cloned())
            .unwrap_or_default()
    })
    .into_owned()
}

fn blocks(text: &str) -> Vec<(&'static str, Vec<String>)> {
    static BULLET: LazyLock<Regex> = LazyLock::new(|| re(r"^\s{0,3}[-*]\s+(.*)$"));
    static NUMBERED: LazyLock<Regex> = LazyLock::new(|| re(r"^\s{0,3}\d{1,3}[.)]\s+(.*)$"));
    static QUOTE: LazyLock<Regex> = LazyLock::new(|| re(r"^\s{0,3}>\s?(.*)$"));
    let mut out: Vec<(&'static str, Vec<String>)> = vec![];
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    for line in unified.split('\n') {
        if octipus_models::js::trim(line).is_empty() {
            out.push(("p", vec![]));
            continue;
        }
        let (kind, content) = if let Some(c) = BULLET.captures(line) {
            ("ul", c[1].to_owned())
        } else if let Some(c) = NUMBERED.captures(line) {
            ("ol", c[1].to_owned())
        } else if let Some(c) = QUOTE.captures(line) {
            ("quote", c[1].to_owned())
        } else {
            ("p", line.to_owned())
        };
        match out.last_mut() {
            Some((k, lines)) if *k == kind && (kind != "p" || !lines.is_empty()) => {
                lines.push(content);
            }
            _ => out.push((kind, vec![content])),
        }
    }
    out.retain(|(_, l)| !l.is_empty());
    out
}

fn fragment(html: &str) -> String {
    sanitize(html, Opts::default())
}

/// `formattedHtml`.
fn formatted_html(text: &str) -> String {
    let html: Vec<String> = blocks(text)
        .into_iter()
        .map(|(kind, lines)| match kind {
            "ul" | "ol" => format!(
                "<{kind}>{}</{kind}>",
                lines
                    .iter()
                    .map(|l| format!("<li>{}</li>", inline(l)))
                    .collect::<Vec<_>>()
                    .concat()
            ),
            "quote" => format!(
                "<blockquote>{}</blockquote>",
                lines
                    .iter()
                    .map(|l| inline(l))
                    .collect::<Vec<_>>()
                    .join("<br>")
            ),
            _ => format!(
                "<p>{}</p>",
                lines
                    .iter()
                    .map(|l| inline(l))
                    .collect::<Vec<_>>()
                    .join("<br>")
            ),
        })
        .collect();
    fragment(&format!("<div>{}</div>", html.join("\n")))
}

/// `formattedText`.
fn formatted_text(text: &str) -> String {
    let s = replace_js(&LINK, text, |m, t| {
        let (label, url) = (g(m, t, 1), g(m, t, 2));
        if label == url {
            url.to_owned()
        } else {
            format!("{label} ({url})")
        }
    });
    let s = replace_js(&BOLD, &s, |m, t| g(m, t, 1).to_owned());
    let s = replace_js(&ITALIC_STAR, &s, |m, t| {
        format!("{}{}", g(m, t, 1), g(m, t, 2))
    });
    replace_js(&ITALIC_UNDERSCORE, &s, |m, t| {
        format!("{}{}", g(m, t, 1), g(m, t, 2))
    })
}

/// `originalHtml`.
fn original_html(original: &str) -> String {
    let unified = original.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = unified.split('\n').collect();
    let plain = |part: &[&str]| {
        part.iter()
            .map(|l| escape(l))
            .collect::<Vec<_>>()
            .join("<br>")
    };
    let quoted = lines.iter().position(|l| l.starts_with('>'));
    let html = match quoted {
        Some(q)
            if lines[q..]
                .iter()
                .all(|l| l.starts_with('>') || octipus_models::js::trim(l).is_empty()) =>
        {
            let rest: Vec<&str> = lines[q..]
                .iter()
                .map(|l| {
                    l.strip_prefix("> ")
                        .or_else(|| l.strip_prefix('>'))
                        .unwrap_or(l)
                })
                .collect();
            format!(
                "<p>{}</p><blockquote>{}</blockquote>",
                plain(&lines[..q]),
                plain(&rest)
            )
        }
        _ => format!("<p>{}</p>", plain(&lines)),
    };
    fragment(&format!("<div>{html}</div>"))
}

/// `composeParts`: `(text, html)`.
pub(crate) fn compose_parts(
    body: &str,
    rich: bool,
    original_at: Option<i64>,
) -> (String, Option<String>) {
    if !rich {
        return (body.to_owned(), None);
    }
    let len = octipus_models::js::utf16_len(body);
    let at = original_at
        .and_then(|a| usize::try_from(a).ok())
        .filter(|a| *a <= len)
        .unwrap_or(len);
    let split = octipus_models::js::utf16_to_byte(body, at);
    let (own, original) = body.split_at(split);
    if original.is_empty() {
        return (formatted_text(own), Some(formatted_html(own)));
    }
    (
        format!("{}{original}", formatted_text(own)),
        Some(format!(
            "{}\n{}",
            formatted_html(own),
            original_html(original)
        )),
    )
}

// ── sending (service.ts sendReply, send-full.ts) ─────────────────────────

pub(crate) struct Send {
    pub(crate) to: String,
    pub(crate) cc: Option<String>,
    pub(crate) bcc: Option<String>,
    pub(crate) subject: String,
    pub(crate) body: String,
    pub(crate) html: Option<String>,
    pub(crate) attachments: Vec<OutgoingFile>,
    pub(crate) reply_to: Option<String>,
}

fn graph_list(list: &[String]) -> Value {
    Value::Array(
        list.iter()
            .map(|a| json!({ "emailAddress": { "address": a } }))
            .collect(),
    )
}

/// The Message-ID, References and thread of the Gmail message answered.
async fn gmail_original(
    m: &Mail,
    id: &str,
) -> Result<(Option<String>, Option<String>, Option<String>), MErr> {
    let o = m
        .gmail(
            "GET",
            &format!("/messages/{}?format=metadata&metadataHeaders=Message-ID&metadataHeaders=References", enc(id)),
            None,
        )
        .await?;
    let h = |n: &str| {
        o.pointer("/payload/headers")
            .and_then(Value::as_array)
            .and_then(|hs| {
                hs.iter()
                    .find(|x| x["name"].as_str().is_some_and(|k| k.to_lowercase() == n))
                    .and_then(|x| x["value"].as_str().map(str::to_owned))
            })
    };
    Ok((
        h("message-id"),
        h("references"),
        o.get("threadId")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
    ))
}

/// `sendReply`.
pub(crate) async fn send_reply(m: &Mail, provider: &str, s: Send) -> Result<Value, MErr> {
    let r = parse_recipients(&s.to, s.cc.as_deref(), s.bcc.as_deref())?;
    let mut graph_recipients = json!({ "toRecipients": graph_list(&r.to) });
    if !r.cc.is_empty() {
        graph_recipients["ccRecipients"] = graph_list(&r.cc);
    }
    if !r.bcc.is_empty() {
        graph_recipients["bccRecipients"] = graph_list(&r.bcc);
    }
    if s.html.is_some() || !s.attachments.is_empty() {
        check_attachments(&s.attachments)?;
        if provider == "google" {
            send_gmail_full(m, &r, &s).await?;
        } else {
            send_graph_full(m, &r, &s).await?;
        }
    } else if provider == "google" {
        let (raw, thread) = if let Some(id) = &s.reply_to {
            let (mid, refs, thread) = gmail_original(m, id).await?;
            let subject = reply_subject(&s.subject);
            let i = MimeInput {
                r: &r,
                subject: &subject,
                body: &s.body,
                html: None,
                attachments: &[],
                in_reply_to: mid.as_deref(),
                references: refs.as_deref(),
            };
            (build_send_mime(&i)?, thread)
        } else {
            let i = MimeInput {
                r: &r,
                subject: &s.subject,
                body: &s.body,
                html: None,
                attachments: &[],
                in_reply_to: None,
                references: None,
            };
            (build_send_mime(&i)?, None)
        };
        let mut body = json!({ "raw": b64url(&raw) });
        if let Some(t) = thread {
            body["threadId"] = t.into();
        }
        m.gmail("POST", "/messages/send", Some(&body)).await?;
    } else if let Some(id) = &s.reply_to {
        m.graph(
            "POST",
            &format!("/me/messages/{}/reply", enc(id)),
            Some(&json!({ "message": graph_recipients, "comment": s.body })),
        )
        .await?;
    } else {
        let mut message = json!({ "subject": flat(&s.subject), "body": { "contentType": "Text", "content": s.body } });
        if let (Some(o), Value::Object(r)) = (message.as_object_mut(), graph_recipients) {
            o.extend(r);
        }
        m.graph("POST", "/me/sendMail", Some(&json!({ "message": message })))
            .await?;
    }
    super::mailbox::invalidate(m);
    tracing::info!(
        user = m.user,
        provider,
        recipients = r.to.len() + r.cc.len() + r.bcc.len(),
        threaded = s.reply_to.is_some(),
        attachments = s.attachments.len(),
        html = s.html.is_some(),
        "email: mail sent"
    );
    Ok(json!({ "sent": true }))
}

const GMAIL_JSON_MAX_BYTES: usize = 4 * 1024 * 1024;
const GRAPH_SIMPLE_MAX_BYTES: usize = 3 * 1024 * 1024;
const GRAPH_CHUNK_BYTES: usize = 12 * 320 * 1024;

fn text_as_html(text: &str) -> String {
    let unified = text.replace("\r\n", "\n");
    format!(
        "<div>{}</div>",
        unified
            .split('\n')
            .map(escape)
            .collect::<Vec<_>>()
            .join("<br>")
    )
}

fn refused(status: reqwest::StatusCode, what: &str) -> MErr {
    let status = status.as_u16();
    tracing::warn!(status, "email: {what} failed");
    MErr::other(format!("Mail provider returned an error (HTTP {status})."))
}

async fn send_gmail_full(m: &Mail, r: &Recipients, s: &Send) -> Result<(), MErr> {
    let (mut mid, mut refs, mut thread) = (None, None, None);
    if let Some(id) = &s.reply_to {
        (mid, refs, thread) = gmail_original(m, id).await?;
    }
    let subject = if s.reply_to.is_some() {
        reply_subject(&s.subject)
    } else {
        s.subject.clone()
    };
    let mime = build_send_mime(&MimeInput {
        r,
        subject: &subject,
        body: &s.body,
        html: s.html.as_deref(),
        attachments: &s.attachments,
        in_reply_to: mid.as_deref(),
        references: refs.as_deref(),
    })?;
    if mime.len() <= GMAIL_JSON_MAX_BYTES {
        let mut body = json!({ "raw": b64url(&mime) });
        if let Some(t) = thread {
            body["threadId"] = t.into();
        }
        m.gmail("POST", "/messages/send", Some(&body)).await?;
        return Ok(());
    }
    let b = format!("octipus_upload_{}", now_ms());
    let meta = thread.map_or_else(|| json!({}), |t| json!({ "threadId": t }));
    let body = format!(
        "--{b}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{b}\r\nContent-Type: message/rfc822\r\n\r\n{mime}\r\n--{b}--"
    );
    let answer = m
        .http
        .post(format!(
            "{}/upload/gmail/v1/users/me/messages/send?uploadType=multipart",
            super::roots().0
        ))
        .bearer_auth(m.token("google").await?)
        .header("Content-Type", format!("multipart/related; boundary={b}"))
        .body(body)
        .timeout(Duration::from_mins(2))
        .send()
        .await
        .map_err(|e| MErr::other(e.to_string()))?;
    if !answer.status().is_success() {
        return Err(refused(answer.status(), "Gmail upload send"));
    }
    Ok(())
}

/// `isGraphUploadUrl`.
fn is_graph_upload_url(raw: Option<&Value>) -> Option<String> {
    static HOST: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"(?i)(^|\.)(office\.com|office365\.com|outlook\.com|microsoft\.com|microsoftonline\.com|graph\.microsoft\.com)$",
        )
    });
    let s = raw?.as_str()?;
    let u = url::Url::parse(s).ok()?;
    (u.scheme() == "https" && u.host_str().is_some_and(|h| HOST.is_match(h))).then(|| s.to_owned())
}

async fn attach_graph(m: &Mail, draft: &str, f: &OutgoingFile) -> Result<(), MErr> {
    let base = format!("/me/messages/{}/attachments", enc(draft));
    if f.content.len() <= GRAPH_SIMPLE_MAX_BYTES {
        m.graph(
            "POST",
            &base,
            Some(&json!({
                "@odata.type": "#microsoft.graph.fileAttachment", "name": f.name, "contentType": f.content_type,
                "contentBytes": base64::engine::general_purpose::STANDARD.encode(&f.content),
            })),
        )
        .await?;
        return Ok(());
    }
    let session = m
        .graph(
            "POST",
            &format!("{base}/createUploadSession"),
            Some(&json!({ "AttachmentItem": { "attachmentType": "file", "name": f.name, "size": f.content.len(), "contentType": f.content_type } })),
        )
        .await?;
    let Some(url) = is_graph_upload_url(session.get("uploadUrl")) else {
        return Err(MErr::other(
            "Microsoft 365 did not offer a place to upload the attachment.",
        ));
    };
    let total = f.content.len();
    for start in (0..total).step_by(GRAPH_CHUNK_BYTES) {
        let end = (start + GRAPH_CHUNK_BYTES).min(total) - 1;
        let res = m
            .http
            .put(&url)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Range", format!("bytes {start}-{end}/{total}"))
            .body(f.content[start..=end].to_vec())
            .timeout(Duration::from_mins(2))
            .send()
            .await
            .map_err(|e| MErr::other(e.without_url().to_string()))?;
        if !res.status().is_success() {
            return Err(refused(res.status(), "Microsoft 365 attachment upload"));
        }
    }
    Ok(())
}

async fn send_graph_full(m: &Mail, r: &Recipients, s: &Send) -> Result<(), MErr> {
    let ours = s.html.clone().unwrap_or_else(|| text_as_html(&s.body));
    let recipients = json!({ "toRecipients": graph_list(&r.to), "ccRecipients": graph_list(&r.cc), "bccRecipients": graph_list(&r.bcc) });
    let mut draft_id: Option<String> = None;
    let result: Result<(), MErr> = async {
        if let Some(reply) = &s.reply_to {
            let draft = m.graph("POST", &format!("/me/messages/{}/createReply", enc(reply)), Some(&json!({}))).await?;
            let Some(id) = draft.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()) else {
                return Err(MErr::other("Microsoft 365 did not create the reply."));
            };
            draft_id = Some(id.to_owned());
            let content = draft.pointer("/body/content").and_then(Value::as_str).unwrap_or_default();
            let quoted = if content.is_empty() {
                String::new()
            } else if draft.pointer("/body/contentType").and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case("html")) {
                content.to_owned()
            } else {
                text_as_html(content)
            };
            let mut patch = recipients.clone();
            patch["body"] = json!({
                "contentType": "HTML",
                "content": format!("{ours}{}", if quoted.is_empty() { String::new() } else { format!("<br>{quoted}") }),
            });
            m.graph("PATCH", &format!("/me/messages/{}", enc(id)), Some(&patch)).await?;
        } else {
            let mut body = recipients.clone();
            body["subject"] = flat(&s.subject).into();
            body["body"] = json!({ "contentType": "HTML", "content": ours });
            let draft = m.graph("POST", "/me/messages", Some(&body)).await?;
            let Some(id) = draft.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()) else {
                return Err(MErr::other("Microsoft 365 did not create the message."));
            };
            draft_id = Some(id.to_owned());
        }
        let id = draft_id.clone().unwrap_or_default();
        for f in &s.attachments {
            attach_graph(m, &id, f).await?;
        }
        m.graph("POST", &format!("/me/messages/{}/send", enc(&id)), Some(&json!({}))).await?;
        Ok(())
    }
    .await;
    if result.is_err()
        && let Some(id) = draft_id
    {
        let _ = m
            .graph("DELETE", &format!("/me/messages/{}", enc(&id)), None)
            .await;
    }
    result
}

// ── reply drafts in the mailbox (drafts.ts) ──────────────────────────────

/// `saveReplyDraft`.
pub(crate) async fn save_reply_draft(
    m: &Mail,
    provider: &str,
    id: &str,
    body: &str,
) -> Result<Value, MErr> {
    let text = cut(octipus_models::js::trim(body), 20_000).to_owned();
    if text.is_empty() {
        return Err(MErr::other("A reply draft needs a body"));
    }
    if provider == "google" {
        let original = m
            .gmail(
                "GET",
                &format!(
                    "/messages/{}?format=metadata&metadataHeaders=From&metadataHeaders=Reply-To&metadataHeaders=Subject&metadataHeaders=Message-ID&metadataHeaders=References",
                    enc(id)
                ),
                None,
            )
            .await?;
        let to = parse_address(
            gmail_header(&original, "reply-to").or_else(|| gmail_header(&original, "from")),
        )["email"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if to.is_empty() {
            return Err(MErr::other(
                "The original message has no sender to reply to",
            ));
        }
        let subject = gmail_header(&original, "subject")
            .unwrap_or_default()
            .to_owned();
        let mut lines = vec![
            format!("To: {}", flat(&to)),
            format!("Subject: {}", reply_subject(&subject)),
        ];
        if let Some(mid) = gmail_header(&original, "message-id").filter(|v| !v.is_empty()) {
            lines.push(format!("In-Reply-To: {}", flat(mid)));
            let refs: Vec<&str> = [
                gmail_header(&original, "references").filter(|v| !v.is_empty()),
                Some(mid),
            ]
            .into_iter()
            .flatten()
            .collect();
            lines.push(format!("References: {}", flat(&refs.join(" "))));
        }
        lines.extend([
            "Content-Type: text/plain; charset=utf-8".into(),
            String::new(),
            text,
        ]);
        let mut message = json!({ "raw": b64url(&lines.join("\r\n")) });
        if let Some(t) = original.get("threadId").filter(|t| !t.is_null()) {
            message["threadId"] = t.clone();
        }
        let draft = m
            .gmail("POST", "/drafts", Some(&json!({ "message": message })))
            .await?;
        tracing::info!(user = m.user, provider, "email: reply draft saved");
        return Ok(json!({
            "draftId": draft.get("id").and_then(Value::as_str).unwrap_or_default(),
            "provider": provider, "to": to, "subject": reply_subject(&subject),
        }));
    }
    let draft = m
        .graph(
            "POST",
            &format!("/me/messages/{}/createReply", enc(id)),
            Some(&json!({ "comment": text })),
        )
        .await?;
    tracing::info!(user = m.user, provider, "email: reply draft saved");
    Ok(json!({
        "draftId": draft.get("id").and_then(Value::as_str).unwrap_or_default(),
        "provider": provider,
        "to": draft.pointer("/toRecipients/0/emailAddress/address").and_then(Value::as_str).unwrap_or_default(),
        "subject": draft.get("subject").and_then(Value::as_str).unwrap_or_default(),
    }))
}

/// The plugin host's `saveInboxDraft`: a new plain-text draft in the
/// connected provider's mailbox (`buildGmailRaw` / Graph `POST
/// /me/messages`). Never sends.
pub(crate) async fn save_new_draft(
    m: &Mail,
    provider: &str,
    to: &[String],
    subject: &str,
    body: &str,
) -> Result<Value, MErr> {
    let draft = if provider == "google" {
        let raw = [
            format!("To: {}", flat(&to.join(", "))),
            format!("Subject: {}", flat(subject)),
            "Content-Type: text/plain; charset=utf-8".into(),
            String::new(),
            body.to_owned(),
        ]
        .join("\r\n");
        m.gmail(
            "POST",
            "/drafts",
            Some(&json!({ "message": { "raw": b64url(&raw) } })),
        )
        .await?
    } else {
        let recipients: Vec<String> = to.to_vec();
        m.graph(
            "POST",
            "/me/messages",
            Some(&json!({
                "subject": subject,
                "body": { "contentType": "Text", "content": body },
                "toRecipients": graph_list(&recipients),
            })),
        )
        .await?
    };
    // No address, subject or body logged.
    tracing::info!(user = m.user, provider, "plugin-host: inbox draft saved");
    Ok(json!({ "draftId": draft.get("id").and_then(Value::as_str).unwrap_or_default() }))
}

// ── held uploads (outgoing.ts) ───────────────────────────────────────────

const UPLOAD_TTL_MS: i64 = 60 * 60_000;
const USER_MAX_BYTES: usize = 2 * MAX_ATTACHMENT_BYTES;
const USER_MAX_FILES: usize = 40;
/// One file plus the multipart framing around it.
pub(crate) const UPLOAD_BODY_MAX: usize = MAX_ATTACHMENT_BYTES + 64 * 1024;

type Held = HashMap<String, (OutgoingFile, i64)>;
static HELD: LazyLock<Mutex<HashMap<String, Held>>> = LazyLock::new(Mutex::default);

/// Drop every user's expired files (`sweepUploads`, run on each use).
fn sweep(all: &mut HashMap<String, Held>, now: i64) {
    for files in all.values_mut() {
        files.retain(|_, (_, at)| now - *at <= UPLOAD_TTL_MS);
    }
    all.retain(|_, f| !f.is_empty());
}

/// `holdUpload`.
pub(crate) fn hold_upload(
    user: &str,
    name: &str,
    content_type: &str,
    content: Vec<u8>,
) -> Result<Value, MErr> {
    if content.is_empty() {
        return Err(input("The file is empty."));
    }
    if content.len() > MAX_ATTACHMENT_BYTES {
        return Err(input("A file may be at most 25 MB."));
    }
    let now = now_ms();
    let mut all = lock(&HELD);
    sweep(&mut all, now);
    let files = all.entry(user.to_owned()).or_default();
    if files.len() >= USER_MAX_FILES {
        return Err(input(
            "Too many files are waiting to be sent. Send or remove some first.",
        ));
    }
    if files.values().map(|(f, _)| f.content.len()).sum::<usize>() + content.len() > USER_MAX_BYTES
    {
        return Err(input(
            "Too much is waiting to be sent. Send or remove some files first.",
        ));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let file = OutgoingFile {
        name: safe_file_name(name),
        content_type: safe_content_type(Some(content_type)),
        content,
    };
    let view = json!({ "id": id, "name": file.name, "size": file.content.len(), "contentType": file.content_type });
    files.insert(id, (file, now));
    Ok(view)
}

/// `dropUploads`.
pub(crate) fn drop_uploads(user: &str, ids: &[String]) {
    let mut all = lock(&HELD);
    if let Some(files) = all.get_mut(user) {
        for id in ids {
            files.remove(id);
        }
        if files.is_empty() {
            all.remove(user);
        }
    }
}

fn held_uploads(user: &str, ids: &[String]) -> Result<Vec<OutgoingFile>, MErr> {
    let mut all = lock(&HELD);
    sweep(&mut all, now_ms());
    let files = all.get(user);
    ids.iter()
        .map(|id| {
            files.and_then(|f| f.get(id)).map(|(f, _)| f.clone()).ok_or_else(|| {
                input("An attachment is no longer waiting on the server. Remove it and add it again.")
            })
        })
        .collect()
}

/// An attachment a send names: a held upload, or a file of a forwarded message.
pub(crate) enum Ref {
    Upload(String),
    Forward(String, String),
}

/// `resolveAttachments`: `(files, uploads)`.
pub(crate) async fn resolve_attachments(
    m: &Mail,
    provider: &str,
    refs: &[Ref],
) -> Result<(Vec<OutgoingFile>, Vec<String>), MErr> {
    let uploads: Vec<String> = refs
        .iter()
        .filter_map(|r| match r {
            Ref::Upload(id) => Some(id.clone()),
            Ref::Forward(..) => None,
        })
        .collect();
    let from_memory = held_uploads(&m.user, &uploads)?;
    let too_much = || input("Attachments may add up to 25 MB.");
    let held_bytes: usize = from_memory.iter().map(|f| f.content.len()).sum();
    let mut total = held_bytes;
    let mut listed: HashMap<String, HashMap<String, f64>> = HashMap::new();
    for r in refs {
        let Ref::Forward(mid, aid) = r else { continue };
        if !listed.contains_key(mid) {
            let msg = super::mailbox::read_message(m, provider, mid).await?;
            let sizes = msg
                .get("attachments")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|x| {
                            (
                                x["id"].as_str().unwrap_or_default().to_owned(),
                                x["size"].as_f64().unwrap_or(0.0),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            listed.insert(mid.clone(), sizes);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let size = listed
            .get(mid)
            .and_then(|s| s.get(aid))
            .copied()
            .unwrap_or(0.0) as usize;
        total += size;
        if total > MAX_ATTACHMENT_BYTES {
            return Err(too_much());
        }
    }
    if total > MAX_ATTACHMENT_BYTES {
        return Err(too_much());
    }
    let mut fetched = held_bytes;
    let mut files = vec![];
    let mut next = from_memory.into_iter();
    for r in refs {
        match r {
            Ref::Upload(_) => files.extend(next.next()),
            Ref::Forward(mid, aid) => {
                let f = super::mailbox::get_attachment(m, provider, mid, aid).await?;
                fetched += f.content.len();
                if fetched > MAX_ATTACHMENT_BYTES {
                    return Err(too_much());
                }
                files.push(OutgoingFile {
                    name: safe_file_name(&f.name),
                    content_type: safe_content_type(Some(&f.content_type)),
                    content: f.content,
                });
            }
        }
    }
    Ok((files, uploads))
}

/// One `multipart/form-data` part: `(name, filename, type, bytes)`.
type Part = (String, Option<String>, String, Vec<u8>);

/// The parts of a `multipart/form-data` body (`None`: not one).
// ponytail: copy of documents.rs `multipart` (private there); share one parser when it goes public.
pub(crate) fn multipart(headers: &HeaderMap, body: &[u8]) -> Option<Vec<Part>> {
    let ct = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    if !ct.to_ascii_lowercase().starts_with("multipart/form-data") {
        return None;
    }
    let boundary = ct
        .split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))?
        .trim_matches('"');
    let delim = format!("--{boundary}").into_bytes();
    let find = |hay: &[u8], needle: &[u8], from: usize| {
        hay.get(from..)?
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|i| i + from)
    };
    let mut parts = vec![];
    let mut at = find(body, &delim, 0)? + delim.len();
    loop {
        if body.get(at..at + 2) == Some(b"--") {
            return Some(parts);
        }
        let head_start = at + 2;
        let head_end = find(body, b"\r\n\r\n", head_start)?;
        let head = String::from_utf8_lossy(&body[head_start..head_end]).into_owned();
        let next = find(body, &[b"\r\n".as_slice(), &delim].concat(), head_end + 4)?;
        let attr = |key: &str| {
            head.split(['\r', '\n', ';']).find_map(|h| {
                h.trim()
                    .strip_prefix(&format!("{key}=\""))
                    .map(|v| v.trim_end_matches('"').to_owned())
            })
        };
        let ctype = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-type")
                    .then(|| v.trim().to_owned())
            })
            .unwrap_or_default();
        if let Some(name) = attr("name") {
            parts.push((
                name,
                attr("filename"),
                ctype,
                body[head_end + 4..next].to_vec(),
            ));
        }
        at = next + 2 + delim.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipients_mime_and_format() {
        let r = parse_recipients("a@x.de, Jane <j@y.de>; A@x.de", None, None)
            .ok()
            .map(|r| r.to);
        assert_eq!(r, Some(vec!["a@x.de".to_owned(), "j@y.de".to_owned()]));
        assert!(parse_recipients("nope", None, None).is_err());
        assert_eq!(header_text("Hi"), "Hi");
        assert!(header_text("Grüße").starts_with("=?UTF-8?B?"));
        assert_eq!(reply_subject("re: x"), "re: x");
        assert_eq!(reply_subject(""), "Re: (no subject)");
        assert_eq!(safe_file_name("../a/b\"c.txt"), "bc.txt");
        assert_eq!(safe_content_type(Some("Text/Plain; x")), "text/plain");
        let (text, html) = compose_parts("**b** [l](https://x.io)\n- i", true, None);
        assert_eq!(text, "b l (https://x.io)\n- i");
        let html = html.unwrap_or_default();
        assert!(
            html.contains("<strong>b</strong>") && html.contains("<li>i</li>"),
            "{html}"
        );
        let held = hold_upload("u", "a.txt", "text/plain", b"hi".to_vec()).unwrap_or_default();
        let id = held["id"].as_str().unwrap_or_default().to_owned();
        assert_eq!(
            held_uploads("u", std::slice::from_ref(&id))
                .map(|f| f.len())
                .ok(),
            Some(1)
        );
        drop_uploads("u", std::slice::from_ref(&id));
        assert!(held_uploads("u", &[id]).is_err());
    }
}
