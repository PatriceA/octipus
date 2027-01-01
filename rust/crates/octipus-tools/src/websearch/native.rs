//! Browser-independent public HTTP. Every hop uses the same address and
//! operator checks as linked API documentation. No cookies or login state.
use super::{
    BrowserHost, Duration, ID, Request, ToolContext, Value, WebSearch, WebSearchConfig, bot_wall,
    fetch_guarded_response_with, js, json,
};
use crate::article::{attr, by_tag, extract_article, text_content};
use octipus_models::ssrf::{is_private_ip, system_resolve};
use std::collections::HashSet;
use url::Url;

const UA: &str = "Octipus/1.0 (https://github.com/PatriceA/octipus)";
const PROBE: &str = "Rust programming language documentation";
const MAX_BYTES: usize = 4 * 1024 * 1024;

struct Page {
    url: String,
    mime: String,
    body: Vec<u8>,
}

async fn read(mut response: reqwest::Response) -> Result<Page, String> {
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let url = response.url().to_string();
    let mime = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        if bytes.len() + chunk.len() > MAX_BYTES {
            return Err("Response exceeds 4 MiB".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Page {
        url,
        mime,
        body: bytes,
    })
}

async fn public_get<H: BrowserHost>(
    url: &str,
    group: &WebSearch<H>,
    ctx: &ToolContext,
) -> Result<Page, String> {
    let check = |hop: &str, ips: Option<&[std::net::IpAddr]>| {
        if let Some(judge) = &group.egress {
            crate::egress_policy::hop_refusal(judge.as_ref(), ctx, ID, hop, ips)?;
            if let Some(addresses) = ips.filter(|a| a.len() > 1) {
                crate::egress_policy::hop_refusal(
                    judge.as_ref(),
                    ctx,
                    ID,
                    hop,
                    Some(&addresses[..1]),
                )?;
            }
        }
        Ok(())
    };
    let resolve = |name: String| async move { group.browser.host().resolve(name).await };
    let request = Request {
        method: "GET".into(),
        headers: vec![("User-Agent".into(), UA.into())],
        body: None,
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        read(
            fetch_guarded_response_with(
                url,
                &request,
                5,
                &resolve,
                group.browser.host().private_ip(),
                &check,
            )
            .await?,
        )
        .await
    })
    .await
    .map_err(|_| "Public HTTP request timed out".to_owned())?
}

/// Explicit operator opt-in, separate from model and MCP credentials.
#[must_use]
pub fn brave_enabled() -> bool {
    std::env::var("OCTIPUS_BRAVE_SEARCH_KEY").is_ok_and(|s| !s.trim().is_empty())
}

pub(super) const BRAVE: &str = "https://api.search.brave.com/res/v1/web/search";

type Policy<'a> = Option<(&'a dyn super::EgressJudge, &'a ToolContext)>;

// Configured providers may be on an internal network. Pin the exact DNS
// answer used for the policy decision and refuse redirects to other hosts.
async fn provider_client(
    url: &str,
    seconds: u64,
    policy: Policy<'_>,
) -> Result<reqwest::Client, String> {
    let endpoint = Url::parse(url).map_err(|_| "Invalid provider address")?;
    let host = endpoint.host_str().ok_or("Missing provider host")?;
    let ips = tokio::time::timeout(
        Duration::from_secs(5),
        system_resolve(host.trim_matches(['[', ']']).to_owned()),
    )
    .await
    .map_err(|_| "Provider DNS timeout")?
    .map_err(|_| "Provider DNS failed")?;
    if ips.is_empty() {
        return Err("No provider addresses".into());
    }
    if let Some((judge, ctx)) = policy {
        crate::egress_policy::hop_refusal(judge, ctx, ID, url, Some(&ips))?;
        for ip in &ips {
            crate::egress_policy::hop_refusal(judge, ctx, ID, url, Some(std::slice::from_ref(ip)))?;
        }
    }
    let addresses: Vec<_> = ips
        .into_iter()
        .map(|ip| std::net::SocketAddr::new(ip, 0))
        .collect();
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &addresses)
        .timeout(Duration::from_secs(seconds))
        .build()
        .map_err(|e| e.to_string())
}

pub(super) async fn brave(
    query: &str,
    limit: usize,
    time: &str,
    policy: Policy<'_>,
) -> Result<Value, String> {
    let key = std::env::var("OCTIPUS_BRAVE_SEARCH_KEY").map_err(|_| "Brave Search key missing")?;
    let mut token = reqwest::header::HeaderValue::from_str(key.trim())
        .map_err(|_| "Invalid Brave Search key")?;
    token.set_sensitive(true);
    let client = provider_client(BRAVE, 8, policy).await?;
    let mut request = client
        .get(BRAVE)
        .header("X-Subscription-Token", token)
        .header("accept", "application/json")
        .query(&[
            ("q", query),
            ("count", &limit.min(20).to_string()),
            ("text_decorations", "false"),
        ]);
    if let Some(code) = time.get(..1) {
        request = request.query(&[("freshness", format!("p{code}"))]);
    }
    let body = read(
        request
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?,
    )
    .await?;
    let data: Value =
        serde_json::from_slice(&body.body).map_err(|_| "Invalid Brave Search response")?;
    let mut rows = Vec::new();
    for row in data["web"]["results"]
        .as_array()
        .ok_or("Brave Search returned no results")?
        .iter()
        .take(20)
    {
        if let Some(url) = row["url"]
            .as_str()
            .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        {
            rows.push(json!({"title":row["title"],"url":url,"snippet":row["description"],"age":row["age"]}));
        }
    }
    if rows.is_empty() {
        return Err("Brave Search returned no usable results".into());
    }
    Ok(ranked(query, rows, limit, "brave"))
}

fn destination(href: &str) -> Option<String> {
    let base = Url::parse("https://html.duckduckgo.com/").ok()?;
    let mut target = base.join(href).ok()?;
    if matches!(
        target.host_str(),
        Some("duckduckgo.com" | "html.duckduckgo.com")
    ) {
        let (_, v) = target.query_pairs().find(|(k, _)| k == "uddg")?;
        target = Url::parse(&v).ok()?;
    }
    if !matches!(target.scheme(), "http" | "https")
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return None;
    }
    target.set_fragment(None);
    Some(target.to_string())
}

fn duck_results(body: &str) -> Result<Vec<Value>, String> {
    let dom = crate::html_tree::parse(body).ok_or("Search response too deeply nested")?;
    let mut rows: Vec<Value> = Vec::new();
    for link in by_tag(&dom.document, "a") {
        let class = attr(&link, "class").unwrap_or_default();
        let has = |key: &str| class.split_ascii_whitespace().any(|c| c == key);
        if has("result__a") {
            if rows.len() == 50 {
                break;
            }
            if let Some(url) = attr(&link, "href").and_then(|href| destination(&href)) {
                rows.push(json!({"title":text_content(&link).trim(),"url":url,"snippet":""}));
            }
        } else if has("result__snippet")
            && let Some(row) = rows.last_mut()
        {
            row["snippet"] = json!(text_content(&link).trim());
        }
    }
    if rows.is_empty() {
        return Err("DuckDuckGo returned no usable results or a challenge".into());
    }
    Ok(rows)
}

fn mwmbl_url(query: &str) -> String {
    // Mwmbl treats site: as literal text. Apply the domain restriction
    // locally and retain the original query in the response.
    let words = query
        .split_whitespace()
        .filter(|w| !w.starts_with("site:"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", if words.is_empty() { query } else { &words });
    format!("https://api.mwmbl.org/api/v2/search/?{}", params.finish())
}

fn mwmbl_results(body: &str, query: &str, limit: usize) -> Result<Value, String> {
    let data: Value = serde_json::from_str(body).map_err(|_| "Invalid Mwmbl response")?;
    let site = query
        .split_whitespace()
        .find_map(|s| s.strip_prefix("site:"))
        .map(str::to_ascii_lowercase);
    let mut rows = Vec::new();
    for row in data["results"]
        .as_array()
        .ok_or("Malformed Mwmbl response")?
        .iter()
        .take(100)
    {
        let Some(mut url) = row["url"].as_str().and_then(|u| Url::parse(u).ok()) else {
            continue;
        };
        let Some(host) = url.host_str() else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            continue;
        }
        if let Some(domain) = &site
            && host != domain
            && !host.ends_with(&format!(".{domain}"))
        {
            continue;
        }
        let title = row["title"]
            .as_str()
            .filter(|t| !t.is_empty())
            .unwrap_or(host)
            .to_owned();
        url.set_fragment(None);
        rows.push(json!({"title":title,"url":url.as_str(),"snippet":row["content"].as_str().unwrap_or_default()}));
    }
    if rows.is_empty() {
        return Err("Mwmbl returned no matching web pages".into());
    }
    Ok(ranked(query, rows, limit, "mwmbl"))
}

fn duck_url(query: &str, time: &str) -> String {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", query);
    if let Some(code) = time.get(..1) {
        params.append_pair("df", code);
    }
    format!("https://html.duckduckgo.com/html/?{}", params.finish())
}

fn ranked(query: &str, rows: Vec<Value>, limit: usize, method: &str) -> Value {
    let mut seen = HashSet::new();
    let words: Vec<_> = query
        .split_whitespace()
        .filter(|w| w.len() > 2 && !w.contains(':'))
        .take(16)
        .map(str::to_lowercase)
        .collect();
    let mut rows: Vec<_> = rows
        .into_iter()
        .filter(|row| {
            row["url"]
                .as_str()
                .is_some_and(|url| seen.insert(url.to_owned()))
        })
        .collect();
    rows.sort_by_cached_key(|row| {
        let title = row["title"].as_str().unwrap_or_default().to_lowercase();
        let text = row["snippet"].as_str().unwrap_or_default().to_lowercase();
        std::cmp::Reverse(
            words
                .iter()
                .map(|w| 2 * usize::from(title.contains(w)) + usize::from(text.contains(w)))
                .sum::<usize>(),
        )
    });
    rows.truncate(limit);
    for (i, row) in rows.iter_mut().enumerate() {
        row["source"] = json!(i + 1);
    }
    json!({"query":query,"method":method,"resultCount":rows.len(),"results":rows,"evidence":"snippets"})
}

impl<H: BrowserHost> WebSearch<H> {
    pub(super) async fn index_search(
        &self,
        query: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        let page = public_get(&mwmbl_url(query), self, ctx).await?;
        mwmbl_results(&octipus_models::ssrf::body_text(&page.body), query, limit)
    }

    pub(super) async fn native_search(
        &self,
        query: &str,
        limit: usize,
        time: &str,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        let page = public_get(&duck_url(query, time), self, ctx).await?;
        Ok(ranked(
            query,
            duck_results(&octipus_models::ssrf::body_text(&page.body))?,
            limit,
            "duckduckgo-http",
        ))
    }

    pub(super) async fn encyclopedia(
        &self,
        query: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        let url = format!(
            "https://en.wikipedia.org/w/rest.php/v1/search/page?q={}&limit={limit}",
            js::encode_uri_component(query)
        );
        let page = public_get(&url, self, ctx).await?;
        let data: Value =
            serde_json::from_slice(&page.body).map_err(|_| "Invalid encyclopedia response")?;
        let mut rows = Vec::new();
        for entry in data["pages"]
            .as_array()
            .ok_or("No encyclopedia results")?
            .iter()
            .take(limit)
        {
            let Some(key) = entry["key"].as_str() else {
                continue;
            };
            let text = entry["excerpt"]
                .as_str()
                .unwrap_or_default()
                .replace("<span class=\"searchmatch\">", "")
                .replace("</span>", "");
            rows.push(json!({"url":format!("https://en.wikipedia.org/wiki/{}",js::encode_uri_component(key)),"title":entry["title"],"snippet":text}));
        }
        if rows.is_empty() {
            return Err("No encyclopedia results".into());
        }
        let mut answer = ranked(query, rows, limit, "wikipedia");
        answer["warning"] = json!(
            "General web search unavailable. Encyclopedia only. Do not treat as current or comprehensive."
        );
        Ok(answer)
    }

    pub(super) async fn native_read(
        &self,
        url: &str,
        limit: usize,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        let page = public_get(url, self, ctx).await?;
        // Cite the publisher's link, never a signed redirect target.
        let citation = crate::browser::display_url(url);
        let (title, text, published) = match page.mime.as_str() {
            "application/pdf" => (
                citation.clone(),
                super::pdf::extract(&page.body).await?,
                None,
            ),
            "text/html" | "application/xhtml+xml" => {
                let address = page.url.clone();
                let article = tokio::task::spawn_blocking(move || {
                    extract_article(&octipus_models::ssrf::body_text(&page.body), &address)
                })
                .await
                .map_err(|_| "Reader task failed")?
                .ok_or("Page too deeply nested")?;
                (article.title, article.text_content, article.published_at)
            }
            "text/plain" | "text/markdown" | "application/json" | "application/xml"
            | "text/xml" => (
                citation.clone(),
                octipus_models::ssrf::body_text(&page.body),
                None,
            ),
            _ => return Err(format!("Unsupported content type: {}", page.mime)),
        };
        let text = text.trim();
        let full = js::utf16_len(text);
        let clipped = &text[..js::utf16_to_byte(text, limit.min(full)).min(text.len())];
        let mut result = json!({"url":citation,"title":title,"text":clipped,"textLength":js::utf16_len(clipped),"truncated":full>limit,"publishedAt":published,"extraction":"http"});
        if page.mime == "application/pdf" {
            result["extraction"] = json!("pdf");
            result["pageLimit"] = json!(50);
        }
        if matches!(page.mime.as_str(), "text/html" | "application/xhtml+xml")
            && (text.is_empty() || (full < 800 && bot_wall(text)))
        {
            result["warning"] = json!(
                "Empty page or access challenge. Try another source or render with Chromium."
            );
        }
        Ok(result)
    }
}

pub(super) async fn searx(
    config: &WebSearchConfig,
    q: &str,
    time: &str,
    policy: Policy<'_>,
) -> Result<Value, String> {
    let mut params = super::searxng_params(q, config.searxng_engines.as_deref());
    if !time.is_empty() {
        params.push_str("&time_range=");
        params.push_str(time);
    }
    let url = format!(
        "{}/search?{params}",
        config.searxng_url.trim_end_matches('/')
    );
    let client = provider_client(&url, 5, policy).await?;
    let page = read(
        client
            .get(url)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?,
    )
    .await?;
    serde_json::from_slice(&page.body).map_err(|_| "SearXNG must have JSON output enabled".into())
}

/// Check the configured provider only on an explicit administrator test.
/// # Errors
/// Returns the provider failure or an empty result.
pub async fn probe() -> Result<(), String> {
    let config = WebSearchConfig::from_env();
    if !config.searxng_url.is_empty() {
        let data = searx(&config, PROBE, "", None).await?;
        if data["results"].as_array().is_some_and(|a| !a.is_empty()) {
            return Ok(());
        }
        return Err("SearXNG returned no results".into());
    }
    if brave_enabled() {
        return brave(PROBE, 3, "", None).await.map(|_| ());
    }
    let req = Request {
        method: "GET".into(),
        headers: vec![("User-Agent".into(), UA.into())],
        body: None,
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let page = read(
            fetch_guarded_response_with(
                &mwmbl_url(PROBE),
                &req,
                5,
                &system_resolve,
                is_private_ip,
                &|_, _| Ok(()),
            )
            .await?,
        )
        .await?;
        mwmbl_results(&octipus_models::ssrf::body_text(&page.body), PROBE, 3).map(|_| ())
    })
    .await
    .map_err(|_| "Search timed out".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_redirects_and_deduplication_preserve_real_sources() {
        let html = r#"<a class="result__a" href="https://example.org/a#other">Extra</a>
        <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fb%3Fq%3D1">Rust <b>guide</b></a>
        <a class="result__snippet">learn &amp; use</a>
        <a class="result__a" href="javascript:alert(1)">Unsafe</a>
        <a class="result__a" href="https://example.org/a">Duplicate</a>"#;
        let Ok(rows) = duck_results(html) else {
            panic!("expected search results")
        };
        let answer = ranked("rust", rows, 10, "duckduckgo-http");
        assert_eq!(answer["resultCount"], 2);
        let first = &answer["results"][0];
        assert_eq!(first["title"], "Rust guide");
        assert_eq!(first["url"], "https://example.org/b?q=1");
        assert_eq!(first["snippet"], "learn & use");
        assert_eq!(first["source"], 1);
    }
    #[test]
    fn search_index_respects_site_boundaries() {
        let query = "site:docs.python.org pathlib";
        let result = mwmbl_results(
            r#"{"results":[{"url":"https://fakedocs.python.org/"},{"url":"https://docs.python.org/3/library/pathlib.html","title":"pathlib"},{"url":"file:///home"}]}"#,
            query,
            5,
        );
        assert!(mwmbl_url(query).ends_with("?q=pathlib"));
        assert_eq!(result.map(|v| v["resultCount"].clone()), Ok(json!(1)));
    }
    #[test]
    fn challenges_do_not_count_as_success() {
        assert!(duck_results("<title>Challenge</title>").is_err());
        assert_eq!(
            duck_url("music & news", "month"),
            "https://html.duckduckgo.com/html/?q=music+%26+news&df=m"
        );
        assert_eq!(destination("https://foo:secret@example.com"), None);
    }
}
