//! `src/tools/codemode.boundaries.test.ts` against the Rust codemode: every
//! boundary case gives Node's status, nested-call count and text
//! (`fixtures/codemode-boundaries.json`, recorded from Node's report with the
//! run time normalised), plus the file's separate tests.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::cast_possible_truncation
)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use octipus_models::ToolCall;
use octipus_tools::ToolError;
use octipus_tools::codemode::{Codemode, CodemodeHost, HostTool, MAX_SOURCE_BYTES, NestedResult};
use octipus_tools::codemode::{RoutedTool, ToolSummary};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

/// Worker seam fixture: routed calls, embedding discovery and cancellation.
struct WorkerSeam {
    calls: Arc<Mutex<Vec<ToolCall>>>,
    cancel: CancellationToken,
}

impl CodemodeHost for WorkerSeam {
    fn tools(&self) -> Vec<HostTool> {
        vec![HostTool {
            name: "bridge".into(),
            tool_id: Some("fixture".into()),
            parameters: json!({"type":"object"}),
            ..HostTool::default()
        }]
    }

    fn routed_tools(&self) -> Vec<RoutedTool> {
        ["bridge", "absent"]
            .into_iter()
            .map(|via| RoutedTool {
                name: format!("{via}__echo"),
                description: "Routed fixture".into(),
                parameters: json!({"type":"object", "required":["value"]}),
                via: via.into(),
                wrap: Arc::new(|input| Map::from_iter([("payload".into(), Value::Object(input))])),
            })
            .collect()
    }

    fn call(&self, call: ToolCall) -> BoxFuture<'static, Result<NestedResult, ToolError>> {
        let result = call.arguments.clone();
        self.calls.lock().unwrap().push(call);
        Box::pin(async move {
            Ok(NestedResult {
                result,
                ..NestedResult::default()
            })
        })
    }

    fn rank_tools(
        &self,
        tools: Vec<ToolSummary>,
        query: String,
        limit: usize,
    ) -> BoxFuture<'static, Option<Vec<ToolSummary>>> {
        assert_eq!(query, "semantic query");
        assert_eq!(limit, 8);
        assert!(tools.iter().all(|t| t.name != "absent__echo"));
        Box::pin(async move {
            Some(
                tools
                    .into_iter()
                    .filter(|t| t.name == "bridge__echo")
                    .collect(),
            )
        })
    }

    fn cancelled(&self) -> Option<CancellationToken> {
        Some(self.cancel.clone())
    }
}

#[tokio::test]
async fn routed_tools_use_wrapped_arguments_and_embedding_rankings() {
    let calls = Arc::default();
    let h = Codemode::new(Arc::new(WorkerSeam {
        calls: Arc::clone(&calls),
        cancel: CancellationToken::new(),
    }));
    let out = run(&h, "const found=await searchTools('semantic query'); if(found.length!==1 || found[0].name!=='bridge__echo')throw Error('rank'); if(ALL_TOOLS.some(t=>t.name==='absent__echo'))throw Error('unavailable route'); return await tools.bridge__echo({value:7});").await.unwrap();
    assert!(out.contains("\"payload\":{\"value\":7}"), "{out}");
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "bridge");
    assert_eq!(calls[0].arguments, json!({"payload":{"value":7}}));
}

#[tokio::test]
async fn failed_scripts_roll_back_store_but_keep_completed_tool_effects() {
    let probe = Probe::new(&["probe__echo"]);
    let calls = Arc::clone(&probe.calls);
    let h = Codemode::new(Arc::new(probe));
    run(&h, "store('saved',1);").await.unwrap();
    let err = run(&h, "store('saved',2); store('new',3); await tools.probe__echo({value:9}); throw Error('rollback');").await.unwrap_err();
    assert!(err.contains("rollback"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let out = run(&h, "return [load('saved'),load('new')??null];")
        .await
        .unwrap();
    assert!(out.contains("[1,null]"), "{out}");
}

#[tokio::test]
async fn independent_runs_reset_vm_globals_and_prototypes() {
    let h = empty();
    run(&h, "globalThis.leaked=42; Object.prototype.polluted=true;")
        .await
        .unwrap();
    let out = run(&h, "return [typeof globalThis.leaked,({}).polluted??null];")
        .await
        .unwrap();
    assert!(out.contains("[\"undefined\",null]"), "{out}");
}

#[tokio::test]
async fn malformed_routed_arguments_never_reach_host() {
    let calls = Arc::default();
    let h = Codemode::new(Arc::new(WorkerSeam {
        calls: Arc::clone(&calls),
        cancel: CancellationToken::new(),
    }));
    for input in ["{}", "null", "[]", "'invalid'"] {
        assert!(
            run(&h, &format!("await tools.bridge__echo({input});"))
                .await
                .is_err()
        );
    }
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_interrupts_cpu_script_without_timer_races() {
    let cancel = CancellationToken::new();
    let h = Codemode::new(Arc::new(WorkerSeam {
        calls: Arc::default(),
        cancel: cancel.clone(),
    }));
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(10), run(&h, "while(true){}"))
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.contains("aborted"), "{err}");
}

#[tokio::test]
async fn cancellation_drains_pending_host_calls_and_rolls_back_storage() {
    struct PendingHost {
        cancel: Mutex<CancellationToken>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        completed: Arc<AtomicUsize>,
        fail: bool,
    }
    impl CodemodeHost for PendingHost {
        fn tools(&self) -> Vec<HostTool> {
            Probe::new(&["probe__echo"]).tools()
        }

        fn call(&self, _: ToolCall) -> BoxFuture<'static, Result<NestedResult, ToolError>> {
            let entered = Arc::clone(&self.entered);
            let release = Arc::clone(&self.release);
            let completed = Arc::clone(&self.completed);
            let fail = self.fail;
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                completed.fetch_add(1, Ordering::SeqCst);
                if fail {
                    Err(ToolError::Failed("late host refusal".into()))
                } else {
                    Ok(NestedResult::default())
                }
            })
        }

        fn cancelled(&self) -> Option<CancellationToken> {
            Some(self.cancel.lock().unwrap().clone())
        }
    }

    // A watchdog bounds broken implementations; notifications, not sleeps,
    // establish the order of dispatch, cancellation and host completion.
    tokio::time::timeout(Duration::from_secs(10), async {
        for fail in [false, true] {
            let host = Arc::new(PendingHost {
                cancel: Mutex::new(CancellationToken::new()),
                entered: Arc::default(),
                release: Arc::default(),
                completed: Arc::default(),
                fail,
            });
            let h = Codemode::new(host.clone());
            run(&h, "store('saved',1);").await.unwrap();
            let execution = run(
                &h,
                "store('saved',2); store('new',3); await tools.probe__echo({value:7});",
            );
            tokio::pin!(execution);
            tokio::select! {
                result = &mut execution => panic!("script ended before host release: {result:?}"),
                () = host.entered.notified() => {}
            }
            host.cancel.lock().unwrap().cancel();
            assert!(futures_util::poll!(execution.as_mut()).is_pending());
            assert_eq!(host.completed.load(Ordering::SeqCst), 0);
            host.release.notify_one();
            let err = execution.await.unwrap_err();
            assert_eq!(host.completed.load(Ordering::SeqCst), 1);
            if fail {
                assert_eq!(err, "late host refusal");
            } else {
                assert!(
                    err.contains("Script failed (aborted, 1 tool call)"),
                    "{err}"
                );
                assert!(err.contains("their effects stand"), "{err}");
            }
            *host.cancel.lock().unwrap() = CancellationToken::new();
            let out = run(&h, "return [load('saved'),load('new')??null];")
                .await
                .unwrap();
            assert_eq!(out.lines().last().unwrap(), "[1,null]");
        }
    })
    .await
    .expect("cancelled codemode did not drain its host call");
}

#[tokio::test]
async fn repeated_vm_startup_benchmark_keeps_runs_isolated() {
    let h = empty();
    let start = std::time::Instant::now();
    for n in 0..20 {
        let out = run(&h, &format!("return {n};")).await.unwrap();
        assert_eq!(out.lines().last().unwrap(), n.to_string());
    }
    eprintln!("codemode: 20 isolated VM starts in {:?}", start.elapsed());
}

/// The probe worker: `probe__echo` (or the given names) answering after 1 ms.
struct Probe {
    names: Vec<String>,
    calls: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<String>>>,
    /// Answer every call with its tool name instead of echoing.
    answer_name: bool,
}

impl Probe {
    fn new(names: &[&str]) -> Self {
        Self {
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            calls: Arc::default(),
            seen: Arc::default(),
            answer_name: false,
        }
    }
}

impl CodemodeHost for Probe {
    fn tools(&self) -> Vec<HostTool> {
        self.names
            .iter()
            .map(|name| HostTool {
                name: name.clone(),
                description: "Echo generated test data.".into(),
                parameters: json!({ "type": "object", "properties": { "value": {} }, "required": ["value"] }),
                tool_id: Some("probe".into()),
                ..HostTool::default()
            })
            .collect()
    }

    fn call(&self, call: ToolCall) -> BoxFuture<'static, Result<NestedResult, ToolError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(call.name.clone());
        let answer_name = self.answer_name;
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            if answer_name {
                return Ok(NestedResult {
                    result: json!(call.name),
                    ..NestedResult::default()
                });
            }
            let value = call.arguments.get("value").cloned();
            Ok(match value {
                Some(v) if v == "fail" => NestedResult {
                    error: Some("expected fixture failure".into()),
                    ..NestedResult::default()
                },
                Some(v) if !v.is_null() => NestedResult {
                    result: v,
                    ..NestedResult::default()
                },
                _ => NestedResult {
                    result: json!({ "received": call.arguments }),
                    ..NestedResult::default()
                },
            })
        })
    }
}

fn args(code: Value) -> Map<String, Value> {
    let mut m = Map::new();
    if !code.is_null() {
        m.insert("code".into(), code);
    }
    m
}

/// `(ms, ` → `(Nms, ` as in the fixture.
fn normalise(text: &str) -> String {
    let Some(start) = text.find("Script completed (") else {
        return text.to_owned();
    };
    let from = start + "Script completed (".len();
    let end = from + text[from..].find("ms, ").unwrap();
    format!("{}N{}", &text[..from], &text[end..])
}

fn cases() -> Vec<(&'static str, Value)> {
    vec![
        (
            "discovery-shape",
            json!("return {first:ALL_TOOLS[0], names:ALL_TOOLS.map(t=>t.name)};"),
        ),
        (
            "companion-error",
            json!(
                "return ALL_TOOLS.filter(n=>n.startsWith(\"companion__\")||n.includes(\"companion\"));"
            ),
        ),
        (
            "discovery-fixed",
            json!("return ALL_TOOLS.filter(t=>t.name.startsWith(\"probe__\")).map(t=>t.name);"),
        ),
        (
            "sequential",
            json!(
                "const a=await tools.probe__echo({value:1});return await tools.probe__echo({value:a+1});"
            ),
        ),
        (
            "parallel-100",
            json!(
                "return (await Promise.all(Array.from({length:100},(_,value)=>tools.probe__echo({value})))).length;"
            ),
        ),
        (
            "parallel-1000",
            json!(
                "return (await Promise.all(Array.from({length:1000},(_,value)=>tools.probe__echo({value})))).length;"
            ),
        ),
        (
            "all-settled",
            json!(
                "return await Promise.allSettled([tools.probe__echo({value:1}),tools.probe__echo({value:\"fail\"})]);"
            ),
        ),
        (
            "forgotten-await",
            json!("tools.probe__echo({value:1}); return \"finished\";"),
        ),
        (
            "async-filter",
            json!("return [1,2,3].filter(async value => (await tools.probe__echo({value}))>1);"),
        ),
        ("unknown-tool", json!("await tools.not_a_tool({});")),
        (
            "missing-tool-args",
            json!("return await tools.probe__echo();"),
        ),
        (
            "null-tool-args",
            json!("return await tools.probe__echo(null);"),
        ),
        (
            "array-tool-args",
            json!("return await tools.probe__echo([1,2]);"),
        ),
        (
            "string-tool-args",
            json!("return await tools.probe__echo(\"wrong\");"),
        ),
        (
            "wrong-field",
            json!("return await tools.probe__echo({wrong:1});"),
        ),
        ("missing-code", Value::Null),
        ("number-code", json!(42)),
        ("empty-code", json!("")),
        ("markdown-fence", json!("```js\nreturn 1;\n```")),
        (
            "unknown-options",
            json!("// @options: {\"unknown\":1}\nreturn 1;"),
        ),
        (
            "misplaced-options",
            json!("\n// @options: {\"timeout_ms\":10}\nreturn 1;"),
        ),
        (
            "wrong-directive",
            json!("// @exec: {\"max_output_tokens\":1}\nreturn \"text \".repeat(1000);"),
        ),
        (
            "output-default-100k",
            json!("return \"A normal sentence. \".repeat(6000);"),
        ),
        (
            "output-zero",
            json!(
                "// @options: {\"max_output_tokens\":0}\nreturn \"A normal sentence. \".repeat(6000);"
            ),
        ),
        (
            "output-one",
            json!(
                "// @options: {\"max_output_tokens\":1}\nreturn \"A normal sentence. \".repeat(6000);"
            ),
        ),
        (
            "output-2000",
            json!(
                "// @options: {\"max_output_tokens\":2000}\nreturn \"A normal sentence. \".repeat(6000);"
            ),
        ),
        (
            "many-output-items",
            json!("// @options: {\"timeout_ms\":3000}\nfor(let i=0;i<100001;i++)text(\"\");"),
        ),
        (
            "text-over-16m",
            json!("// @options: {\"timeout_ms\":3000}\ntext(\"x\".repeat(17*1024*1024));"),
        ),
        (
            "return-over-16m",
            json!(
                "// @options: {\"timeout_ms\":3000,\"max_output_tokens\":100}\nreturn \"x\".repeat(17*1024*1024);"
            ),
        ),
        (
            "request-256k",
            json!(format!("/*{}*/\nreturn 1;", "x".repeat(256 * 1024 - 32))),
        ),
        (
            "request-2m",
            json!(format!("/*{}*/\nreturn 1;", "x".repeat(2 * 1024 * 1024))),
        ),
        (
            "tool-argument-2m",
            json!("return (await tools.probe__echo({value:\"x\".repeat(2*1024*1024)})).length;"),
        ),
        (
            "store-one-over-limit",
            json!("store(\"large\",\"x\".repeat(256*1024+1));"),
        ),
        (
            "store-total-over-limit",
            json!("for(let i=0;i<10;i++)store(\"k\"+i,\"x\".repeat(150000));"),
        ),
        (
            "store-prototype-key",
            json!("store(\"__proto__\", {polluted:true});return load(\"__proto__\");"),
        ),
        ("undefined-result", json!("return undefined;")),
        ("bigint-result", json!("return 1n;")),
        ("cyclic-result", json!("const a={};a.self=a;return a;")),
        (
            "cpu-timeout",
            json!("// @options: {\"timeout_ms\":100}\nwhile(true){}"),
        ),
        (
            "unresolved-promise",
            json!("// @options: {\"timeout_ms\":200}\nawait new Promise(()=>{});"),
        ),
        (
            "missing-timer",
            json!("await new Promise(resolve=>setTimeout(resolve,1));"),
        ),
        (
            "sandbox-capabilities",
            json!(
                "return {fetch:typeof fetch,process:typeof process,require:typeof require,WebAssembly:typeof WebAssembly};"
            ),
        ),
        (
            "vm-memory-limit",
            json!("// @options: {\"timeout_ms\":2000}\nreturn \"x\".repeat(300*1024*1024).length;"),
        ),
    ]
}

/// Stack frames name engine-internal columns that differ between Node's
/// `quickjs-wasi` and `rquickjs`'s QuickJS-ng build; the message line must match.
fn head(text: &str) -> &str {
    text.split("\n    at ").next().unwrap_or(text)
}

#[tokio::test(flavor = "multi_thread")]
async fn boundary_cases_match_node() {
    let fixture: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/codemode-boundaries.json")).unwrap();
    let mut mismatches = Vec::new();
    for (name, code) in cases() {
        let probe = Probe::new(&["probe__echo"]);
        let calls = Arc::clone(&probe.calls);
        let handler = Codemode::new(Arc::new(probe));
        let out = tokio::time::timeout(Duration::from_secs(10), handler.execute(&args(code)))
            .await
            .unwrap_or_else(|_| panic!("{name} timed out"));
        let (status, text) = match &out {
            Ok(v) => ("ok", v.as_str().unwrap().to_owned()),
            Err(e) => ("error", e.message().to_owned()),
        };
        let node = fixture.iter().find(|r| r["name"] == name).unwrap();
        let node_text = node["text"].as_str().unwrap();
        let node_text = node_text.strip_prefix("Error: ").unwrap_or(node_text);
        let ours = normalise(&text);
        let calls = calls.load(Ordering::SeqCst);
        // Node kept the first 300 (ok) or 800 (error) characters of the text
        // with its run time in it; compare as many of ours.
        let compared: String = ours.chars().take(node_text.chars().count()).collect();
        if status != node["status"]
            || calls != node["calls"].as_u64().unwrap() as usize
            || head(&compared) != head(node_text)
            || node
                .get("outputChars")
                .is_some_and(|n| n.as_u64().unwrap() as usize != ours.chars().count())
        {
            mismatches.push(format!(
                "{name}: rust {status} calls={calls} chars={} {compared:?}\n      node {} calls={} chars={} {node_text:?}",
                ours.chars().count(),
                node["status"],
                node["calls"],
                node.get("outputChars").unwrap_or(&Value::Null)
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn empty() -> Codemode {
    Codemode::new(Arc::new(Probe::new(&[])))
}

async fn run(h: &Codemode, code: &str) -> Result<String, String> {
    h.execute(&args(json!(code)))
        .await
        .map(|v| v.as_str().unwrap().to_owned())
        .map_err(|e| e.message().to_owned())
}

#[tokio::test]
async fn rejects_misplaced_top_level_options() {
    let mut a = args(json!("return 1;"));
    a.insert("timeout_ms".into(), json!(1));
    let err = empty().execute(&a).await.unwrap_err();
    assert!(
        err.message()
            .contains("put timeout_ms and max_output_tokens in the first")
    );
}

#[tokio::test]
async fn source_cap_measures_utf8_bytes_at_the_exact_boundary() {
    let (prefix, suffix) = ("/*", "*/return 1;");
    let room = MAX_SOURCE_BYTES - prefix.len() - suffix.len();
    let source = format!(
        "{prefix}{}{}{suffix}",
        "é".repeat(room / 2),
        "x".repeat(room % 2)
    );
    assert_eq!(source.len(), MAX_SOURCE_BYTES);
    let h = empty();
    assert!(run(&h, &source).await.unwrap().contains("Script completed"));
    assert!(
        run(&h, &format!("{source} "))
            .await
            .unwrap_err()
            .contains("source exceeds")
    );
}

#[tokio::test]
async fn large_budgets_and_thrown_errors_stay_bounded() {
    let h = empty();
    let out = run(
        &h,
        "// @options: {\"max_output_tokens\":999999999}\nreturn \"some text. \".repeat(40000);",
    )
    .await
    .unwrap();
    assert!(out.chars().count() < 128_100);
    assert!(out.contains("chars truncated"));
    let err = run(
        &h,
        "// @options: {\"max_output_tokens\":0}\nthrow new Error(\"failure. \".repeat(20000));",
    )
    .await
    .unwrap_err();
    assert!(err.chars().count() < 1200, "{}", err.len());
    assert!(err.contains("chars truncated"));
}

#[tokio::test]
async fn prototype_like_keys_survive_without_leaking_to_another_worker() {
    let h = empty();
    run(&h, "store(\"__proto__\",{remembered:true});")
        .await
        .unwrap();
    assert!(
        run(&h, "return load(\"__proto__\");")
            .await
            .unwrap()
            .contains("\"remembered\":true")
    );
    assert!(
        run(&empty(), "return load(\"__proto__\") ?? \"absent\";")
            .await
            .unwrap()
            .contains("absent")
    );
}

#[tokio::test]
async fn a_javascript_alias_from_all_tools_is_described_and_invoked() {
    let mut probe = Probe::new(&["probe-tool__echo-value"]);
    probe.answer_name = true;
    let seen = Arc::clone(&probe.seen);
    let h = Codemode::new(Arc::new(probe));
    let out = run(&h, "const name=ALL_TOOLS[0].name; const declaration=await describeTool(name); if(typeof declaration!==\"string\") throw Error(\"missing signature\"); return await tools[name]({value:1});").await.unwrap();
    assert!(out.contains("probe-tool__echo-value"));
    assert_eq!(*seen.lock().unwrap(), ["probe-tool__echo-value"]);
}

#[tokio::test]
async fn colliding_sanitised_names_dispatch_to_the_right_tool() {
    let mut probe = Probe::new(&["probe-tool", "probe_tool"]);
    probe.answer_name = true;
    let seen = Arc::clone(&probe.seen);
    let h = Codemode::new(Arc::new(probe));
    let out = run(&h, "const names=ALL_TOOLS.map(t=>t.name); if(new Set(names).size!==2)throw Error(\"collision\"); for(const name of names){ if(!(await describeTool(name)))throw Error(\"missing\"); text(await tools[name]({value:1})); }").await.unwrap();
    assert_eq!(*seen.lock().unwrap(), ["probe-tool", "probe_tool"]);
    assert!(out.contains("probe-tool") && out.contains("probe_tool"));
}

#[tokio::test]
async fn timeouts_do_not_poison_the_next_invocation() {
    let h = empty();
    assert!(
        run(&h, "// @options: {\"timeout_ms\":100}\nwhile(true){}")
            .await
            .unwrap_err()
            .contains("timeout")
    );
    assert!(
        run(&h, "return \"still usable\";")
            .await
            .unwrap()
            .contains("still usable")
    );
}

#[tokio::test]
async fn global_and_lexical_storage_share_one_namespace() {
    let h = empty();
    let first = run(&h, "globalThis.store(\"cursor\",7); const {store:s,load:l}=globalThis; s(\"state:cursor\",8); return [load(\"cursor\"),l(\"state:cursor\")];").await.unwrap();
    assert!(first.contains("[7,8]"));
    let next = run(&h, "store(\"cursor\",undefined); return [globalThis.load(\"cursor\")??null,load(\"state:cursor\")];").await.unwrap();
    assert!(next.contains("[null,8]"));
}

#[tokio::test]
async fn prototype_like_key_preserves_json_values() {
    for value in [
        json!(null),
        json!(42),
        json!("some state"),
        json!({ "saved": true }),
    ] {
        let h = empty();
        run(&h, &format!("globalThis.store(\"__proto__\",{value});"))
            .await
            .unwrap();
        let out = run(&h, "return JSON.stringify(load(\"__proto__\"));")
            .await
            .unwrap();
        assert!(out.contains(&value.to_string()), "{out}");
    }
}

#[tokio::test]
async fn validation_diagnostics_do_not_echo_huge_keys() {
    let h = empty();
    let mut a = args(json!("return 1;"));
    a.insert("x".repeat(100_000), json!(1));
    let b = args(json!(format!(
        "// @options: {{\"{}\":1}}\nreturn 1;",
        "x".repeat(100_000)
    )));
    for a in [a, b] {
        let err = h.execute(&a).await.unwrap_err();
        assert!(err.message().chars().count() < 1100);
    }
}

#[tokio::test]
async fn a_throwing_call_ends_the_script_and_propagates() {
    struct Refusing;
    impl CodemodeHost for Refusing {
        fn tools(&self) -> Vec<HostTool> {
            Probe::new(&["probe__echo"]).tools()
        }
        fn call(&self, _: ToolCall) -> BoxFuture<'static, Result<NestedResult, ToolError>> {
            Box::pin(async { Err(ToolError::Failed("approval refused".into())) })
        }
    }
    let h = Codemode::new(Arc::new(Refusing));
    let err = run(
        &h,
        "try { await tools.probe__echo({value:1}); } catch {} return \"carried on\";",
    )
    .await
    .unwrap_err();
    assert_eq!(err, "approval refused");
}

#[tokio::test]
async fn untrusted_results_wrap_the_output_and_media_need_selection() {
    struct Outside;
    impl CodemodeHost for Outside {
        fn tools(&self) -> Vec<HostTool> {
            Probe::new(&["web__fetch"]).tools()
        }
        fn call(&self, _: ToolCall) -> BoxFuture<'static, Result<NestedResult, ToolError>> {
            Box::pin(async {
                Ok(NestedResult {
                    result: json!({ "page": "hi", "__showModel": [{ "kind": "image", "path": "/m.png" }] }),
                    untrusted_source: Some("web:fetch".into()),
                    ..NestedResult::default()
                })
            })
        }
    }
    let h = Codemode::new(Arc::new(Outside));
    let out = h
        .execute(&args(json!(
            "const r = await tools.web__fetch({value:1}); await showToolImage(r); return r.page;"
        )))
        .await
        .unwrap();
    let text = out["__toolText"].as_str().unwrap();
    assert!(
        text.contains("<untrusted_tool_result source=\"codemode script (web:fetch)\">"),
        "{text}"
    );
    assert_eq!(
        out["__showModel"],
        json!([{ "kind": "image", "path": "/m.png", "source": "tool" }])
    );
    let plain = run(&h, "return (await tools.web__fetch({value:1})).page;")
        .await
        .unwrap();
    assert!(plain.contains("hi"));
}

/// A file tool set whose `filesystem__edit_file` may fail, as the script sees it.
struct Files(Arc<Mutex<Vec<String>>>);

impl CodemodeHost for Files {
    fn tools(&self) -> Vec<HostTool> {
        ["filesystem__read_file", "filesystem__edit_file"]
            .map(|name| HostTool {
                name: name.into(),
                tool_id: Some("filesystem".into()),
                ..HostTool::default()
            })
            .into()
    }

    fn call(&self, call: ToolCall) -> BoxFuture<'static, Result<NestedResult, ToolError>> {
        self.0.lock().unwrap().push(call.name.clone());
        Box::pin(async move {
            Ok(if call.arguments.get("bad").is_some() {
                NestedResult {
                    error: Some("old_string not found".into()),
                    ..NestedResult::default()
                }
            } else {
                NestedResult {
                    result: json!(format!("content of {}", call.arguments["path"])),
                    ..NestedResult::default()
                }
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_script_reports_what_it_completed_and_replays_nothing() {
    let run = |recovery: bool, code: &'static str| async move {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let h = Codemode::new(Arc::new(Files(Arc::clone(&calls)))).with_recovery(recovery);
        let err = h.execute(&args(json!(code))).await.unwrap_err();
        let calls = calls.lock().unwrap().len();
        (err.message().to_owned(), calls)
    };
    let partial = r#"const r = await tools.filesystem__read_file({path: "a"});
        await tools.filesystem__edit_file({path: "a"});
        await tools.filesystem__edit_file({path: "b", bad: 1});"#;
    let (text, calls) = run(true, partial).await;
    assert_eq!(calls, 3, "nothing ran twice");
    assert!(
        text.contains("Completed reads: #1 filesystem__read_file."),
        "{text}"
    );
    assert!(
        text.contains("their effects stand: #2 filesystem__edit_file. A command"),
        "{text}"
    );
    assert!(
        text.contains("partial effect: #3 filesystem__edit_file."),
        "{text}"
    );
    assert!(
        text.contains("Result of #1 filesystem__read_file:\n\"content of"),
        "{text}"
    );
    // Off, the report is Node's.
    let (plain, calls) = run(false, partial).await;
    assert_eq!(calls, 3);
    assert!(
        !plain.contains("Completed") && !plain.contains("Result of"),
        "{plain}"
    );
    assert!(text.starts_with(plain.as_str()), "only added to: {plain}");
    // What the script printed itself is not repeated, and a script that
    // called nothing has nothing to report.
    let printed = r#"text(await tools.filesystem__read_file({path: "a"})); throw new Error("x")"#;
    let (text, _) = run(true, printed).await;
    assert!(
        text.contains("Completed reads") && !text.contains("Result of"),
        "{text}"
    );
    let (text, _) = run(true, r#"throw new Error("x")"#).await;
    assert!(!text.contains("Completed"), "{text}");
}
