//! Guarded Reader plugin requests and scheduled page watches.
use octipus_tools::article::{Article, answer, extract_article};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::Response;

use octipus_models::js;
use octipus_models::ssrf;
use octipus_tools::egress_policy::{EgressPolicy, PolicyJudge, hop_refusal};

use serde_json::{Map, Value, json};

use crate::AppState;

use super::authz::{Host, Out, run};
use super::tasks::{body_of, invalid};
use super::validate as v;

const BROWSER_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// `MAX_HTML_BYTES`.
const MAX_HTML_BYTES: usize = 5_000_000;
// ─── fetch.ts ───────────────────────────────────────────────────────────────

/// `WebReadError`: the message (logged only) and whether a guard refused it.
#[derive(Debug)]
struct WebReadError {
    message: String,
    blocked: bool,
}

impl WebReadError {
    fn failed(message: String) -> Self {
        Self {
            message,
            blocked: false,
        }
    }
}

/// For `crate::hostile`.
#[cfg(test)]
pub(super) fn hostile_input(html: &str) {
    if let Some(article) = extract_article(html, "https://x.example/") {
        let _ = answer(article, "https://x.example/");
    }
}

/// `readCapped`: at most [`MAX_HTML_BYTES`] of the body, decoded as UTF-8.
async fn read_capped(mut res: reqwest::Response) -> Result<String, String> {
    let mut all: Vec<u8> = vec![];
    while all.len() < MAX_HTML_BYTES {
        match res.chunk().await.map_err(|e| e.without_url().to_string())? {
            Some(c) => {
                let room = MAX_HTML_BYTES - all.len();
                all.extend_from_slice(&c[..c.len().min(room)]);
            }
            None => break,
        }
    }
    Ok(ssrf::body_text(&all))
}

/// `fetchArticle` under `withEgressSubject({ tool: plugin:<name>, userId })`.
async fn fetch_article(
    url: &str,
    judge: Option<&PolicyJudge>,
    user_id: &str,
    tool: &str,
) -> Result<Article, WebReadError> {
    let req = ssrf::Request {
        method: "GET".into(),
        headers: vec![
            ("User-Agent".into(), BROWSER_UA.into()),
            (
                "Accept".into(),
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".into(),
            ),
        ],
        body: None,
    };
    let ctx = octipus_tools::ToolContext {
        user_id: user_id.to_owned(),
        ..Default::default()
    };
    let egress_refused = AtomicBool::new(false);
    let check = |hop: &str, resolved: Option<&[std::net::IpAddr]>| {
        let Some(judge) = judge else {
            return Ok(());
        };
        hop_refusal(judge, &ctx, tool, hop, resolved).inspect_err(|_| {
            egress_refused.store(true, Ordering::Relaxed);
        })
    };
    let work = async {
        let res = ssrf::fetch_guarded_response_with(
            url,
            &req,
            5,
            &ssrf::system_resolve,
            ssrf::is_private_ip,
            &check,
        )
        .await
        .map_err(|message| {
            let lower = message.to_lowercase();
            WebReadError {
                blocked: egress_refused.load(Ordering::Relaxed)
                    || lower.contains("ssrf guard")
                    || lower.contains("blocked"),
                message,
            }
        })?;
        let status = res.status().as_u16();
        if !res.status().is_success() {
            return Err(WebReadError::failed(format!(
                "Web read failed: HTTP {status} for {url}"
            )));
        }
        let header = |k: &str| {
            res.headers()
                .get(k)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        let content_type = header("content-type");
        let lower = content_type.to_lowercase();
        if !content_type.is_empty() && !lower.contains("html") && !lower.contains("xml") {
            return Err(WebReadError::failed(format!(
                "Only HTML pages can be read pages (got \"{content_type}\")"
            )));
        }
        let declared = js::string_to_number(&header("content-length")).unwrap_or(0.0);
        #[allow(clippy::cast_precision_loss)]
        if declared > MAX_HTML_BYTES as f64 {
            return Err(WebReadError::failed(format!(
                "Page too large ({} MB)",
                js::number_to_string((declared / 1e6).round())
            )));
        }
        read_capped(res).await.map_err(WebReadError::failed)
    };
    let html = tokio::time::timeout(Duration::from_secs(15), work)
        .await
        .map_err(|_| WebReadError::failed("The operation was aborted due to timeout".into()))??;
    // Off the async workers: a large page parses for a while.
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || extract_article(&html, &url))
        .await
        .map_err(|e| WebReadError::failed(e.to_string()))?
        .ok_or_else(|| WebReadError::failed("Maximum call stack size exceeded".into()))
}

/// `webReadAuditOf`: the host and a sha256 of the whole URL, never the URL.
fn audit_of(url: &str) -> (String, String) {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| {
            let h = u.host_str()?.to_owned();
            Some(u.port().map_or_else(|| h.clone(), |p| format!("{h}:{p}")))
        })
        .unwrap_or_default();
    (host, super::super::plugin_host::sha256_hex(url))
}

/// The install's `security.egressPolicy`, judged as `subject` on the
/// `fetch` path; `None` when the policy changes nothing.
async fn judge_of(
    state: &AppState,
    subject: &str,
    db: sqlx::PgPool,
) -> Result<Option<PolicyJudge>, ()> {
    let raw = match state.native.as_ref() {
        Some(n) => n
            .settings()
            .current()
            .await
            .and_then(|s| s.service.get("security.egressPolicy").cloned()),
        None => None,
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    match serde_json::from_value::<EgressPolicy>(raw.clone()) {
        Ok(p) => Ok(PolicyJudge::active(
            p,
            subject.to_owned(),
            "fetch",
            Some(db),
        )),
        // ponytail: an active policy this front cannot read refuses the fetch
        // (fail closed); Node validates the setting on write, so it never parses badly there.
        Err(_) if crate::routes::settings_host::egress_policy_active(&raw) => Err(()),
        Err(_) => Ok(None),
    }
}

/// The hash of a page's article text, for a schedule that watches it: the
/// same guarded read as `web:read`, without a plugin.
pub(crate) async fn watched_page(
    state: &AppState,
    db: &sqlx::PgPool,
    user_id: &str,
    url: &str,
) -> Result<Value, String> {
    let judge = judge_of(state, "schedule", db.clone())
        .await
        .map_err(|()| "security.egressPolicy does not parse")?;
    let page = fetch_article(url, judge.as_ref(), user_id, "schedule")
        .await
        .map_err(|e| e.message)?;
    let text = format!("{}\n{}", page.title, page.text_content);
    Ok(super::sha256_hex(&text).into())
}

/// `POST /plugin-host/web/read`.
#[allow(clippy::too_many_lines)] // one Node handler, its refusals included
pub(crate) async fn web_read(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::web_read) else {
        return invalid();
    };
    let url = b
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let host = Host {
        state: Arc::clone(&h.state),
        headers: h.headers.clone(),
        ip: h.ip.clone(),
    };
    run(&h, "web.read", Some("web:read"), false, |a| async move {
        let (url_host, sha) = audit_of(&url);
        let mut details = Map::new();
        details.insert("host".into(), json!(url_host));
        details.insert("urlSha256".into(), json!(sha));
        let plugin = a.grant.plugin.clone();
        let fetched = match judge_of(&host.state, &format!("plugin:{plugin}"), a.db.clone()).await {
            Ok(judge) => {
                fetch_article(
                    &url,
                    judge.as_ref(),
                    &a.grant.user_id,
                    &format!("plugin:{plugin}"),
                )
                .await
            }
            Err(()) => Err(WebReadError {
                message: "security.egressPolicy does not parse".into(),
                blocked: true,
            }),
        };
        let mut out = match fetched {
            Ok(article) => Out::ok(answer(article, &url)),
            Err(err) => {
                let code = if err.blocked {
                    "blocked"
                } else {
                    "fetch_failed"
                };
                tracing::info!(
                    err = err.message,
                    plugin,
                    host = url_host,
                    code,
                    "plugin-host: web:read refused or failed"
                );
                let error = if err.blocked {
                    "This address may not be fetched"
                } else {
                    "The page could not be fetched"
                };
                details.insert("code".into(), json!(code));
                Out {
                    status: Some(StatusCode::UNPROCESSABLE_ENTITY),
                    body: json!({ "error": error, "code": code }),
                    ..Out::default()
                }
            }
        };
        out.details = details;
        Ok(out)
    })
    .await
}

#[cfg(test)]
mod unit {
    use super::*;
    #[test]
    fn audit_keeps_host_and_hash_only() {
        let (host, sha) = audit_of("https://example.com:8443/secret?q=1");
        assert_eq!(host, "example.com:8443");
        assert_eq!(sha.len(), 64);
        assert_eq!(audit_of("https://example.com/").0, "example.com");
    }
}
