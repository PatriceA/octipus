//! The Google / Microsoft 365 mailbox as the Email page reads it
//! (src/core/email/mailbox.ts, gmail-batch.ts and the read/archive half of
//! service.ts): folders, search, conversations, attachments and actions on
//! several messages. A message is never deleted: `trash` moves it.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use regex::Regex;
use serde_json::{Value, json};

use super::normalize::{
    decode_b64url, find_gmail_part, gmail_to_message, m365_to_message, normalize_gmail,
    normalize_m365,
};
use super::{MErr, Mail, Obj, cut, enc, index, lock, roots};
use octipus_models::js;

pub(crate) const FOLDERS: [&str; 6] = ["inbox", "starred", "sent", "drafts", "archive", "trash"];
pub(crate) const BATCH_ACTIONS: [&str; 8] = [
    "archive",
    "unarchive",
    "trash",
    "untrash",
    "read",
    "unread",
    "star",
    "unstar",
];
pub(crate) const BATCH_MAX: usize = 100;
const THREAD_MAX: usize = 50;
pub(crate) const ATTACHMENT_MAX_BYTES: usize = 25 * 1024 * 1024;
const ATTACHMENT_MAX_F64: f64 = 26_214_400.0;
const TOO_LARGE: &str =
    "This attachment is too large to download here. Open the message in your mail client.";
const GRAPH_LIST_SELECT: &str = "id,conversationId,subject,from,toRecipients,receivedDateTime,isRead,bodyPreview,hasAttachments,flag";
const GMAIL_METADATA: &str = "format=metadata&metadataHeaders=From&metadataHeaders=To&metadataHeaders=Subject&metadataHeaders=Date";

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|_| unreachable!())
}

static GMAIL_PAGE_TOKEN: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_-]{1,512}$"));
static GRAPH_SKIP_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[A-Za-z0-9_\-.~!*'()%=+/]{1,2000}$"));
pub(crate) static GMAIL_ID: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_-]{1,64}$"));

/// One folder page request (`ListOptions`).
#[derive(Clone, Debug, Default)]
pub(crate) struct ListOptions {
    pub(crate) folder: String,
    pub(crate) q: Option<String>,
    pub(crate) unread: bool,
    pub(crate) limit: usize,
    pub(crate) page_token: Option<String>,
    /// Epoch ms: only mail received before it.
    pub(crate) before: Option<i64>,
}

/// `cleanQuery`.
pub(crate) fn clean_query(q: Option<&str>) -> String {
    let joined = q
        .unwrap_or_default()
        .split(octipus_models::js::js_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    cut(&joined, 300).to_owned()
}

fn invalid_token() -> MErr {
    MErr::mailbox("Invalid page token.")
}

/// `gmailListPath`.
fn gmail_list_path(o: &ListOptions) -> Result<String, MErr> {
    let (labels, fq, spam_trash): (&[&str], Option<&str>, bool) = match o.folder.as_str() {
        "starred" => (&["STARRED"], None, false),
        "sent" => (&["SENT"], None, false),
        "drafts" => (&["DRAFT"], None, false),
        "archive" => (&[], Some("-in:inbox -in:sent -in:drafts -in:chats"), false),
        "trash" => (&["TRASH"], None, true),
        _ => (&["INBOX"], None, false),
    };
    let mut params = vec![format!("maxResults={}", o.limit)];
    for l in labels
        .iter()
        .chain(if o.unread { &["UNREAD"][..] } else { &[] })
    {
        params.push(format!("labelIds={l}"));
    }
    let before = o.before.map(|b| format!("before:{}", b.div_euclid(1000)));
    let q: Vec<String> = [
        fq.map(str::to_owned),
        Some(clean_query(o.q.as_deref())),
        before,
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect();
    if !q.is_empty() {
        params.push(format!("q={}", enc(&q.join(" "))));
    }
    if spam_trash {
        params.push("includeSpamTrash=true".into());
    }
    if let Some(t) = o.page_token.as_deref().filter(|t| !t.is_empty()) {
        if !GMAIL_PAGE_TOKEN.is_match(t) {
            return Err(invalid_token());
        }
        params.push(format!("pageToken={t}"));
    }
    Ok(format!("/messages?{}", params.join("&")))
}

enum GraphPage {
    Skip(usize),
    Token(String),
}

/// `parseGraphPageToken`.
fn parse_graph_page_token(token: Option<&str>) -> Result<GraphPage, MErr> {
    let Some(t) = token.filter(|t| !t.is_empty()) else {
        return Ok(GraphPage::Skip(0));
    };
    if let Some(n) = t.strip_prefix('s')
        && (1..=7).contains(&n.len())
        && n.bytes().all(|b| b.is_ascii_digit())
    {
        return Ok(GraphPage::Skip(n.parse().unwrap_or(0)));
    }
    if let Some(k) = t.strip_prefix('k')
        && GRAPH_SKIP_TOKEN.is_match(k)
    {
        return Ok(GraphPage::Token(k.to_owned()));
    }
    Err(invalid_token())
}

/// `graphNextPageToken`.
fn graph_next_page_token(next: Option<&Value>) -> Option<String> {
    let url = url::Url::parse(next?.as_str()?).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("graph.microsoft.com") {
        return None;
    }
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let token = get("$skiptoken").or_else(|| get("$skipToken"))?;
    GRAPH_SKIP_TOKEN
        .is_match(&token)
        .then(|| format!("k{token}"))
}

fn graph_folder(folder: &str) -> &'static str {
    match folder {
        "starred" => "/me/messages",
        "sent" => "/me/mailFolders/sentitems/messages",
        "drafts" => "/me/mailFolders/drafts/messages",
        "archive" => "/me/mailFolders/archive/messages",
        "trash" => "/me/mailFolders/deleteditems/messages",
        _ => "/me/mailFolders/inbox/messages",
    }
}

/// `graphListPath`.
fn graph_list_path(o: &ListOptions) -> Result<String, MErr> {
    let page = parse_graph_page_token(o.page_token.as_deref())?;
    let mut params = vec![
        format!("$select={GRAPH_LIST_SELECT}"),
        format!("$top={}", o.limit),
    ];
    let q = js::trim(&clean_query(o.q.as_deref()).replace(['"', '\\'], " ")).to_owned();
    let before_iso = o.before.map(super::iso);
    if q.is_empty() {
        if matches!(page, GraphPage::Token(_)) {
            return Err(invalid_token());
        }
        let mut filters = vec![];
        if let Some(b) = &before_iso {
            filters.push(format!("receivedDateTime lt {b}"));
        }
        if o.unread {
            filters.push("isRead eq false".into());
        }
        if o.folder == "starred" {
            filters.push("flag/flagStatus eq 'flagged'".into());
        }
        if !filters.is_empty() {
            filters.insert(0, "receivedDateTime ge 1900-01-01T00:00:00Z".into());
            params.push(format!("$filter={}", enc(&filters.join(" and "))));
        }
        params.push(format!("$orderby={}", enc("receivedDateTime desc")));
        if let GraphPage::Skip(n) = page
            && n > 0
        {
            params.push(format!("$skip={n}"));
        }
    } else {
        let mut kql = vec![q];
        if o.unread {
            kql.push("isread:false".into());
        }
        if o.folder == "starred" {
            kql.push("isflagged:true".into());
        }
        if let Some(b) = &before_iso {
            kql.push(format!("received<={}", &b[..10]));
        }
        params.push(format!(
            "$search={}",
            enc(&format!("\"{}\"", kql.join(" ")))
        ));
        match page {
            GraphPage::Token(t) => params.push(format!("$skiptoken={}", enc(&t))),
            GraphPage::Skip(n) if n > 0 => return Err(invalid_token()),
            GraphPage::Skip(_) => {}
        }
    }
    Ok(format!("{}?{}", graph_folder(&o.folder), params.join("&")))
}

// ── Gmail batch (gmail-batch.ts) ─────────────────────────────────────────

/// `buildGmailBatch`.
pub(crate) fn build_gmail_batch(paths: &[String], boundary: &str) -> Result<String, MErr> {
    static SAFE_PATH: LazyLock<Regex> =
        LazyLock::new(|| re(r"^/gmail/v1/users/me/[A-Za-z0-9/_\-.?=&%]+$"));
    if paths.is_empty() || paths.len() > 100 {
        return Err(MErr::other("a Gmail batch takes 1 to 100 requests"));
    }
    let mut out = String::new();
    for (i, p) in paths.iter().enumerate() {
        if !SAFE_PATH.is_match(p) {
            return Err(MErr::other("invalid batch request path"));
        }
        let _ = write!(
            out,
            "--{boundary}\r\nContent-Type: application/http\r\nContent-ID: <item-{i}>\r\n\r\nGET {p} HTTP/1.1\r\n\r\n"
        );
    }
    Ok(format!("{out}--{boundary}--\r\n"))
}

/// `parseGmailBatch`: `(index, status, body)` per readable part.
pub(crate) fn parse_gmail_batch(content_type: &str, text: &str) -> HashMap<usize, (u16, Value)> {
    static BOUNDARY: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?i)boundary=(?:"([^"]+)"|([^;\s]+))"#));
    static ID: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?im)^content-id:\s*<?response-item-(\d+)>?\s*$"));
    static STATUS: LazyLock<Regex> = LazyLock::new(|| re(r"^HTTP/[\d.]+\s+(\d{3})"));
    static BLANK: LazyLock<Regex> = LazyLock::new(|| re(r"\r?\n\r?\n"));
    let mut out = HashMap::new();
    let Some(c) = BOUNDARY.captures(content_type) else {
        return out;
    };
    let boundary = c.get(1).or_else(|| c.get(2)).map_or("", |m| m.as_str());
    for raw in text.split(&format!("--{boundary}")) {
        let part = raw
            .strip_prefix("\r\n")
            .or_else(|| raw.strip_prefix('\n'))
            .unwrap_or(raw);
        if js::trim(part).is_empty() || part.starts_with("--") {
            continue;
        }
        let Some(split) = BLANK.find(part) else {
            continue;
        };
        let Some(id) = ID.captures(&part[..split.start()]) else {
            continue;
        };
        let inner = part[split.start()..].trim_start_matches(['\r', '\n']);
        let Some(status) = STATUS.captures(inner) else {
            continue;
        };
        let body_text = BLANK
            .find(inner)
            .map_or("", |m| js::trim(&inner[m.start()..]));
        let body = if body_text.is_empty() {
            Value::Null
        } else {
            match serde_json::from_str(body_text) {
                Ok(v) => v,
                Err(_) => continue,
            }
        };
        if let (Ok(i), Ok(s)) = (id[1].parse(), status[1].parse()) {
            out.insert(i, (s, body));
        }
    }
    out
}

/// A boundary of `batch_` and 24 hex characters.
fn batch_boundary() -> String {
    format!("batch_{}", &uuid::Uuid::new_v4().simple().to_string()[..24])
}

/// `gmailBatch`: one multipart request to Gmail's batch endpoint.
pub(crate) async fn gmail_batch(
    m: &Mail,
    paths: &[String],
) -> Result<HashMap<usize, (u16, Value)>, MErr> {
    let boundary = batch_boundary();
    let body = build_gmail_batch(paths, &boundary)?;
    let token = m.token("google").await?;
    let res = m
        .http
        .post(format!("{}/batch/gmail/v1", roots().0))
        .bearer_auth(token)
        .header(
            "Content-Type",
            format!("multipart/mixed; boundary={boundary}"),
        )
        .body(body)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| MErr::other(e.to_string()))?;
    if !res.status().is_success() {
        return Err(MErr::other(format!(
            "Mail provider returned an error (HTTP {}).",
            res.status().as_u16()
        )));
    }
    let ct = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let text = res.text().await.map_err(|e| MErr::other(e.to_string()))?;
    Ok(parse_gmail_batch(&ct, &text))
}

/// `gmailRows`: list rows for Gmail ids, in order; unreadable ones left out.
async fn gmail_rows(m: &Mail, ids: &[String]) -> Vec<Value> {
    if ids.is_empty() {
        return vec![];
    }
    let mut got: HashMap<String, Value> = HashMap::new();
    if ids.iter().all(|id| GMAIL_ID.is_match(id)) {
        let paths: Vec<String> = ids
            .iter()
            .map(|id| format!("/gmail/v1/users/me/messages/{id}?{GMAIL_METADATA}"))
            .collect();
        match gmail_batch(m, &paths).await {
            Ok(results) => {
                for (i, (status, body)) in results {
                    if status == 200
                        && body.get("id").and_then(Value::as_str) == ids.get(i).map(String::as_str)
                    {
                        got.insert(ids[i].clone(), body);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    user = m.user,
                    error = cut(e.msg(), 120),
                    "email: Gmail batch failed; fetching messages one by one"
                );
            }
        }
    }
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !got.contains_key(*id))
        .cloned()
        .collect();
    let fetched = super::map_limit(missing, 5, |id| async move {
        let r = m
            .gmail(
                "GET",
                &format!("/messages/{}?{GMAIL_METADATA}", enc(&id)),
                None,
            )
            .await
            .ok();
        (id, r)
    })
    .await;
    for (id, r) in fetched {
        if let Some(v) = r {
            got.insert(id, v);
        }
    }
    ids.iter()
        .filter_map(|id| got.get(id).map(normalize_gmail))
        .collect()
}

async fn unread_in_inbox(m: &Mail, provider: &str) -> Option<f64> {
    let n = if provider == "google" {
        m.gmail("GET", "/labels/INBOX", None)
            .await
            .ok()?
            .get("messagesUnread")
            .cloned()
    } else {
        m.graph("GET", "/me/mailFolders/inbox?$select=unreadItemCount", None)
            .await
            .ok()?
            .get("unreadItemCount")
            .cloned()
    };
    n?.as_f64().filter(|n| n.is_finite())
}

// ── the 30-second memory of list pages ───────────────────────────────────

const CACHE_TTL: Duration = Duration::from_secs(30);
const CACHE_MAX: usize = 400;
static CACHE: LazyLock<Mutex<HashMap<String, (Instant, Value)>>> = LazyLock::new(Mutex::default);

fn cache_key(m: &Mail, provider: &str, o: &ListOptions) -> String {
    [
        m.user.clone(),
        m.key(provider),
        o.folder.clone(),
        clean_query(o.q.as_deref()),
        if o.unread { "u".into() } else { String::new() },
        o.limit.to_string(),
        o.page_token.clone().unwrap_or_default(),
        o.before.map(super::iso).unwrap_or_default(),
    ]
    .join("\n")
}

/// `invalidateEmailCache`: forget the user's pages; the index syncs soon.
pub(crate) fn invalidate(m: &Mail) {
    let prefix = format!("{}\n", m.user);
    lock(&CACHE).retain(|k, _| !k.starts_with(&prefix));
    index::sync_soon(m);
}

/// `listMessages`: from the local index when it can answer, else live.
pub(crate) async fn list_messages(
    m: &Mail,
    provider: &str,
    o: ListOptions,
    fresh: bool,
) -> Result<Value, MErr> {
    index::list_with_index(m, provider, o, fresh).await
}

/// `listLive`.
pub(crate) async fn list_live(
    m: &Mail,
    provider: &str,
    o: &ListOptions,
    fresh: bool,
) -> Result<Value, MErr> {
    let key = cache_key(m, provider, o);
    if !fresh
        && let Some((at, v)) = lock(&CACHE).get(&key)
        && at.elapsed() < CACHE_TTL
    {
        return Ok(v.clone());
    }
    let wants_count = o.folder == "inbox"
        && o.page_token.as_deref().is_none_or(str::is_empty)
        && o.before.is_none()
        && clean_query(o.q.as_deref()).is_empty();
    let counting = async {
        if wants_count {
            unread_in_inbox(m, provider).await
        } else {
            None
        }
    };
    let listing = async {
        if provider == "google" {
            let list = m.gmail("GET", &gmail_list_path(o)?, None).await?;
            let ids: Vec<String> = list
                .get("messages")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .take(o.limit)
                        .filter_map(|x| x.get("id").and_then(Value::as_str).map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let items = gmail_rows(m, &ids).await;
            let next = list
                .get("nextPageToken")
                .and_then(Value::as_str)
                .filter(|t| GMAIL_PAGE_TOKEN.is_match(t))
                .map(str::to_owned);
            Ok::<_, MErr>((items, next))
        } else {
            let page = parse_graph_page_token(o.page_token.as_deref())?;
            let res = m.graph("GET", &graph_list_path(o)?, None).await?;
            let items: Vec<Value> = res
                .get("value")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(normalize_m365).collect())
                .unwrap_or_default();
            let next = if clean_query(o.q.as_deref()).is_empty() {
                match page {
                    GraphPage::Skip(n) if items.len() == o.limit => {
                        Some(format!("s{}", n + o.limit))
                    }
                    _ => None,
                }
            } else {
                graph_next_page_token(res.get("@odata.nextLink"))
            };
            Ok((items, next))
        }
    };
    let (listed, unread) = tokio::join!(listing, counting);
    let (items, next) = listed?;
    let mut v = Obj::new();
    v.insert("provider".into(), provider.into());
    v.insert("items".into(), items.into());
    if let Some(n) = next {
        v.insert("nextPageToken".into(), n.into());
    }
    if let Some(n) = unread {
        v.insert("unreadCount".into(), js::number(n));
    }
    let v = Value::Object(v);
    let mut cache = lock(&CACHE);
    if cache.len() >= CACHE_MAX {
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        if cache.len() >= CACHE_MAX {
            cache.clear();
        }
    }
    cache.insert(key, (Instant::now(), v.clone()));
    Ok(v)
}

// ── reading ──────────────────────────────────────────────────────────────

fn graph_full_select() -> String {
    format!("{GRAPH_LIST_SELECT},ccRecipients,body")
}

async fn graph_attachments(m: &Mail, id: &str) -> Result<Vec<Value>, MErr> {
    let res = m
        .graph(
            "GET",
            &format!(
                "/me/messages/{}/attachments?$select=id,name,size,contentType,isInline",
                enc(id)
            ),
            None,
        )
        .await?;
    Ok(res
        .get("value")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|x| {
                    x.get("id").and_then(Value::as_str).is_some_and(|i| !i.is_empty())
                        && !js::truthy(x.get("isInline").unwrap_or(&Value::Null))
                })
                .map(|x| {
                    let str_or = |k: &str, d: &str| {
                        x.get(k)
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(d)
                            .to_owned()
                    };
                    json!({
                        "id": x["id"], "name": str_or("name", "attachment"),
                        "size": x.get("size").filter(|s| !s.is_null()).cloned().unwrap_or(json!(0)),
                        "contentType": str_or("contentType", "application/octet-stream").to_lowercase(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

async fn graph_full(m: &Mail, msg: &Value) -> Value {
    let mut message = m365_to_message(msg);
    if !js::truthy(msg.get("hasAttachments").unwrap_or(&Value::Null)) {
        return message;
    }
    let id = msg.get("id").and_then(Value::as_str).unwrap_or_default();
    let list = graph_attachments(m, id).await.unwrap_or_default();
    if !list.is_empty()
        && let Some(o) = message.as_object_mut()
    {
        o.insert("attachments".into(), list.into());
    }
    message
}

/// `readMessage`.
pub(crate) async fn read_message(m: &Mail, provider: &str, id: &str) -> Result<Value, MErr> {
    if provider == "google" {
        let msg = m
            .gmail("GET", &format!("/messages/{}?format=full", enc(id)), None)
            .await?;
        return Ok(gmail_to_message(&msg));
    }
    let msg = m
        .graph(
            "GET",
            &format!("/me/messages/{}?$select={}", enc(id), graph_full_select()),
            None,
        )
        .await?;
    Ok(graph_full(m, &msg).await)
}

/// `getThread`: oldest first, the newest 50 of a longer one.
pub(crate) async fn get_thread(m: &Mail, provider: &str, thread: &str) -> Result<Vec<Value>, MErr> {
    let mut messages: Vec<Value> = if provider == "google" {
        let t = m
            .gmail(
                "GET",
                &format!("/threads/{}?format=full", enc(thread)),
                None,
            )
            .await?;
        t.get("messages")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(gmail_to_message).collect())
            .unwrap_or_default()
    } else {
        let filter = enc(&format!(
            "conversationId eq '{}'",
            thread.replace('\'', "''")
        ));
        let res = m
            .graph(
                "GET",
                &format!(
                    "/me/messages?$filter={filter}&$select={}&$top={THREAD_MAX}",
                    graph_full_select()
                ),
                None,
            )
            .await?;
        let list = res
            .get("value")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        super::map_limit(list, 4, |msg| async move { graph_full(m, &msg).await }).await
    };
    let at = |v: &Value| v["receivedAt"].as_str().unwrap_or_default().to_owned();
    messages.sort_by(|a, b| at(a).encode_utf16().cmp(at(b).encode_utf16()));
    let skip = messages.len().saturating_sub(THREAD_MAX);
    Ok(messages.split_off(skip))
}

/// An attachment's bytes.
pub(crate) struct AttachmentFile {
    pub(crate) name: String,
    pub(crate) content_type: String,
    pub(crate) content: Vec<u8>,
}

fn not_found() -> MErr {
    MErr::Mailbox(StatusCode::NOT_FOUND, "Attachment not found".into())
}

/// `getAttachment`: Gmail by the part's position, Graph by attachment id.
#[allow(clippy::too_many_lines)]
pub(crate) async fn get_attachment(
    m: &Mail,
    provider: &str,
    msg_id: &str,
    att: &str,
) -> Result<AttachmentFile, MErr> {
    if provider == "google" {
        static PART: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]{1,3}(\.[0-9]{1,3}){0,9}$"));
        if !PART.is_match(att) {
            return Err(not_found());
        }
        let msg = m
            .gmail(
                "GET",
                &format!("/messages/{}?format=full", enc(msg_id)),
                None,
            )
            .await?;
        let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
        let part = find_gmail_part(&payload, att, 0).ok_or_else(not_found)?;
        let filename = part
            .get("filename")
            .and_then(Value::as_str)
            .filter(|f| !f.is_empty());
        let body = part.get("body").cloned().unwrap_or(Value::Null);
        let aid = body
            .get("attachmentId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let data = body
            .get("data")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(filename) = filename.filter(|_| aid.is_some() || data.is_some()) else {
            return Err(not_found());
        };
        if body.get("size").and_then(Value::as_f64).unwrap_or(0.0) > ATTACHMENT_MAX_F64 {
            return Err(MErr::Mailbox(
                StatusCode::PAYLOAD_TOO_LARGE,
                TOO_LARGE.into(),
            ));
        }
        let data = match body.get("data").and_then(Value::as_str) {
            Some(d) => Some(d.to_owned()),
            None => m
                .gmail(
                    "GET",
                    &format!(
                        "/messages/{}/attachments/{}",
                        enc(msg_id),
                        enc(aid.unwrap_or_default())
                    ),
                    None,
                )
                .await?
                .get("data")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        let data = data.filter(|d| !d.is_empty()).ok_or_else(not_found)?;
        let content = decode_b64url(&data);
        if content.len() > ATTACHMENT_MAX_BYTES {
            return Err(MErr::Mailbox(
                StatusCode::PAYLOAD_TOO_LARGE,
                TOO_LARGE.into(),
            ));
        }
        return Ok(AttachmentFile {
            name: filename.to_owned(),
            content_type: part
                .get("mimeType")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("application/octet-stream")
                .to_owned(),
            content,
        });
    }
    let base = format!("/me/messages/{}/attachments/{}", enc(msg_id), enc(att));
    let meta = m
        .graph(
            "GET",
            &format!("{base}?$select=id,name,size,contentType"),
            None,
        )
        .await?;
    if let Some(t) = meta
        .get("@odata.type")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        && t != "#microsoft.graph.fileAttachment"
    {
        return Err(MErr::Mailbox(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "This attachment is not a file and cannot be downloaded here. Open the message in Outlook.".into(),
        ));
    }
    if meta.get("size").and_then(Value::as_f64).unwrap_or(0.0) > ATTACHMENT_MAX_F64 {
        return Err(MErr::Mailbox(
            StatusCode::PAYLOAD_TOO_LARGE,
            TOO_LARGE.into(),
        ));
    }
    let token = m.token("microsoft").await?;
    let res = m
        .http
        .get(format!("{}{base}/$value", super::graph_base()))
        .bearer_auth(token)
        .timeout(Duration::from_mins(1))
        .send()
        .await
        .map_err(|e| MErr::other(e.to_string()))?;
    if !res.status().is_success() {
        return Err(MErr::other(format!(
            "Mail provider returned an error (HTTP {}).",
            res.status().as_u16()
        )));
    }
    let content = res
        .bytes()
        .await
        .map_err(|e| MErr::other(e.to_string()))?
        .to_vec();
    if content.len() > ATTACHMENT_MAX_BYTES {
        return Err(MErr::other(
            "This attachment is too large to download here.",
        ));
    }
    let str_or = |k: &str, d: &str| {
        meta.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(d)
            .to_owned()
    };
    Ok(AttachmentFile {
        name: str_or("name", "attachment"),
        content_type: str_or("contentType", "application/octet-stream"),
        content,
    })
}

// ── single-message actions (service.ts) ──────────────────────────────────

/// `markRead`.
pub(crate) async fn mark_read(m: &Mail, provider: &str, id: &str) -> Result<Value, MErr> {
    if provider == "google" {
        m.gmail(
            "POST",
            &format!("/messages/{id}/modify"),
            Some(&json!({ "removeLabelIds": ["UNREAD"] })),
        )
        .await?;
    } else {
        m.graph(
            "PATCH",
            &format!("/me/messages/{id}"),
            Some(&json!({ "isRead": true })),
        )
        .await?;
    }
    Ok(json!({ "read": true }))
}

/// `archiveMessage` / `unarchiveMessage`.
pub(crate) async fn archive(m: &Mail, provider: &str, id: &str, back: bool) -> Result<Value, MErr> {
    if provider == "google" {
        let change = if back {
            json!({ "addLabelIds": ["INBOX"] })
        } else {
            json!({ "removeLabelIds": ["INBOX"] })
        };
        m.gmail("POST", &format!("/messages/{id}/modify"), Some(&change))
            .await?;
    } else {
        let dest = if back { "inbox" } else { "archive" };
        m.graph(
            "POST",
            &format!("/me/messages/{id}/move"),
            Some(&json!({ "destinationId": dest })),
        )
        .await?;
    }
    Ok(if back {
        json!({ "unarchived": true })
    } else {
        json!({ "archived": true })
    })
}

/// `getInbox` (the triage-lite list): Google first.
pub(crate) async fn get_inbox(
    m: &Mail,
    limit: usize,
    page_token: Option<&str>,
) -> Result<Value, MErr> {
    let Some(provider) = m.detect_provider().await? else {
        return Ok(json!({ "provider": null, "items": [] }));
    };
    if provider == "google" {
        let token = page_token
            .map(|t| format!("&pageToken={}", enc(t)))
            .unwrap_or_default();
        let list = m
            .gmail(
                "GET",
                &format!("/messages?maxResults={limit}&labelIds=INBOX{token}"),
                None,
            )
            .await?;
        let ids: Vec<String> = list
            .get("messages")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .take(limit)
                    .map(|x| {
                        x.get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let fetched = super::map_limit(ids, 5, |id| async move {
            m.gmail(
                "GET",
                &format!("/messages/{id}?format=metadata&metadataHeaders=From&metadataHeaders=Subject&metadataHeaders=Date"),
                None,
            )
            .await
            .map(|v| normalize_gmail(&v))
        })
        .await;
        let items = fetched.into_iter().collect::<Result<Vec<_>, _>>()?;
        let mut o = Obj::new();
        o.insert("provider".into(), provider.into());
        o.insert("items".into(), items.into());
        if let Some(n) = list.get("nextPageToken").filter(|n| !n.is_null()) {
            o.insert("nextPageToken".into(), n.clone());
        }
        return Ok(Value::Object(o));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let skip = page_token
        .and_then(js::parse_int)
        .filter(|n| n.is_finite() && *n > 0.0)
        .map_or(0, |n| n as usize);
    let res = m
        .graph(
            "GET",
            &format!("/me/messages?$top={limit}&$skip={skip}&$select=id,conversationId,subject,from,receivedDateTime,isRead,bodyPreview&$orderby=receivedDateTime desc"),
            None,
        )
        .await?;
    let items: Vec<Value> = res
        .get("value")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(normalize_m365).collect())
        .unwrap_or_default();
    let mut o = Obj::new();
    o.insert("provider".into(), provider.into());
    let full = items.len() == limit;
    o.insert("items".into(), items.into());
    if full {
        o.insert("nextPageToken".into(), (skip + limit).to_string().into());
    }
    Ok(Value::Object(o))
}

// ── accounts ─────────────────────────────────────────────────────────────

const ADDRESS_TTL: Duration = Duration::from_mins(10);
static ADDRESSES: LazyLock<Mutex<HashMap<String, (Instant, String)>>> =
    LazyLock::new(Mutex::default);

async fn account_address(m: &Mail, provider: &str) -> Option<String> {
    let key = format!("{}\n{}", m.user, m.key(provider));
    if let Some((at, a)) = lock(&ADDRESSES).get(&key)
        && at.elapsed() < ADDRESS_TTL
    {
        return Some(a.clone());
    }
    let found = if provider == "google" {
        m.gmail("GET", "/profile", None)
            .await
            .ok()?
            .get("emailAddress")?
            .as_str()?
            .to_owned()
    } else {
        let me = m
            .graph("GET", "/me?$select=mail,userPrincipalName", None)
            .await
            .ok()?;
        me.get("mail")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| me.get("userPrincipalName").and_then(Value::as_str))?
            .to_owned()
    };
    if found.is_empty() {
        return None;
    }
    let mut cache = lock(&ADDRESSES);
    if cache.len() > 2000 {
        cache.clear();
    }
    cache.insert(key, (Instant::now(), found.clone()));
    Some(found)
}

/// The user's connected accounts of `provider` (`listAccounts`), the default
/// first: `(address, isDefault)`.
// ponytail: an account without a stored address is listed without one; Node's
// manager also asks the provider for it (the OAuth accounts page stores it).
pub(crate) async fn oauth_accounts(m: &Mail, provider: &str) -> Vec<(Option<String>, bool)> {
    let rows: Vec<(Option<String>, Option<bool>, i64)> = sqlx::query_as(
        "SELECT metadata -> 'oauthConfig' ->> 'account',
                CASE jsonb_typeof(metadata -> 'oauthConfig' -> 'isDefault') WHEN 'boolean'
                  THEN (metadata -> 'oauthConfig' ->> 'isDefault')::boolean END,
                floor(extract(epoch FROM created_at) * 1000)::bigint
         FROM vault WHERE user_id = $1 AND scope = 'user' AND credential_type = 'oauth_token'
           AND is_active AND metadata -> 'oauthConfig' ->> 'provider' = $2",
    )
    .bind(&m.user)
    .bind(provider)
    .fetch_all(&m.db)
    .await
    .unwrap_or_default();
    let mut rows: Vec<_> = rows
        .into_iter()
        .map(|(a, d, at)| {
            let a = crate::routes::oauth_rest::normalize_account(a.map(Value::from).as_ref());
            (
                a,
                match d {
                    Some(true) => 0,
                    Some(false) => 2,
                    None => 1,
                },
                at,
            )
        })
        .collect();
    rows.sort_by_key(|(_, rank, at)| (*rank, *at));
    rows.into_iter()
        .enumerate()
        .map(|(i, (a, _, _))| (a, i == 0))
        .collect()
}

/// `listAccounts`: Google first, each provider's default first.
pub(crate) async fn list_accounts(m: &Mail) -> Value {
    let mut out = vec![];
    for provider in m.connected().await {
        let connected = oauth_accounts(m, provider).await;
        if connected.len() <= 1 {
            let address = match connected.first().and_then(|(a, _)| a.clone()) {
                Some(a) => Some(a),
                None => account_address(m, provider).await,
            };
            let mut o = Obj::new();
            o.insert("provider".into(), provider.into());
            if let Some(a) = address {
                o.insert("address".into(), a.into());
            }
            o.insert("isDefault".into(), true.into());
            out.push(Value::Object(o));
        } else {
            for (a, d) in connected {
                let mut o = Obj::new();
                o.insert("provider".into(), provider.into());
                if let Some(a) = a {
                    o.insert("address".into(), a.into());
                }
                o.insert("isDefault".into(), d.into());
                out.push(Value::Object(o));
            }
        }
    }
    json!({ "accounts": out })
}

// ── actions on several messages ──────────────────────────────────────────

async fn graph_action(m: &Mail, id: &str, action: &str) -> Result<Value, MErr> {
    let path = format!("/me/messages/{}", enc(id));
    let mv = |d: &str| json!({ "destinationId": d });
    match action {
        "archive" => {
            m.graph("POST", &format!("{path}/move"), Some(&mv("archive")))
                .await
        }
        "trash" => {
            m.graph("POST", &format!("{path}/move"), Some(&mv("deleteditems")))
                .await
        }
        "unarchive" | "untrash" => {
            m.graph("POST", &format!("{path}/move"), Some(&mv("inbox")))
                .await
        }
        "read" => {
            m.graph("PATCH", &path, Some(&json!({ "isRead": true })))
                .await
        }
        "unread" => {
            m.graph("PATCH", &path, Some(&json!({ "isRead": false })))
                .await
        }
        "star" => {
            m.graph(
                "PATCH",
                &path,
                Some(&json!({ "flag": { "flagStatus": "flagged" } })),
            )
            .await
        }
        _ => {
            m.graph(
                "PATCH",
                &path,
                Some(&json!({ "flag": { "flagStatus": "notFlagged" } })),
            )
            .await
        }
    }
}

fn gmail_label_change(action: &str) -> Option<Value> {
    Some(match action {
        "archive" => json!({ "removeLabelIds": ["INBOX"] }),
        "unarchive" => json!({ "addLabelIds": ["INBOX"] }),
        "read" => json!({ "removeLabelIds": ["UNREAD"] }),
        "unread" => json!({ "addLabelIds": ["UNREAD"] }),
        "star" => json!({ "addLabelIds": ["STARRED"] }),
        "unstar" => json!({ "removeLabelIds": ["STARRED"] }),
        _ => return None,
    })
}

/// `batchAction`: `(done, failed)`, the ids as asked.
pub(crate) async fn batch_action(
    m: &Mail,
    provider: &str,
    ids: &[String],
    action: &str,
) -> Result<(Vec<String>, Vec<String>), MErr> {
    let mut seen = HashSet::new();
    let unique: Vec<String> = ids
        .iter()
        .filter(|i| seen.insert(i.as_str()))
        .cloned()
        .collect();
    if unique.is_empty() {
        return Ok((vec![], vec![]));
    }
    if unique.len() > BATCH_MAX {
        return Err(MErr::mailbox(format!(
            "At most {BATCH_MAX} messages at once."
        )));
    }
    let result = if provider == "google"
        && let Some(change) = gmail_label_change(action)
    {
        let Value::Object(b) = change else {
            unreachable!()
        };
        let mut ordered = Obj::new();
        ordered.insert("ids".into(), json!(unique));
        ordered.extend(b);
        match m
            .gmail(
                "POST",
                "/messages/batchModify",
                Some(&Value::Object(ordered)),
            )
            .await
        {
            Ok(_) => (unique, vec![]),
            Err(_) => (vec![], unique),
        }
    } else {
        let ok = super::map_limit(unique.clone(), 5, |id| async move {
            if provider == "google" {
                let verb = if action == "trash" {
                    "trash"
                } else {
                    "untrash"
                };
                m.gmail("POST", &format!("/messages/{}/{verb}", enc(&id)), None)
                    .await
                    .is_ok()
            } else {
                graph_action(m, &id, action).await.is_ok()
            }
        })
        .await;
        let (mut done, mut failed) = (vec![], vec![]);
        for (id, ok) in unique.into_iter().zip(ok) {
            if ok { done.push(id) } else { failed.push(id) }
        }
        (done, failed)
    };
    invalidate(m);
    if let Err(e) = index::apply_action(m, provider, &result.0, action).await {
        tracing::warn!(
            user = m.user,
            error = cut(e.msg(), 120),
            "email: index not updated after an action; the next sync catches up"
        );
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_paths_and_tokens() {
        let o = ListOptions {
            folder: "archive".into(),
            q: Some("  invoice   2024 ".into()),
            unread: true,
            limit: 25,
            ..ListOptions::default()
        };
        assert_eq!(
            gmail_list_path(&o).ok().unwrap_or_default(),
            "/messages?maxResults=25&labelIds=UNREAD&q=-in%3Ainbox%20-in%3Asent%20-in%3Adrafts%20-in%3Achats%20invoice%202024"
        );
        let g = ListOptions {
            folder: "starred".into(),
            limit: 10,
            page_token: Some("s20".into()),
            ..ListOptions::default()
        };
        assert_eq!(
            graph_list_path(&g).ok().unwrap_or_default(),
            format!(
                "/me/messages?$select={GRAPH_LIST_SELECT}&$top=10&$filter=receivedDateTime%20ge%201900-01-01T00%3A00%3A00Z%20and%20flag%2FflagStatus%20eq%20'flagged'&$orderby=receivedDateTime%20desc&$skip=20"
            )
        );
        assert!(parse_graph_page_token(Some("x1")).is_err());
        assert_eq!(
            graph_next_page_token(Some(&json!(
                "https://graph.microsoft.com/v1.0/me/messages?$skiptoken=abc"
            )))
            .as_deref(),
            Some("kabc")
        );
    }

    #[test]
    fn gmail_batch_round_trip() {
        let body = build_gmail_batch(
            &["/gmail/v1/users/me/messages/a?format=metadata".into()],
            "batch_abcdefgh",
        )
        .ok()
        .unwrap_or_default();
        assert!(body.starts_with(
            "--batch_abcdefgh\r\nContent-Type: application/http\r\nContent-ID: <item-0>"
        ));
        let answer = "--b1\r\nContent-Type: application/http\r\nContent-ID: <response-item-0>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"id\":\"a\"}\r\n--b1\r\nContent-ID: <response-item-1>\r\n\r\nHTTP/1.1 404 Not Found\r\n\r\n\r\n--b1--";
        let parsed = parse_gmail_batch("multipart/mixed; boundary=b1", answer);
        assert_eq!(
            parsed.get(&0).map(|(s, b)| (*s, b["id"].clone())),
            Some((200, json!("a")))
        );
        assert_eq!(parsed.get(&1).map(|(s, _)| *s), Some(404));
    }
}
