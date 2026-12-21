//! Differential test against Node (tests/models-peer.ts) over
//! tests/fixtures/models-parity.json: `o200k_base` token counts and token
//! truncation (js-tiktoken), the circuit breaker state machine under a
//! scripted clock, the `cost_log` row `logUsageWithCost` inserts, and the
//! capability family table.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use octipus_models::{
    BreakerConfig, BreakerRegistry, DetectedInputs, Funding, PricingModel, UsageOptions,
    cost_entry, estimate_tokens, infer_inputs_from_family, pick_pricing_model,
    truncate_lines_to_tokens, truncate_to_tokens,
};
use serde_json::{Map, Value, json};

fn fixture_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/models-parity.json")
}

fn node_results() -> Value {
    let root = node_reference();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg(in_node_reference(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/models-peer.ts"),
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

fn build(parts: &Value) -> String {
    parts
        .as_array()
        .unwrap()
        .iter()
        .map(|p| match p {
            Value::String(s) => s.clone(),
            Value::Array(a) => a[0]
                .as_str()
                .unwrap()
                .repeat(usize::try_from(a[1].as_u64().unwrap()).unwrap()),
            other => panic!("bad part {other}"),
        })
        .collect()
}

/// Numbers compared as doubles: Node prints `0`, serde `0.0`.
fn numbers_as_f64(v: Value) -> Value {
    match v {
        Value::Number(n) => json!(n.as_f64().unwrap()),
        Value::Array(a) => Value::Array(a.into_iter().map(numbers_as_f64).collect()),
        Value::Object(o) => {
            Value::Object(o.into_iter().map(|(k, v)| (k, numbers_as_f64(v))).collect())
        }
        v => v,
    }
}

#[test]
#[allow(clippy::too_many_lines)] // one Node run, five sections
fn rust_matches_node() {
    let fx: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture_path()).unwrap()).unwrap();
    let node = node_results();
    let mut diffs = Vec::new();
    // Comparisons that must be equal; declared deviations are counted apart.
    let mut compared = 0;

    // A missing or extra Node result would otherwise be skipped by `zip`.
    for section in ["tokens", "lines", "breaker", "cost", "families"] {
        assert_eq!(
            fx[section].as_array().unwrap().len(),
            node[section].as_array().unwrap().len(),
            "{section}: fixture cases vs Node results"
        );
    }
    let issue16_declared = fx["rustDeviations"].get("16").is_some();

    // ── tokens ──
    let budgets: Vec<usize> = fx["budgets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| usize::try_from(b.as_u64().unwrap()).unwrap())
        .collect();
    let mut deviations = 0;
    for (case, want) in fx["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .zip(node["tokens"].as_array().unwrap())
    {
        let name = case["name"].as_str().unwrap();
        let text = build(&case["parts"]);
        let has_special = ["<|endoftext|>", "<|endofprompt|>"]
            .iter()
            .any(|s| text.contains(s));
        compared += 1;
        if json!(estimate_tokens(&text)) != want["count"] {
            diffs.push(format!(
                "tokens {name}: count {} vs node {}",
                estimate_tokens(&text),
                want["count"]
            ));
        }
        let truncated = want["truncated"].as_array().unwrap();
        assert_eq!(
            truncated.len(),
            budgets.len(),
            "{name}: one result per budget"
        );
        // Node returns '' for budget <= 0 before encoding, so no throw.
        assert_eq!(truncate_to_tokens(&text, 0), "", "{name}: budget 0");
        for (&budget, want) in budgets.iter().zip(truncated) {
            let got = truncate_to_tokens(&text, budget);
            if let Some(err) = want.get("error") {
                // Known issue 16, declared in the fixture's `rustDeviations`:
                // Node throws on a special token; Rust takes the chars/4 path.
                // Any other Node error is a difference.
                if !(issue16_declared
                    && has_special
                    && err.as_str().is_some_and(|e| e.contains("special token")))
                {
                    diffs.push(format!("truncate {name}/{budget}: Node error {err}"));
                    continue;
                }
                let fits = text.encode_utf16().count().div_ceil(4) <= budget;
                assert!(
                    fits == (got == text) && (fits || got.ends_with("\n…[truncated]")),
                    "{name}/{budget}: {got:?}"
                );
                deviations += 1;
            } else {
                compared += 1;
                if json!(got) != *want {
                    diffs.push(format!("truncate {name}/{budget}: {got:?} vs node {want}"));
                }
            }
        }
    }
    assert!(deviations > 0, "the issue-16 deviation is still exercised");

    for (case, want) in fx["lines"]
        .as_array()
        .unwrap()
        .iter()
        .zip(node["lines"].as_array().unwrap())
    {
        compared += 1;
        let lines: Vec<String> = case["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(build)
            .collect();
        let budget = usize::try_from(case["budget"].as_u64().unwrap()).unwrap();
        let (kept, truncated) = truncate_lines_to_tokens(&lines, budget);
        let got = json!({ "lines": kept, "truncated": truncated });
        if got != *want {
            diffs.push(format!("lines {}: {got} vs node {want}", case["name"]));
        }
    }

    // ── breaker ──
    for (case, want) in fx["breaker"]
        .as_array()
        .unwrap()
        .iter()
        .zip(node["breaker"].as_array().unwrap())
    {
        let name = case["name"].as_str().unwrap();
        assert_eq!(
            case["events"].as_array().unwrap().len(),
            want.as_array().unwrap().len(),
            "breaker {name}: one Node result per event"
        );
        let now = Arc::new(AtomicI64::new(0));
        let clock = now.clone();
        let reg = BreakerRegistry::new(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            BreakerConfig::default(),
        );
        for (i, (e, want)) in case["events"]
            .as_array()
            .unwrap()
            .iter()
            .zip(want.as_array().unwrap())
            .enumerate()
        {
            compared += 1;
            now.store(e["t"].as_i64().unwrap(), Ordering::SeqCst);
            let p = e["provider"].as_str().unwrap_or("p");
            let got = match e["op"].as_str().unwrap() {
                "check" => match reg.check_allowed(p) {
                    Ok(()) => json!({ "ok": true }),
                    Err(err) => json!({ "error": err.to_string() }),
                },
                "success" => {
                    reg.record_success(p);
                    Value::Null
                }
                "failure" => {
                    reg.record_failure(p);
                    Value::Null
                }
                "status" => serde_json::to_value(reg.status(p)).unwrap(),
                "all" => serde_json::to_value(reg.all_statuses()).unwrap(),
                "reset" => {
                    reg.reset(p);
                    Value::Null
                }
                "resetAll" => {
                    reg.reset_all();
                    Value::Null
                }
                op => panic!("unknown op {op}"),
            };
            if got != *want {
                diffs.push(format!(
                    "breaker {name} #{i} {}: {got} vs node {want}",
                    e["op"]
                ));
            }
        }
    }

    // ── cost rows ──
    let s = |v: &Value| v.as_str().map(str::to_owned);
    for (case, want) in fx["cost"]
        .as_array()
        .unwrap()
        .iter()
        .zip(node["cost"].as_array().unwrap())
    {
        compared += 1;
        let a = &case["args"];
        let o = &a["options"];
        let rows = case["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| PricingModel {
                name: s(&r["name"]).unwrap(),
                provider: s(&r["provider"]).unwrap(),
                cost_per_input_token: r["costPerInputToken"].as_f64().unwrap(),
                cost_per_output_token: r["costPerOutputToken"].as_f64().unwrap(),
                metadata: r["metadata"].clone(),
            })
            .collect();
        let model_name = a["modelName"].as_str().unwrap();
        let picked = pick_pricing_model(
            rows,
            model_name,
            o["lookupByModelId"].as_bool().unwrap_or(false),
        );
        let options = UsageOptions {
            session_id: s(&o["sessionId"]),
            agent_id: s(&o["agentId"]),
            request_type: s(&o["requestType"]),
            metadata: o["metadata"].as_object().cloned(),
            cached_input_tokens: o["cachedInputTokens"].as_u64(),
            cache_creation_tokens: o["cacheCreationTokens"].as_u64(),
            reported_cost: o.get("reportedCost").cloned(),
            usage_available: o["usageAvailable"].as_bool(),
            workspace_id: s(&o["workspaceId"]),
            funding: o["funding"].as_str().map(|f| match f {
                "sponsor" => Funding::Sponsor,
                "install" => Funding::Install,
                _ => Funding::Own,
            }),
        };
        let row = cost_entry(
            a["userId"].as_str().unwrap(),
            model_name,
            a["inputTokens"].as_u64().unwrap(),
            a["outputTokens"].as_u64().unwrap(),
            picked.as_ref(),
            options,
        );
        let got = numbers_as_f64(serde_json::to_value(row).unwrap());
        if got != numbers_as_f64(want.clone()) {
            diffs.push(format!("cost {}: {got} vs node {want}", case["name"]));
        }
    }

    // ── capability families ──
    for (id, want) in fx["families"]
        .as_array()
        .unwrap()
        .iter()
        .zip(node["families"].as_array().unwrap())
    {
        compared += 1;
        let got = infer_inputs_from_family(id.as_str().unwrap()).map_or(
            Value::Null,
            |d: DetectedInputs| {
                let mut m = Map::new();
                for (k, v) in [("image", d.image), ("audio", d.audio), ("tools", d.tools)] {
                    if let Some(v) = v {
                        m.insert(k.into(), v.into());
                    }
                }
                Value::Object(m)
            },
        );
        if got != *want {
            diffs.push(format!("family {id}: {got} vs node {want}"));
        }
    }

    assert!(
        diffs.is_empty(),
        "{} differ ({compared} equality comparisons, {deviations} declared issue-16 deviations):\n{}",
        diffs.len(),
        diffs.join("\n")
    );
    eprintln!(
        "{compared} equality comparisons equal; {deviations} declared issue-16 deviations checked ({} scenarios)",
        compared + deviations
    );
}
