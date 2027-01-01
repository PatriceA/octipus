//! `browser` (src/tools/browser/index.ts, shared-chromium.ts, login-fill.ts
//! and the browser parts of src/security/browser-egress.ts): a headless
//! Chromium the agent drives page by page.
//!
//! Node drives it with Playwright; here it is the `DevTools` protocol
//! (chromiumoxide) with Playwright's page semantics: selectors, actionability,
//! click navigation waits and HTML5 drag come from Playwright's own
//! `InjectedScript` and its ported server half (`browser/injected.rs`);
//! `page.type` presses each character, `evaluate` runs the string through
//! indirect `eval` and answers what Playwright's serialisation and
//! `JSON.stringify` leave of the value, `content()` is the doctype plus
//! `outerHTML`, `pdf` uses Playwright's paper formats.
//!
//! One shared Chromium (Node's `sharedChromium`, also `websearch`'s):
//! launched on first use, closed `idle` after the last use; its pages and
//! contexts go with it.
//! Calls are serialised (Node's `commandTail`). Each page without a
//! `contextId` has a context of its own that closes with it.
//!
//! The SSRF guard: `open`/`navigate` refuse what `validateExternalUrl`
//! refuses, and a page served from a private address is closed (Playwright
//! cannot pin a connection, nor can CDP). Under the operator's egress policy
//! ([`EgressJudge`]) the name is judged first, and every context is routed
//! through its own [`egress_proxy`](crate::egress_proxy), which judges every
//! request the pages make before it is sent.
//!
//! A saved Login (`fill_login`) marks its context: script execution and raw
//! captures are refused there, answers are masked
//! ([`redact_credential_data`]) and errors withheld.
//!
//! What the rest of the install provides is the [`BrowserHost`]: DNS, the
//! vault's `getLoginAuthorized`, and the decision model's page-state hints.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::browser::{
    BrowserContextId, SetDownloadBehaviorBehavior, SetDownloadBehaviorParams,
};
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, InsertTextParams,
};
use chromiumoxide::cdp::browser_protocol::network::{EventResponseReceived, ResourceType};
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams, NavigateParams, PrintToPdfParams,
    Viewport as Clip,
};
use chromiumoxide::cdp::browser_protocol::target::{
    CreateBrowserContextParams, CreateTargetParams, GetTargetsParams,
};
use chromiumoxide::cdp::js_protocol::runtime::{
    CallArgument, CallFunctionOnParams, EvaluateParams, ExceptionDetails,
};
use chromiumoxide::error::CdpError;
use chromiumoxide::handler::viewport::Viewport;
use futures_util::{FutureExt as _, StreamExt as _};
use octipus_models::ssrf::{is_private_ip, validate_external_url_with};
use rustix::process::{Pid, WaitId, WaitIdOptions};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::credential_redaction::redact_credential_data;
use crate::egress_proxy::{self, EGRESS_REFUSED_HEADER, EgressProxy};
use crate::git::{EgressJudge, EgressTarget, egress_denied, js_string};
use crate::permissions::{Level, Permission};
use crate::tool_media::{TOOL_MEDIA_KEY, keep_tool_image};
use crate::{
    Handler, ToolContext, ToolError, ToolGroup, WorkspaceConfig, parameter_schema, truthy,
};

mod injected;

pub(crate) use injected::wait_state;
use injected::{Mouse, Pointer, element_value, pointer};

const ID: &str = "browser";
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// A headless Chromium nobody used for this long is closed (`BROWSER_IDLE_MS`).
pub const BROWSER_IDLE: Duration = Duration::from_mins(5);
/// `BROWSER_HARDENING_ARGS`: WebRTC held to proxied UDP and QUIC off, so
/// every request is TCP the egress proxy sees.
pub const BROWSER_HARDENING_ARGS: [&str; 2] = [
    "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
    "--disable-quic",
];
/// Playwright's `chromiumSwitches` (playwright-core 1.65) plus the headless
/// and launch arguments it adds in `defaultArgs`, which the Node tool
/// launches with. They replace chromiumoxide's Puppeteer defaults: those
/// leave the New Tab Page, component updater, network time and account
/// lookups on, so the browser made its own requests to Google outside any
/// context's egress judge (pipeline item 4b6385f1), and Chrome for Testing
/// ran field trials and the stack sampling profiler that crashed it with
/// SIGTRAP (2e91a485). Not adopted: `--no-sandbox` (the Rust launch keeps
/// Chromium's sandbox) and `--remote-debugging-pipe` (chromiumoxide talks
/// over its debugging port).
const PLAYWRIGHT_CHROMIUM_ARGS: [&str; 40] = [
    "--disable-field-trial-config",
    "--disable-background-networking",
    "--disable-background-timer-throttling",
    "--disable-backgrounding-occluded-windows",
    "--disable-back-forward-cache",
    "--disable-breakpad",
    "--disable-component-extensions-with-background-pages",
    "--disable-component-update",
    "--no-default-browser-check",
    "--disable-default-apps",
    "--disable-dev-shm-usage",
    "--disable-edgeupdater",
    "--disable-extensions",
    "--disable-features=AvoidUnnecessaryBeforeUnloadCheckSync,DestroyProfileOnBrowserClose,\
     HttpsUpgrades,HttpsFirstBalancedModeAutoEnable,LensOverlay,MediaRouter,PaintHolding,\
     ThirdPartyStoragePartitioning,AvoidCorsURLLoaderRestartOnRedirect,TcpPortRandomizationWin,\
     OptimizationHints,NetworkTimeServiceQuerying,AimEnabled,PreconnectToSearch,\
     msForceBrowserSignIn,msEdgeUpdateLaunchServicesPreferredVersion",
    "--enable-features=CDPScreenshotNewSurface,SkipListAccountsWithoutGaiaCookies",
    "--allow-pre-commit-input",
    "--disable-hang-monitor",
    "--disable-ipc-flooding-protection",
    "--disable-popup-blocking",
    "--disable-prompt-on-repost",
    "--disable-renderer-backgrounding",
    "--disable-updater-scheduler",
    "--force-color-profile=srgb",
    "--metrics-recording-only",
    "--no-first-run",
    "--password-store=basic",
    "--use-mock-keychain",
    "--no-service-autorun",
    "--disable-search-engine-choice-screen",
    "--unsafely-disable-devtools-self-xss-warnings",
    "--enable-unsafe-swiftshader",
    "--edge-skip-compat-layer-relaunch",
    "--disable-stack-profiler",
    "--disable-infobars",
    "--disable-sync",
    "--do-not-de-elevate",
    "--hide-scrollbars",
    "--mute-audio",
    "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
    "--no-startup-window",
];
/// Hints at or above this confidence are shown (`HINT_P`).
const HINT_P: f64 = 0.8;
const PAGE_QUESTIONS: [(&str, &str); 3] = [
    (
        "cookieBanner",
        "A cookie or consent banner or dialog is shown that must be accepted or dismissed.",
    ),
    (
        "loginWall",
        "The content is hidden behind a sign-in or registration requirement.",
    ),
    (
        "captcha",
        "The page shows a captcha or bot check instead of its content.",
    ),
];

/// Where the Chromium is and how it runs.
#[derive(Debug, Clone)]
pub struct BrowserConfig {
    /// The Chromium or Google Chrome executable.
    pub chromium: PathBuf,
    /// Extra launch arguments after [`BROWSER_HARDENING_ARGS`].
    pub args: Vec<String>,
    pub idle: Duration,
    pub workspace: WorkspaceConfig,
}

/// A vault Login authorized for one origin.
#[derive(Debug, Clone)]
pub struct SavedLogin {
    pub username: String,
    pub password: String,
}

/// The services the group asks of the install (see the module docs).
pub trait BrowserHost: Send + Sync + 'static {
    /// Every address of `host` (the SSRF guard and the egress proxy).
    fn resolve(&self, host: String) -> impl Future<Output = io::Result<Vec<IpAddr>>> + Send;
    /// `isPrivateIP`.
    fn private_ip(&self) -> fn(IpAddr) -> bool {
        is_private_ip
    }
    /// `getVault().getLoginAuthorized(context, name, origin)`.
    fn login(
        &self,
        ctx: &ToolContext,
        name: &str,
        origin: &str,
    ) -> impl Future<Output = Result<Option<SavedLogin>, String>> + Send;
    /// `decisionModelBound()`.
    fn decision_model_bound(&self) -> impl Future<Output = bool> + Send;
    /// `decide(BROWSER_SITE, state, PAGE_QUESTIONS)` for the caller's
    /// conversation: the answers by question (`{ type, p }`), or `None`.
    fn decide_page_state(
        &self,
        ctx: &ToolContext,
        state: Value,
        questions: Value,
    ) -> impl Future<Output = Option<Value>> + Send;
}

/// One browser context (Node's `BrowserContext` plus the tool's maps about it).
struct Context {
    cdp: BrowserContextId,
    /// `judgedContexts`: the egress subject it was opened for.
    judged: Option<String>,
    /// Closed with the context (`context.once('close', egress.close)`).
    _proxy: Option<EgressProxy>,
    /// `protectedContexts`: the saved Login values to mask.
    protected: Option<Vec<String>>,
    /// `scriptedContexts`.
    scripted: bool,
    /// Opened for one page without a `contextId`: closes with it.
    own: bool,
}

struct OpenPage {
    page: Page,
    context: u64,
    owner: String,
}

struct Running {
    browser: chromiumoxide::Browser,
    /// Ends when the connection closes or Chromium exits (`exit` set first).
    handler: JoinHandle<()>,
    pid: Option<Pid>,
    exit: Arc<OnceLock<String>>,
    idle: JoinHandle<()>,
    _profile: tempfile::TempDir,
}

#[derive(Default)]
struct State {
    chromium: Option<Running>,
    last_used: Option<Instant>,
    contexts: HashMap<u64, Context>,
    /// `contexts`: `<owner>:<contextId>` → context.
    named: HashMap<String, u64>,
    pages: HashMap<String, OpenPage>,
    next: u64,
}

impl State {
    /// The browser went away: its pages and contexts go with it (`onClosed`).
    fn forget_all(&mut self) {
        self.pages.clear();
        self.named.clear();
        self.contexts.clear();
    }
}

/// The `browser` group.
pub struct Browser<H: BrowserHost> {
    config: BrowserConfig,
    host: Arc<H>,
    egress: Option<Arc<dyn EgressJudge>>,
    handlers: Vec<Handler>,
    state: Arc<Mutex<State>>,
}

impl<H: BrowserHost> Browser<H> {
    #[must_use]
    pub fn new(config: BrowserConfig, host: H) -> Self {
        Self {
            config,
            host: Arc::new(host),
            egress: None,
            handlers: handlers(),
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Under the operator's egress policy (a tool call with an active policy).
    #[must_use]
    pub fn with_egress(mut self, judge: Arc<dyn EgressJudge>) -> Self {
        self.egress = Some(judge);
        self
    }

    /// The install's DNS, SSRF test and vault (shared with `websearch`).
    pub(crate) fn host(&self) -> &Arc<H> {
        &self.host
    }

    /// `shutdown`: every page and context closed, the browser closed and reaped.
    pub async fn shutdown(&self) {
        let mut state = self.state.lock().await;
        state.forget_all();
        if let Some(running) = state.chromium.take() {
            running.idle.abort();
            close_running(running).await;
        }
    }

    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let mut state = self.state.lock().await;
        let page_id = args.get("pageId").map(js_string).unwrap_or_default();
        // Open uses only the named context. Every other handler resolves
        // the page ID with the same coercion used at the call boundary.
        let context = if name == "open" {
            named_context_key(args, ctx).and_then(|key| state.named.get(&key).copied())
        } else if state.pages.contains_key(&page_id) {
            Some(self.get_page(&mut state, &page_id, ctx)?.context)
        } else {
            None
        };
        if let Some(c) = context.and_then(|c| state.contexts.get_mut(&c)) {
            if name == "evaluate" {
                c.scripted = true;
            }
            if c.protected.is_some()
                && ["evaluate", "screenshot", "pdf", "get_html"].contains(&name)
            {
                return Err(ToolError::Failed(
                    "This browser contains a saved Login. Script execution and raw captures are disabled; use normal page controls.".into(),
                ));
            }
        }
        let prior_mask = context
            .and_then(|c| state.contexts.get(&c))
            .and_then(|c| c.protected.clone());
        let result = self.handle(&mut state, name, &page_id, args, ctx).await.map_err(|e| {
            // A call cut short by Chromium exiting names the exit, not the
            // dropped CDP channel (Playwright's "Target … closed").
            match state.chromium.as_ref().and_then(Running::exited) {
                Some(exit) => failed(format!(
                    "Target page, context or browser has been closed: the headless browser exited ({exit})"
                )),
                None => e,
            }
        });
        let mask = context
            .and_then(|c| state.contexts.get(&c))
            .and_then(|c| c.protected.clone())
            .or(prior_mask);
        match (result, mask) {
            (Ok(v), Some(mask)) => Ok(redact_credential_data(&v, &mask)),
            (Ok(v), None) => Ok(v),
            (Err(_), Some(_)) => Err(ToolError::Failed(
                "Browser command failed in a protected Login session; credential-bearing details withheld".into(),
            )),
            (Err(e), None) => Err(e),
        }
    }

    #[allow(clippy::too_many_lines)] // one arm per handler, as Node registers them
    async fn handle(
        &self,
        state: &mut State,
        name: &str,
        page_id: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let s = |k: &str| args.get(k).map(js_string).unwrap_or_default();
        match name {
            "fill_login" => self.fill_login(state, page_id, args, ctx).await,
            "open" => self.open(state, args, ctx).await,
            "navigate" => self.navigate(state, page_id, args, ctx).await,
            "list_tabs" => self.list_tabs(state, page_id, ctx).await,
            "close" => {
                if state.pages.contains_key(page_id) {
                    self.get_page(state, page_id, ctx)?;
                    if let Some(open) = state.pages.remove(page_id) {
                        self.close_page(state, open).await.map_err(failed)?;
                    }
                }
                Ok(json!({ "closed": args.get("pageId") }))
            }
            _ => {
                let page = self.get_page(state, page_id, ctx)?.page.clone();
                match name {
                    "observe" => injected::observe(&page).await,
                    "click" => {
                        let sel = s("selector");
                        pointer(
                            &page,
                            &sel,
                            Pointer::Click,
                            &mut Mouse::default(),
                            "page.click",
                        )
                        .await?;
                        Ok(
                            json!({ "clicked": args.get("selector"), "url": displayed_url_of(&page).await? }),
                        )
                    }
                    "type" => {
                        let sel = s("selector");
                        if truthy(args.get("clear")) {
                            injected::fill(&page, &sel, "", "page.fill").await?;
                        }
                        type_text(&page, &sel, &s("text")).await?;
                        Ok(omit_absent(&[
                            ("typed", args.get("text")),
                            ("selector", args.get("selector")),
                        ]))
                    }
                    "screenshot" => self.screenshot(&page, args, ctx).await,
                    "get_text" => {
                        let sel = if truthy(args.get("selector")) {
                            s("selector")
                        } else {
                            "body".into()
                        };
                        let text = element_value(
                            &page,
                            &sel,
                            "el => el.textContent",
                            "locator.textContent",
                        )
                        .await?;
                        Ok(json!({ "text": text }))
                    }
                    "get_html" => {
                        if truthy(args.get("selector")) {
                            let html = element_value(
                                &page,
                                &s("selector"),
                                "el => el.innerHTML",
                                "locator.innerHTML",
                            )
                            .await?;
                            Ok(json!({ "html": html }))
                        } else {
                            let html = js(&page, CONTENT, vec![])
                                .await
                                .map_err(|e| page_error("page.content", &e))?;
                            Ok(json!({ "html": html }))
                        }
                    }
                    "evaluate" => {
                        let out = js(&page, EVALUATE, vec![Value::String(s("script"))])
                            .await
                            .map_err(|e| page_error("page.evaluate", &e))?;
                        // The page answered `JSON.stringify({ result })`.
                        let text = out.as_str().unwrap_or("{}");
                        serde_json::from_str(text).map_err(|e| failed(e.to_string()))
                    }
                    "wait_for" => {
                        if truthy(args.get("selector")) {
                            let st = args
                                .get("state")
                                .filter(|v| !v.is_null())
                                .map_or_else(|| "visible".to_owned(), js_string);
                            if !["visible", "hidden", "attached", "detached"].contains(&st.as_str())
                            {
                                return Err(failed("page.waitForSelector: state: expected one of (attached|detached|visible|hidden)".into()));
                            }
                            let timeout = args
                                .get("timeout")
                                .and_then(Value::as_f64)
                                .map_or(DEFAULT_TIMEOUT_MS, ms);
                            wait_state(&page, &s("selector"), &st, timeout, "page.waitForSelector")
                                .await?;
                        }
                        Ok(json!({ "success": true }))
                    }
                    "select" => {
                        injected::select_option(
                            &page,
                            &s("selector"),
                            &s("value"),
                            "page.selectOption",
                        )
                        .await?;
                        Ok(omit_absent(&[
                            ("selected", args.get("value")),
                            ("selector", args.get("selector")),
                        ]))
                    }
                    "scroll" => {
                        let amount = if truthy(args.get("amount")) {
                            args["amount"].clone()
                        } else {
                            json!(500)
                        };
                        let direction = args.get("direction").cloned().unwrap_or(Value::Null);
                        js(&page, SCROLL, vec![direction, amount.clone()])
                            .await
                            .map_err(|e| page_error("page.evaluate", &e))?;
                        Ok(omit_absent(&[
                            ("scrolled", args.get("direction")),
                            ("amount", Some(&amount)),
                        ]))
                    }
                    "hover" => {
                        let sel = s("selector");
                        pointer(
                            &page,
                            &sel,
                            Pointer::Hover,
                            &mut Mouse::default(),
                            "page.hover",
                        )
                        .await?;
                        Ok(omit_absent(&[("hovered", args.get("selector"))]))
                    }
                    "press_key" => {
                        press(&page, &s("key"), "keyboard.press").await?;
                        Ok(omit_absent(&[("pressed", args.get("key"))]))
                    }
                    "drag" => {
                        // ponytail: one 30 s deadline per half, not one for
                        // both as Playwright's; a ceiling only for slow drags.
                        let mut held = Mouse::default();
                        let api = "page.dragAndDrop";
                        pointer(&page, &s("sourceSelector"), Pointer::Down, &mut held, api).await?;
                        pointer(&page, &s("targetSelector"), Pointer::Up, &mut held, api).await?;
                        Ok(omit_absent(&[
                            ("dragged", args.get("sourceSelector")),
                            ("to", args.get("targetSelector")),
                        ]))
                    }
                    "pdf" => {
                        let format = if truthy(args.get("format")) {
                            s("format")
                        } else {
                            "A4".into()
                        };
                        let Some((w, h)) = paper(&format) else {
                            return Err(failed(format!(
                                "page.pdf: Unknown paper format: {format}"
                            )));
                        };
                        let params = PrintToPdfParams {
                            print_background: Some(true),
                            paper_width: Some(w),
                            paper_height: Some(h),
                            margin_top: Some(0.0),
                            margin_bottom: Some(0.0),
                            margin_left: Some(0.0),
                            margin_right: Some(0.0),
                            scale: Some(1.0),
                            landscape: Some(false),
                            display_header_footer: Some(false),
                            prefer_css_page_size: Some(false),
                            ..Default::default()
                        };
                        let bytes = page
                            .pdf(params)
                            .await
                            .map_err(|e| page_error("page.pdf", &e.to_string()))?;
                        Ok(json!({
                            "base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
                            "size": bytes.len(),
                            "url": displayed_url_of(&page).await?,
                        }))
                    }
                    other => Ok(json!({ "error": format!("Tool '{ID}__{other}' not found") })),
                }
            }
        }
    }

    async fn fill_login(
        &self,
        state: &mut State,
        page_id: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        if ctx.in_space || !state.pages.contains_key(page_id) {
            return Err(failed(
                "A private browser page owned by this user is required".into(),
            ));
        }
        let open = self.get_page(state, page_id, ctx)?;
        let (page, cid) = (open.page.clone(), open.context);
        if state.contexts.get(&cid).is_some_and(|c| c.scripted) {
            return Err(failed(
                "Use a fresh browser context for saved Logins; arbitrary scripts were previously run here".into(),
            ));
        }
        let origin = url::Url::parse(&url_of(&page).await?)
            .map(|u| u.origin().ascii_serialization())
            .map_err(|e| failed(e.to_string()))?;
        let name = args.get("credential").map(js_string).unwrap_or_default();
        let Some(login) = self.host.login(ctx, &name, &origin).await.map_err(failed)? else {
            return Err(failed(
                "Login unavailable, expired, denied, or bound to a different domain".into(),
            ));
        };
        if let Some(c) = state.contexts.get_mut(&cid) {
            let basic = base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", login.username, login.password));
            c.protected.get_or_insert_with(Vec::new).extend([
                login.username.clone(),
                login.password.clone(),
                basic,
            ]);
        }
        let input = json!({
            "origin": origin,
            "username": login.username,
            "password": login.password,
            "usernameSelector": args.get("usernameSelector").map(js_string),
            "passwordSelector": args.get("passwordSelector").map(js_string),
        });
        // Credentials are arguments of the page function, never its source.
        match js(&page, FILL_LOGIN_FIELDS, vec![input]).await {
            Ok(Value::Bool(true)) => Ok(json!({ "filled": true, "origin": origin, "submitted": false })),
            _ => Err(failed(
                "Login was not filled. Check the domain and visible same-origin username/password fields.".into(),
            )),
        }
    }

    /// `precheckEgressUrl` + `validateExternalUrl` (+ `enforceEgressForUrl`,
    /// the same name judgement here): `Ok(Some(reason))` when the SSRF guard
    /// blocks the URL.
    async fn guard_url(&self, url: &str, ctx: &ToolContext) -> Result<Option<String>, ToolError> {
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
        let host = self.host.clone();
        let resolve = move |name: String| {
            let host = host.clone();
            async move { host.resolve(name).await }
        };
        Ok(
            validate_external_url_with(url, &resolve, self.host.private_ip())
                .await
                .err(),
        )
    }

    async fn open(
        &self,
        state: &mut State,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let url = args.get("url").map(js_string).unwrap_or_default();
        if let Some(reason) = self.guard_url(&url, ctx).await? {
            return Ok(json!({ "error": format!("URL blocked: {reason}") }));
        }
        let (page, cid) = self
            .page_in(state, named_context_key(args, ctx), ctx)
            .await?;
        let judged = state.contexts.get(&cid).is_some_and(|c| c.judged.is_some());
        let blocked = match judge_navigation(
            &page,
            &url,
            judged,
            self.host.private_ip(),
            DEFAULT_TIMEOUT_MS,
        )
        .await
        {
            Ok(b) => b,
            Err(e) => {
                self.discard(state, page, cid).await;
                return Err(e);
            }
        };
        if let Some(reason) = blocked {
            self.discard(state, page, cid).await;
            return Ok(json!({ "error": format!("URL blocked: {reason}") }));
        }
        let page_id = generate_page_id();
        state.pages.insert(
            page_id.clone(),
            OpenPage {
                page: page.clone(),
                context: cid,
                owner: owner(ctx),
            },
        );
        let mut out = json!({ "pageId": page_id, "url": displayed_url_of(&page).await?, "title": title_of(&page).await? });
        self.add_hints(state, cid, &page, ctx, &mut out).await;
        Ok(out)
    }

    /// Discover popups and other tabs in the same context. The supplied
    /// page is checked before looking up any targets, and exposed IDs never
    /// cross the browser context's owner or egress subject.
    async fn list_tabs(
        &self,
        state: &mut State,
        page_id: &str,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let open = self.get_page(state, page_id, ctx)?;
        let cid = open.context;
        let owner = open.owner.clone();
        let context_id = state
            .contexts
            .get(&cid)
            .ok_or_else(|| failed("Browser context no longer exists".into()))?
            .cdp
            .clone();
        let browser = &state
            .chromium
            .as_ref()
            .ok_or_else(|| failed("Headless browser is not running".into()))?
            .browser;
        let targets = browser
            .execute(GetTargetsParams::default())
            .await
            .map_err(|err| failed(err.to_string()))?
            .result
            .target_infos;
        let mut tabs = Vec::new();
        let mut live_targets = std::collections::HashSet::new();
        for target in targets.into_iter().filter(|target| {
            target.r#type == "page"
                && target.subtype.is_none()
                && target.browser_context_id.as_ref() == Some(&context_id)
        }) {
            live_targets.insert(target.target_id.clone());
            if target.url != "about:blank" && self.guard_url(&target.url, ctx).await?.is_some() {
                continue;
            }
            let existing = state.pages.iter().find(|(_, open)| {
                open.context == cid && open.page.target_id() == &target.target_id
            });
            let id = if let Some((id, _)) = existing {
                id.clone()
            } else {
                let page = match browser.get_page(target.target_id).await {
                    Ok(page) => page,
                    Err(CdpError::NotFound) => {
                        tracing::debug!("Browser popup closed or is still initializing");
                        continue;
                    }
                    Err(err) => return Err(failed(err.to_string())),
                };
                let id = generate_page_id();
                state.pages.insert(
                    id.clone(),
                    OpenPage {
                        page,
                        context: cid,
                        owner: owner.clone(),
                    },
                );
                id
            };
            let url = display_url(&target.url);
            // While loading, Chromium can title a tab with only part of
            // the callback URL. Do not copy that provisional title.
            let title = if url == target.url {
                &target.title
            } else {
                &url
            };
            tabs.push(json!({ "pageId": id, "url": url, "title": title }));
        }
        state
            .pages
            .retain(|_, open| open.context != cid || live_targets.contains(open.page.target_id()));
        Ok(json!({ "tabs": tabs }))
    }

    async fn navigate(
        &self,
        state: &mut State,
        page_id: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let url = args.get("url").map(js_string).unwrap_or_default();
        if let Some(reason) = self.guard_url(&url, ctx).await? {
            return Ok(json!({ "error": format!("URL blocked: {reason}") }));
        }
        let open = self.get_page(state, page_id, ctx)?;
        let (page, cid) = (open.page.clone(), open.context);
        let judged = state.contexts.get(&cid).is_some_and(|c| c.judged.is_some());
        let leave = |p: Page| async move {
            if let Err(err) = p.goto("about:blank").await {
                tracing::warn!(%err, "Leaving a refused page failed");
            }
        };
        match judge_navigation(
            &page,
            &url,
            judged,
            self.host.private_ip(),
            DEFAULT_TIMEOUT_MS,
        )
        .await
        {
            Err(e) => {
                leave(page).await;
                Err(e)
            }
            Ok(Some(reason)) => {
                leave(page).await;
                Ok(json!({ "error": format!("URL blocked: {reason}") }))
            }
            Ok(None) => {
                let mut out = json!({ "url": displayed_url_of(&page).await?, "title": title_of(&page).await? });
                self.add_hints(state, cid, &page, ctx, &mut out).await;
                Ok(out)
            }
        }
    }

    /// `pageStateHints`, skipped for a protected context.
    async fn add_hints(
        &self,
        state: &State,
        cid: u64,
        page: &Page,
        ctx: &ToolContext,
        out: &mut Value,
    ) {
        if state
            .contexts
            .get(&cid)
            .is_some_and(|c| c.protected.is_some())
        {
            return;
        }
        if !self.host.decision_model_bound().await {
            return;
        }
        let url = displayed_url_of(page).await.unwrap_or_default();
        let title = title_of(page).await.unwrap_or_default();
        let text = js(
            page,
            "() => document.body ? document.body.innerText.slice(0, 6000) : ''",
            vec![],
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
        let questions: Map<String, Value> = PAGE_QUESTIONS
            .iter()
            .map(|(k, i)| {
                (
                    (*k).to_owned(),
                    json!({ "type": "noul", "instructions": i }),
                )
            })
            .collect();
        let state = json!({ "url": url, "title": title, "text": text });
        let Some(Value::Object(answers)) = self
            .host
            .decide_page_state(ctx, state, Value::Object(questions))
            .await
        else {
            return;
        };
        let hints: Vec<&String> = answers
            .iter()
            .filter(|(_, a)| a["type"] == "noul" && a["p"].as_f64().is_some_and(|p| p >= HINT_P))
            .map(|(k, _)| k)
            .collect();
        if !hints.is_empty() {
            out["pageState"] = json!(hints);
        }
    }

    async fn screenshot(
        &self,
        page: &Page,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let bytes = if truthy(args.get("selector")) {
            let sel = args.get("selector").map(js_string).unwrap_or_default();
            let (x, y, width, height) =
                injected::element_box(page, &sel, "locator.screenshot").await?;
            let clip = Clip {
                x,
                y,
                width,
                height,
                scale: 1.0,
            };
            capture(page, Some(clip), true).await?
        } else if truthy(args.get("fullPage")) {
            let r = js(page, "() => ({ w: document.documentElement.scrollWidth, h: document.documentElement.scrollHeight })", vec![])
                .await
                .map_err(|e| page_error("page.screenshot", &e))?;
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
        let url = displayed_url_of(page).await?;
        let Some((path, media)) =
            keep_tool_image(&self.config.workspace, ctx, &bytes, "screenshots")?
        else {
            return Ok(
                json!({ "base64": base64::engine::general_purpose::STANDARD.encode(&bytes), "size": bytes.len(), "url": url }),
            );
        };
        Ok(
            json!({ "path": path, "size": bytes.len(), "url": url, TOOL_MEDIA_KEY: [media.to_json("tool")] }),
        )
    }

    /// `getPage`: owner check, a use of the browser, `assertJudged`.
    fn get_page<'s>(
        &self,
        state: &'s mut State,
        id: &str,
        ctx: &ToolContext,
    ) -> Result<&'s OpenPage, ToolError> {
        if state.pages.get(id).is_some_and(|p| p.owner != owner(ctx)) {
            return Err(failed("Browser page access denied".into()));
        }
        let Some(open) = state.pages.get(id) else {
            return Err(failed(format!(
                "Page not found: {id} (pages close with the browser after {} min idle)",
                idle_minutes(self.config.idle)
            )));
        };
        state.last_used = Some(Instant::now());
        self.assert_judged(state.contexts.get(&open.context), ctx)?;
        Ok(open)
    }

    /// `assertJudged`: under a policy a context is used only through its own
    /// proxy and only by the subject it was opened for.
    fn assert_judged(&self, context: Option<&Context>, ctx: &ToolContext) -> Result<(), ToolError> {
        let Some(judge) = &self.egress else {
            return Ok(());
        };
        match context.and_then(|c| c.judged.as_deref()) {
            None => Err(failed("This browser context was opened before the egress policy applied, so its traffic is not judged. Open a new page (without contextId, or with a new one).".into())),
            Some(key) if key != subject_key(judge.as_ref(), ctx) => Err(failed("This browser context was opened by another tool or agent role, whose egress policy its traffic is judged under. Open a new page (without contextId, or with a new one).".into())),
            Some(_) => Ok(()),
        }
    }

    /// `getOrCreatePage`: a page in the named context, or in a new one.
    async fn page_in(
        &self,
        state: &mut State,
        key: Option<String>,
        ctx: &ToolContext,
    ) -> Result<(Page, u64), ToolError> {
        self.ensure_browser(state).await?;
        if let Some(cid) = key.as_ref().and_then(|k| state.named.get(k)).copied() {
            self.assert_judged(state.contexts.get(&cid), ctx)?;
            let page = self.new_page(state, cid).await?;
            return Ok((page, cid));
        }
        let cid = self
            .new_context(state, self.egress.as_ref(), ctx, key)
            .await?;
        match self.new_page(state, cid).await {
            Ok(page) => Ok((page, cid)),
            Err(e) => {
                self.drop_context(state, cid).await;
                Err(e)
            }
        }
    }

    /// A page in a context of its own for another tool: `websearch` shares
    /// this Chromium as Node's shares `sharedChromium`. Under `egress` the
    /// context is routed through its own egress proxy (`true` = proxied).
    /// Hand it back with [`Self::release`].
    pub(crate) async fn scratch_page(
        &self,
        ctx: &ToolContext,
        egress: Option<&Arc<dyn EgressJudge>>,
    ) -> Result<(Page, u64, bool), ToolError> {
        let mut state = self.state.lock().await;
        self.ensure_browser(&mut state).await?;
        let cid = self.new_context(&mut state, egress, ctx, None).await?;
        match self.new_page(&state, cid).await {
            Ok(page) => Ok((page, cid, egress.is_some())),
            Err(e) => {
                self.drop_context(&mut state, cid).await;
                Err(e)
            }
        }
    }

    /// Whether a Chromium executable has been configured.
    pub(crate) fn chromium_missing(&self) -> bool {
        !self.config.chromium.is_file()
    }

    /// `page.close()` + `context.close()` for a [`Self::scratch_page`].
    pub(crate) async fn release(&self, page: Page, cid: u64) {
        let mut state = self.state.lock().await;
        state.last_used = Some(Instant::now());
        self.discard(&mut state, page, cid).await;
    }

    /// A new context (`browser.newContext`), named by `key` or the page's own.
    async fn new_context(
        &self,
        state: &mut State,
        egress: Option<&Arc<dyn EgressJudge>>,
        ctx: &ToolContext,
        key: Option<String>,
    ) -> Result<u64, ToolError> {
        // Under an active policy the context is routed through its own proxy.
        let proxy = match egress {
            Some(judge) => {
                let host = self.host.clone();
                Some(
                    egress_proxy::start_browser(
                        Arc::new(move |name: String| {
                            let host = host.clone();
                            Box::pin(async move { host.resolve(name).await })
                        }),
                        self.host.private_ip(),
                        Arc::clone(judge),
                        ctx.clone(),
                    )
                    .await
                    .map_err(|e| failed(e.to_string()))?,
                )
            }
            None => None,
        };
        let mut params = CreateBrowserContextParams::default();
        if let Some(p) = &proxy {
            params.proxy_server = Some(p.url.clone());
            params.proxy_bypass_list = Some("<-loopback>".into());
        }
        let running = state
            .chromium
            .as_ref()
            .ok_or_else(|| failed("Headless browser is not running".into()))?;
        let cdp = running
            .browser
            .create_browser_context(params)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let mut downloads = SetDownloadBehaviorParams::new(SetDownloadBehaviorBehavior::Deny);
        downloads.browser_context_id = Some(cdp.clone());
        if let Err(err) = running.browser.execute(downloads).await {
            if let Err(cleanup) = running.browser.dispose_browser_context(cdp).await {
                tracing::warn!(%cleanup, "Closing browser context after download guard failed");
            }
            return Err(failed(format!(
                "Could not disable browser downloads: {err}"
            )));
        }
        state.next += 1;
        let cid = state.next;
        state.contexts.insert(
            cid,
            Context {
                cdp,
                judged: egress.map(|j| subject_key(j.as_ref(), ctx)),
                _proxy: proxy,
                protected: None,
                scripted: false,
                own: key.is_none(),
            },
        );
        if let Some(k) = key {
            state.named.insert(k, cid);
        }
        Ok(cid)
    }

    async fn new_page(&self, state: &State, cid: u64) -> Result<Page, ToolError> {
        let (Some(running), Some(c)) = (state.chromium.as_ref(), state.contexts.get(&cid)) else {
            return Err(failed("Headless browser is not running".into()));
        };
        let mut params = CreateTargetParams::new("about:blank");
        params.browser_context_id = Some(c.cdp.clone());
        running
            .browser
            .new_page(params)
            .await
            .map_err(|e| failed(e.to_string()))
    }

    /// A page never handed out (refused or failed): closed, with its own context.
    async fn discard(&self, state: &mut State, page: Page, cid: u64) {
        if let Err(err) = self
            .close_page(
                state,
                OpenPage {
                    page,
                    context: cid,
                    owner: String::new(),
                },
            )
            .await
        {
            tracing::warn!(%err, "Closing a refused page failed");
        }
    }

    async fn close_page(&self, state: &mut State, open: OpenPage) -> Result<(), String> {
        let closed = open.page.close().await.map_err(|e| e.to_string());
        if state.contexts.get(&open.context).is_some_and(|c| c.own)
            && !state
                .pages
                .values()
                .any(|page| page.context == open.context)
        {
            self.drop_context(state, open.context).await;
        }
        closed
    }

    async fn drop_context(&self, state: &mut State, cid: u64) {
        let Some(c) = state.contexts.remove(&cid) else {
            return;
        };
        state.named.retain(|_, v| *v != cid);
        if let Some(running) = &state.chromium
            && let Err(err) = running.browser.dispose_browser_context(c.cdp).await
        {
            tracing::warn!(%err, "Closing a page context failed");
        }
    }

    /// `sharedChromium.get()`: the running browser, launched if needed.
    async fn ensure_browser(&self, state: &mut State) -> Result<(), ToolError> {
        state.last_used = Some(Instant::now());
        if let Some(running) = &state.chromium {
            if running.alive() {
                return Ok(());
            }
            // Crashed or gone: its pages and contexts went with it.
            state.forget_all();
            if let Some(dead) = state.chromium.take() {
                dead.handler.abort();
                dead.idle.abort();
            }
        }
        if self.chromium_missing() {
            return Err(failed(
                "Chromium or Google Chrome was not found. Install one on the server or set OCTIPUS_CHROMIUM_PATH.".into(),
            ));
        }
        let profile = tempfile::Builder::new()
            .prefix("octipus-chromium-")
            .tempdir()
            .map_err(|e| failed(e.to_string()))?;
        let launch = chromium_launch(&self.config.chromium, profile.path(), &self.config.args)
            .build()
            .map_err(failed)?;
        let (mut browser, mut handler) = chromiumoxide::Browser::launch(launch)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let pid = browser
            .get_mut_child()
            .and_then(|c| c.inner.id())
            .and_then(|id| Pid::from_raw(i32::try_from(id).ok()?));
        let exit = Arc::new(OnceLock::new());
        let exit_seen = Arc::clone(&exit);
        // chromiumoxide's handler stays pending once the socket closes and
        // only re-arms its request-timeout sweep when something wakes it: a
        // dead Chromium would leave every in-flight command waiting forever.
        // The tick re-polls it and watches the process; on exit the handler
        // is dropped, which fails every pending command at once.
        let handler = tokio::spawn(async move {
            let mut tick = tokio::time::interval(EXIT_POLL);
            loop {
                tokio::select! {
                    event = handler.next() => match event {
                        Some(Err(err)) => tracing::debug!(%err, "Headless browser connection event failed"),
                        Some(Ok(())) => {}
                        None => return,
                    },
                    _ = tick.tick() => {
                        if let Some(status) = pid.and_then(exit_status) {
                            tracing::warn!(%status, "Headless browser exited");
                            let _ = exit_seen.set(status);
                            return;
                        }
                    }
                }
            }
        });
        let idle = tokio::spawn(idle_watch(Arc::downgrade(&self.state), self.config.idle));
        tracing::info!("Headless browser launched");
        state.chromium = Some(Running {
            browser,
            handler,
            pid,
            exit,
            idle,
            _profile: profile,
        });
        Ok(())
    }
}

/// The launch configuration shared by the tool and the capability probe.
fn chromium_launch(
    chromium: &std::path::Path,
    profile: &std::path::Path,
    extra_args: &[String],
) -> chromiumoxide::browser::BrowserConfigBuilder {
    let args: Vec<String> = PLAYWRIGHT_CHROMIUM_ARGS
        .iter()
        .chain(&BROWSER_HARDENING_ARGS)
        .map(|a| (*a).to_owned())
        .chain(extra_args.iter().cloned())
        .map(|a| a.trim_start_matches("--").to_owned())
        .collect();
    chromiumoxide::BrowserConfig::builder()
        .chrome_executable(chromium)
        .new_headless_mode()
        .disable_default_args()
        .user_data_dir(profile)
        .viewport(Viewport {
            width: 1280,
            height: 720,
            ..Viewport::default()
        })
        .request_timeout(Duration::from_millis(DEFAULT_TIMEOUT_MS))
        .args(args)
}

/// Launch sandboxed Chromium and execute JavaScript in a local page.
///
/// # Errors
///
/// Returns the launch diagnostic or an error if the `DevTools` connection or
/// renderer fails.
pub async fn probe_chromium(chromium: &std::path::Path) -> Result<(), String> {
    let profile = tempfile::Builder::new()
        .prefix("octipus-chromium-probe-")
        .tempdir()
        .map_err(|err| err.to_string())?;
    let timeout = Duration::from_secs(5);
    // This local probe has no reason to make external requests.
    let config = chromium_launch(
        chromium,
        profile.path(),
        &["--proxy-server=http://127.0.0.1:9".into()],
    )
    .launch_timeout(timeout)
    .request_timeout(timeout)
    .build()?;
    let (mut browser, mut handler) = chromiumoxide::Browser::launch(config)
        .await
        .map_err(|err| err.to_string())?;
    let handler = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some(event) = handler.next().await {
            if let Err(err) = event {
                tracing::debug!(%err, "Headless browser probe connection event failed");
            }
        }
    }));
    let outcome = tokio::time::timeout(timeout, async {
        let page = browser.new_page("about:blank").await?;
        page.evaluate("document.readyState").await?;
        Ok::<(), chromiumoxide::error::CdpError>(())
    })
    .await;
    close_browser(&mut browser).await;
    drop(handler);
    outcome
        .map_err(|_| "Chromium renderer did not respond within 5 seconds".to_owned())?
        .map_err(|err| err.to_string())
}

/// How often the handler task checks whether Chromium is still running.
const EXIT_POLL: Duration = Duration::from_millis(200);

impl Running {
    /// Usable for the next call. The handler task only notices an exit on
    /// its next tick, while a failed call already sees it via `exited`: an
    /// immediate retry must relaunch rather than reuse the dead browser.
    fn alive(&self) -> bool {
        !self.handler.is_finished() && self.exited().is_none()
    }

    /// How Chromium exited, if it did (seen by the handler task or now).
    fn exited(&self) -> Option<String> {
        self.exit
            .get()
            .cloned()
            .or_else(|| self.pid.and_then(exit_status))
    }
}

/// The child's exit, without reaping it (chromiumoxide's `wait`/`kill` and
/// `Drop` reap): `None` while it runs.
fn exit_status(pid: Pid) -> Option<String> {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    match rustix::process::waitid(WaitId::Pid(pid), options) {
        Ok(None) => None,
        Ok(Some(s)) => Some(match (s.exit_status(), s.terminating_signal()) {
            (Some(code), _) => format!("exit code {code}"),
            (None, Some(sig)) => format!("signal {sig}"),
            (None, None) => "exited".into(),
        }),
        // ECHILD: already reaped, so it exited.
        Err(err) => Some(format!("no longer running: {err}")),
    }
}

/// Close the browser once nobody used it for `idle` (`checkIdle`).
async fn idle_watch(state: Weak<Mutex<State>>, idle: Duration) {
    let mut wait = idle;
    loop {
        tokio::time::sleep(wait).await;
        let Some(state) = state.upgrade() else { return };
        let mut state = state.lock().await;
        let used = state.last_used.map_or(idle, |t| t.elapsed());
        if used < idle {
            wait = idle.saturating_sub(used);
            continue;
        }
        tracing::info!(idle_ms = used.as_millis(), "Closing idle headless browser");
        state.forget_all();
        if let Some(running) = state.chromium.take() {
            close_running(running).await;
        }
        return;
    }
}

async fn close_running(mut running: Running) {
    close_browser(&mut running.browser).await;
    running.handler.abort();
    tracing::info!("Headless browser closed");
}

async fn close_browser(browser: &mut chromiumoxide::Browser) {
    // Browser::close waits on a one-shot acknowledgement, without the CDP
    // request timeout. Chromium may exit before answering or stop responding.
    let grace = Duration::from_secs(5);
    match tokio::time::timeout(grace, browser.close()).await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::error!(%err, "Closing the headless browser failed");
            kill_browser(browser).await;
        }
        Err(err) => {
            tracing::error!(%err, "Closing the headless browser timed out");
            kill_browser(browser).await;
        }
    }
    match tokio::time::timeout(grace, browser.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::error!(%err, "Reaping the headless browser failed");
            kill_browser(browser).await;
        }
        Err(err) => {
            tracing::error!(%err, "Waiting for the headless browser timed out");
            kill_browser(browser).await;
        }
    }
}

async fn kill_browser(browser: &mut chromiumoxide::Browser) {
    // chromiumoxide's kill also reaps the child.
    if let Some(Err(err)) = browser.kill().await {
        tracing::error!(%err, "Killing the headless browser failed");
    }
}

impl<H: BrowserHost> ToolGroup for Browser<H> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        const P: &[Permission] = &[
            Permission {
                action: "navigate",
                description: "Open and navigate to URLs in a headless Chromium browser",
                default_level: Level::Ask,
                dangerous: false,
            },
            Permission {
                action: "interact",
                description: "Click buttons, fill forms, and type text on web pages via Chromium",
                default_level: Level::Ask,
                dangerous: false,
            },
            Permission {
                action: "screenshot",
                description: "Capture PNG screenshots of web pages in the headless browser",
                default_level: Level::Allow,
                dangerous: false,
            },
            Permission {
                action: "execute",
                description: "Run arbitrary JavaScript code in the context of the loaded web page",
                default_level: Level::Ask,
                dangerous: true,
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
        tokio::runtime::Handle::try_current()
            .map_err(|e| failed(e.to_string()))?
            .block_on(self.run_async(name, args, ctx))
    }
}

fn failed(m: String) -> ToolError {
    ToolError::Failed(m)
}

/// `owner(context)`.
fn owner(ctx: &ToolContext) -> String {
    format!(
        "{}:{}:{}",
        ctx.user_id,
        ctx.workspace_id.as_deref().unwrap_or_default(),
        if ctx.in_space { "shared" } else { "private" }
    )
}

fn named_context_key(args: &Map<String, Value>, ctx: &ToolContext) -> Option<String> {
    truthy(args.get("contextId"))
        .then(|| format!("{}:{}", owner(ctx), js_string(&args["contextId"])))
}

/// `egressSubjectKey`: who a context was opened for.
fn subject_key(judge: &dyn EgressJudge, ctx: &ToolContext) -> String {
    json!([ctx.user_id, ID, judge.role(ctx)]).to_string()
}

fn idle_minutes(idle: Duration) -> u64 {
    (idle.as_secs() + 30) / 60
}

/// `generatePageId`: `page_<ms>_<base36>`.
fn generate_page_id() -> String {
    let ms = chrono::Utc::now().timestamp_millis();
    let n = uuid::Uuid::new_v4().as_u128();
    let tail: String = (0..6)
        .map(|i| {
            char::from_digit(u32::try_from((n >> (i * 6)) % 36).unwrap_or(0), 36).unwrap_or('0')
        })
        .collect();
    format!("page_{ms}_{tail}")
}

/// `egressTargetOf`: host, port (or the scheme's), scheme; `None` off http(s).
pub(crate) fn egress_target_of(url: &str) -> Option<EgressTarget> {
    let u = url::Url::parse(url).ok()?;
    let scheme = match u.scheme() {
        "http" => "http",
        "https" => "https",
        _ => return None,
    };
    Some(EgressTarget {
        host: u.host_str()?.to_owned(),
        port: u32::from(u.port_or_known_default()?),
        scheme,
    })
}

/// A JSON object of the present (non-undefined) values, as `JSON.stringify` drops undefined.
fn omit_absent(fields: &[(&str, Option<&Value>)]) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|(k, v)| v.map(|v| ((*k).to_owned(), v.clone())))
            .collect(),
    )
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // finite and positive
fn ms(v: f64) -> u64 {
    if v.is_finite() && v > 0.0 {
        v as u64
    } else {
        0
    }
}

/// Playwright's error text: `<api>: <first line of the cause>`.
fn page_error(api: &str, cause: &str) -> ToolError {
    failed(format!(
        "{api}: {}",
        cause.lines().next().unwrap_or_default()
    ))
}

/// `PagePaperFormats` (inches).
fn paper(format: &str) -> Option<(f64, f64)> {
    Some(match format.to_lowercase().as_str() {
        "letter" => (8.5, 11.0),
        "legal" => (8.5, 14.0),
        "tabloid" => (11.0, 17.0),
        "ledger" => (17.0, 11.0),
        "a0" => (33.1102, 46.811),
        "a1" => (23.3858, 33.1102),
        "a2" => (16.5354, 23.3858),
        "a3" => (11.6929, 16.5354),
        "a4" => (8.2677, 11.6929),
        "a5" => (5.8268, 8.2677),
        "a6" => (4.1339, 5.8268),
        _ => return None,
    })
}

/// `page.goto(url, { timeout })`: the main frame's document response (none
/// for `about:` or a same-document jump), or Playwright's error text.
pub(crate) async fn goto(
    page: &Page,
    url: &str,
    timeout_ms: u64,
) -> Result<Option<chromiumoxide::cdp::browser_protocol::network::Response>, String> {
    // Chromium does not commit a new document when revisiting the same
    // fragment. Waiting for a load event in this case would time out.
    if url.contains('#') && url_of(page).await.is_ok_and(|current| current == url) {
        return Ok(None);
    }
    let mut responses = page
        .event_listener::<EventResponseReceived>()
        .await
        .map_err(|e| e.to_string())?;
    let main = page.mainframe().await.ok().flatten();
    let timeout = format!("page.goto: Timeout {timeout_ms}ms exceeded.");
    match tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        page.goto(NavigateParams::new(url)),
    )
    .await
    {
        Err(_) | Ok(Err(CdpError::Timeout)) => return Err(timeout),
        Ok(Err(other)) => {
            let at = display_url(url);
            let detail = other.to_string().replace(url, &at);
            return Err(format!("page.goto: {detail} at {at}"));
        }
        Ok(Ok(_)) => {}
    }
    let mut response = None;
    while let Some(Some(event)) = responses.next().now_or_never() {
        if event.r#type == ResourceType::Document && (main.is_none() || event.frame_id == main) {
            response = Some(event.response.clone());
        }
    }
    Ok(response)
}

/// Navigate and judge where it went (`judgeNavigation`): `Some(reason)`
/// when the SSRF check blocks the page; a policy refusal is an error.
pub(crate) async fn judge_navigation(
    page: &Page,
    url: &str,
    proxied: bool,
    private_ip: fn(IpAddr) -> bool,
    timeout_ms: u64,
) -> Result<Option<String>, ToolError> {
    let response = goto(page, url, timeout_ms).await.map_err(|message| {
        failed(if proxied {
            explain_proxy_failure(&message)
        } else {
            message
        })
    })?;
    let Some(response) = response else {
        return Ok(None);
    };
    if proxied {
        let refused = response
            .headers
            .inner()
            .as_object()
            .and_then(|h| {
                h.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(EGRESS_REFUSED_HEADER))
            })
            .and_then(|(_, v)| v.as_str().map(str::to_owned));
        if response.status == 403
            && let Some(reason) = refused
        {
            return Err(failed(format!(
                "Network access refused by the egress proxy: {reason}. Do not retry this host; use an allowed source or ask the user."
            )));
        }
        return Ok(None);
    }
    // ponytail: `assertBrowserNavigationAllowed` (the redirect-chain backstop)
    // has nothing to do here: it applies only under a policy, and under a
    // policy every context is proxied (returned above). Port it if
    // unproxied contexts are ever allowed under a policy.
    let ip = response
        .remote_ip_address
        .as_deref()
        .map(|a| a.trim_start_matches('[').trim_end_matches(']'))
        .filter(|a| !a.is_empty());
    Ok(ip.and_then(|a| {
        let parsed: IpAddr = a.parse().ok()?;
        private_ip(parsed).then(|| format!("Connected to private/reserved IP {a}"))
    }))
}

/// `explainProxyFailure`.
fn explain_proxy_failure(message: &str) -> String {
    if message.contains("ERR_TUNNEL_CONNECTION_FAILED")
        || message.contains("ERR_PROXY_CONNECTION_FAILED")
    {
        format!(
            "Network access refused by the egress proxy (the egress policy or the private-address guard). Do not retry this host; use an allowed source or ask the user. ({})",
            message.lines().next().unwrap_or_default()
        )
    } else {
        message.to_owned()
    }
}

/// Call a page function with JSON arguments (`Runtime.callFunctionOn` on the
/// global object; the arguments never enter the source). The page's answer
/// by value, or the exception's text.
pub(crate) async fn js(page: &Page, decl: &str, args: Vec<Value>) -> Result<Value, String> {
    let global = page
        .execute(EvaluateParams::new("globalThis"))
        .await
        .map_err(|e| e.to_string())?
        .result
        .result
        .object_id
        .ok_or("The page has no global object")?;
    let mut call = CallFunctionOnParams::new(decl);
    call.object_id = Some(global);
    call.arguments = Some(
        args.into_iter()
            .map(|v| CallArgument {
                value: Some(v),
                ..Default::default()
            })
            .collect(),
    );
    call.return_by_value = Some(true);
    call.await_promise = Some(true);
    let res = page.execute(call).await.map_err(|e| e.to_string())?.result;
    if let Some(ex) = res.exception_details {
        return Err(thrown(ex));
    }
    Ok(res.result.value.unwrap_or(Value::Null))
}

/// An exception's text as Playwright's `getExceptionMessage` gives it.
fn thrown(ex: ExceptionDetails) -> String {
    ex.exception
        .and_then(|o| o.description.or_else(|| o.value.map(|v| js_string(&v))))
        .unwrap_or(ex.text)
}

/// `page.type`: focus the first match, then press each character.
async fn type_text(page: &Page, sel: &str, text: &str) -> Result<(), ToolError> {
    injected::focus(page, sel, "page.type").await?;
    for c in text.chars() {
        let name = match c {
            '\n' | '\r' => "Enter".to_owned(),
            '\t' => "Tab".to_owned(),
            c => c.to_string(),
        };
        match key_definition(&name) {
            Some(def) => key(page, &def, 0).await?,
            None => {
                page.execute(InsertTextParams::new(c.to_string()))
                    .await
                    .map_err(|e| failed(e.to_string()))?;
            }
        }
    }
    Ok(())
}

pub(crate) async fn url_of(page: &Page) -> Result<String, ToolError> {
    js(page, "() => location.href", vec![])
        .await
        .map(|v| v.as_str().unwrap_or_default().to_owned())
        .map_err(failed)
}

/// Keep callback credentials and URL user info out of tool results. The
/// fragment is removed regardless of its format because it can be opaque.
pub(crate) fn display_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return if raw == "about:blank" {
            raw.to_owned()
        } else {
            format!("{}:", url.scheme())
        };
    }
    let _ = url.set_password(None);
    let _ = url.set_username("");
    url.set_fragment(None);
    if let Some(query) = url.query() {
        let safe = query
            .split('&')
            .filter(|pair| {
                url::form_urlencoded::parse(pair.as_bytes())
                    .next()
                    .is_some_and(|(key, _)| !sensitive_query_key(&key))
            })
            .collect::<Vec<_>>()
            .join("&");
        url.set_query((!safe.is_empty()).then_some(&safe));
    }
    url.into()
}

fn sensitive_query_key(key: &str) -> bool {
    let key: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    key.contains("token")
        || key.contains("password")
        || key.contains("secret")
        || key.ends_with("signature")
        || key.ends_with("credential")
        || matches!(
            key.as_str(),
            "apikey"
                | "assertion"
                | "auth"
                | "authcode"
                | "authorization"
                | "authorizationcode"
                | "code"
                | "codeverifier"
                | "key"
                | "oauthverifier"
                | "otp"
                | "passcode"
                | "passwd"
                | "pwd"
                | "relaystate"
                | "samlrequest"
                | "samlresponse"
                | "session"
                | "sessionid"
                | "sid"
                | "sig"
                | "state"
                | "ticket"
        )
}

async fn displayed_url_of(page: &Page) -> Result<String, ToolError> {
    url_of(page).await.map(|url| display_url(&url))
}

pub(crate) async fn title_of(page: &Page) -> Result<String, ToolError> {
    js(page, "() => document.title", vec![])
        .await
        .map(|v| v.as_str().unwrap_or_default().to_owned())
        .map_err(failed)
}

/// A key of Playwright's US layout that the tool's callers press.
struct KeyDef {
    key: String,
    code: String,
    key_code: i64,
    text: Option<String>,
}

fn key_definition(name: &str) -> Option<KeyDef> {
    let named = |key: &str, code: &str, key_code: i64, text: Option<&str>| KeyDef {
        key: key.into(),
        code: code.into(),
        key_code,
        text: text.map(str::to_owned),
    };
    Some(match name {
        "Enter" => named("Enter", "Enter", 13, Some("\r")),
        "Tab" => named("Tab", "Tab", 9, None),
        "Escape" => named("Escape", "Escape", 27, None),
        "Backspace" => named("Backspace", "Backspace", 8, None),
        "Delete" => named("Delete", "Delete", 46, None),
        "Insert" => named("Insert", "Insert", 45, None),
        "Home" => named("Home", "Home", 36, None),
        "End" => named("End", "End", 35, None),
        "PageUp" => named("PageUp", "PageUp", 33, None),
        "PageDown" => named("PageDown", "PageDown", 34, None),
        "ArrowLeft" => named("ArrowLeft", "ArrowLeft", 37, None),
        "ArrowUp" => named("ArrowUp", "ArrowUp", 38, None),
        "ArrowRight" => named("ArrowRight", "ArrowRight", 39, None),
        "ArrowDown" => named("ArrowDown", "ArrowDown", 40, None),
        "Space" | " " => named(" ", "Space", 32, Some(" ")),
        "Shift" => named("Shift", "ShiftLeft", 16, None),
        "Control" => named("Control", "ControlLeft", 17, None),
        "Alt" => named("Alt", "AltLeft", 18, None),
        "Meta" => named("Meta", "MetaLeft", 91, None),
        f if f.len() > 1
            && f.starts_with('F')
            && f[1..].parse::<i64>().is_ok_and(|n| (1..=12).contains(&n)) =>
        {
            let n: i64 = f[1..].parse().unwrap_or(1);
            named(f, f, 111 + n, None)
        }
        _ => {
            let mut chars = name.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return None;
            };
            if !c.is_ascii_graphic() {
                return None;
            }
            let (code, key_code) = if c.is_ascii_alphabetic() {
                (
                    format!("Key{}", c.to_ascii_uppercase()),
                    i64::from(u32::from(c.to_ascii_uppercase())),
                )
            } else if c.is_ascii_digit() {
                (format!("Digit{c}"), i64::from(u32::from(c)))
            } else {
                (String::new(), 0)
            };
            KeyDef {
                key: c.to_string(),
                code,
                key_code,
                text: Some(c.to_string()),
            }
        }
    })
}

/// Bits of CDP's `modifiers`.
fn modifier_bit(key: &str) -> i64 {
    match key {
        "Alt" => 1,
        "Control" => 2,
        "Meta" => 4,
        "Shift" => 8,
        _ => 0,
    }
}

async fn key_event(
    page: &Page,
    kind: DispatchKeyEventType,
    def: &KeyDef,
    modifiers: i64,
    text: Option<String>,
) -> Result<(), ToolError> {
    let mut e = DispatchKeyEventParams::new(kind);
    e.key = Some(def.key.clone());
    e.code = Some(def.code.clone());
    e.windows_virtual_key_code = Some(def.key_code);
    e.modifiers = Some(modifiers);
    e.unmodified_text.clone_from(&text);
    e.text = text;
    page.execute(e)
        .await
        .map(drop)
        .map_err(|e| failed(e.to_string()))
}

/// Down and up of one key.
async fn key(page: &Page, def: &KeyDef, modifiers: i64) -> Result<(), ToolError> {
    // With Control/Alt/Meta held, a key types nothing.
    let text = if modifiers.trailing_zeros() >= 3 {
        def.text.clone().map(|t| {
            if modifiers & 8 != 0 {
                t.to_uppercase()
            } else {
                t
            }
        })
    } else {
        None
    };
    let down = if text.is_some() {
        DispatchKeyEventType::KeyDown
    } else {
        DispatchKeyEventType::RawKeyDown
    };
    key_event(page, down, def, modifiers, text).await?;
    key_event(page, DispatchKeyEventType::KeyUp, def, modifiers, None).await
}

/// `keyboard.press`: `Mod+Mod+Key`, modifiers down in order and up in reverse.
async fn press(page: &Page, combo: &str, api: &str) -> Result<(), ToolError> {
    let mut tokens: Vec<&str> = combo.split('+').collect();
    // `Shift++` and `+` press the plus key.
    if combo.ends_with('+') && tokens.len() >= 2 {
        tokens.truncate(tokens.len() - 2);
        tokens.push("+");
    }
    let mut defs = Vec::new();
    for t in &tokens {
        defs.push(key_definition(t).ok_or_else(|| failed(format!("{api}: Unknown key: \"{t}\"")))?);
    }
    let Some(main) = defs.pop() else {
        return Err(failed(format!("{api}: Unknown key: \"{combo}\"")));
    };
    let mut modifiers = 0;
    for d in &defs {
        modifiers |= modifier_bit(&d.key);
        key_event(page, DispatchKeyEventType::RawKeyDown, d, modifiers, None).await?;
    }
    key(page, &main, modifiers).await?;
    for d in defs.iter().rev() {
        modifiers &= !modifier_bit(&d.key);
        key_event(page, DispatchKeyEventType::KeyUp, d, modifiers, None).await?;
    }
    Ok(())
}

pub(crate) async fn capture(
    page: &Page,
    clip: Option<Clip>,
    beyond: bool,
) -> Result<Vec<u8>, ToolError> {
    let params = CaptureScreenshotParams {
        format: Some(CaptureScreenshotFormat::Png),
        clip,
        capture_beyond_viewport: Some(beyond),
        ..Default::default()
    };
    let res = page
        .execute(params)
        .await
        .map_err(|e| page_error("page.screenshot", &e.to_string()))?;
    base64::engine::general_purpose::STANDARD
        .decode::<&str>(res.result.data.as_ref())
        .map_err(|e| failed(e.to_string()))
}

/// `page.content()`: the doctype plus the document element's markup.
pub(crate) const CONTENT: &str = "() => { let s = ''; if (document.doctype) s = new XMLSerializer().serializeToString(document.doctype); if (document.documentElement) s += document.documentElement.outerHTML; return s; }";

/// `page.evaluate(string)`: indirect `eval`, promises awaited, the value as
/// `JSON.stringify({ result })` leaves it after Playwright's round trip.
const EVALUATE: &str = "async (script) => { const result = await globalThis.eval(script); return JSON.stringify({ result }); }";

const SCROLL: &str = "(direction, amount) => { const map = { down: [0, amount], up: [0, -amount], right: [amount, 0], left: [-amount, 0] }; const [x, y] = map[direction] || [0, amount]; window.scrollBy(x, y); }";

/// `fillLoginFields` (src/tools/browser/login-fill.ts), unchanged.
const FILL_LOGIN_FIELDS: &str = r"function fillLoginFields(input) {
  if (location.origin !== input.origin) return false;
  const users = document.querySelectorAll(input.usernameSelector);
  const passwords = document.querySelectorAll(input.passwordSelector);
  if (users.length !== 1 || passwords.length !== 1) return false;
  const user = users[0], password = passwords[0];
  if (!(user instanceof HTMLInputElement) || !(password instanceof HTMLInputElement) || user === password) return false;
  if (!['text', 'email', 'tel'].includes(user.type) || password.type !== 'password') return false;
  if ([user, password].some(el => el.disabled || el.readOnly || !el.getClientRects().length)) return false;
  if (user.form !== password.form) return false;
  if (user.form && new URL(user.form.action, location.href).origin !== input.origin) return false;
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set;
  if (!setter) return false;
  setter.call(user, input.username); setter.call(password, input.password);
  for (const el of [user, password]) { el.dispatchEvent(new Event('input', { bubbles: true })); el.dispatchEvent(new Event('change', { bubbles: true })); }
  return true;
}";

#[allow(clippy::too_many_lines)] // the schema table
fn handlers() -> Vec<Handler> {
    let h = |name: &'static str,
             description: &'static str,
             parameters: Value,
             permission_action: &'static str| Handler {
        name,
        description,
        parameters,
        permission_action,
    };
    let page = || ("pageId", "string", "Page ID", true, None);
    vec![
        h(
            "fill_login",
            "Fill a saved Login on its exact domain. Credentials stay out of tool arguments. Does not submit.",
            parameter_schema(&[
                ("credential", "string", "Vault Login entry name", true, None),
                page(),
                (
                    "usernameSelector",
                    "string",
                    "Unique username input CSS selector",
                    true,
                    None,
                ),
                (
                    "passwordSelector",
                    "string",
                    "Unique password input CSS selector",
                    true,
                    None,
                ),
            ]),
            "interact",
        ),
        h(
            "open",
            "Open a new browser page",
            parameter_schema(&[
                ("url", "string", "URL to navigate to", true, None),
                ("contextId", "string", "Browser context ID", false, None),
                (
                    "headless",
                    "boolean",
                    "Run headless",
                    false,
                    Some(json!(true)),
                ),
            ]),
            "navigate",
        ),
        h(
            "navigate",
            "Navigate to a URL on an existing page",
            parameter_schema(&[page(), ("url", "string", "URL to navigate to", true, None)]),
            "navigate",
        ),
        h(
            "list_tabs",
            "List tabs in an owned browser context and get page IDs for newly opened tabs",
            parameter_schema(&[page()]),
            "navigate",
        ),
        h(
            "observe",
            "Observe accessible page elements and get references for selector-based actions",
            parameter_schema(&[page()]),
            "navigate",
        ),
        h(
            "click",
            "Click an element on the page",
            parameter_schema(&[
                page(),
                ("selector", "string", "CSS selector or text", true, None),
            ]),
            "interact",
        ),
        h(
            "type",
            "Type text into an input field",
            parameter_schema(&[
                page(),
                ("selector", "string", "Input selector", true, None),
                ("text", "string", "Text to type", true, None),
                (
                    "clear",
                    "boolean",
                    "Clear field first",
                    false,
                    Some(json!(false)),
                ),
            ]),
            "interact",
        ),
        h(
            "screenshot",
            "Take a screenshot of the page. It is saved in the workspace (path returned); if you can see images it is shown to you, otherwise look at it with vision__view_image.",
            parameter_schema(&[
                page(),
                (
                    "fullPage",
                    "boolean",
                    "Capture full page",
                    false,
                    Some(json!(false)),
                ),
                (
                    "selector",
                    "string",
                    "Element selector to screenshot",
                    false,
                    None,
                ),
            ]),
            "screenshot",
        ),
        h(
            "get_text",
            "Get text content from the page",
            parameter_schema(&[
                page(),
                ("selector", "string", "Element selector", false, None),
            ]),
            "navigate",
        ),
        h(
            "get_html",
            "Get HTML content from the page",
            parameter_schema(&[
                page(),
                ("selector", "string", "Element selector", false, None),
            ]),
            "navigate",
        ),
        h(
            "evaluate",
            "Execute JavaScript in the page context",
            parameter_schema(&[page(), ("script", "string", "JavaScript code", true, None)]),
            "execute",
        ),
        h(
            "wait_for",
            "Wait for an element or condition",
            with_enum(
                parameter_schema(&[
                    page(),
                    ("selector", "string", "Element selector", false, None),
                    (
                        "state",
                        "string",
                        "Element state",
                        false,
                        Some(json!("visible")),
                    ),
                    (
                        "timeout",
                        "number",
                        "Timeout in ms",
                        false,
                        Some(json!(DEFAULT_TIMEOUT_MS)),
                    ),
                ]),
                "state",
                &["visible", "hidden", "attached", "detached"],
            ),
            "navigate",
        ),
        h(
            "close",
            "Close a browser page",
            parameter_schema(&[page()]),
            "navigate",
        ),
        h(
            "select",
            "Select an option from a dropdown",
            parameter_schema(&[
                page(),
                ("selector", "string", "Select element selector", true, None),
                ("value", "string", "Option value or label", true, None),
            ]),
            "interact",
        ),
        h(
            "scroll",
            "Scroll the page",
            with_enum(
                parameter_schema(&[
                    page(),
                    (
                        "direction",
                        "string",
                        "Scroll direction",
                        false,
                        Some(json!("down")),
                    ),
                    (
                        "amount",
                        "number",
                        "Scroll amount in pixels",
                        false,
                        Some(json!(500)),
                    ),
                ]),
                "direction",
                &["up", "down", "left", "right"],
            ),
            "interact",
        ),
        h(
            "hover",
            "Hover over an element on the page",
            parameter_schema(&[
                page(),
                ("selector", "string", "CSS selector to hover", true, None),
            ]),
            "interact",
        ),
        h(
            "press_key",
            "Press a keyboard key on the page",
            parameter_schema(&[
                page(),
                (
                    "key",
                    "string",
                    "Key to press (Enter, Tab, Escape, etc.)",
                    true,
                    None,
                ),
            ]),
            "interact",
        ),
        h(
            "drag",
            "Drag an element to a target position",
            parameter_schema(&[
                page(),
                (
                    "sourceSelector",
                    "string",
                    "Source element selector",
                    true,
                    None,
                ),
                (
                    "targetSelector",
                    "string",
                    "Target element selector",
                    true,
                    None,
                ),
            ]),
            "interact",
        ),
        h(
            "pdf",
            "Generate a PDF of the current page",
            parameter_schema(&[
                page(),
                (
                    "format",
                    "string",
                    "Paper format (A4, Letter, etc.)",
                    false,
                    Some(json!("A4")),
                ),
            ]),
            "screenshot",
        ),
    ]
}

/// `createParameterSchema`'s `enum` on one property (after `default`).
fn with_enum(mut schema: Value, prop: &str, values: &[&str]) -> Value {
    schema["properties"][prop]["enum"] = json!(values);
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_display_url_omits_callback_credentials() {
        assert_eq!(
            display_url(
                "https://user:pass@example.org/callback?tab=mine&%63ode=oauth-code&ID_Token=jwt&state=state&x-amz-signature=abc#access_token=secret"
            ),
            "https://example.org/callback?tab=mine"
        );
        assert_eq!(
            display_url("https://example.org/path?query=one%20two&tag=1&tag=2#opaque-secret"),
            "https://example.org/path?query=one%20two&tag=1&tag=2"
        );
        assert_eq!(display_url("about:blank"), "about:blank");
        assert_eq!(display_url("data:text/html,private"), "data:");
    }

    #[tokio::test]
    async fn chromium_probe_requires_an_operative_browser() {
        assert!(
            probe_chromium(std::path::Path::new("/bin/true"))
                .await
                .is_err()
        );
        if let Some(path) = std::env::var_os("OCTIPUS_TEST_CHROMIUM") {
            assert_eq!(probe_chromium(std::path::Path::new(&path)).await, Ok(()));
        }
    }

    #[tokio::test]
    async fn chromium_observation_references_real_elements_without_field_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let Some(chromium) = std::env::var_os("OCTIPUS_TEST_CHROMIUM") else {
            return Ok(());
        };
        let profile = tempfile::tempdir()?;
        let config =
            chromium_launch(std::path::Path::new(&chromium), profile.path(), &[]).build()?;
        let (mut browser, mut handler) = chromiumoxide::Browser::launch(config).await?;
        let handler = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            while handler.next().await.is_some() {}
        }));
        let result = async {
            let page = browser.new_page("about:blank").await?;
            page.set_content(
                r#"<label for="account">Account</label>
                <input id="account" value="filled-account-value">
                <label for="password">Password</label>
                <input type="password" id="password" value="filled-password-value">
                <button aria-label="filled-password-value">Other</button>
                <button onclick="this.textContent = 'Clicked'">Continue</button>"#,
            )
            .await?;
            let first = injected::observe(&page).await?;
            let selector = first["elements"]
                .as_array()
                .and_then(|elements| {
                    elements.iter().find(|element| {
                        element["role"] == "button" && element["name"] == "Continue"
                    })
                })
                .and_then(|button| button["selector"].as_str())
                .ok_or("Continue button missing from observation")?;
            pointer(
                &page,
                selector,
                Pointer::Click,
                &mut Mouse::default(),
                "page.click",
            )
            .await?;
            let second = injected::observe(&page).await?;
            let expired = injected::element_value(
                &page,
                selector,
                "el => el.textContent",
                "locator.textContent",
            )
            .await;
            Ok::<_, Box<dyn std::error::Error>>((first, second, expired))
        }
        .await;
        close_browser(&mut browser).await;
        drop(handler);
        let (first, second, expired) = result?;
        let first = first.to_string();
        assert!(first.contains("Account"));
        assert!(!first.contains("filled-account-value"));
        assert!(!first.contains("filled-password-value"));
        assert!(second.to_string().contains("Clicked"));
        assert!(expired.is_err_and(|e| e.to_string().contains("reference expired")));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    async fn shutdown_reaps_a_browser_that_cannot_acknowledge_close() {
        let chromium = std::env::var_os("OCTIPUS_TEST_CHROMIUM").map_or_else(
            || {
                PathBuf::from(std::env::var_os("HOME").unwrap())
                    .join(".cache/ms-playwright/chromium-1254/chrome-linux64/chrome")
            },
            PathBuf::from,
        );
        let profile = tempfile::Builder::new()
            .prefix("octipus-shutdown-test-")
            .tempdir()
            .unwrap();
        let config = chromiumoxide::BrowserConfig::builder()
            .chrome_executable(chromium)
            .new_headless_mode()
            .user_data_dir(profile.path())
            .build()
            .unwrap();
        let (mut browser, mut handler) = chromiumoxide::Browser::launch(config).await.unwrap();
        let handler = tokio::spawn(async move { while handler.next().await.is_some() {} });
        let pid = browser
            .get_mut_child()
            .unwrap()
            .as_mut_inner()
            .id()
            .unwrap();
        let stopped = std::process::Command::new("kill")
            .args(["-STOP", &pid.to_string()])
            .status()
            .unwrap();
        assert!(stopped.success());
        let closed =
            tokio::time::timeout(Duration::from_secs(8), close_browser(&mut browser)).await;
        // Always clean up the test's child, including on the pre-fix failure.
        if closed.is_err() {
            browser.kill().await.unwrap().unwrap();
        }
        handler.abort();
        let _ = handler.await;
        assert!(
            browser.try_wait().unwrap().is_some(),
            "Chromium must be reaped"
        );
        assert!(
            closed.is_ok(),
            "shutdown waited indefinitely for the close acknowledgement"
        );
    }

    /// Review #66: a Chromium exit the handler task has not ticked over yet
    /// must still count as dead, or `ensure_browser` reuses it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    async fn an_exited_browser_is_dead_before_the_handler_notices() {
        let chromium = std::env::var_os("OCTIPUS_TEST_CHROMIUM").map_or_else(
            || {
                PathBuf::from(std::env::var_os("HOME").unwrap())
                    .join(".cache/ms-playwright/chromium-1254/chrome-linux64/chrome")
            },
            PathBuf::from,
        );
        let profile = tempfile::Builder::new()
            .prefix("octipus-alive-test-")
            .tempdir()
            .unwrap();
        let config = chromiumoxide::BrowserConfig::builder()
            .chrome_executable(chromium)
            .new_headless_mode()
            .user_data_dir(profile.path())
            .build()
            .unwrap();
        let (mut browser, _handler) = chromiumoxide::Browser::launch(config).await.unwrap();
        let raw = browser
            .get_mut_child()
            .unwrap()
            .as_mut_inner()
            .id()
            .unwrap();
        let mut running = Running {
            browser,
            // Never finishes: stands in for a handler between ticks.
            handler: tokio::spawn(std::future::pending()),
            pid: Pid::from_raw(i32::try_from(raw).unwrap()),
            exit: Arc::new(OnceLock::new()),
            idle: tokio::spawn(std::future::pending()),
            _profile: profile,
        };
        assert!(running.alive());
        let killed = std::process::Command::new("kill")
            .args(["-KILL", &raw.to_string()])
            .status()
            .unwrap();
        assert!(killed.success());
        let deadline = Instant::now() + Duration::from_secs(10);
        while running.exited().is_none() {
            assert!(Instant::now() < deadline, "SIGKILL not observed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!running.handler.is_finished());
        assert!(!running.alive(), "exited Chromium reported alive");
        running.handler.abort();
        running.idle.abort();
        running.browser.kill().await;
        assert!(
            running.browser.try_wait().unwrap().is_some(),
            "Chromium must be reaped"
        );
    }

    #[test]
    fn keys_and_paper_follow_playwright() {
        assert_eq!(key_definition("Enter").map(|k| k.key_code), Some(13));
        assert_eq!(key_definition("a").map(|k| k.code), Some("KeyA".into()));
        assert_eq!(key_definition("F12").map(|k| k.key_code), Some(123));
        assert!(key_definition("Foo").is_none() && key_definition("ä").is_none());
        assert_eq!(paper("LETTER"), Some((8.5, 11.0)));
        assert!(paper("B5").is_none());
        assert_eq!(idle_minutes(BROWSER_IDLE), 5);
        let id = generate_page_id();
        assert!(id.starts_with("page_") && id.rsplit('_').next().is_some_and(|t| t.len() == 6));
        assert_eq!(
            explain_proxy_failure(
                "page.goto: net::ERR_TUNNEL_CONNECTION_FAILED at https://x/\nmore"
            ),
            "Network access refused by the egress proxy (the egress policy or the private-address guard). Do not retry this host; use an allowed source or ask the user. (page.goto: net::ERR_TUNNEL_CONNECTION_FAILED at https://x/)"
        );
        assert_eq!(
            egress_target_of("https://Ex.com/x").map(|t| (t.host, t.port)),
            Some(("ex.com".into(), 443))
        );
        assert!(egress_target_of("file:///etc").is_none());
    }
}
