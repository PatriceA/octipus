//! `visual` (src/tools/visual/index.ts, src/visual/analyzer.ts and the parts
//! of src/visual/screenshot.ts it uses): capture web pages and have a vision
//! model analyze or compare them.
//!
//! Capture is the `browser` group's Chromium ([`Browser`]): a page in a
//! context of its own at Node's 1920×1080 viewport, routed through its own
//! egress proxy under the operator's policy. Without a Chromium (Node: the
//! Playwright browsers are not installed) the connected browser extension
//! ([`BrowserBridge`]) captures instead, unless the policy requires
//! enforcement: the extension's own traffic is not judged.
//!
//! The model is `resolveMedia('see')`'s row ([`resolve_see`]); the call is
//! `getLiteLLMClient().complete`, which is not native yet: the
//! [`VisualHost`] supplies it. Analyses are the model's JSON answer, parsed
//! as Node's analyzer does.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
use chromiumoxide::cdp::browser_protocol::network::{
    EventLoadingFailed, EventLoadingFinished, EventRequestWillBeSent, RequestId,
};
use chromiumoxide::cdp::browser_protocol::page::Viewport as Clip;
use futures_util::StreamExt as _;
use octipus_models::image_lane::ModelRow;
use octipus_models::ssrf::validate_external_url_with;
use octipus_models::vision::{VisionHost, resolve_see};
use serde_json::{Map, Value, json};

use crate::browser::{
    Browser, BrowserHost, capture, egress_target_of, goto, js, judge_navigation, url_of,
};
use crate::browser_ext::BrowserBridge;
use crate::git::{EgressJudge, egress_denied, js_string};
use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "visual";
/// `ScreenshotCapture`'s context viewport.
const VIEWPORT: (u32, u32) = (1920, 1080);
const NAV_TIMEOUT_MS: u64 = 30_000;
/// `sendCommand`'s default timeout.
const BRIDGE_TIMEOUT: Duration = Duration::from_secs(30);
/// The extension's screenshot does not wait for the load.
const EXT_SETTLE: Duration = Duration::from_millis(1200);
/// Playwright's `networkidle`: no request in flight for 500 ms after the load.
const NETWORK_IDLE: Duration = Duration::from_millis(500);

const PERMISSIONS: &[Permission] = &[Permission {
    action: "analyze",
    description: "Capture and visually analyze a web page",
    default_level: Level::Allow,
    dangerous: false,
}];

const ANALYZE_SYSTEM: &str = r#"You are a UI/UX expert analyzing web application screenshots.
Provide detailed analysis including:
1. Overall description of the UI
2. Identified elements and their purposes
3. Any visual or functional issues
4. Accessibility concerns
5. Improvement suggestions

Respond in JSON format with this structure:
{
  "description": "Overall description",
  "elements": [{"selector": "css selector", "description": "what it is", "purpose": "what it does", "state": "normal|error|disabled|loading|hidden"}],
  "issues": [{"type": "error|warning|info", "category": "visual|functional|accessibility|performance", "description": "issue description", "selector": "affected element", "suggestion": "how to fix"}],
  "suggestions": ["improvement suggestions"],
  "accessibility": {"score": 0-100, "issues": [{"type": "issue type", "description": "description", "wcagLevel": "A|AA|AAA"}]}
}"#;

const COMPARE_SYSTEM: &str = r#"You are a visual regression testing expert comparing two screenshots.
Identify differences between the images and assess their impact.

Respond in JSON format:
{
  "similarity": 0-100,
  "differences": [{"region": {"x": 0, "y": 0, "width": 100, "height": 100}, "description": "what changed", "severity": "major|minor|cosmetic"}],
  "summary": "brief summary of changes"
}"#;

/// What the group asks of the install beyond `resolveMedia('see')`'s rows.
pub trait VisualHost: VisionHost {
    /// `getLiteLLMClient().complete({ model, messages, temperature })` for the
    /// caller's conversation: the answer's `content`.
    ///
    /// # Errors
    /// What the completion throws (its message), or the protection refusal.
    fn complete(
        &self,
        row: &ModelRow,
        ctx: &ToolContext,
        messages: Value,
        temperature: f64,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;
}

/// `ScreenshotResult` (PNG only, as the tool captures).
struct Shot {
    image: Vec<u8>,
    width: u32,
    height: u32,
    /// `page.url()`, or the extension's `res.url` (`None` = undefined).
    url: Option<Value>,
}

/// The `visual` group.
pub struct Visual<B: BrowserHost, V> {
    browser: Arc<Browser<B>>,
    bridge: Arc<BrowserBridge>,
    host: V,
    egress: Option<Arc<dyn EgressJudge>>,
    handlers: Vec<Handler>,
}

impl<B: BrowserHost, V: VisualHost> Visual<B, V> {
    #[must_use]
    pub fn new(browser: Arc<Browser<B>>, bridge: Arc<BrowserBridge>, host: V) -> Self {
        let browser_type = (
            "browserType",
            "string",
            "chromium | firefox | webkit",
            false,
            Some(json!("chromium")),
        );
        let handlers = vec![
            Handler {
                name: "analyze_page",
                description: "Navigate to a URL, take a screenshot, and analyze the UI with the assigned vision model. Returns elements, visual/functional/accessibility issues, and improvement suggestions.",
                parameters: parameter_schema(&[
                    ("url", "string", "Page URL to analyze", true, None),
                    (
                        "context",
                        "string",
                        "Optional context describing what to check for (e.g. \"verify the login button is prominent\")",
                        false,
                        None,
                    ),
                    (
                        "fullPage",
                        "boolean",
                        "Capture the entire scrollable page",
                        false,
                        Some(json!(false)),
                    ),
                    browser_type.clone(),
                ]),
                permission_action: "analyze",
            },
            Handler {
                name: "compare_pages",
                description: "Capture screenshots of two URLs and compare them with the vision model. Use for regression checks, A/B comparison, or before/after validation.",
                parameters: parameter_schema(&[
                    ("urlA", "string", "First URL", true, None),
                    ("urlB", "string", "Second URL", true, None),
                    browser_type,
                ]),
                permission_action: "analyze",
            },
        ];
        Self {
            browser,
            bridge,
            host,
            egress: None,
            handlers,
        }
    }

    /// Under the operator's egress policy (a tool call with an active policy).
    #[must_use]
    pub fn with_egress(mut self, judge: Arc<dyn EgressJudge>) -> Self {
        self.egress = Some(judge);
        self
    }

    /// `resolveVisionModel`: the `see` row for the caller's conversation.
    async fn vision_model(&self, ctx: &ToolContext) -> Result<ModelRow, ToolError> {
        let non_empty = |s| Some(s).filter(|s: &&str| !s.is_empty());
        resolve_see(
            &self.host,
            non_empty(ctx.session_id.as_str()),
            non_empty(ctx.user_id.as_str()),
        )
        .await
        .map_err(ToolError::Failed)
    }

    async fn analyze_page(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let url = arg(args, "url");
        let model = self.vision_model(ctx).await?;
        let (backend, shots) = self
            .capture_urls(&[(url, truthy(args.get("fullPage")))], ctx)
            .await?;
        let shot = shots
            .into_iter()
            .next()
            .ok_or_else(|| ToolError::Failed("No screenshot was captured".into()))?;
        let user = if truthy(args.get("context")) {
            format!("Analyze this screenshot. Context: {}", arg(args, "context"))
        } else {
            "Analyze this screenshot and identify any issues or areas for improvement.".into()
        };
        let content = format!("{user}\n\n[Image: {}]", data_url(&shot.image));
        let answer = self.ask(&model, ctx, ANALYZE_SYSTEM, content).await?;
        // `result.issues?.length` throws on null: the fallback answers.
        let result = parse_answer(answer.as_deref())
            .filter(|v| !v.is_null())
            .unwrap_or_else(|| {
                tracing::error!("Failed to parse analysis result");
                json!({
                    "description": "Unable to analyze screenshot",
                    "elements": [], "issues": [], "suggestions": [],
                    "accessibility": { "score": 0, "issues": [] },
                })
            });
        let mut out = Map::new();
        if let Some(u) = shot.url {
            out.insert("url".into(), u);
        }
        out.insert("width".into(), json!(shot.width));
        out.insert("height".into(), json!(shot.height));
        out.insert("backend".into(), json!(backend));
        spread(&mut out, &result);
        Ok(Value::Object(out))
    }

    async fn compare_pages(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let (a, b) = (arg(args, "urlA"), arg(args, "urlB"));
        let model = self.vision_model(ctx).await?;
        let (backend, shots) = self.capture_urls(&[(a, false), (b, false)], ctx).await?;
        let [first, second] = shots.as_slice() else {
            return Err(ToolError::Failed("No screenshot was captured".into()));
        };
        let content = format!(
            "Compare these two screenshots. The first image is the \"before\" state and the second is the \"after\" state. Identify any visual differences.\n\n[Image 1: {}]\n[Image 2: {}]",
            data_url(&first.image),
            data_url(&second.image)
        );
        let answer = self.ask(&model, ctx, COMPARE_SYSTEM, content).await?;
        let result = parse_answer(answer.as_deref()).unwrap_or_else(|| {
            tracing::error!("Failed to parse comparison result");
            json!({ "similarity": 0, "differences": [], "summary": "Unable to compare screenshots" })
        });
        let mut out = Map::new();
        out.insert("backend".into(), json!(backend));
        spread(&mut out, &result);
        Ok(Value::Object(out))
    }

    async fn ask(
        &self,
        model: &ModelRow,
        ctx: &ToolContext,
        system: &str,
        user: String,
    ) -> Result<Option<String>, ToolError> {
        let messages = json!([
            { "role": "system", "content": system },
            { "role": "user", "content": user },
        ]);
        self.host
            .complete(model, ctx, messages, 0.3)
            .await
            .map_err(ToolError::Failed)
    }

    /// `captureUrls`: every URL judged first, then the shared Chromium, or
    /// the extension when there is none.
    async fn capture_urls(
        &self,
        urls: &[(String, bool)],
        ctx: &ToolContext,
    ) -> Result<(&'static str, Vec<Shot>), ToolError> {
        // `precheckEgressUrl` + `validateExternalUrl` + `enforceEgressForUrl`
        // (the same name judgement here), for every URL before any capture.
        let host = self.browser.host().clone();
        for (url, _) in urls {
            if let Some(judge) = &self.egress
                && let Some(target) = egress_target_of(url)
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
            let h = host.clone();
            let resolve = move |name: String| {
                let h = h.clone();
                async move { h.resolve(name).await }
            };
            if let Err(reason) = validate_external_url_with(url, &resolve, host.private_ip()).await
            {
                return Err(ToolError::Failed(format!("URL blocked: {reason}")));
            }
        }
        if !self.browser.chromium_missing() {
            let (page, cid, proxied) = self.browser.scratch_page(ctx, self.egress.as_ref()).await?;
            let shots = shoot(&page, urls, proxied, host.private_ip()).await;
            self.browser.release(page, cid).await;
            return shots.map(|s| ("playwright", s));
        }
        if self
            .egress
            .as_ref()
            .is_some_and(|j| j.require_enforcement())
        {
            return Err(ToolError::Failed(
                "Visual capture through the Browser Extension cannot be judged by the egress policy, and security.egressPolicy.requireEnforcement is set. Install the Playwright browsers instead.".into(),
            ));
        }
        if !self.bridge.status().connected {
            return Err(ToolError::Failed(
                "Visual capture unavailable: Playwright browsers not installed (run `npx playwright install`) and the Browser Extension is not connected.".into(),
            ));
        }
        let mut shots = Vec::new();
        for (url, _) in urls {
            self.bridge
                .send_command("navigate", json!({ "url": url }), BRIDGE_TIMEOUT)
                .await
                .map_err(ToolError::Failed)?;
            tokio::time::sleep(EXT_SETTLE).await;
            let res = self
                .bridge
                .send_command("screenshot", json!({}), BRIDGE_TIMEOUT)
                .await
                .map_err(ToolError::Failed)?;
            let Some(image) = res.get("image").and_then(Value::as_str) else {
                return Err(ToolError::Failed(
                    "Cannot read properties of undefined (reading 'replace')".into(),
                ));
            };
            shots.push(Shot {
                image: decode_lenient(strip_data_prefix(image)),
                width: 0,
                height: 0,
                url: res.get("url").cloned(),
            });
        }
        Ok(("browser-ext", shots))
    }
}

/// `cap.navigate(url)` + `cap.capture({ fullPage })` for each URL on one page.
async fn shoot(
    page: &Page,
    urls: &[(String, bool)],
    proxied: bool,
    private_ip: fn(std::net::IpAddr) -> bool,
) -> Result<Vec<Shot>, ToolError> {
    let (w, h) = VIEWPORT;
    page.execute(SetDeviceMetricsOverrideParams::new(
        i64::from(w),
        i64::from(h),
        1.0,
        false,
    ))
    .await
    .map_err(|e| ToolError::Failed(e.to_string()))?;
    let mut shots = Vec::new();
    for (url, full_page) in urls {
        let started = tokio::time::Instant::now();
        // Subscribed before the navigation: requests the load starts count.
        let mut sent = listen::<EventRequestWillBeSent>(page).await?;
        let mut done = listen::<EventLoadingFinished>(page).await?;
        let mut failed = listen::<EventLoadingFailed>(page).await?;
        if proxied {
            // The proxy's refusal is a refusal, not a page to capture.
            judge_navigation(page, url, true, private_ip, NAV_TIMEOUT_MS).await?;
        } else {
            // ScreenshotCapture has no served-from check: the URL was judged.
            goto(page, url, NAV_TIMEOUT_MS)
                .await
                .map_err(ToolError::Failed)?;
        }
        // Per request: started minus ended. The three streams drain in any
        // order, so an end may be seen before its start; a redirect starts
        // again under the same id and ends once.
        let mut balance: HashMap<RequestId, i32> = HashMap::new();
        let deadline = started + Duration::from_millis(NAV_TIMEOUT_MS);
        loop {
            let idle = balance.values().all(|&n| n <= 0);
            let quiet = tokio::time::sleep(NETWORK_IDLE);
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {
                    return Err(ToolError::Failed(format!(
                        "page.goto: Timeout {NAV_TIMEOUT_MS}ms exceeded."
                    )));
                }
                Some(e) = sent.next() => {
                    if e.redirect_response.is_none() {
                        *balance.entry(e.request_id.clone()).or_default() += 1;
                    }
                }
                Some(e) = done.next() => *balance.entry(e.request_id.clone()).or_default() -= 1,
                Some(e) = failed.next() => *balance.entry(e.request_id.clone()).or_default() -= 1,
                () = quiet, if idle => break,
            }
        }
        let image = if *full_page {
            let r = js(page, "() => ({ w: document.documentElement.scrollWidth, h: document.documentElement.scrollHeight })", vec![])
                .await
                .map_err(|e| ToolError::Failed(format!("page.screenshot: {e}")))?;
            let clip = Clip {
                x: 0.0,
                y: 0.0,
                width: r["w"].as_f64().unwrap_or_default(),
                height: r["h"].as_f64().unwrap_or_default(),
                scale: 1.0,
            };
            capture(page, Some(clip), true).await?
        } else {
            capture(page, None, false).await?
        };
        shots.push(Shot {
            image,
            width: w,
            height: h,
            url: Some(json!(url_of(page).await?)),
        });
    }
    Ok(shots)
}

async fn listen<T: chromiumoxide::cdp::IntoEventKind + Unpin + std::fmt::Debug>(
    page: &Page,
) -> Result<chromiumoxide::listeners::EventStream<T>, ToolError> {
    page.event_listener::<T>()
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))
}

/// `args[name] as string`, as a template literal prints it.
fn arg(args: &Map<String, Value>, name: &str) -> String {
    args.get(name).map_or_else(|| "undefined".into(), js_string)
}

fn data_url(png: &[u8]) -> String {
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png)
    )
}

/// `/^data:image\/\w+;base64,/` removed.
fn strip_data_prefix(image: &str) -> &str {
    let Some(rest) = image.strip_prefix("data:image/") else {
        return image;
    };
    let word = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    match rest[word..].strip_prefix(";base64,") {
        Some(b64) if word > 0 => b64,
        _ => image,
    }
}

/// `Buffer.from(b64, 'base64')`: characters outside the alphabet skipped,
/// padding optional.
// ponytail: stops at nothing undecodable as Buffer does (it decodes up to a
// stray `=`); an empty image when the rest cannot be decoded.
fn decode_lenient(b64: &str) -> Vec<u8> {
    let clean: String = b64
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/')
        .collect();
    let engine = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(true),
    );
    engine.decode(clean).unwrap_or_default()
}

/// The analyzer's parse: `content || '{}'`, a fenced `` ```json `` block or the
/// span from the first `{` to the last `}`, then `JSON.parse`. `None` when
/// that throws.
fn parse_answer(content: Option<&str>) -> Option<Value> {
    let content = content.filter(|c| !c.is_empty()).unwrap_or("{}");
    let json = fenced(content)
        .or_else(|| braces(content).map(|m| (m, m)))
        .map_or(
            content,
            |(group, whole)| {
                if group.is_empty() { whole } else { group }
            },
        );
    serde_json::from_str(json).ok()
}

/// `` /```json\n?([\s\S]*?)\n?```/ ``: `(group, whole match)`.
fn fenced(s: &str) -> Option<(&str, &str)> {
    let open = s.find("```json")?;
    let mut start = open + "```json".len();
    if s[start..].starts_with('\n') {
        start += 1;
    }
    let rest = &s[start..];
    // The lazy group ends at the first place where `\n?` + ``` follows.
    let end = rest
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(rest.len()))
        .find(|&i| rest[i..].starts_with("```") || rest[i..].starts_with("\n```"))?;
    let close = if rest[end..].starts_with('\n') {
        end + 4
    } else {
        end + 3
    };
    Some((&rest[..end], &s[open..start + close]))
}

/// `/\{[\s\S]*\}/`: the first `{` to the last `}` after it.
fn braces(s: &str) -> Option<&str> {
    let open = s.find('{')?;
    let close = s.rfind('}').filter(|&c| c > open)?;
    Some(&s[open..=close])
}

/// `{ ...value }` into `out`: an object's keys, an array's or string's
/// indices; nothing for other values.
// ponytail: a string spreads by `char`, JS by UTF-16 unit; astral
// characters differ, which no analysis answer is expected to be.
fn spread(out: &mut Map<String, Value>, value: &Value) {
    match value {
        Value::Object(m) => out.extend(m.clone()),
        Value::Array(a) => out.extend(
            a.iter()
                .enumerate()
                .map(|(i, v)| (i.to_string(), v.clone())),
        ),
        Value::String(s) => out.extend(
            s.chars()
                .enumerate()
                .map(|(i, c)| (i.to_string(), json!(c.to_string()))),
        ),
        _ => {}
    }
}

impl<B: BrowserHost, V: VisualHost> ToolGroup for Visual<B, V> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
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
            "analyze_page" => rt.block_on(self.analyze_page(args, ctx)),
            "compare_pages" => rt.block_on(self.compare_pages(args, ctx)),
            _ => Err(ToolError::Failed(format!("Unknown function {name}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_parse_as_the_analyzer_does() {
        let p = |s: &str| parse_answer(Some(s));
        assert_eq!(p("x ```json\n{\"a\":1}\n``` y"), Some(json!({ "a": 1 })));
        assert_eq!(p("```json{\"a\":2}```"), Some(json!({ "a": 2 })));
        // An empty fenced group falls back to the whole match: not JSON.
        assert_eq!(p("```json\n```"), None);
        assert_eq!(p("Sure: {\"a\":3} and {\"b\":4}"), None);
        assert_eq!(
            p("Sure: {\"a\":{\"b\":4}} done"),
            Some(json!({ "a": { "b": 4 } }))
        );
        assert_eq!(parse_answer(None), Some(json!({})));
        assert_eq!(p(""), Some(json!({})));
        assert_eq!(p("null"), Some(Value::Null));
        assert_eq!(p("[1]"), Some(json!([1])));
        assert_eq!(p("no json"), None);
        assert_eq!(p("} {"), None);
    }

    #[test]
    fn answer_parsing_respects_fence_precedence_and_json_boundaries() {
        // A matched fence wins over surrounding braces, even if its JSON is
        // malformed. It must not silently fall back to another object.
        assert_eq!(
            parse_answer(Some("{\"outside\":1} ```json\nnot JSON\n```")),
            None
        );
        assert_eq!(
            parse_answer(Some(
                "```json\r\n{\"first\":1}\r\n``` ```json{\"second\":2}```"
            )),
            Some(json!({ "first": 1 }))
        );
        assert_eq!(parse_answer(Some("   \n\t")), None);
        assert_eq!(parse_answer(Some("{\"a\":1,}")), None);
        assert_eq!(parse_answer(Some("[1,]")), None);
        assert_eq!(parse_answer(Some("false")), Some(json!(false)));
        assert_eq!(parse_answer(Some("0")), Some(json!(0)));
        assert_eq!(
            parse_answer(Some("\"plain text\"")),
            Some(json!("plain text"))
        );
    }

    #[test]
    fn spread_follows_object_spread() {
        let mut out = Map::new();
        spread(&mut out, &json!({ "a": 1 }));
        spread(&mut out, &json!(["x"]));
        spread(&mut out, &json!("yz"));
        spread(&mut out, &json!(5));
        spread(&mut out, &Value::Null);
        assert_eq!(Value::Object(out), json!({ "a": 1, "0": "y", "1": "z" }));
    }

    #[test]
    fn extension_images_decode_as_buffer_does() {
        assert_eq!(strip_data_prefix("data:image/png;base64,QUI="), "QUI=");
        assert_eq!(
            strip_data_prefix("data:image/;base64,QUI="),
            "data:image/;base64,QUI="
        );
        assert_eq!(decode_lenient("QUI="), b"AB");
        assert_eq!(decode_lenient("QU\nI"), b"AB");
    }
}
