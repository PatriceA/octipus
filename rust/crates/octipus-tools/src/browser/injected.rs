//! Playwright's element semantics for the `browser` group: its own
//! `InjectedScript` (`injected-script.js`, vendored verbatim from
//! playwright-core 1.65.0, the version Node's tool runs; Apache-2.0, see
//! `PLAYWRIGHT-LICENSE`) in each page's utility world, and the server half
//! ported from playwright-core (`frames.ts`, `dom.ts`, `crInput.ts`,
//! `crDragDrop.ts`):
//!
//! - selectors: every engine and combinator Playwright has (`css=`, `text=`,
//!   `role=`, `xpath=`, `>>` chains, `:has-text`, `nth=`, …), resolved by
//!   `querySelectorAll` and polled with `retryWithProgressAndBackoff`;
//! - actionability: `checkElementStates` (visible, enabled, stable,
//!   non-inert, editable), scrolling with the four retry scroll options,
//!   `DOM.getContentQuads` for the click point and the hit-target check
//!   (`expectHitTarget` plus the event interceptor), retried with
//!   `_retryAction`'s waits;
//! - `click` waits for a navigation it requested (`waitForSignalsCreatedBy`:
//!   the `Page.enable` round trip flushes the request event, then the main
//!   frame's commit);
//! - `dragAndDrop` moves with `Input.setInterceptDrags` and replays an
//!   intercepted HTML5 drag as `dragEnter`/`drop` (`DragManager`).
//!
//! Regenerate `injected-script.js` after a Playwright upgrade from the
//! repository root (then update the version above and in the file header):
//!
//! ```text
//! node -e 'const s=require("fs").readFileSync("node_modules/playwright-core/lib/coreBundle.js","utf8");
//!   const a=s.indexOf("source5 = ");process.stdout.write(eval(s.slice(a+10,s.indexOf("\n",a)).replace(/;$/,"")))'
//! ```
//!
//! ponytail: main frame only. Selectors entering iframes
//! (`internal:control=enter-frame`) and the frame hit-target chain are not
//! ported; add them with a scenario that needs them.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::dom::{
    GetContentQuadsParams, ScrollIntoViewIfNeededParams,
};
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchDragEventParams, DispatchDragEventType, DispatchMouseEventParams,
    DispatchMouseEventType, DragData, EventDragIntercepted, InsertTextParams, MouseButton,
    SetInterceptDragsParams,
};
use chromiumoxide::cdp::browser_protocol::page::{
    EnableParams, EventFrameNavigated, EventFrameRequestedNavigation, EventFrameStoppedLoading,
    EventNavigatedWithinDocument,
};
use chromiumoxide::cdp::js_protocol::runtime::{
    CallArgument, CallFunctionOnParams, EvaluateParams, ReleaseObjectGroupParams,
    ReleaseObjectParams, RemoteObject, RemoteObjectId,
};
use chromiumoxide::error::CdpError;
use futures_util::{FutureExt as _, StreamExt as _};
use serde_json::{Value, json};

use super::{failed, js, key, key_definition, page_error, thrown};
use crate::ToolError;
use crate::git::js_string;

const SOURCE: &str = include_str!("injected-script.js");
/// The instance's name in the utility world's global object.
const GLOBAL: &str = "__octipusInjectedScript";
/// `FrameExecutionContext.injectedScript()`'s options for Chromium's utility world.
const OPTIONS: &str = r#"{"isUnderTest":false,"sdkLanguage":"javascript","frameSeq":0,"testIdAttributeName":"data-testid","stableRafCount":1,"browserName":"chromium","shouldPrependErrorPrefix":false,"isUtilityWorld":true,"customEngines":[]}"#;

/// Why an evaluation failed.
enum Fail {
    /// The page function threw (`isJavaScriptErrorInEvaluate`) or the
    /// browser went away: not retried.
    Threw(String),
    /// The context or object went away (a navigation, a detached node):
    /// Playwright resolves the selector again.
    Gone,
}

/// A protocol error (no such context or object) is a vanished document;
/// anything else (the connection or browser gone) ends the call, as a closed
/// session does for Playwright.
fn gone(e: CdpError) -> Fail {
    match e {
        CdpError::Chrome(_) => Fail::Gone,
        other => Fail::Threw(other.to_string()),
    }
}

/// An operation's deadline (Playwright's `Progress`); 0 waits forever.
/// Its remote handles share an object group: those of a lookup the deadline
/// abandoned are released with it ([`Progress::release`]).
pub(super) struct Progress<'a> {
    api: &'a str,
    timeout_ms: u64,
    start: Instant,
    group: String,
}

impl<'a> Progress<'a> {
    pub(super) fn new(api: &'a str, timeout_ms: u64) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            api,
            timeout_ms,
            start: Instant::now(),
            group: format!("octipus-op-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        }
    }

    /// Every handle the operation made, also one an abandoned lookup got
    /// after its deadline: the protocol runs the lookup before this.
    async fn release(&self, page: &Page) {
        // Nothing to release is fine.
        let _ = page
            .execute(ReleaseObjectGroupParams::new(self.group.clone()))
            .await;
    }

    fn timed_out(&self) -> ToolError {
        failed(format!(
            "{}: Timeout {}ms exceeded.",
            self.api, self.timeout_ms
        ))
    }

    fn remaining(&self) -> Option<Duration> {
        (self.timeout_ms > 0)
            .then(|| Duration::from_millis(self.timeout_ms).saturating_sub(self.start.elapsed()))
    }

    /// `progress.wait(ms)`: the timeout error if the deadline comes first.
    async fn sleep(&self, ms: u64) -> Result<(), ToolError> {
        let want = Duration::from_millis(ms);
        match self.remaining() {
            Some(left) if left <= want => {
                tokio::time::sleep(left).await;
                Err(self.timed_out())
            }
            _ => {
                tokio::time::sleep(want).await;
                Ok(())
            }
        }
    }

    /// `progress.race(f)`: `f`, or the timeout error.
    async fn race<T>(&self, f: impl Future<Output = T>) -> Result<T, ToolError> {
        match self.remaining() {
            Some(left) => tokio::time::timeout(left, f)
                .await
                .map_err(|_| self.timed_out()),
            None => Ok(f.await),
        }
    }

    fn threw(&self, message: &str) -> ToolError {
        page_error(self.api, message)
    }
}

/// `retryWithProgressAndBackoff`'s waits: [0, 20, 50, 100, 100, 500] ms,
/// without the steps longer than a fifth of the timeout, then the last again.
fn backoff(timeout_ms: u64) -> impl Iterator<Item = u64> {
    let mut scale = vec![20, 50, 100, 100, 500];
    if timeout_ms > 0 {
        while scale.last().is_some_and(|&s| s * 5 > timeout_ms) {
            scale.pop();
        }
    }
    let last = scale.last().copied().unwrap_or(0);
    std::iter::once(0)
        .chain(scale)
        .chain(std::iter::repeat(last))
}

/// The page's utility-world context and its `InjectedScript`, created on
/// first use in each document; a handle in `group`, as is every handle
/// `call_on` gets through it (`objectGroup` is inherited).
async fn injected(page: &Page, group: &str) -> Result<RemoteObjectId, Fail> {
    static CREATE: OnceLock<String> = OnceLock::new();
    let ctx = page
        .secondary_execution_context()
        .await
        .map_err(gone)?
        .ok_or(Fail::Gone)?;
    for expr in [
        format!("globalThis.{GLOBAL}"),
        CREATE
            .get_or_init(|| {
                format!(
                    "globalThis.{GLOBAL} ??= (() => {{ const module = {{}};\n{SOURCE}\nreturn new (module.exports.InjectedScript())(globalThis, {OPTIONS}); }})()"
                )
            })
            .clone(),
    ] {
        let mut eval = EvaluateParams::new(expr);
        eval.context_id = Some(ctx);
        eval.object_group = Some(group.to_owned());
        let res = page.execute(eval).await.map_err(gone)?.result;
        if let Some(ex) = res.exception_details {
            return Err(Fail::Threw(thrown(ex)));
        }
        if let Some(id) = res.result.object_id {
            return Ok(id);
        }
    }
    Err(Fail::Gone)
}

/// An object argument.
fn obj(id: &RemoteObjectId) -> CallArgument {
    CallArgument {
        object_id: Some(id.clone()),
        ..Default::default()
    }
}

/// A JSON argument.
fn val(v: Value) -> CallArgument {
    CallArgument {
        value: Some(v),
        ..Default::default()
    }
}

/// `decl` called on the object `on` (`this`), awaited.
async fn call_on(
    page: &Page,
    on: &RemoteObjectId,
    decl: &str,
    args: Vec<CallArgument>,
    by_value: bool,
) -> Result<RemoteObject, Fail> {
    let mut call = CallFunctionOnParams::new(decl);
    call.object_id = Some(on.clone());
    call.arguments = Some(args);
    call.return_by_value = Some(by_value);
    call.await_promise = Some(true);
    let res = page.execute(call).await.map_err(gone)?.result;
    match res.exception_details {
        Some(ex) => Err(Fail::Threw(thrown(ex))),
        None => Ok(res.result),
    }
}

/// `(injected, ...args) => …` on the page's `InjectedScript`, by value.
async fn with_injected(
    page: &Page,
    inj: &RemoteObjectId,
    body: &str,
    args: Vec<CallArgument>,
) -> Result<Value, Fail> {
    let decl = format!("function(...a) {{ return ({body})(this, ...a); }}");
    Ok(call_on(page, inj, &decl, args, true)
        .await?
        .value
        .unwrap_or(Value::Null))
}

async fn release(page: &Page, id: RemoteObjectId) {
    // A released or collected object is gone anyway.
    let _ = page.execute(ReleaseObjectParams::new(id)).await;
}

/// A bounded accessibility observation in the same isolated world as
/// selector actions. References bind to the actual DOM node in this document.
pub(super) async fn observe(page: &Page) -> Result<Value, ToolError> {
    let p = Progress::new("page.observe", super::DEFAULT_TIMEOUT_MS);
    let prefix = format!("oct-{}-", uuid::Uuid::new_v4().simple());
    let out = async {
        for wait in backoff(p.timeout_ms) {
            p.sleep(wait).await?;
            let result = p
                .race(async {
                    let inj = injected(page, &p.group).await?;
                    with_injected(
                        page,
                        &inj,
                        include_str!("observation.js"),
                        vec![val(json!(prefix))],
                    )
                    .await
                })
                .await?;
            match result {
                Ok(value) => return Ok(value),
                Err(Fail::Gone) => {}
                Err(Fail::Threw(err)) => return Err(p.threw(&err)),
            }
        }
        Err(p.timed_out())
    }
    .await;
    p.release(page).await;
    out
}

/// The server's `parseSelector`: a malformed selector or an unknown engine
/// fails at once, with the parser's message (no `Error:` prefix).
async fn parse(page: &Page, sel: &str, p: &Progress<'_>) -> Result<(), ToolError> {
    for wait in backoff(p.timeout_ms) {
        p.sleep(wait).await?;
        let inj = match injected(page, &p.group).await {
            Ok(inj) => inj,
            Err(Fail::Gone) => continue,
            Err(Fail::Threw(e)) => return Err(p.threw(&e)),
        };
        let out = with_injected(
            page,
            &inj,
            "(injected, sel) => { try { injected.parseSelector(sel); return null; } catch (e) { return String(e.message); } }",
            vec![val(json!(sel))],
        )
        .await;
        release(page, inj).await;
        return match out {
            Ok(Value::String(e)) | Err(Fail::Threw(e)) => Err(p.threw(&e)),
            Ok(_) => Ok(()),
            Err(Fail::Gone) => continue,
        };
    }
    Err(p.timed_out())
}

/// The first element the selector matches now, with the `InjectedScript`;
/// the caller releases both.
async fn first_match(
    page: &Page,
    sel: &str,
    group: &str,
) -> Result<Option<(RemoteObjectId, RemoteObjectId)>, Fail> {
    let inj = injected(page, group).await?;
    let found = call_on(
        page,
        &inj,
        "function(sel) { return this.querySelectorAll(this.parseSelector(sel), document)[0] ?? null; }",
        vec![val(json!(sel))],
        false,
    )
    .await;
    match found {
        Ok(RemoteObject {
            object_id: Some(el),
            ..
        }) => Ok(Some((inj, el))),
        other => {
            release(page, inj).await;
            other.map(|_| None)
        }
    }
}

/// Element state as `frame.waitForSelector` sees it: (attached, visible).
async fn presence(page: &Page, sel: &str, group: &str) -> Result<(bool, bool), Fail> {
    let inj = injected(page, group).await?;
    let v = with_injected(
        page,
        &inj,
        "(injected, sel) => { const el = injected.querySelectorAll(injected.parseSelector(sel), document)[0]; return [!!el, el ? injected.elementState(el, 'visible', true).matches : false]; }",
        vec![val(json!(sel))],
    )
    .await;
    release(page, inj).await;
    let v = v?;
    Ok((v[0] == Value::Bool(true), v[1] == Value::Bool(true)))
}

/// `frame.waitForSelector(sel, { state, timeout })`.
pub(crate) async fn wait_state(
    page: &Page,
    sel: &str,
    state: &str,
    timeout_ms: u64,
    api: &str,
) -> Result<(), ToolError> {
    let p = Progress::new(api, timeout_ms);
    let out = async {
        parse(page, sel, &p).await?;
        for wait in backoff(timeout_ms) {
            p.sleep(wait).await?;
            let (attached, visible) = match p.race(presence(page, sel, &p.group)).await? {
                Ok(found) => found,
                Err(Fail::Gone) => continue,
                Err(Fail::Threw(e)) => return Err(p.threw(&e)),
            };
            let ok = match state {
                "attached" => attached,
                "detached" => !attached,
                "hidden" => !visible,
                _ => visible,
            };
            if ok {
                return Ok(());
            }
        }
        Err(p.timed_out())
    }
    .await;
    p.release(page).await;
    out
}

/// `frame._waitForFunctionOnSelector`: `getter(el)` of the first match, once
/// there is one (`textContent`, `innerHTML`).
pub(super) async fn element_value(
    page: &Page,
    sel: &str,
    getter: &str,
    api: &str,
) -> Result<Value, ToolError> {
    with_element(
        page,
        sel,
        &Progress::new(api, super::DEFAULT_TIMEOUT_MS),
        async |inj, el| {
            let v = with_injected(
                page,
                inj,
                &format!("(injected, el) => [({getter})(el)]"),
                vec![obj(el)],
            )
            .await;
            Ok(match v {
                Ok(v) => Found::Done(v[0].clone()),
                Err(Fail::Gone) => Found::Again,
                Err(Fail::Threw(e)) => Found::Threw(e),
            })
        },
    )
    .await
}

/// What an attempt on a resolved element came to.
enum Found<T> {
    Done(T),
    /// `error:notconnected` or a vanished context: resolve again.
    Again,
    Threw(String),
}

/// `_retryWithProgressIfNotConnected`: poll for the selector's first match
/// and run `action` on it until it is done.
async fn with_element<T>(
    page: &Page,
    sel: &str,
    p: &Progress<'_>,
    mut action: impl AsyncFnMut(&RemoteObjectId, &RemoteObjectId) -> Result<Found<T>, ToolError>,
) -> Result<T, ToolError> {
    let out = async {
        parse(page, sel, p).await?;
        for wait in backoff(p.timeout_ms) {
            p.sleep(wait).await?;
            let (inj, el) = match p.race(first_match(page, sel, &p.group)).await? {
                Ok(Some(found)) => found,
                Ok(None) if sel.starts_with("aria-ref=oct-") => {
                    return Err(p.threw("The element reference expired. Observe the page again."));
                }
                Ok(None) | Err(Fail::Gone) => continue,
                Err(Fail::Threw(e)) => return Err(p.threw(&e)),
            };
            let out = action(&inj, &el).await;
            release(page, el).await;
            release(page, inj).await;
            match out? {
                Found::Done(v) => return Ok(v),
                Found::Again => {}
                Found::Threw(e) => return Err(p.threw(&e)),
            }
        }
        Err(p.timed_out())
    }
    .await;
    p.release(page).await;
    out
}

/// An element step's answer: go on (`undefined`/`done`), resolve again
/// (`error:notconnected`), or retry the action (any other error or a
/// `{ missingState }`/`{ hitTargetDescription }`).
enum Step {
    Go,
    Again,
    Retry,
    Threw(String),
}

fn step(v: Result<Value, Fail>) -> Step {
    match v {
        Ok(Value::Null) => Step::Go,
        Ok(Value::String(s)) if s == "done" => Step::Go,
        Ok(Value::String(s)) if s == "error:notconnected" => Step::Again,
        Ok(_) => Step::Retry,
        Err(Fail::Gone) => Step::Again,
        Err(Fail::Threw(e)) => Step::Threw(e),
    }
}

/// `_retryAction`: run `attempt(retry)` until it is done, waiting
/// 0, 20, 100, 100, 500, 500, … ms between retries.
async fn retry_action<T>(
    p: &Progress<'_>,
    mut attempt: impl AsyncFnMut(usize) -> Result<Result<T, Step>, ToolError>,
) -> Result<Found<T>, ToolError> {
    const WAIT: [u64; 5] = [0, 20, 100, 100, 500];
    for retry in 0.. {
        if retry > 0 {
            p.sleep(WAIT[(retry - 1).min(WAIT.len() - 1)]).await?;
        } else {
            p.sleep(0).await?;
        }
        match attempt(retry).await? {
            Ok(v) => return Ok(Found::Done(v)),
            Err(Step::Again) => return Ok(Found::Again),
            Err(Step::Threw(e)) => return Ok(Found::Threw(e)),
            Err(Step::Go | Step::Retry) => {}
        }
    }
    Err(p.timed_out())
}

/// `checkElementStates(node, states)`.
async fn check_states(
    page: &Page,
    inj: &RemoteObjectId,
    el: &RemoteObjectId,
    states: &[&str],
) -> Step {
    step(
        with_injected(
            page,
            inj,
            "(injected, node, states) => injected.checkElementStates(node, states, true)",
            vec![obj(el), val(json!(states))],
        )
        .await,
    )
}

/// The pointer actions `page.click`, `page.hover` and the two halves of
/// `page.dragAndDrop`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pointer {
    Click,
    Hover,
    /// "move and down" on the source.
    Down,
    /// "move and up" on the target.
    Up,
}

/// The page's mouse during one tool call: the button held and an
/// intercepted HTML5 drag (`DragManager._dragState`).
#[derive(Default)]
pub(super) struct Mouse {
    pressed: bool,
    drag: Option<DragData>,
}

/// `page.click` / `page.hover` / one half of `page.dragAndDrop` on `sel`.
pub(super) async fn pointer(
    page: &Page,
    sel: &str,
    action: Pointer,
    mouse: &mut Mouse,
    api: &str,
) -> Result<(), ToolError> {
    let p = Progress::new(api, super::DEFAULT_TIMEOUT_MS);
    with_element(page, sel, &p, async |inj, el| {
        retry_action(&p, async |retry| {
            pointer_attempt(page, inj, el, action, retry, mouse, &p).await
        })
        .await
    })
    .await
}

/// `_performPointerAction`, once.
async fn pointer_attempt(
    page: &Page,
    inj: &RemoteObjectId,
    el: &RemoteObjectId,
    action: Pointer,
    retry: usize,
    mouse: &mut Mouse,
    p: &Progress<'_>,
) -> Result<Result<(), Step>, ToolError> {
    let states: &[&str] = if action == Pointer::Click {
        &["visible", "enabled", "stable", "non-inert"]
    } else {
        &["visible", "stable"]
    };
    match check_states(page, inj, el, states).await {
        Step::Go => {}
        other => return Ok(Err(other)),
    }
    match scroll_into_view(page, inj, el, retry).await? {
        Step::Go => {}
        other => return Ok(Err(other)),
    }
    let Some((x, y)) = clickable_point(page, el).await? else {
        return Ok(Err(Step::Retry));
    };
    let kind = match action {
        Pointer::Hover => "hover",
        Pointer::Up => "drag",
        Pointer::Click | Pointer::Down => "mouse",
    };
    let interceptor = call_on(
        page,
        inj,
        "function(node, a) { return this.setupHitTargetInterceptor(node, a.kind, a.point, false); }",
        vec![obj(el), val(json!({ "kind": kind, "point": { "x": x, "y": y } }))],
        false,
    )
    .await;
    let interceptor = match interceptor {
        Ok(RemoteObject {
            object_id: Some(id),
            ..
        }) => id,
        Ok(r) => {
            // The target's description, or `error:notconnected`.
            return Ok(Err(step(Ok(json!(
                r.value.as_ref().map(js_string).unwrap_or_default()
            )))));
        }
        Err(e) => return Ok(Err(step(Err(e)))),
    };
    let out = perform(page, action, x, y, &interceptor, mouse, p).await;
    // `stop()` again in `finally`: the interceptor must not outlive the action.
    let _ = call_on(
        page,
        &interceptor,
        "function() { return this.stop(); }",
        vec![],
        true,
    )
    .await;
    release(page, interceptor).await;
    out
}

/// `doScrollIntoView`: the element into view, by `scrollRectIntoViewIfNeeded`
/// on the first try and one of three forced alignments on retries.
async fn scroll_into_view(
    page: &Page,
    inj: &RemoteObjectId,
    el: &RemoteObjectId,
    retry: usize,
) -> Result<Step, ToolError> {
    let forced = [None, Some("end"), Some("center"), Some("start")][retry % 4];
    if let Some(align) = forced {
        return Ok(step(
            with_injected(
                page,
                inj,
                "(injected, node, align) => { if (node.nodeType === 1) node.scrollIntoView({ block: align, inline: align, behavior: 'instant' }); return 'done'; }",
                vec![obj(el), val(json!(align))],
            )
            .await,
        ));
    }
    let params = ScrollIntoViewIfNeededParams {
        object_id: Some(el.clone()),
        ..Default::default()
    };
    Ok(match page.execute(params).await {
        Ok(_) => Step::Go,
        Err(e) if e.to_string().contains("Node does not have a layout object") => Step::Retry,
        Err(e) if e.to_string().contains("Node is detached from document") => Step::Again,
        Err(e) => return Err(failed(e.to_string())),
    })
}

/// `_clickablePoint`: the middle of the first content quad left with an
/// area inside the viewport, rounded down to 1/100 px; `None` when there is
/// none (not visible, outside the viewport).
async fn clickable_point(
    page: &Page,
    el: &RemoteObjectId,
) -> Result<Option<(f64, f64)>, ToolError> {
    let params = GetContentQuadsParams {
        object_id: Some(el.clone()),
        ..Default::default()
    };
    let Ok(quads) = page.execute(params).await else {
        return Ok(None);
    };
    let size = js(page, "() => ({ w: innerWidth, h: innerHeight })", vec![])
        .await
        .map_err(failed)?;
    let (w, h) = (
        size["w"].as_f64().unwrap_or_default(),
        size["h"].as_f64().unwrap_or_default(),
    );
    let clamped = quads.result.quads.iter().map(|q| {
        q.inner()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| (c[0].clamp(0.0, w), c[1].clamp(0.0, h)))
            .collect::<Vec<_>>()
    });
    let area = |q: &[(f64, f64)]| {
        (0..q.len())
            .map(|i| {
                let ((x1, y1), (x2, y2)) = (q[i], q[(i + 1) % q.len()]);
                (x1 * y2 - x2 * y1) / 2.0
            })
            .sum::<f64>()
            .abs()
    };
    let round = |v: f64| (v * 100.0).trunc() / 100.0;
    Ok(clamped.into_iter().find(|q| area(q) > 0.99).map(|q| {
        let n = 4.0;
        (
            round(q.iter().map(|p| p.0 / n).sum()),
            round(q.iter().map(|p| p.1 / n).sum()),
        )
    }))
}

/// The action itself, then the interceptor's verdict (`stop()`); for a
/// click, inside `waitForSignalsCreatedBy`.
async fn perform(
    page: &Page,
    action: Pointer,
    x: f64,
    y: f64,
    interceptor: &RemoteObjectId,
    mouse: &mut Mouse,
    p: &Progress<'_>,
) -> Result<Result<(), Step>, ToolError> {
    // A failed `stop()` counts as done (`.catch(e => 'done')`): the action
    // may have navigated the interceptor's document away.
    let verdict = async || {
        call_on(
            page,
            interceptor,
            "function() { return this.stop(); }",
            vec![],
            true,
        )
        .await
        .map_or(Step::Go, |r| step(Ok(r.value.unwrap_or(Value::Null))))
    };
    let done = |s: Step| match s {
        Step::Go => Ok(()),
        // A hit-target verdict (the events went elsewhere): retry.
        other => Err(other),
    };
    match action {
        Pointer::Hover => {
            mouse_event(
                page,
                DispatchMouseEventType::MouseMoved,
                x,
                y,
                mouse.pressed,
                None,
            )
            .await?;
            Ok(done(verdict().await))
        }
        Pointer::Down => {
            mouse_event(page, DispatchMouseEventType::MouseMoved, x, y, false, None).await?;
            if mouse.drag.is_none() {
                mouse_event(
                    page,
                    DispatchMouseEventType::MousePressed,
                    x,
                    y,
                    true,
                    Some(1),
                )
                .await?;
            }
            mouse.pressed = true;
            Ok(done(verdict().await))
        }
        Pointer::Up => {
            drag_move(page, x, y, mouse, p).await?;
            if let Some(data) = mouse.drag.take() {
                drag_event(page, DispatchDragEventType::Drop, x, y, data).await?;
            } else {
                mouse_event(
                    page,
                    DispatchMouseEventType::MouseReleased,
                    x,
                    y,
                    false,
                    Some(1),
                )
                .await?;
            }
            mouse.pressed = false;
            Ok(done(verdict().await))
        }
        Pointer::Click => {
            let signals = Signals::listen(page).await?;
            mouse_event(page, DispatchMouseEventType::MouseMoved, x, y, false, None).await?;
            mouse_event(
                page,
                DispatchMouseEventType::MousePressed,
                x,
                y,
                true,
                Some(1),
            )
            .await?;
            mouse_event(
                page,
                DispatchMouseEventType::MouseReleased,
                x,
                y,
                false,
                Some(1),
            )
            .await?;
            let out = done(verdict().await);
            signals.wait(page, p).await?;
            Ok(out)
        }
    }
}

/// One `Input.dispatchMouseEvent` as Playwright's `RawMouseImpl` sends it:
/// the left button, `buttons` the held set, force 0.5 while held.
async fn mouse_event(
    page: &Page,
    kind: DispatchMouseEventType,
    x: f64,
    y: f64,
    held: bool,
    clicks: Option<i64>,
) -> Result<(), ToolError> {
    let mut e = DispatchMouseEventParams::new(kind.clone(), x, y);
    let moved = kind == DispatchMouseEventType::MouseMoved;
    e.button = Some(if moved && !held {
        MouseButton::None
    } else {
        MouseButton::Left
    });
    e.buttons = Some(i64::from(held));
    e.click_count = clicks;
    if kind != DispatchMouseEventType::MouseReleased {
        e.force = Some(if held { 0.5 } else { 0.0 });
    }
    page.execute(e)
        .await
        .map(drop)
        .map_err(|e| failed(e.to_string()))
}

async fn drag_event(
    page: &Page,
    kind: DispatchDragEventType,
    x: f64,
    y: f64,
    data: DragData,
) -> Result<(), ToolError> {
    page.execute(DispatchDragEventParams::new(kind, x, y, data))
        .await
        .map(drop)
        .map_err(|e| failed(e.to_string()))
}

/// `setupDragListeners` (crDragDrop.ts): did the next `mousemove` start a
/// drag nobody cancelled?
const SETUP_DRAG: &str = "(() => { let didStartDrag = Promise.resolve(false); let dragEvent = null; const dragListener = (event) => dragEvent = event; const mouseListener = () => { didStartDrag = new Promise((callback) => { window.addEventListener('dragstart', dragListener, { once: true, capture: true }); setTimeout(() => callback(dragEvent ? !dragEvent.defaultPrevented : false), 0); }); }; window.addEventListener('mousemove', mouseListener, { once: true, capture: true }); window.__cleanupDrag = async () => { const val = await didStartDrag; window.removeEventListener('mousemove', mouseListener, { capture: true }); window.removeEventListener('dragstart', dragListener, { capture: true }); delete window.__cleanupDrag; return val; }; })()";

/// `interceptDragCausedByMove`: a move with the button held, through
/// `Input.setInterceptDrags`; a drag it starts is entered with `dragEnter`,
/// and later moves are `dragOver`.
async fn drag_move(
    page: &Page,
    x: f64,
    y: f64,
    mouse: &mut Mouse,
    p: &Progress<'_>,
) -> Result<(), ToolError> {
    if let Some(data) = &mouse.drag {
        return drag_event(page, DispatchDragEventType::DragOver, x, y, data.clone()).await;
    }
    if !mouse.pressed {
        return mouse_event(page, DispatchMouseEventType::MouseMoved, x, y, false, None).await;
    }
    utility_eval(page, SETUP_DRAG).await;
    let mut intercepted = page
        .event_listener::<EventDragIntercepted>()
        .await
        .map_err(|e| failed(e.to_string()))?;
    page.execute(SetInterceptDragsParams::new(true))
        .await
        .map_err(|e| failed(e.to_string()))?;
    let moved = mouse_event(page, DispatchMouseEventType::MouseMoved, x, y, true, None).await;
    let expecting = utility_eval(page, "window.__cleanupDrag?.()").await == Value::Bool(true);
    page.execute(SetInterceptDragsParams::new(false))
        .await
        .map_err(|e| failed(e.to_string()))?;
    moved?;
    if expecting {
        let event = p.race(intercepted.next()).await?;
        mouse.drag = event.map(|e| e.data.clone());
    }
    if let Some(data) = &mouse.drag {
        drag_event(page, DispatchDragEventType::DragEnter, x, y, data.clone()).await?;
    }
    Ok(())
}

/// An expression in the utility world, awaited, by value; `null` on any
/// failure (`nonStallingEvaluateInExistingContext(...).catch(() => false)`).
async fn utility_eval(page: &Page, expr: &str) -> Value {
    let Ok(Some(ctx)) = page.secondary_execution_context().await else {
        return Value::Null;
    };
    let mut eval = EvaluateParams::new(expr);
    eval.context_id = Some(ctx);
    eval.await_promise = Some(true);
    eval.return_by_value = Some(true);
    match page.execute(eval).await {
        Ok(r) if r.result.exception_details.is_none() => r.result.result.value.unwrap_or_default(),
        _ => Value::Null,
    }
}

/// `waitForSignalsCreatedBy`'s `SignalBarrier` for the main frame.
struct Signals {
    requested: chromiumoxide::listeners::EventStream<EventFrameRequestedNavigation>,
    committed: chromiumoxide::listeners::EventStream<EventFrameNavigated>,
    same_document: chromiumoxide::listeners::EventStream<EventNavigatedWithinDocument>,
    stopped: chromiumoxide::listeners::EventStream<EventFrameStoppedLoading>,
}

impl Signals {
    async fn listen(page: &Page) -> Result<Self, ToolError> {
        let f = |e: CdpError| failed(e.to_string());
        Ok(Self {
            requested: page.event_listener().await.map_err(f)?,
            committed: page.event_listener().await.map_err(f)?,
            same_document: page.event_listener().await.map_err(f)?,
            stopped: page.event_listener().await.map_err(f)?,
        })
    }

    /// `inputActionEpilogue` (a `Page.enable` round trip, after which the
    /// action's navigation requests have arrived), then the main frame's
    /// navigation, if the action requested one, to commit or end.
    async fn wait(mut self, page: &Page, p: &Progress<'_>) -> Result<(), ToolError> {
        // Only a round trip: Page is enabled already.
        let _ = page.execute(EnableParams::default()).await;
        let main = page.mainframe().await.map_err(|e| failed(e.to_string()))?;
        let mut requested = false;
        while let Some(Some(e)) = self.requested.next().now_or_never() {
            requested |= main.as_ref() == Some(&e.frame_id);
        }
        if !requested {
            return Ok(());
        }
        let is_main = |id: &_| main.as_ref() == Some(id);
        p.race(async {
            loop {
                tokio::select! {
                    Some(e) = self.committed.next() => if is_main(&e.frame.id) { break },
                    Some(e) = self.same_document.next() => if is_main(&e.frame_id) { break },
                    Some(e) = self.stopped.next() => if is_main(&e.frame_id) { break },
                    else => break,
                }
            }
        })
        .await
    }
}

/// `page.fill(sel, value)`: an editable element's text selected, then
/// `value` inserted, or Delete pressed for `''`.
pub(super) async fn fill(page: &Page, sel: &str, value: &str, api: &str) -> Result<(), ToolError> {
    let p = Progress::new(api, super::DEFAULT_TIMEOUT_MS);
    with_element(page, sel, &p, async |inj, el| {
        retry_action(&p, async |_| {
            match check_states(
                page,
                inj,
                el,
                &["visible", "enabled", "editable", "non-inert"],
            )
            .await
            {
                Step::Go => {}
                other => return Ok(Err(other)),
            }
            let filled = with_injected(
                page,
                inj,
                "(injected, node, value) => injected.fill(node, value)",
                vec![obj(el), val(json!(value))],
            )
            .await;
            match filled {
                Ok(Value::String(s)) if s == "needsinput" => {}
                // `done` (a value set directly) or a state to retry.
                other => {
                    return Ok(match step(other) {
                        Step::Go => Ok(()),
                        s => Err(s),
                    });
                }
            }
            if value.is_empty() {
                if let Some(def) = key_definition("Delete") {
                    key(page, &def, 0).await?;
                }
            } else {
                page.execute(InsertTextParams::new(value))
                    .await
                    .map_err(|e| failed(e.to_string()))?;
            }
            Ok(Ok(()))
        })
        .await
    })
    .await
}

/// `page.type`'s target: the first match focused (`focusNode(node, true)`);
/// the caller then types.
pub(super) async fn focus(page: &Page, sel: &str, api: &str) -> Result<(), ToolError> {
    let p = Progress::new(api, super::DEFAULT_TIMEOUT_MS);
    with_element(page, sel, &p, async |inj, el| {
        Ok(
            match step(
                with_injected(
                    page,
                    inj,
                    "(injected, node) => injected.focusNode(node, true)",
                    vec![obj(el)],
                )
                .await,
            ) {
                Step::Go | Step::Retry => Found::Done(()),
                Step::Again => Found::Again,
                Step::Threw(e) => Found::Threw(e),
            },
        )
    })
    .await
}

/// `page.selectOption(sel, value)`: the first option whose value or label is
/// `value`, once the select is visible and enabled.
pub(super) async fn select_option(
    page: &Page,
    sel: &str,
    value: &str,
    api: &str,
) -> Result<(), ToolError> {
    let p = Progress::new(api, super::DEFAULT_TIMEOUT_MS);
    with_element(page, sel, &p, async |inj, el| {
        retry_action(&p, async |_| {
            let out = with_injected(
                page,
                inj,
                "async (injected, node, value) => { const blocked = await injected.checkElementStates(node, ['visible', 'enabled', 'non-inert'], true); return blocked ?? injected.selectOptions(node, [{ valueOrLabel: value }]); }",
                vec![obj(el), val(json!(value))],
            )
            .await;
            Ok(match out {
                Ok(Value::Array(_)) => Ok(()),
                other => Err(match step(other) {
                    Step::Go => Step::Retry,
                    s => s,
                }),
            })
        })
        .await
    })
    .await
}

/// `locator.screenshot`'s element: the first match, visible and stable,
/// scrolled into view; its box in document coordinates (`enclosingIntRect`).
pub(super) async fn element_box(
    page: &Page,
    sel: &str,
    api: &str,
) -> Result<(f64, f64, f64, f64), ToolError> {
    let p = Progress::new(api, super::DEFAULT_TIMEOUT_MS);
    with_element(page, sel, &p, async |inj, el| {
        retry_action(&p, async |_| {
            match check_states(page, inj, el, &["visible", "stable"]).await {
                Step::Go => {}
                other => return Ok(Err(other)),
            }
            match scroll_into_view(page, inj, el, 0).await? {
                Step::Go => {}
                other => return Ok(Err(other)),
            }
            let rect = with_injected(
                page,
                inj,
                "(injected, el) => { const r = el.getBoundingClientRect(); return [r.x + scrollX, r.y + scrollY, r.width, r.height]; }",
                vec![obj(el)],
            )
            .await;
            Ok(match rect {
                Ok(Value::Array(parts)) => {
                    let at = |i: usize| parts.get(i).and_then(Value::as_f64).unwrap_or_default();
                    let (x, y) = ((at(0) + 1e-3).floor(), (at(1) + 1e-3).floor());
                    let (x2, y2) = ((at(0) + at(2) - 1e-3).ceil(), (at(1) + at(3) - 1e-3).ceil());
                    Ok((x, y, x2 - x, y2 - y))
                }
                other => Err(match step(other) {
                    Step::Go => Step::Retry,
                    s => s,
                }),
            })
        })
        .await
    })
    .await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn selector_polling_includes_exact_one_fifth_timeout_boundaries() {
        for (timeout, expected) in [
            (99, vec![0, 0, 0, 0, 0, 0, 0, 0]),
            (100, vec![0, 20, 20, 20, 20, 20, 20, 20]),
            (249, vec![0, 20, 20, 20, 20, 20, 20, 20]),
            (250, vec![0, 20, 50, 50, 50, 50, 50, 50]),
            (499, vec![0, 20, 50, 50, 50, 50, 50, 50]),
            (500, vec![0, 20, 50, 100, 100, 100, 100, 100]),
            (2499, vec![0, 20, 50, 100, 100, 100, 100, 100]),
            (2500, vec![0, 20, 50, 100, 100, 500, 500, 500]),
            (0, vec![0, 20, 50, 100, 100, 500, 500, 500]),
            (u64::MAX, vec![0, 20, 50, 100, 100, 500, 500, 500]),
        ] {
            assert_eq!(
                backoff(timeout).take(8).collect::<Vec<_>>(),
                expected,
                "timeout={timeout}"
            );
        }
    }

    #[tokio::test]
    async fn zero_timeout_keeps_immediate_work_unbounded() {
        let progress = Progress::new("page.click", 0);
        assert_eq!(progress.remaining(), None);
        assert_eq!(progress.race(async { 42 }).await.unwrap(), 42);
        progress.sleep(0).await.unwrap();
    }

    #[tokio::test]
    async fn expired_selector_deadline_preserves_api_error_and_cancels_work() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        // Move the start into the past instead of sleeping or asserting on
        // scheduler speed. Even a heavily loaded gate has the same result.
        let mut progress = Progress::new("page.waitForSelector", 1);
        progress.start = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        assert_eq!(progress.remaining(), Some(Duration::ZERO));
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = Dropped(Arc::clone(&dropped));
        let error = progress
            .race(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.message(),
            "page.waitForSelector: Timeout 1ms exceeded."
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "timed-out work must be dropped"
        );
        assert_eq!(
            progress.sleep(0).await.unwrap_err().message(),
            error.message()
        );
    }

    /// Review of #50: every poll resolved the `InjectedScript` into a new
    /// remote handle and never released it, so a page's handle table grew
    /// for as long as it lived. V8 numbers a context's handles
    /// `<isolate>.<context>.<n>` with `n` counting up, so every handle made
    /// between two probes is one of the ids in between: all must be gone.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn polling_releases_every_remote_handle() {
        use chromiumoxide::cdp::js_protocol::runtime::GetPropertiesParams;

        let chromium = std::env::var_os("OCTIPUS_TEST_CHROMIUM").map_or_else(
            || {
                std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
                    .join(".cache/ms-playwright/chromium-1254/chrome-linux64/chrome")
            },
            std::path::PathBuf::from,
        );
        let profile = tempfile::Builder::new()
            .prefix("octipus-handles-test-")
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

        let leaked = async {
            let page = browser.new_page("about:blank").await.unwrap();
            page.set_content(r#"<div id="a">x</div>"#).await.unwrap();
            let probe = async || loop {
                if let Ok(Some(ctx)) = page.secondary_execution_context().await {
                    let mut eval = EvaluateParams::new("({})");
                    eval.context_id = Some(ctx);
                    let id = page.execute(eval).await.unwrap().result.result.object_id;
                    break id.unwrap();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            let first = probe().await;
            for _ in 0..5 {
                // parse + presence, polled to its deadline.
                wait_state(&page, "#a", "visible", 1000, "t").await.unwrap();
                wait_state(&page, "#missing", "attached", 300, "t")
                    .await
                    .unwrap_err();
                // parse's error path.
                wait_state(&page, "nope=x", "attached", 300, "t")
                    .await
                    .unwrap_err();
                // first_match with and without a match, and the action.
                with_element(&page, "#a", &Progress::new("t", 1000), async |_, _| {
                    Ok(Found::Done(()))
                })
                .await
                .unwrap();
                with_element(&page, "#missing", &Progress::new("t", 300), async |_, _| {
                    Ok(Found::Done(()))
                })
                .await
                .unwrap_err();
            }
            let last = probe().await;
            let n = |id: &RemoteObjectId| {
                let (head, n) = id.inner().rsplit_once('.').unwrap();
                (head.to_owned(), n.parse::<u64>().unwrap())
            };
            let ((head, from), (head2, to)) = (n(&first), n(&last));
            assert_eq!(head, head2, "both probes come from one context");
            assert!(to > from + 1, "the polls made handles: {from}..{to}");
            let alive =
                async |id: RemoteObjectId| page.execute(GetPropertiesParams::new(id)).await.is_ok();
            assert!(alive(first.clone()).await, "the id format is V8's");
            let mut leaked = Vec::new();
            for i in from + 1..to {
                let id = RemoteObjectId::new(format!("{head}.{i}"));
                if alive(id.clone()).await {
                    leaked.push(id.inner().clone());
                }
            }
            leaked
        }
        .await;
        let _ = browser.close().await;
        let _ = browser.wait().await;
        handler.abort();
        let _ = handler.await;
        assert!(leaked.is_empty(), "handles left behind: {leaked:?}");
    }
}
