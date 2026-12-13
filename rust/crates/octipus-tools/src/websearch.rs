//! `websearch` (src/tools/websearch/index.ts, page-content.ts): search the
//! web and read pages.
//!
//! `search` asks `SearXNG` (`SEARXNG_URL`, optionally pinned to the
//! `SEARXNG_ENGINES` allowlist) and, once `SearXNG` failed, stays with the
//! browser for the life of the group: Google's results page, then
//! `DuckDuckGo`'s HTML one. `fetch_page` renders a page in the headless
//! browser and returns its text; a Swagger UI or `ReDoc` page that renders
//! nothing is read through the `OpenAPI` schema it links.
//!
//! The browser is the `browser` group's ([`Browser`]): one shared Chromium,
//! as Node's `sharedChromium`. Each search and page gets a context of its
//! own, routed through its own egress proxy under the operator's policy.
//! `fetch_page` runs the SSRF guard first and judges where the page was
//! served from, as `browser__open` does.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::emulation::SetUserAgentOverrideParams;
use chromiumoxide::cdp::browser_protocol::network::{Headers, SetExtraHttpHeadersParams};
use octipus_models::js;
use octipus_models::ssrf::{Request, fetch_guarded_response_with, validate_external_url_with};
use serde_json::{Map, Value, json};

use crate::browser::{
    BrowserHost, CONTENT, egress_target_of, judge_navigation, title_of, url_of, wait_state,
};
use crate::git::{EgressJudge, egress_denied, js_string};
use crate::permissions::{Level, Permission};
use crate::{Browser, Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "websearch";
/// `page.goto(…, { timeout: 20000 })`.
const GOTO_TIMEOUT_MS: u64 = 20_000;
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MAX_SCHEMA_BYTES: usize = 2 * 1024 * 1024;

/// Where `SearXNG` is (read from the environment per call in Node).
#[derive(Debug, Clone)]
pub struct WebSearchConfig {
    /// `SEARXNG_URL || 'http://localhost:8888'`.
    pub searxng_url: String,
    /// `SEARXNG_ENGINES`, trimmed; `None` when unset or blank.
    pub searxng_engines: Option<String>,
}

impl WebSearchConfig {
    #[must_use]
    pub fn from_env() -> Self {
        let url = std::env::var("SEARXNG_URL").unwrap_or_default();
        let engines = std::env::var("SEARXNG_ENGINES").unwrap_or_default();
        Self {
            searxng_url: if url.is_empty() {
                "http://localhost:8888".into()
            } else {
                url
            },
            searxng_engines: Some(js::trim(&engines).to_owned()).filter(|e| !e.is_empty()),
        }
    }
}

/// The `websearch` group.
pub struct WebSearch<H: BrowserHost> {
    config: WebSearchConfig,
    browser: Arc<Browser<H>>,
    egress: Option<Arc<dyn EgressJudge>>,
    /// `searxngAvailable`: `None` = not checked yet.
    searxng_available: Mutex<Option<bool>>,
    handlers: Vec<Handler>,
}

impl<H: BrowserHost> WebSearch<H> {
    #[must_use]
    pub fn new(config: WebSearchConfig, browser: Arc<Browser<H>>) -> Self {
        Self {
            config,
            browser,
            egress: None,
            searxng_available: Mutex::new(None),
            handlers: handlers(),
        }
    }

    /// Under the operator's egress policy (a tool call with an active policy).
    #[must_use]
    pub fn with_egress(mut self, judge: Arc<dyn EgressJudge>) -> Self {
        self.egress = Some(judge);
        self
    }

    /// `shutdown`: closes the shared browser.
    pub async fn shutdown(&self) {
        self.browser.shutdown().await;
    }

    async fn search(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let query = args.get("query");
        let max = or_default(args.get("max_results"), 10.0);
        let available = self.searxng_available.lock().map_or(None, |a| *a);
        if available != Some(false) {
            let outcome = self.search_via_searxng(query, &max).await;
            if let Ok(mut a) = self.searxng_available.lock() {
                *a = Some(outcome.is_ok());
            }
            match outcome {
                Ok(v) => return Ok(v),
                Err(err) => tracing::info!(
                    %err,
                    "SearXNG unavailable, falling back to browser-based search"
                ),
            }
        }
        let q = query.map_or_else(|| "undefined".into(), js_string);
        match self
            .search_via_browser(Engine::Google, query, &q, &max, ctx)
            .await
        {
            Ok(v) => return Ok(v),
            Err(err) => {
                tracing::warn!(error = %err, query = %q, "Google search failed, trying DuckDuckGo");
            }
        }
        self.search_via_browser(Engine::DuckDuckGo, query, &q, &max, ctx)
            .await
            .map_err(|err| {
                tracing::error!(error = %err, query = %q, "All browser search methods failed");
                ToolError::Failed(format!("Web search failed: {err}"))
            })
    }

    async fn search_via_searxng(
        &self,
        query: Option<&Value>,
        max: &Value,
    ) -> Result<Value, String> {
        let q = query.map_or_else(|| "undefined".into(), js_string);
        let params = searxng_params(&q, self.config.searxng_engines.as_deref());
        let url = format!("{}/search?{params}", self.config.searxng_url);
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .map_err(|e| e.to_string())?;
        // The 5 s abort covers the response head only, as Node clears it there.
        let response = tokio::time::timeout(Duration::from_secs(5), client.get(&url).send())
            .await
            .map_err(|_| "This operation was aborted".to_owned())?
            .map_err(|_| "fetch failed".to_owned())?;
        if !response.status().is_success() {
            return Err(format!("SearXNG returned {}", response.status().as_u16()));
        }
        let data: Value = response.json().await.map_err(|e| e.to_string())?;
        searxng_answer(query, &data, max)
    }

    async fn search_via_browser(
        &self,
        engine: Engine,
        query: Option<&Value>,
        q: &str,
        max: &Value,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        let (page, cid, _) = self
            .browser
            .scratch_page(ctx, self.egress.as_ref())
            .await
            .map_err(|e| e.message().to_owned())?;
        let outcome = async {
            dress(&page).await?;
            let url = match engine {
                Engine::Google => format!(
                    "https://www.google.com/search?q={}&num={}&hl=en",
                    js::encode_uri_component(q),
                    js_string(max)
                ),
                Engine::DuckDuckGo => format!(
                    "https://html.duckduckgo.com/html/?q={}",
                    js::encode_uri_component(q)
                ),
            };
            crate::browser::goto(&page, &url, GOTO_TIMEOUT_MS).await?;
            if engine == Engine::Google
                && let Err(err) =
                    wait_state(&page, "#search", "visible", 5000, "page.waitForSelector").await
            {
                tracing::error!(err = %err, "background task failed in index");
            }
            let script = match engine {
                Engine::Google => GOOGLE_RESULTS,
                Engine::DuckDuckGo => DUCKDUCKGO_RESULTS,
            };
            let results = crate::browser::js(&page, script, vec![max.clone()]).await?;
            let count = results.as_array().map_or(0, Vec::len);
            let (name, method) = match engine {
                Engine::Google => ("Google", "google"),
                Engine::DuckDuckGo => ("DuckDuckGo", "duckduckgo"),
            };
            if count == 0 {
                return Err(format!("No results extracted from {name}"));
            }
            tracing::debug!(query = %q, count, method, "Search completed");
            let mut out = Map::new();
            if let Some(query) = query {
                out.insert("query".into(), query.clone());
            }
            out.insert("resultCount".into(), json!(count));
            out.insert("results".into(), results);
            out.insert("method".into(), json!(method));
            Ok(Value::Object(out))
        }
        .await;
        self.browser.release(page, cid).await;
        outcome
    }

    async fn fetch_page(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let url = args
            .get("url")
            .map_or_else(|| "undefined".into(), js_string);
        let max = or_default(args.get("max_length"), 10_000.0);
        // `precheckEgressUrl` / `enforceEgressForUrl`, judged by name.
        if let Some(judge) = &self.egress
            && let Some(target) = egress_target_of(&url)
            && let Some(d) = judge.refuses(ctx, &target)
        {
            return Err(egress_denied(
                judge.as_ref(),
                ctx,
                ID,
                &d.host,
                target.port,
                target.scheme,
                &d.rule,
            ));
        }
        let host = self.browser.host();
        let resolve = |name: String| {
            let host = host.clone();
            async move { host.resolve(name).await }
        };
        if let Err(reason) = validate_external_url_with(&url, &resolve, host.private_ip()).await {
            return Ok(json!({ "error": format!("URL blocked: {reason}") }));
        }
        let (page, cid, proxied) = self.browser.scratch_page(ctx, self.egress.as_ref()).await?;
        let outcome = self.read_page(&page, &url, &max, proxied, ctx).await;
        self.browser.release(page, cid).await;
        outcome.map_err(|err| {
            tracing::error!(%err, url, "Browser page fetch failed");
            ToolError::Failed(format!("Failed to fetch page: {err}"))
        })
    }

    /// The `try` body of `fetchPage`: the answer, or what it throws.
    async fn read_page(
        &self,
        page: &Page,
        url: &str,
        max: &Value,
        proxied: bool,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        dress(page).await?;
        let private_ip = self.browser.host().private_ip();
        if let Some(reason) = judge_navigation(page, url, proxied, private_ip, GOTO_TIMEOUT_MS)
            .await
            .map_err(|e| e.message().to_owned())?
        {
            return Ok(json!({ "error": format!("URL blocked: {reason}") }));
        }
        wait_network_idle(page, Duration::from_secs(3)).await;
        tokio::time::sleep(Duration::from_millis(500)).await;

        let mut text = page_text(page).await?;
        let mut source_url = None;
        let mut extraction_warning = None;
        if js::utf16_len(js::trim(&text)) < 80 {
            let html = crate::browser::js(page, CONTENT, vec![])
                .await
                .map(|v| v.as_str().unwrap_or_default().to_owned())?;
            let at = url_of(page).await.map_err(|e| e.message().to_owned())?;
            if let Some(schema) = api_document_url(&html, &at) {
                match self.fetch_api_document(&schema, ctx).await {
                    Ok(doc) => {
                        text = doc;
                        source_url = Some(schema);
                    }
                    Err(err) => {
                        extraction_warning = Some(format!(
                            "The API documentation UI did not render; its linked schema could not be read: {err}"
                        ));
                    }
                }
            }
        }

        let collapsed = collapse_newlines(&text);
        let trimmed = js_slice(js::trim(&collapsed), max);
        let title = title_of(page).await.map_err(|e| e.message().to_owned())?;
        let length = js::utf16_len(&trimmed);
        let warning = if length == 0 {
            Some(extraction_warning.unwrap_or_else(|| "Page rendered no extractable text (JS-heavy SPA, empty render, or bot-wall). This is NOT confirmation the information is absent — try another source.".into()))
        } else if length < 800 && bot_wall(&text) {
            Some("Page looks like a bot-wall / CAPTCHA / \"enable JavaScript\" interstitial, not real content — treat this text as unreliable and try another source.".into())
        } else {
            extraction_warning
        };
        tracing::debug!(url, length, ?warning, "Page fetched via browser");

        let mut out = Map::new();
        out.insert("url".into(), json!(url));
        out.insert("title".into(), json!(title));
        out.insert("textLength".into(), json!(length));
        out.insert("text".into(), json!(trimmed));
        if let Some(source) = source_url {
            out.insert("sourceUrl".into(), json!(source));
            out.insert("extraction".into(), json!("linked-openapi-schema"));
        }
        if let Some(w) = warning {
            out.insert("warning".into(), json!(w));
        }
        Ok(Value::Object(out))
    }

    /// `fetchApiDocument`: the linked schema through the SSRF guard (and,
    /// inside a tool call, the egress policy), at most 2 MiB in 10 s.
    async fn fetch_api_document(&self, url: &str, ctx: &ToolContext) -> Result<String, String> {
        // The policy judges every hop, redirects included, as `fetchGuarded`.
        let egress = |hop: &str, addresses: Option<&[std::net::IpAddr]>| {
            let (Some(judge), Some(target)) = (&self.egress, egress_target_of(hop)) else {
                return Ok(());
            };
            let addresses: Option<Vec<String>> = addresses
                .filter(|a| !a.is_empty())
                .map(|a| a.iter().map(ToString::to_string).collect());
            let refused = judge.refuses_resolved(ctx, &target, addresses.as_deref());
            refused.map_or(Ok(()), |d| {
                let err = egress_denied(
                    judge.as_ref(),
                    ctx,
                    ID,
                    &d.host,
                    target.port,
                    target.scheme,
                    &d.rule,
                );
                Err(err.message().to_owned())
            })
        };
        let host = self.browser.host();
        let resolve = |name: String| {
            let host = host.clone();
            async move { host.resolve(name).await }
        };
        let get = Request {
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
        };
        let read = async {
            let mut res =
                fetch_guarded_response_with(url, &get, 5, &resolve, host.private_ip(), &egress)
                    .await?;
            if !res.status().is_success() {
                return Err(format!("API schema HTTP {}", res.status().as_u16()));
            }
            let mut body = Vec::new();
            while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
                body.extend_from_slice(&chunk);
                if body.len() > MAX_SCHEMA_BYTES {
                    return Err("API schema exceeds 2 MiB".into());
                }
            }
            Ok(String::from_utf8_lossy(&body).into_owned())
        };
        let text = tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .map_err(|_| "The operation was aborted due to timeout".to_owned())??;
        if !is_openapi(&text) {
            return Err("Linked document is not an OpenAPI schema".into());
        }
        Ok(text)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Engine {
    Google,
    DuckDuckGo,
}

impl<H: BrowserHost> ToolGroup for WebSearch<H> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        const P: &[Permission] = &[
            Permission {
                action: "search",
                description: "Search the web via SearXNG or DuckDuckGo/Google and return result titles, URLs, and snippets",
                default_level: Level::Allow,
                dangerous: false,
            },
            Permission {
                action: "fetch",
                description: "Fetch and extract text content from web pages using a headless browser",
                default_level: Level::Allow,
                dangerous: false,
            },
        ];
        P
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let rt =
            tokio::runtime::Handle::try_current().map_err(|e| ToolError::Failed(e.to_string()))?;
        match name {
            "search" => rt.block_on(self.search(args, ctx)),
            "fetch_page" => rt.block_on(self.fetch_page(args, ctx)),
            _ => Err(ToolError::Failed(format!(
                "Unknown websearch handler {name}"
            ))),
        }
    }
}

fn handlers() -> Vec<Handler> {
    vec![
        Handler {
            name: "search",
            description: "Search the web for information. Returns a list of results with titles, URLs, and snippets.",
            parameters: parameter_schema(&[
                ("query", "string", "Search query", true, None),
                (
                    "max_results",
                    "number",
                    "Maximum results to return (default: 10)",
                    false,
                    None,
                ),
            ]),
            permission_action: "search",
        },
        Handler {
            name: "fetch_page",
            description: "Fetch a web page and extract its text content. Uses a real browser for JavaScript-rendered pages.",
            parameters: parameter_schema(&[
                ("url", "string", "URL to fetch", true, None),
                (
                    "max_length",
                    "number",
                    "Maximum text length to return (default: 10000)",
                    false,
                    None,
                ),
            ]),
            permission_action: "fetch",
        },
    ]
}

/// `(args[key] as number) || fallback`.
fn or_default(v: Option<&Value>, fallback: f64) -> Value {
    match v {
        Some(v) if truthy(Some(v)) => v.clone(),
        _ => js::number(fallback),
    }
}

/// `ToNumber` of the values a call carries; `None` is `NaN`.
fn to_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => js::string_to_number(s),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Null => Some(0.0),
        Value::Array(a) if a.is_empty() => Some(0.0),
        Value::Array(a) if a.len() == 1 => to_number(&Value::String(js_string(&a[0]))),
        _ => None,
    }
}

/// The `end` of `x.slice(0, end)` for a list or string of `len` items.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn slice_end(end: &Value, len: usize) -> usize {
    let n = to_number(end).unwrap_or(0.0).trunc();
    let n = if n.is_nan() { 0.0 } else { n };
    let len_f = len as f64;
    let at = if n < 0.0 {
        (len_f + n).max(0.0)
    } else {
        n.min(len_f)
    };
    at as usize
}

/// `s.slice(0, end)` in UTF-16 units. A cut inside a surrogate pair leaves
/// U+FFFD where Node keeps the lone half: same length, and the character
/// Node's own UTF-8 encoding of that string carries (as `spill::js_head`).
fn js_slice(s: &str, end: &Value) -> String {
    let n = slice_end(end, js::utf16_len(s));
    String::from_utf16_lossy(&s.encode_utf16().take(n).collect::<Vec<u16>>())
}

/// `buildSearxngParams`: an allowlist is sent alone, never with
/// `categories` (`SearXNG` unions the two, so it could only add engines).
fn searxng_params(query: &str, engines: Option<&str>) -> String {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", query).append_pair("format", "json");
    match engines {
        Some(e) => params.append_pair("engines", e),
        None => params.append_pair("categories", "general"),
    };
    params.finish()
}

/// The answer of `searchViaSearxng` for a parsed body, or what it throws.
fn searxng_answer(query: Option<&Value>, data: &Value, max: &Value) -> Result<Value, String> {
    let property = |v: &Value, key: &str| -> Result<Option<Value>, String> {
        match v {
            Value::Null => Err(format!("Cannot read properties of null (reading '{key}')")),
            Value::Object(o) => Ok(o.get(key).cloned()),
            _ => Ok(None),
        }
    };
    let raw = property(data, "results")?;
    let list = match raw {
        Some(Value::Array(a)) => a,
        Some(v) if truthy(Some(&v)) => {
            return Err("(data.results || []).slice is not a function".into());
        }
        _ => Vec::new(),
    };
    let end = slice_end(max, list.len());
    let mut results = Vec::new();
    for r in &list[..end] {
        let mut item = Map::new();
        if let Some(t) = property(r, "title")? {
            item.insert("title".into(), t);
        }
        if let Some(u) = property(r, "url")? {
            item.insert("url".into(), u);
        }
        let content = property(r, "content")?.filter(|c| truthy(Some(c)));
        item.insert("snippet".into(), content.unwrap_or_else(|| json!("")));
        results.push(Value::Object(item));
    }
    // HTTP 200, no results and dead engines: an infra failure, not an answer.
    let unresponsive = match property(data, "unresponsive_engines")? {
        Some(Value::Array(a)) => a.len(),
        Some(Value::String(s)) => js::utf16_len(&s),
        _ => 0,
    };
    if results.is_empty() && unresponsive > 0 {
        return Err(format!(
            "SearXNG returned no results and {unresponsive} engine(s) are unresponsive — treating as infra failure"
        ));
    }
    let mut out = Map::new();
    if let Some(query) = query {
        out.insert("query".into(), query.clone());
    }
    out.insert("resultCount".into(), json!(results.len()));
    out.insert("results".into(), Value::Array(results));
    Ok(Value::Object(out))
}

/// The context options of `createBrowserContext`: user agent, locale and
/// request headers.
async fn dress(page: &Page) -> Result<(), String> {
    let mut ua = SetUserAgentOverrideParams::new(USER_AGENT);
    ua.accept_language = Some("en-US".into());
    page.execute(ua).await.map_err(|e| e.to_string())?;
    let headers = json!({
        "Accept": "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,*/*;q=0.8",
        "Accept-Language": "en-US,en;q=0.9",
        "Accept-Encoding": "gzip, deflate, br",
        "Sec-Fetch-Dest": "document",
        "Sec-Fetch-Mode": "navigate",
        "Sec-Fetch-Site": "none",
        "Sec-Fetch-User": "?1",
        "Upgrade-Insecure-Requests": "1",
    });
    page.execute(SetExtraHttpHeadersParams::new(Headers::new(headers)))
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// `waitForLoadState('networkidle', { timeout })`, errors ignored.
// ponytail: idle = the document loaded and no new resource entry for 500 ms
// (Playwright counts open connections). Track CDP request events if a page
// type shows the difference.
async fn wait_network_idle(page: &Page, cap: Duration) {
    const PROBE: &str = "() => document.readyState === 'complete' ? performance.getEntriesByType('resource').length : -1";
    let start = Instant::now();
    let mut last = (-1_i64, Instant::now());
    while start.elapsed() < cap {
        let n = crate::browser::js(page, PROBE, vec![])
            .await
            .ok()
            .and_then(|v| v.as_i64())
            .unwrap_or(-1);
        if n < 0 || n != last.0 {
            last = (n, Instant::now());
        } else if last.1.elapsed() >= Duration::from_millis(500) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// `extractPageText`, on a clone so a still-rendering SPA is left intact.
async fn page_text(page: &Page) -> Result<String, String> {
    crate::browser::js(page, EXTRACT_TEXT, vec![])
        .await
        .map(|v| v.as_str().unwrap_or_default().to_owned())
}

const EXTRACT_TEXT: &str = r#"function extractPageText() {
  const body = document.body?.cloneNode(true);
  if (!body) return '';
  body.querySelectorAll('script, style, nav, header, footer, iframe, .cookie-banner, #cookie-consent')
    .forEach(el => el.remove());
  body.querySelectorAll('br, p, div, section, article, li, tr, h1, h2, h3, h4, pre').forEach(el => el.append('\n'));
  const candidates = [...body.querySelectorAll('main, article, [role="main"], .content, #content'), body];
  for (const target of candidates) {
    const text = (target.textContent || '').trim();
    if (text) return text;
  }
  return '';
}"#;

const GOOGLE_RESULTS: &str = r#"(max) => {
  const items = [];
  const resultDivs = Array.from(document.querySelectorAll('#search .g'));
  for (const div of resultDivs) {
    if (items.length >= max) break;
    const linkEl = div.querySelector('a[href^="http"]');
    const titleEl = div.querySelector('h3');
    const snippetParts = Array.from(div.querySelectorAll('span'))
      .filter(s => s.textContent && s.textContent.length > 40)
      .map(s => s.textContent?.trim() || '');
    if (linkEl && titleEl) {
      items.push({ title: titleEl.textContent?.trim() || '', url: linkEl.href, snippet: snippetParts[0] || '' });
    }
  }
  return items;
}"#;

const DUCKDUCKGO_RESULTS: &str = r"(max) => {
  const items = [];
  const resultElements = Array.from(document.querySelectorAll('.result'));
  for (const el of resultElements) {
    if (items.length >= max) break;
    const linkEl = el.querySelector('.result__a');
    const snippetEl = el.querySelector('.result__snippet');
    if (linkEl) {
      let url = linkEl.href;
      try {
        const decoded = new URL(url);
        const uddg = decoded.searchParams.get('uddg');
        if (uddg) url = decodeURIComponent(uddg);
      } catch { /* use original */ }
      items.push({ title: linkEl.textContent?.trim() || '', url, snippet: snippetEl?.textContent?.trim() || '' });
    }
  }
  return items;
}";

/// `text.replace(/\n{3,}/g, '\n\n')`.
fn collapse_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = 0;
    for c in text.chars() {
        if c == '\n' {
            run += 1;
            if run <= 2 {
                out.push(c);
            }
        } else {
            run = 0;
            out.push(c);
        }
    }
    out
}

fn regex(pattern: &str, flags: &str) -> Option<regress::Regex> {
    regress::Regex::with_flags(pattern, flags).ok()
}

/// An interstitial signature in the first 2000 characters.
fn bot_wall(text: &str) -> bool {
    let head = &text[..js::utf16_to_byte(text, 2000)];
    regex(
        r"enable javascript|verify (you'?re|that you'?re|you are).*(human|robot)|are you a robot|complete the captcha|access denied|just a moment",
        "i",
    )
    .is_some_and(|r| r.find(head).is_some())
}

/// `apiDocumentUrl`: only a literal schema reference a Swagger UI or `ReDoc`
/// page publishes, resolved against the page's final URL.
fn api_document_url(html: &str, page_url: &str) -> Option<String> {
    regex(r"SwaggerUIBundle|<redoc\b", "i")?.find(html)?;
    let m = regex(
        r#"\b(?:url\s*:\s*|spec-url\s*=\s*)["']([^"'<>\s]+\.(?:yaml|yml|json)(?:\?[^"'<>\s]*)?)["']"#,
        "i",
    )?
    .find(html)?;
    let reference = &html[m.group(1)?];
    let url = url::Url::parse(page_url).ok()?.join(reference).ok()?;
    (["https", "http"].contains(&url.scheme())
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.to_string())
}

/// The schema check of `fetchApiDocument`.
fn is_openapi(text: &str) -> bool {
    regex(
        r#"(?:"(?:openapi|swagger)"\s*:|^\s*(?:openapi|swagger)\s*:)"#,
        "m",
    )
    .is_some_and(|r| r.find(text).is_some())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn searxng_params_follow_node() {
        // No allowlist: the instance picks the general category.
        assert_eq!(
            searxng_params("dog friendly Chiemsee", None),
            "q=dog+friendly+Chiemsee&format=json&categories=general"
        );
        // An allowlist alone (with categories it would not restrict), spaces as `+`.
        assert_eq!(
            searxng_params("q", Some("google cse,duckduckgo")),
            "q=q&format=json&engines=google+cse%2Cduckduckgo"
        );
    }

    #[test]
    fn schema_links_follow_node() {
        let at = "https://example.com/docs";
        assert_eq!(
            api_document_url(r#"SwaggerUIBundle({ url: "/openapi.yaml" })"#, at).as_deref(),
            Some("https://example.com/openapi.yaml")
        );
        assert_eq!(
            api_document_url(
                r#"<redoc spec-url="schema.json"></redoc>"#,
                "https://example.com/api/docs"
            )
            .as_deref(),
            Some("https://example.com/api/schema.json")
        );
        assert_eq!(api_document_url(r#"url: "/openapi.yaml""#, at), None);
        assert_eq!(
            api_document_url(r#"SwaggerUIBundle({ url: "file:///secret.json" })"#, at),
            None
        );
        assert!(is_openapi("openapi: 3.0.0\npaths: {}"));
        assert!(is_openapi("x\n  swagger: '2.0'"));
        assert!(!is_openapi("<html>Sign in</html>"));
    }

    #[test]
    fn text_shaping_follows_node() {
        assert_eq!(
            collapse_newlines("a\n\n\n\nb\n\nc\n\n\n"),
            "a\n\nb\n\nc\n\n"
        );
        assert_eq!(js_slice("h\u{e9}llo", &json!(2)), "h\u{e9}");
        assert_eq!(js_slice("hello", &json!(-1)), "hell");
        assert_eq!(js_slice("hello", &json!("3")), "hel");
        assert!(bot_wall("Just a moment..."));
        assert!(bot_wall("Please verify you are a human"));
        assert!(!bot_wall("An article about javascript"));
        assert_eq!(or_default(Some(&json!(0)), 10.0), json!(10));
        assert_eq!(or_default(None, 10_000.0), json!(10000));
    }

    #[test]
    fn searxng_answers_follow_node() {
        let q = json!("q");
        let data = json!({ "results": [
            { "title": "A", "url": "https://a", "content": "x" },
            { "title": "B", "url": "https://b", "content": "" },
            { "url": "https://c" },
        ] });
        assert_eq!(
            searxng_answer(Some(&q), &data, &json!(2)).unwrap(),
            json!({ "query": "q", "resultCount": 2, "results": [
                { "title": "A", "url": "https://a", "snippet": "x" },
                { "title": "B", "url": "https://b", "snippet": "" },
            ] })
        );
        assert!(
            searxng_answer(
                Some(&q),
                &json!({ "results": [], "unresponsive_engines": [["bing", "timeout"]] }),
                &json!(10)
            )
            .is_err()
        );
        assert_eq!(
            searxng_answer(Some(&q), &json!({}), &json!(10)).unwrap(),
            json!({ "query": "q", "resultCount": 0, "results": [] })
        );
        assert!(searxng_answer(Some(&q), &Value::Null, &json!(10)).is_err());
        assert!(searxng_answer(Some(&q), &json!({ "results": [null] }), &json!(10)).is_err());
    }

    /// A Swagger UI page linking `reference`, as `apiDocumentUrl` sees it.
    fn swagger(reference: &str) -> String {
        format!(r#"SwaggerUIBundle({{ url: "{reference}" }})"#)
    }

    #[test]
    fn schema_links_refuse_credentials_and_non_http_schemes() {
        // Expected values recorded from Node `apiDocumentUrl` (page-content.ts).
        let at = "https://example.com/a/b/docs";
        for reference in [
            "https://user:pw@evil.test/x.json",
            "https://user@evil.test/x.json",
            "https://:pw@evil.test/x.json",
            "ftp://h/x.json",
            "data:,x.json",
            "javascript:x.json",
            "file:///etc/x.json",
            // Malformed: `new URL` throws, Node returns undefined.
            "http://[bad/x.json",
            // Not a schema extension.
            "spec.txt",
        ] {
            assert_eq!(
                api_document_url(&swagger(reference), at),
                None,
                "{reference}"
            );
        }
        // An unparsable page URL resolves nothing.
        assert_eq!(api_document_url(&swagger("x.json"), "not a url"), None);
        // No Swagger UI / ReDoc marker, or a near-miss tag name.
        assert_eq!(
            api_document_url(r#"<redocly spec-url="s.yml">"#, "http://h/p/"),
            None
        );
        // Unquoted and whitespace-broken references are not matched.
        assert_eq!(
            api_document_url("SwaggerUIBundle({ url: /openapi.json })", at),
            None
        );
        assert_eq!(
            api_document_url(r#"SwaggerUIBundle({ url: "/open api.json" })"#, at),
            None
        );
    }

    #[test]
    fn schema_links_resolve_relative_references_like_node() {
        let at = "https://example.com/a/b/docs";
        for (reference, expected) in [
            ("../spec.json", "https://example.com/a/spec.json"),
            (
                "./v1/openapi.yml?v=2&x=1",
                "https://example.com/a/b/v1/openapi.yml?v=2&x=1",
            ),
            ("/root.json", "https://example.com/root.json"),
            // Protocol-relative and backslash forms leave the page's host
            // (WHATWG parsing); the SSRF guard of `fetch_api_document` judges them.
            ("//other.test/x.json", "https://other.test/x.json"),
            (r"\\evil.test\x.json", "https://evil.test/x.json"),
            // Scheme and host are normalised, the path keeps its case.
            ("HTTP://Example.COM/X.JSON", "http://example.com/X.JSON"),
            ("http://10.0.0.1:8080/s.yaml", "http://10.0.0.1:8080/s.yaml"),
        ] {
            assert_eq!(
                api_document_url(&swagger(reference), at).as_deref(),
                Some(expected),
                "{reference}"
            );
        }
        // Markers and attributes match case-insensitively; the first reference wins.
        assert_eq!(
            api_document_url("<REDOC SPEC-URL='s.yml'>", "http://h/p/").as_deref(),
            Some("http://h/p/s.yml")
        );
        assert_eq!(
            api_document_url(
                r#"SwaggerUIBundle({ url: "a.json", }) url: "b.json""#,
                "http://h/p/"
            )
            .as_deref(),
            Some("http://h/p/a.json")
        );
    }

    #[test]
    fn bot_wall_reads_the_first_2000_utf16_units() {
        let sig = "just a moment"; // 13 units
        // Ends exactly at unit 2000: inside the window.
        assert!(bot_wall(&format!("{}{sig}", "x".repeat(1987))));
        // One unit later its last letter falls outside.
        assert!(!bot_wall(&format!("{}{sig}", "x".repeat(1988))));
        // Astral characters count two units each, as in `text.slice(0, 2000)`.
        assert!(bot_wall(&format!("{}{sig}", "\u{1F600}".repeat(993))));
        assert!(!bot_wall(&format!("{}{sig}", "\u{1F600}".repeat(994))));
        // A cut inside a surrogate pair neither panics nor matches.
        let split = format!("a{}", "\u{1F600}".repeat(1000));
        assert!(!bot_wall(&split));
        // Shorter than the window, and empty.
        assert!(bot_wall("ACCESS DENIED"));
        assert!(bot_wall("verify that you're not a robot"));
        assert!(!bot_wall(""));
    }

    #[test]
    fn result_slicing_follows_js_slice() {
        // Expected values recorded from Node `[1, 2, 3].slice(0, max)`.
        for (max, end) in [
            (json!(0), 0),
            (json!(-1), 2),
            (json!(-100), 0),
            (json!(1_000_000_000), 3),
            (json!(2.7), 2),
            (json!(-1.5), 2),
            (json!("abc"), 0),
            (json!("Infinity"), 3),
            (json!("-Infinity"), 0),
            (json!(null), 0),
            (json!(true), 1),
            (json!([2]), 2),
            (json!({}), 0),
            (json!(""), 0),
            (json!(" 2 "), 2),
            (json!("0x2"), 2),
        ] {
            assert_eq!(slice_end(&max, 3), end, "{max}");
        }
        // Falsy `max_results` takes the default before slicing; truthy invalid stays.
        assert_eq!(or_default(Some(&json!("")), 10.0), json!(10));
        assert_eq!(or_default(Some(&json!(null)), 10.0), json!(10));
        assert_eq!(or_default(Some(&json!("abc")), 10.0), json!("abc"));
        assert_eq!(or_default(Some(&json!(-1)), 10.0), json!(-1));

        let data = json!({ "results": [
            { "title": "A" }, { "title": "B" }, { "title": "C" },
        ] });
        let count = |max: Value| {
            searxng_answer(None, &data, &max).unwrap()["resultCount"]
                .as_u64()
                .unwrap()
        };
        assert_eq!(count(json!(0)), 0);
        assert_eq!(count(json!(-1)), 2);
        assert_eq!(count(json!(99)), 3);
        assert_eq!(count(json!("abc")), 0);
        // No query argument: Node's `query: undefined` drops out of the JSON.
        assert_eq!(
            searxng_answer(None, &data, &json!(1)).unwrap(),
            json!({ "resultCount": 1, "results": [{ "title": "A", "snippet": "" }] })
        );
        // `max_length` slices text the same way.
        assert_eq!(js_slice("hello", &json!(0)), "");
        assert_eq!(js_slice("hello", &json!(-99)), "");
        assert_eq!(js_slice("hello", &json!(1e12)), "hello");
        // Cut on a code-point boundary: 3 units = "a" + the full pair.
        assert_eq!(js_slice("a\u{1F600}b", &json!(3)), "a\u{1F600}");
    }

    /// Node `"a😀b".slice(0, 2)` is `"a\ud83d"`, length 2. Rust keeps the
    /// length and puts U+FFFD for the lone half, the character Node's UTF-8
    /// encoding of that string carries (`Buffer.from("a\ud83d")` is
    /// `61 ef bf bd`). `textLength` is therefore Node's, never above `max_length`.
    #[test]
    fn surrogate_split_keeps_node_length() {
        let cut = js_slice("a\u{1F600}b", &json!(2));
        assert_eq!(cut, "a\u{FFFD}");
        assert_eq!(js::utf16_len(&cut), 2);
        assert_eq!(cut.as_bytes(), [0x61, 0xef, 0xbf, 0xbd]);
        // A low half at the start of the cut, as `"😀b".slice(0, 1)`.
        assert_eq!(js_slice("\u{1F600}b", &json!(1)), "\u{FFFD}");
    }

    #[test]
    fn malformed_searxng_bodies_fail_like_node() {
        let err = |data: Value| searxng_answer(None, &data, &json!(10)).unwrap_err();
        let ok = |data: Value| searxng_answer(None, &data, &json!(10)).unwrap();
        let empty = json!({ "resultCount": 0, "results": [] });

        assert_eq!(
            err(Value::Null),
            "Cannot read properties of null (reading 'results')"
        );
        assert_eq!(
            err(json!({ "results": [null] })),
            "Cannot read properties of null (reading 'title')"
        );
        for results in [json!(5), json!({}), json!(true)] {
            assert_eq!(
                err(json!({ "results": results })),
                "(data.results || []).slice is not a function"
            );
        }
        // Node slices the string, then fails on `.map` (message differs, still a throw).
        assert!(searxng_answer(None, &json!({ "results": "x" }), &json!(10)).is_err());
        // Falsy `results` and non-object bodies are an empty answer.
        for data in [
            json!({ "results": false }),
            json!({ "results": 0 }),
            json!({ "results": "" }),
            json!({ "results": null }),
            json!([]),
            json!("str"),
            json!(42),
        ] {
            assert_eq!(ok(data.clone()), empty, "{data}");
        }
        // Non-object entries carry only an empty snippet; falsy content is "".
        assert_eq!(
            ok(json!({ "results": ["s", 7] })),
            json!({ "resultCount": 2, "results": [{ "snippet": "" }, { "snippet": "" }] })
        );
        assert_eq!(
            ok(json!({ "results": [{ "title": null, "url": 1, "content": 0 }] })),
            json!({ "resultCount": 1, "results": [{ "title": null, "url": 1, "snippet": "" }] })
        );
        // `unresponsive_engines`: only a length > 0 with no results is an infra failure.
        assert_eq!(
            err(json!({ "results": [], "unresponsive_engines": "ab" })),
            "SearXNG returned no results and 2 engine(s) are unresponsive — treating as infra failure"
        );
        for engines in [json!({}), json!(3), json!(null), json!([])] {
            assert_eq!(
                ok(json!({ "results": [], "unresponsive_engines": engines })),
                empty
            );
        }
        assert_eq!(
            ok(json!({ "results": [{ "title": "A" }], "unresponsive_engines": ["x"] }))["resultCount"],
            json!(1)
        );
    }

    /// Observational only: prints timings, never fails on wall time.
    #[test]
    fn parsing_flow_microbenchmark() {
        use std::hint::black_box;
        const N: u32 = 50;
        let results: Vec<Value> = (0..200)
            .map(|i| json!({ "title": format!("T{i}"), "url": format!("https://r{i}.test/"), "content": "c".repeat(200) }))
            .collect();
        let data = json!({ "results": results, "unresponsive_engines": [] });
        let html = format!(
            "<html>{}<script>SwaggerUIBundle({{ url: \"/v1/openapi.json\" }})</script></html>",
            "<div>filler</div>".repeat(2_000)
        );
        let text = format!(
            "{}\n\n\n\n{}",
            "lorem ipsum ".repeat(500),
            "\u{1F600}".repeat(500)
        );
        let time = |stage: &str, f: &dyn Fn()| {
            let start = Instant::now();
            for _ in 0..N {
                f();
            }
            let spent = start.elapsed();
            eprintln!(
                "websearch {stage}: {N} iterations in {spent:?} ({:?}/iteration)",
                spent / N
            );
        };
        time("searxng_answer", &|| {
            let answer = searxng_answer(None, black_box(&data), &json!(10)).unwrap();
            assert_eq!(answer["resultCount"], json!(10));
        });
        time("api_document_url", &|| {
            assert!(api_document_url(black_box(&html), "https://example.com/docs").is_some());
        });
        time("text shaping + bot_wall", &|| {
            let shaped = js_slice(
                js::trim(&collapse_newlines(black_box(&text))),
                &json!(10_000),
            );
            assert!(!bot_wall(&shaped));
        });
    }
}
