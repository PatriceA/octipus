//! Voice parity: the same calls run through Node's `VoiceCallTool`
//! (tests/voice-peer.test.ts, under vitest) and through
//! `octipus_tools::Voice`, each over the same fake telephony provider, call
//! manager and settings (`Host` here, its twin in the peer). Answers, the log
//! of every service call and the call records left behind must be equal.
//! `fixtures/voice.json` is Node's side, recorded with
//! `RECORD_VOICE_FIXTURE=1`; it keeps the check alive once src/ is gone. The
//! live comparison needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use octipus_models::js;
use octipus_tools::voice::{CallRequest, CallSession, VoiceHost};
use octipus_tools::{ToolContext, ToolError, ToolGroup, Voice, call};
use serde_json::{Map, Value, json};

static SERIAL: Mutex<()> = Mutex::new(());

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/voice.json")
}

fn session(id: &str, status: &str, started: i64) -> Value {
    json!({ "id": id, "providerCallId": format!("PC-{id}"), "status": status, "startedAt": started })
}

fn make(args: Value, env: Value) -> Value {
    json!({ "tool": "make_call", "args": args, "env": env })
}

fn end(args: Value, env: Value) -> Value {
    json!({ "tool": "end_call", "args": args, "env": env })
}

fn events(list: &[(&str, i64)]) -> Value {
    list.iter()
        .map(|(s, at)| json!({ "status": s, "at": at }))
        .collect()
}

/// A provider placing call `c1` (started at 1000) plus `extra`.
fn placed(extra: Value) -> Value {
    let mut env = json!({ "provider": "twilio", "publicUrl": "https://octi.example", "session": session("c1", "initiated", 1000) });
    for (k, v) in extra.as_object().unwrap() {
        env[k] = v.clone();
    }
    env
}

fn ops() -> Vec<Value> {
    let call = json!({ "to": "+4915112345678", "message": "Your build finished." });
    let with = |extra: Value| {
        let mut a = call.clone();
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        a
    };
    let held = json!([
        { "id": "c9", "providerCallId": "PC-c9", "status": "active", "startedAt": 500, "answeredAt": 800 },
        { "id": "c8", "providerCallId": "PC-c8", "status": "ended", "startedAt": 100, "endedAt": 400 },
    ]);
    vec![
        json!({ "tool": "#manifest", "args": {} }),
        // Provider lookup.
        make(call.clone(), json!({ "provider": null })),
        make(call.clone(), json!({ "providerError": "vault is locked" })),
        make(
            call.clone(),
            json!({ "provider": "twilio", "publicUrlError": "settings table missing" }),
        ),
        // Outcomes.
        make(
            call.clone(),
            placed(
                json!({ "events": events(&[("ringing", 1200), ("answered", 3000), ("ended", 9000)]) }),
            ),
        ),
        make(
            with(
                json!({ "mode": "conversation", "timeout": 60, "instructions": "  You are the build bot.  " }),
            ),
            placed(json!({
                "events": events(&[("ringing", 1200), ("active", 2000), ("ended", 14_400)]),
                "history": [
                    { "role": "assistant", "content": "Your build finished." },
                    { "role": "user", "content": "Thanks." },
                    { "role": "assistant", "content": "Anything else?" },
                    { "role": "user", "content": "No, bye." },
                ],
            })),
        ),
        make(
            call.clone(),
            placed(json!({ "events": events(&[("ringing", 1200), ("no-answer", 31_000)]) })),
        ),
        make(
            call.clone(),
            placed(json!({ "events": events(&[("busy", 1500)]) })),
        ),
        make(
            call.clone(),
            placed(json!({ "events": events(&[("failed", 1100)]) })),
        ),
        make(
            call.clone(),
            placed(json!({ "initiateError": "Twilio 21211: invalid 'To' number" })),
        ),
        // Timeouts: the wait ends while the call is still up.
        make(
            call.clone(),
            placed(json!({ "events": events(&[("ringing", 1200), ("answered", 3000)]) })),
        ),
        make(
            call.clone(),
            placed(json!({ "events": events(&[("ringing", 1200)]) })),
        ),
        make(
            call.clone(),
            placed(json!({ "session": session("c1", "active", 1000) })),
        ),
        make(call.clone(), placed(json!({ "vanish": true }))),
        // Answered, then rang out: still answered.
        make(
            call.clone(),
            placed(json!({ "events": events(&[("answered", 2000), ("no-answer", 2500)]) })),
        ),
        // Duration rounding (1.5 s up, 2.499 s down).
        make(
            call.clone(),
            placed(json!({ "events": events(&[("answered", 1200), ("ended", 2500)]) })),
        ),
        make(
            call.clone(),
            placed(json!({ "events": events(&[("answered", 1200), ("ended", 3499)]) })),
        ),
        // Timeout coercion.
        make(
            with(json!({ "timeout": "45" })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        make(
            with(json!({ "timeout": 900 })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        make(
            with(json!({ "timeout": -5 })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        make(
            with(json!({ "timeout": "abc" })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        make(
            with(json!({ "timeout": true })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        make(
            with(json!({ "timeout": 0 })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        make(
            with(json!({ "timeout": 12.5 })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        // Webhook URL.
        make(
            call.clone(),
            placed(
                json!({ "publicUrl": null, "apiPort": "4100", "events": events(&[("ended", 1001)]) }),
            ),
        ),
        make(
            call.clone(),
            placed(json!({ "publicUrl": "", "apiPort": "", "events": events(&[("ended", 1001)]) })),
        ),
        make(
            call.clone(),
            placed(
                json!({ "provider": "telnyx", "publicUrl": 8443, "events": events(&[("ended", 1001)]) }),
            ),
        ),
        // Mode and instructions as given.
        make(
            with(json!({ "mode": 7 })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        make(
            with(json!({ "mode": "" })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        make(
            with(json!({ "instructions": "   " })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        make(
            with(json!({ "instructions": 5 })),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ),
        // Odd values the model may send.
        make(
            json!({ "to": 4_915_112_345_678_i64, "message": "hi" }),
            placed(json!({ "events": events(&[("no-answer", 5000)]) })),
        ),
        make(
            json!({ "to": 4_915_112_345_678_i64, "message": ["a", 1] }),
            placed(json!({ "initiateError": "bad number" })),
        ),
        make(
            call.clone(),
            placed(json!({
                "events": events(&[("answered", 1200), ("ended", 4000)]),
                "history": [{ "role": "user", "content": null }, { "role": "user", "content": 42 }, { "role": "system" }],
            })),
        ),
        make(
            call.clone(),
            placed(json!({
                "events": events(&[("answered", 1200), ("ended", 4000)]),
                "history": [{ "role": "assistant", "content": "hello?" }],
            })),
        ),
        // Required parameters.
        make(json!({ "to": "+491" }), placed(json!({}))),
        make(json!({ "message": null }), placed(json!({}))),
        // end_call.
        end(
            json!({ "call_id": "c9" }),
            json!({ "provider": "twilio", "calls": held, "now": 7000 }),
        ),
        end(
            json!({ "call_id": "nope" }),
            json!({ "provider": "twilio", "calls": held }),
        ),
        end(
            json!({ "call_id": 5 }),
            json!({ "provider": "twilio", "calls": held }),
        ),
        end(
            json!({ "call_id": "c9" }),
            json!({ "provider": "twilio", "calls": held, "now": 7000, "endError": "Call is not in-progress" }),
        ),
        end(
            json!({ "call_id": "c9" }),
            json!({ "provider": "twilio", "calls": held, "now": 7000, "endError": "" }),
        ),
        end(
            json!({ "call_id": "c9" }),
            json!({ "provider": null, "calls": held, "now": 7000 }),
        ),
        end(
            json!({ "call_id": "c9" }),
            json!({ "providerError": "vault is locked", "calls": held, "now": 7000 }),
        ),
        end(
            json!({ "call_id": "c8" }),
            json!({ "provider": "twilio", "calls": held, "now": 7000 }),
        ),
        end(json!({}), json!({ "provider": "twilio", "calls": held })),
    ]
}

/// The fake's state for one op (the peer's `state`).
struct State {
    env: Value,
    log: Vec<Value>,
    calls: Vec<CallSession>,
}

#[derive(Clone)]
struct Host(Arc<Mutex<State>>);

const FINAL: &[&str] = &["ended", "failed", "busy", "no-answer"];

fn to_session(p: &Value) -> CallSession {
    CallSession {
        id: p["id"].as_str().unwrap().into(),
        provider_call_id: p["providerCallId"].as_str().unwrap().into(),
        status: p["status"].as_str().unwrap().into(),
        started_at: p["startedAt"].as_i64().unwrap(),
        answered_at: p["answeredAt"].as_i64(),
        ended_at: p["endedAt"].as_i64(),
        metadata: p["metadata"].as_object().cloned().unwrap_or_default(),
    }
}

fn plain(s: &CallSession) -> Value {
    json!({
        "id": s.id, "providerCallId": s.provider_call_id, "status": s.status, "startedAt": s.started_at,
        "answeredAt": s.answered_at, "endedAt": s.ended_at, "metadata": s.metadata,
    })
}

/// `CallManager.updateStatus`'s rules, at a given time.
fn set_status(s: &mut CallSession, status: &str, at: i64) {
    if s.status == status {
        return;
    }
    status.clone_into(&mut s.status);
    if (status == "answered" || status == "active") && s.answered_at.is_none() {
        s.answered_at = Some(at);
    }
    if FINAL.contains(&status) && s.ended_at.is_none() {
        s.ended_at = Some(at);
    }
}

impl Host {
    fn new(env: Value) -> Self {
        let calls = env["calls"]
            .as_array()
            .map(|c| c.iter().map(to_session).collect())
            .unwrap_or_default();
        Self(Arc::new(Mutex::new(State {
            env,
            log: Vec::new(),
            calls,
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
}

fn message(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

impl VoiceHost for Host {
    async fn provider(&self) -> Result<Option<String>, String> {
        let mut st = self.state();
        st.log.push(json!({ "op": "provider" }));
        if let Some(e) = message(&st.env["providerError"]).filter(|e| !e.is_empty()) {
            return Err(e);
        }
        Ok(message(&st.env["provider"]).filter(|p| !p.is_empty()))
    }

    async fn public_url(&self) -> Result<Option<Value>, String> {
        let mut st = self.state();
        st.log
            .push(json!({ "op": "setting", "key": "voice.publicUrl" }));
        if let Some(e) = message(&st.env["publicUrlError"]).filter(|e| !e.is_empty()) {
            return Err(e);
        }
        Ok(st.env.get("publicUrl").filter(|v| !v.is_null()).cloned())
    }

    fn api_port(&self) -> Option<String> {
        message(&self.state().env["apiPort"])
    }

    async fn initiate_call(&self, r: &CallRequest) -> Result<CallSession, String> {
        let mut st = self.state();
        st.log.push(json!({
            "op": "initiate", "to": r.to, "message": r.message, "mode": r.mode, "webhookUrl": r.webhook_url,
            "keys": ["to", "message", "mode", "webhookUrl"],
        }));
        if let Some(e) = message(&st.env["initiateError"]).filter(|e| !e.is_empty()) {
            return Err(e);
        }
        Ok(to_session(&st.env["session"]))
    }

    async fn end_call(&self, provider_call_id: &str) -> Result<(), String> {
        let mut st = self.state();
        st.log
            .push(json!({ "op": "end", "providerCallId": provider_call_id }));
        message(&st.env["endError"]).map_or(Ok(()), Err)
    }

    fn create_call(&self, session: CallSession) {
        let mut st = self.state();
        st.log
            .push(json!({ "op": "create", "session": plain(&session) }));
        st.calls.retain(|c| c.id != session.id);
        st.calls.push(session);
    }

    fn call(&self, id: &str) -> Option<CallSession> {
        let mut st = self.state();
        st.log.push(json!({ "op": "get", "id": id }));
        st.calls.iter().find(|c| c.id == id).cloned()
    }

    fn update_status(&self, id: &str, status: &str) {
        let mut st = self.state();
        st.log
            .push(json!({ "op": "update", "id": id, "status": status }));
        let now = st.env["now"].as_i64().unwrap_or(0);
        if let Some(s) = st.calls.iter_mut().find(|c| c.id == id) {
            set_status(s, status, now);
        }
    }

    async fn wait_for_end(&self, id: &str, timeout_ms: f64) -> Option<String> {
        let mut st = self.state();
        st.log
            .push(json!({ "op": "wait", "id": id, "timeoutMs": js::number(timeout_ms) }));
        if st.env["vanish"].as_bool() == Some(true) {
            st.calls.retain(|c| c.id != id);
            return None;
        }
        let env = st.env.clone();
        let s = st.calls.iter_mut().find(|c| c.id == id)?;
        for e in env["events"].as_array().into_iter().flatten() {
            set_status(s, e["status"].as_str().unwrap(), e["at"].as_i64().unwrap());
        }
        if let Some(h) = env.get("history") {
            s.metadata.insert("conversationHistory".into(), h.clone());
        }
        Some(s.status.clone())
    }
}

fn node(ops: &[Value]) -> Value {
    let d = tempfile::tempdir().unwrap();
    let ops_file = d.path().join("ops.json");
    let out_file = d.path().join("node-answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let root = node_reference();
    let out = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/voice.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", d.path())
        .env("TMPDIR", "/tmp")
        .env("TZ", "UTC")
        .env("VOICE_OPS", &ops_file)
        .env("VOICE_OUT", &out_file)
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .output()
        .expect("the repository's node_modules (vitest) is required");
    assert!(
        out.status.success(),
        "voice peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap()
}

fn answer(op: &Value) -> Value {
    let tool = op["tool"].as_str().unwrap();
    let host = Host::new(op["env"].clone());
    let group = Voice::new(host.clone());
    if tool == "#manifest" {
        let level = |l| match l {
            octipus_tools::permissions::Level::Allow => "ALLOW",
            octipus_tools::permissions::Level::Ask => "ASK",
            octipus_tools::permissions::Level::Deny => "DENY",
        };
        return json!({
            "handlers": group.handlers().iter().map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action })).collect::<Vec<_>>(),
            "permissions": group.permissions().iter().map(|p| json!({ "action": p.action, "description": p.description, "defaultLevel": level(p.default_level) })).collect::<Vec<_>>(),
        });
    }
    let args = op["args"].as_object().cloned().unwrap();
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: "u1".into(),
        session_id: "s1".into(),
        role: "general".into(),
        ..ToolContext::default()
    };
    let action = group
        .handlers()
        .iter()
        .find(|h| h.name == tool)
        .map(|h| h.permission_action);
    let mut a = Map::new();
    a.insert("action".into(), action.into());
    match call(&group, tool, &args, &ctx) {
        Ok(r) => a.insert("result".into(), r),
        Err(ToolError::NotExecuted(m) | ToolError::Failed(m)) => a.insert("error".into(), m.into()),
    };
    let st = host.state();
    a.insert("log".into(), Value::Array(st.log.clone()));
    a.insert(
        "calls".into(),
        st.calls.iter().map(plain).collect::<Vec<_>>().into(),
    );
    Value::Object(a)
}

fn rust(ops: &[Value]) -> Value {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    ops.iter().map(answer).collect()
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/voice.json (record with RECORD_VOICE_FIXTURE=1)"),
    )
    .unwrap()
}

fn assert_side(ops: &[Value], want: &Value, got: &Value, what: &str) {
    assert_eq!(
        want.as_array().unwrap().len(),
        ops.len(),
        "{what} and ops out of step"
    );
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(got[i], want[i], "op {i} differs from {what}: {op}");
    }
}

/// Node and Rust give equal answers, service logs and call records; Node's
/// side is still the fixture.
#[test]
fn rust_matches_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = ops();
    let node_side = node(&ops);
    assert_side(&ops, &node_side, &rust(&ops), "Node");
    if std::env::var_os("RECORD_VOICE_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&node_side).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        node_side,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = ops();
    assert_side(&ops, &recorded(), &rust(&ops), "the fixture");
}

/// Exercise coercion boundaries and guards independently of the recorded
/// happy-path fixture. The fake ends immediately: no network or timer races.
#[test]
fn boundary_inputs_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut ops = Vec::new();
    for timeout in [
        json!(null),
        json!(false),
        json!(""),
        json!(299.999),
        json!(300),
        json!(300.001),
        json!([]),
        json!([30]),
        json!([1, 2]),
        json!({}),
        json!("0x10"),
        json!("Infinity"),
        json!("-Infinity"),
    ] {
        ops.push(make(
            json!({ "to": "+491", "message": "hi", "timeout": timeout }),
            placed(json!({ "events": events(&[("ended", 1001)]) })),
        ));
    }
    for history in [
        json!([]),
        json!(null),
        json!(false),
        json!([
            { "role": "user", "content": "Grüße 🦀" },
            { "role": "assistant", "content": "must not enter recipient summary" },
            { "role": "user", "content": "second reply" },
            { "role": "system", "content": "must not enter recipient summary" },
        ]),
    ] {
        ops.push(make(
            json!({ "to": "+491", "message": "hi" }),
            placed(json!({
                "events": events(&[("answered", 1200), ("ended", 4000)]),
                "history": history,
            })),
        ));
    }
    for args in [json!({}), json!({"to": null, "message": null})] {
        ops.push(make(
            args,
            json!({ "providerError": "must not be reached" }),
        ));
    }
    for args in [json!({}), json!({"call_id": null})] {
        ops.push(end(args, json!({ "providerError": "must not be reached" })));
    }
    let got = rust(&ops);
    assert_side(&ops, &node(&ops), &got, "Node boundary cases");
    for answer in got.as_array().unwrap().iter().rev().take(4) {
        assert_eq!(answer["log"], json!([]), "guard must precede host access");
        assert!(
            answer["result"]["error"]
                .as_str()
                .unwrap()
                .starts_with("Missing required parameter")
        );
    }
    assert_eq!(
        got[16]["result"]["recipientResponse"],
        "Grüße 🦀 second reply"
    );
}

/// Reuse one group and host so stale state or cross-call mutation cannot hide
/// behind the per-operation isolation used by the differential harness.
#[test]
fn repeated_end_call_preserves_other_sessions() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let original = session("other", "active", 1000);
    let host = Host::new(json!({
        "provider": "twilio", "now": 4000,
        "endError": "provider already hung up",
        "calls": [session("target", "active", 1000), original.clone()],
    }));
    let group = Voice::new(host.clone());
    let args = json!({ "call_id": "target" }).as_object().unwrap().clone();
    for _ in 0..2 {
        let result = call(&group, "end_call", &args, &ToolContext::default()).unwrap();
        assert_eq!(
            result,
            json!({
                "callId": "target", "status": "ended", "warning": "provider already hung up",
            })
        );
    }
    let state = host.state();
    assert_eq!(state.calls[0].status, "ended");
    assert_eq!(state.calls[0].ended_at, Some(4000));
    assert_eq!(plain(&state.calls[1]), plain(&to_session(&original)));
    assert_eq!(state.log.iter().filter(|op| op["op"] == "end").count(), 2);
}

/// Informational throughput sample; correctness is asserted without a flaky
/// wall-clock threshold. No provider network traffic or real wait occurs.
#[test]
fn make_call_benchmark() {
    let op = make(
        json!({ "to": "+491", "message": "benchmark" }),
        placed(json!({ "events": events(&[("answered", 1200), ("ended", 2500)]) })),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let start = std::time::Instant::now();
    for _ in 0..1000 {
        let result = answer(&op);
        assert_eq!(result["result"]["success"], true);
        assert_eq!(result["result"]["durationSeconds"], 2);
    }
    eprintln!(
        "1000 isolated fake make_call operations: {:?}",
        start.elapsed()
    );
}
