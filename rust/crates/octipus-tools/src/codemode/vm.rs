//! One `QuickJS` VM running one script (`pi-codemode`'s `runtime/vm.ts`), on
//! its own thread: a `rquickjs` runtime is not `Send`, and a script that
//! spins must not hold an async worker.
//!
//! The VM and the host only exchange [`Event`]s and [`Reply`]s. The host owns
//! the deadline and the abort: it sets the interrupt flag, which `QuickJS` polls
//! while it executes, and drops the reply sender, which ends a VM that waits
//! for a tool result.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;

use rquickjs::context::EvalOptions;
use rquickjs::function::{Rest, This};
use rquickjs::{Context, Ctx, Function, Object, Runtime, Value};
use tokio::sync::mpsc::UnboundedSender;

/// The script-side half of the bridge, vendored from `pi-codemode`.
const PRELUDE: &str = include_str!("prelude.js");
/// `quickjs-wasi`'s `MAX_STACK_SIZE`: deep recursion throws a catchable
/// `RangeError` instead of overflowing the thread.
const MAX_STACK_SIZE: usize = 512 * 1024;
/// The VM thread's own stack, well above `QuickJS`'s limit.
pub(super) const THREAD_STACK_SIZE: usize = 8 * 1024 * 1024;

/// What the VM is started with.
pub(super) struct Launch {
    pub code: String,
    /// `[{ name, jsName, description }]`.
    pub tools_json: String,
    /// `[{ name, spread }]`.
    pub globals_json: String,
    /// `{ key: jsonText }`.
    pub store_json: String,
    pub memory_limit: usize,
}

#[derive(Debug)]
pub(super) enum Output {
    Text(String),
    Image { mime_type: String },
}

#[derive(Debug)]
pub(super) enum Event {
    /// A `tools.<name>(…)` (`tool`) or global call; `args` is JSON text.
    Call {
        id: i32,
        tool: bool,
        name: String,
        args: Option<String>,
    },
    Output(Output),
    /// The script ended: its return value's JSON text and the store writes,
    /// or its error as JSON text.
    Done(Result<(Option<String>, String), String>),
    /// The VM failed outside the script (`kind: "sandbox"`).
    Crash(String),
}

#[derive(Debug)]
pub(super) struct Reply {
    pub id: i32,
    pub ok: bool,
    /// JSON text of the value, or the error message.
    pub payload: Option<String>,
}

/// Run the script until it is done, the host stops answering, or the
/// interrupt flag is set. Every outcome reaches `events`.
pub(super) fn run(
    launch: &Launch,
    interrupt: &Arc<AtomicBool>,
    events: &UnboundedSender<Event>,
    replies: &Receiver<Reply>,
) {
    let outcome = (|| {
        let rt = Runtime::new().map_err(|e| e.to_string())?;
        rt.set_memory_limit(launch.memory_limit);
        rt.set_max_stack_size(MAX_STACK_SIZE);
        let flag = Arc::clone(interrupt);
        rt.set_interrupt_handler(Some(Box::new(move || flag.load(Ordering::Relaxed))));
        let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
        ctx.with(|ctx| drive(&ctx, launch, interrupt, events, replies))
    })();
    // An empty message: the failure was already reported as the script's.
    if let Err(message) = outcome
        && !message.is_empty()
    {
        let _ = events.send(Event::Crash(message));
    }
}

fn options(filename: &str) -> EvalOptions {
    let mut o = EvalOptions::default();
    o.strict = false;
    o.filename = Some(filename.to_owned());
    o
}

fn text(v: Option<&Value<'_>>) -> Option<String> {
    v?.as_string()?.to_string_lossy().ok()
}

/// `describeException`: an error that ends the script outside the prelude's
/// reach (a syntax error; an uncatchable `InternalError`), as the error JSON.
/// Prelude frames are dropped as the prelude's own `errorText` does.
fn describe(caught: &Value<'_>) -> String {
    let (name, message, stack) = match caught.as_exception() {
        Some(ex) => (
            ex.get::<_, String>("name")
                .unwrap_or_else(|_| "Error".into()),
            ex.message().unwrap_or_default(),
            ex.stack().unwrap_or_default(),
        ),
        None => ("Error".into(), format!("{caught:?}"), String::new()),
    };
    let head = if message.is_empty() {
        name.clone()
    } else {
        format!("{name}: {message}")
    };
    let frames = stack
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.contains("codemode-prelude.js"));
    let stack = std::iter::once(head.as_str())
        .chain(frames)
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::json!({ "name": name, "message": message, "stack": stack }).to_string()
}

/// The prelude's `bridge(kind, a, b, c)`.
fn bridge(args: &[Value<'_>], events: &UnboundedSender<Event>, finished: &Cell<bool>) {
    let kind = text(args.first()).unwrap_or_default();
    let event = match kind.as_str() {
        "call" | "global" => Event::Call {
            id: args.get(1).and_then(Value::as_int).unwrap_or(0),
            tool: kind == "call",
            name: text(args.get(2)).unwrap_or_default(),
            args: text(args.get(3)),
        },
        "output" => match text(args.get(1)).as_deref() {
            Some("image") => Event::Output(Output::Image {
                mime_type: text(args.get(3)).unwrap_or_default(),
            }),
            _ => Event::Output(Output::Text(text(args.get(2)).unwrap_or_default())),
        },
        "done" => {
            finished.set(true);
            if args.get(1).and_then(Value::as_bool) == Some(true) {
                Event::Done(Ok((
                    text(args.get(2)),
                    text(args.get(3)).unwrap_or_default(),
                )))
            } else {
                Event::Done(Err(text(args.get(2)).unwrap_or_default()))
            }
        }
        _ => return,
    };
    let _ = events.send(event);
}

fn drive<'js>(
    ctx: &Ctx<'js>,
    launch: &Launch,
    interrupt: &AtomicBool,
    events: &UnboundedSender<Event>,
    replies: &Receiver<Reply>,
) -> Result<(), String> {
    // QuickJS-ng makes every `InternalError` (out of memory included)
    // uncatchable; Node's QuickJS build let the script's promise reject. One
    // that escapes while the host has not interrupted is the script's failure.
    let script_failed = |caught: Value<'js>| {
        if interrupt.load(Ordering::Relaxed) {
            return "Error: Execution interrupted".to_owned();
        }
        let _ = events.send(Event::Done(Err(describe(&caught))));
        String::new()
    };
    let err = |e: rquickjs::Error| match e {
        rquickjs::Error::Exception => script_failed(ctx.catch()),
        other => other.to_string(),
    };
    let finished = Rc::new(Cell::new(false));
    let bridge_fn = {
        let (events, finished) = (events.clone(), Rc::clone(&finished));
        Function::new(ctx.clone(), move |args: Rest<Value<'js>>| {
            bridge(&args.0, &events, &finished);
        })
        .map_err(&err)?
    };
    let prelude: Function = ctx
        .eval_with_options(PRELUDE, options("codemode-prelude.js"))
        .map_err(&err)?;
    let api: Object = prelude
        .call((
            bridge_fn,
            launch.tools_json.as_str(),
            launch.globals_json.as_str(),
            launch.store_json.as_str(),
        ))
        .map_err(&err)?;
    let settle: Function = api.get("settle").map_err(&err)?;
    let run: Function = api.get("run").map_err(&err)?;
    let stalled: Function = api.get("stalled").map_err(&err)?;

    // The prefix shares the first line with the script, so reported line
    // numbers match the script as written.
    let wrapped = format!("(async (tools, console) => {{{}\n}})", launch.code);
    let script: Value = match ctx.eval_with_options(wrapped, options("codemode.js")) {
        Ok(f) => f,
        Err(rquickjs::Error::Exception) => {
            let _ = events.send(Event::Done(Err(describe(&ctx.catch()))));
            return Ok(());
        }
        Err(e) => return Err(e.to_string()),
    };
    let drain = || -> Result<(), String> {
        // A job only fails for uncatchable errors (an interrupt).
        ctx.drain_jobs().map_err(|e| match e.into_value(ctx) {
            Ok(caught) => script_failed(caught),
            Err(_) => "Error: Promise job failed".to_owned(),
        })?;
        stalled.call::<_, ()>((This(api.clone()),)).map_err(&err)
    };
    run.call::<_, ()>((This(api.clone()), script))
        .map_err(&err)?;
    drain()?;
    while !finished.get() {
        let Ok(reply) = replies.recv() else {
            return Ok(());
        };
        settle
            .call::<_, ()>((This(api.clone()), reply.id, reply.ok, reply.payload))
            .map_err(&err)?;
        drain()?;
    }
    Ok(())
}
