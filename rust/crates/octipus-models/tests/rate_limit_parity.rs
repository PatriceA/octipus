//! Differential test against Node's `RateLimitManager` (tests/rate-limiter-peer.ts)
//! over tests/fixtures/rate-limiter-parity.json: queue order by priority
//! (explicit and from the request type), adaptive concurrency, the TPM
//! window, the global cap, backoff refusals, config overrides and stats.
//! Both sides pin the clock to each op's `t` and settle pending acquires
//! after every op; each case's log (grants, refusals, budgets, stats) must
//! be equal.
//!
//! Needs the repository's `node_modules`. Deleted with src/ in phase 6.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use octipus_models::{
    Priority, RateLimitManager, RateLimitOverrides, RateLimitToken, request_priority,
};
use serde_json::{Value, json};

fn fixture_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rate-limiter-parity.json")
}

fn node_results() -> Value {
    let root = node_reference();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg(in_node_reference(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rate-limiter-peer.ts"),
        ))
        .arg(fixture_path())
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .output()
        .expect("the repository's node_modules (tsx) is required");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn overrides(c: &Value) -> RateLimitOverrides {
    let int = |k: &str| c[k].as_i64();
    RateLimitOverrides {
        max_concurrency: int("maxConcurrency").map(|v| u32::try_from(v).unwrap()),
        rpm: int("rpm").map(|v| u32::try_from(v).unwrap()),
        tpm: c["tpm"].as_u64(),
        min_delay_ms: int("minDelay"),
        adaptive: c["adaptive"].as_bool(),
    }
}

fn priority(op: &Value) -> Priority {
    let explicit = match op["priority"].as_str() {
        Some("background") => Some(Priority::Background),
        Some("interactive") => Some(Priority::Interactive),
        _ => None,
    };
    request_priority(explicit, op["requestType"].as_str())
}

/// JSON numbers as JavaScript has them: an integral float is an integer.
fn js_numbers(v: Value) -> Value {
    match v {
        Value::Number(n) => match n.as_f64() {
            #[allow(clippy::cast_possible_truncation, clippy::float_cmp)]
            Some(f) if n.is_f64() && f == f.trunc() => json!(f as i64),
            _ => Value::Number(n),
        },
        Value::Array(a) => Value::Array(a.into_iter().map(js_numbers).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, js_numbers(v))).collect()),
        v => v,
    }
}

/// Lets spawned acquires run to their next wait.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

async fn run(case: &Value) -> Vec<Value> {
    let now = Arc::new(AtomicI64::new(0));
    let clock = now.clone();
    let global = &case["global"];
    let m = RateLimitManager::new(
        Arc::new(move || clock.load(Ordering::SeqCst)),
        global["globalMaxConcurrency"]
            .as_u64()
            .map(|v| u32::try_from(v).unwrap()),
        global["queueTimeout"].as_i64(),
    );
    let tokens: Arc<Mutex<HashMap<String, RateLimitToken>>> = Arc::default();
    let log: Arc<Mutex<Vec<Value>>> = Arc::default();
    for op in case["ops"].as_array().unwrap() {
        now.store(op["t"].as_i64().unwrap(), Ordering::SeqCst);
        let id = op["id"].as_str().unwrap_or_default().to_owned();
        let provider = op["provider"].as_str().unwrap_or_default().to_owned();
        let with = |f: &dyn Fn(&mut RateLimitToken)| {
            if let Some(t) = tokens.lock().unwrap().get_mut(&id) {
                f(t);
            }
        };
        match op["op"].as_str().unwrap() {
            "acquire" => {
                let (m, tokens, log, p) = (m.clone(), tokens.clone(), log.clone(), priority(op));
                tokio::spawn(async move {
                    match m.acquire(&provider, p).await {
                        Ok(t) => {
                            tokens.lock().unwrap().insert(id.clone(), t);
                            log.lock().unwrap().push(json!({ "acquired": id }));
                        }
                        Err(e) => log
                            .lock()
                            .unwrap()
                            .push(json!({ "refused": id, "error": e.to_string() })),
                    }
                });
            }
            "release" => with(&|t| t.release()),
            "success" => with(&|t| {
                t.report_success(
                    op["latency"].as_u64().unwrap(),
                    op["tokens"].as_u64().unwrap_or(0),
                );
            }),
            "error" => with(&|t| t.report_error(op["rateLimit"].as_bool().unwrap())),
            "tokens" => with(&|t| t.report_tokens(op["n"].as_u64().unwrap())),
            "budget" => {
                let n = op["n"].as_u64().unwrap();
                let ok = m.has_token_budget(&provider, n);
                log.lock().unwrap().push(json!({ "budget": n, "ok": ok }));
            }
            "window" => {
                let n = m.token_window_size(&provider);
                log.lock().unwrap().push(json!({ "window": n }));
            }
            "stats" => {
                let s = js_numbers(serde_json::to_value(m.stats(&provider)).unwrap());
                log.lock().unwrap().push(s);
            }
            "config" => m.update_provider_config(&provider, overrides(&op["config"])),
            "global" => m.update_global_config(
                op["globalMaxConcurrency"]
                    .as_u64()
                    .map(|v| u32::try_from(v).unwrap()),
                op["queueTimeout"].as_i64(),
            ),
            other => panic!("unknown op {other}"),
        }
        settle().await;
    }
    std::mem::take(&mut *log.lock().unwrap())
}

#[tokio::test]
async fn rate_limiter_matches_node() {
    let fixture: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture_path()).unwrap()).unwrap();
    let node = node_results();
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(node.as_array().unwrap().len(), cases.len());
    for (case, expected) in cases.iter().zip(node.as_array().unwrap()) {
        let got = Value::Array(run(case).await);
        assert_eq!(&got, expected, "case: {}", case["name"]);
    }
}
