//! Differential test of `embed.rs` against Node's `LiteLLMClient.embed`
//! (tests/embed-peer.test.ts, under vitest), each side against its own
//! conformance fake provider (conformance/src/fake-provider.ts, run by
//! tests/fake-provider-peer.ts): the vectors or the error text, the
//! `cost_log` rows `recordProviderUsage` writes, and the requests the fake
//! received, for `openai`, `ollama` (install and personal rows), the `LiteLLM`
//! proxy, `custom-openai` (no embeddings), a missing binding, a missing key
//! and a protection refusal. Needs the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use octipus_models::embed::{EmbedContext, EmbedHost, EmbedUsage, NO_EMBEDDING_MODEL, embed};
use octipus_models::image_lane::ModelRow;
use octipus_models::vision::{LiteLlmProxy, default_base_url};
use octipus_models::{PricingModel, cost_entry, pick_pricing_model};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

const USER: &str = "11111111-2222-4333-8444-555555555555";
const SESSION: &str = "22222222-3333-4444-8555-666666666666";

/// The Node reference (its `tsx`, `vitest` and sources).
fn root() -> PathBuf {
    node_reference()
}

struct Fake {
    child: Child,
    url: String,
}

impl Fake {
    async fn start() -> Self {
        let script = json!({ "rules": [], "embedding": { "dimension": 8 } });
        let mut child = Command::new(root().join("node_modules/.bin/tsx"))
            .arg(in_node_reference(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-provider-peer.ts"),
            ))
            .arg(script.to_string())
            .env("TSX_TSCONFIG_PATH", root().join("tsconfig.json"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("the repository's node_modules (tsx) is required");
        let mut first = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut first)
            .await
            .unwrap();
        Self {
            url: first.trim().to_owned(),
            child,
        }
    }

    /// Close the fake; the `(api, path, model)` of every request it served.
    async fn finish(mut self) -> Value {
        drop(self.child.stdin.take());
        let mut out = String::new();
        self.child
            .stdout
            .as_mut()
            .unwrap()
            .read_to_string(&mut out)
            .await
            .unwrap();
        assert!(self.child.wait().await.unwrap().success());
        let report: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
        assert_eq!(report["unmatched"], json!([]), "unmatched: {report}");
        report["log"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| json!([e["api"], e["path"], e["model"]]))
            .collect()
    }
}

fn pricing(name: &str, provider: &str, model_id: &str, input: f64) -> Value {
    json!({ "name": name, "provider": provider, "modelId": model_id,
        "costPerInputToken": input, "costPerOutputToken": 0, "metadata": {} })
}

/// The cases; `FAKE` in a row endpoint is the side's fake provider.
fn cases() -> Value {
    let openai =
        json!({ "name": "oai-embed", "provider": "openai", "modelId": "text-embedding-3-small" });
    let ollama = json!({ "name": "nomic", "provider": "ollama", "modelId": "nomic-embed-text", "endpoint": "FAKE/ollama" });
    let personal = json!({ "name": format!("u/{USER}/nomic"), "provider": "ollama", "modelId": "nomic-embed-text",
        "endpoint": "FAKE/mine", "ownerUserId": USER });
    let ctx =
        json!({ "userId": USER, "sessionId": SESSION, "agentId": "agent-1", "workspaceId": null });
    json!([
        { "name": "openai via the embedding topic", "texts": ["alpha beta", "gamma"], "topic": "oai-embed",
          "rows": [openai], "pricing": [pricing("oai-embed", "openai", "text-embedding-3-small", 0.02)],
          "envs": { "OPENAI_API_KEY": "sk-test" }, "context": ctx },
        { "name": "openai key from the vault, accounting metadata kept", "texts": ["one"], "topic": "oai-embed",
          "rows": [openai], "secrets": { "openai_api_key": "sk-vault" },
          "context": { "userId": USER, "accountingMetadata": { "purpose": "note" } } },
        { "name": "ollama by explicit model id, row endpoint", "texts": ["delta", "epsilon", "zeta"],
          "model": "nomic-embed-text", "rows": [ollama], "pricing": [pricing("nomic", "ollama", "nomic-embed-text", 0.0)],
          "context": ctx },
        { "name": "ollama personal row named by the caller", "texts": ["mine"], "model": "nomic-embed-text",
          "rows": [ollama, personal], "context": { "userId": USER, "modelConfigName": format!("u/{USER}/nomic") } },
        { "name": "litellm proxy, unattributed user", "texts": ["x", "y"], "topic": "proxied",
          "rows": [{ "name": "proxied", "provider": "litellm", "modelId": "proxy-embed" }],
          "context": { "userId": "system" } },
        { "name": "custom-openai has no embeddings", "texts": ["a"], "topic": "custom",
          "rows": [{ "name": "custom", "provider": "custom-openai", "modelId": "my-embed", "endpoint": "FAKE/custom" }] },
        { "name": "missing binding", "texts": ["a"], "rows": [] },
        { "name": "openai without a key", "texts": ["a"], "topic": "oai-embed", "rows": [openai] },
        { "name": "protection refusal at level 3", "texts": ["secret"], "topic": "oai-embed", "rows": [openai],
          "level": 3, "envs": { "OPENAI_API_KEY": "sk-test" }, "context": ctx },
    ])
}

fn bind(v: &Value, fake: &str) -> Value {
    serde_json::from_str(&v.to_string().replace("FAKE", fake)).unwrap()
}

/// Numbers compared as doubles: Node prints `0`, serde `0.0`.
fn f64s(v: Value) -> Value {
    match v {
        Value::Number(n) => json!(n.as_f64().unwrap()),
        Value::Array(a) => Value::Array(a.into_iter().map(f64s).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, f64s(v))).collect()),
        v => v,
    }
}

async fn node(cases: &Value) -> (Value, Value) {
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let cases_file = dir.path().join("cases.json");
    let out_file = dir.path().join("answers.json");
    std::fs::write(&cases_file, bind(cases, &fake.url).to_string()).unwrap();
    let out = Command::new(root().join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-models/tests/embed.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(root())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.path())
        .env("TMPDIR", std::env::temp_dir())
        .env("TZ", "UTC")
        .env("WORKSPACE_PATH", dir.path().join("ws"))
        .env("LITELLM_URL", format!("{}/litellm", fake.url))
        .env("FAKE_PROVIDER", &fake.url)
        .env("EMBED_CASES", &cases_file)
        .env("EMBED_OUT", &out_file)
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .kill_on_drop(true)
        .output()
        .await
        .expect("the repository's node_modules (vitest) is required");
    assert!(
        out.status.success(),
        "embed peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    (answers, fake.finish().await)
}

/// The case's services, as the Node peer mocks them.
struct Host {
    c: Value,
    fake: String,
    usage: Mutex<Vec<Value>>,
}

impl Host {
    fn rows(&self) -> impl Iterator<Item = ModelRow> + '_ {
        self.c["rows"].as_array().into_iter().flatten().map(|r| {
            let s = |k: &str| r[k].as_str().map(str::to_owned);
            ModelRow {
                name: s("name").unwrap(),
                provider: s("provider").unwrap(),
                model_id: s("modelId").unwrap(),
                owner_user_id: s("ownerUserId"),
                endpoint: s("endpoint"),
                ..ModelRow::default()
            }
        })
    }
}

impl EmbedHost for Host {
    async fn topic_row(&self, topic: &str) -> Option<ModelRow> {
        let name = self.c["topic"].as_str()?;
        (topic == "embedding")
            .then(|| self.rows().find(|r| r.name == name))
            .flatten()
    }
    async fn row(&self, name: &str) -> Option<ModelRow> {
        self.rows().find(|r| r.name == name)
    }
    async fn row_by_model_id(&self, model_id: &str) -> Option<ModelRow> {
        self.rows()
            .find(|r| r.model_id == model_id && r.owner_user_id.is_none())
    }
    async fn assert_may_leave(
        &self,
        row: &ModelRow,
        _session_id: Option<&str>,
        _via: &str,
    ) -> Result<(), String> {
        // The stand-in for protection routing: Ollama is local, the rest is not.
        match self.c["level"].as_u64() {
            Some(3) if row.provider != "ollama" => Err(format!(
                "This conversation holds confidential content (protection level 3), which stays on local models, \
                 and {} is not a local model. Bind a local model (Models page) or start a new conversation for other work.",
                row.model_id
            )),
            _ => Ok(()),
        }
    }
    async fn secret(&self, name: &str) -> Option<String> {
        self.c["secrets"][name].as_str().map(str::to_owned)
    }
    fn env(&self, name: &str) -> Option<String> {
        self.c["envs"][name].as_str().map(str::to_owned)
    }
    fn ollama_url(&self) -> Option<String> {
        None
    }
    fn base_url(&self, provider: &str) -> Option<String> {
        // The fixed host rewritten to the fake, as the Node peer's fetch wrapper does.
        let url = default_base_url(provider, |n| self.env(n))?;
        let path = url.splitn(4, '/').nth(3).unwrap_or_default();
        Some(format!("{}/{path}", self.fake))
    }
    fn litellm(&self) -> Option<LiteLlmProxy> {
        Some(LiteLlmProxy {
            url: format!("{}/litellm", self.fake),
            api_key: None,
            timeout: Duration::from_mins(2),
            max_retries: 3,
        })
    }
    async fn record_usage(&self, u: EmbedUsage) {
        let rows = self.c["pricing"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| PricingModel {
                name: r["name"].as_str().unwrap().into(),
                provider: r["provider"].as_str().unwrap().into(),
                cost_per_input_token: r["costPerInputToken"].as_f64().unwrap(),
                cost_per_output_token: r["costPerOutputToken"].as_f64().unwrap(),
                metadata: r["metadata"].clone(),
            })
            .collect();
        let pick = pick_pricing_model(rows, &u.model_name, u.lookup_by_model_id);
        let entry = cost_entry(
            &u.user_id,
            &u.model_name,
            u.input_tokens,
            u.output_tokens,
            pick.as_ref(),
            u.options,
        );
        self.usage
            .lock()
            .unwrap()
            .push(serde_json::to_value(entry).unwrap());
    }
}

fn context(v: &Value) -> EmbedContext {
    let s = |k: &str| v[k].as_str().map(str::to_owned);
    EmbedContext {
        user_id: s("userId"),
        session_id: s("sessionId"),
        agent_id: s("agentId"),
        workspace_id: s("workspaceId"),
        model_config_name: s("modelConfigName"),
        accounting_metadata: v["accountingMetadata"].as_object().cloned(),
        ..EmbedContext::default()
    }
}

async fn rust(cases: &Value) -> (Value, Value) {
    let fake = Fake::start().await;
    let mut answers = Vec::new();
    for c in bind(cases, &fake.url).as_array().unwrap() {
        let host = Host {
            c: c.clone(),
            fake: fake.url.clone(),
            usage: Mutex::new(Vec::new()),
        };
        let texts: Vec<String> = serde_json::from_value(c["texts"].clone()).unwrap();
        let answer = match embed(&host, &texts, c["model"].as_str(), &context(&c["context"])).await
        {
            Ok(vectors) => json!({ "vectors": vectors }),
            Err(error) => json!({ "error": error }),
        };
        let mut answer = answer.as_object().unwrap().clone();
        answer.insert(
            "costRows".into(),
            Value::Array(host.usage.into_inner().unwrap()),
        );
        answers.push(Value::Object(answer));
    }
    (Value::Array(answers), fake.finish().await)
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_matches_node() {
    let cases = cases();
    let (node_answers, node_log) = node(&cases).await;
    let (rust_answers, rust_log) = rust(&cases).await;
    let names: Vec<&str> = cases
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(node_answers.as_array().unwrap().len(), names.len());
    let mut diffs = Vec::new();
    for ((name, n), r) in names
        .iter()
        .zip(node_answers.as_array().unwrap())
        .zip(rust_answers.as_array().unwrap())
    {
        if f64s(n.clone()) != f64s(r.clone()) {
            diffs.push(format!("{name}:\n  node {n}\n  rust {r}"));
        }
    }
    assert!(
        diffs.is_empty(),
        "{} diffs:\n{}",
        diffs.len(),
        diffs.join("\n")
    );
    assert_eq!(node_log, rust_log, "requests the fake provider received");

    // The cases do what their names say, on Node's side.
    let errors: Vec<&str> = node_answers
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["error"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        &errors[5..],
        &[
            "Provider 'custom-openai' bound to model 'my-embed' does not implement embeddings. \
             Re-register the model under a provider with embed support (ollama, openai, voyage) or change the model.",
            NO_EMBEDDING_MODEL,
            "OpenAI API key not available. Set OPENAI_API_KEY or store it in the vault.",
            "This conversation holds confidential content (protection level 3), which stays on local models, \
             and text-embedding-3-small is not a local model. Bind a local model (Models page) or start a new conversation for other work.",
        ]
    );
    assert!(errors[..5].iter().all(|e| e.is_empty()), "{errors:?}");
    // Every success logged one row; refusals reached no provider.
    assert_eq!(node_log.as_array().unwrap().len(), 5, "{node_log}");
}

/// Each call has fresh billing state; both sides use private fake servers and
/// ephemeral ports. Timings are informational, never pass/fail thresholds.
#[tokio::test(flavor = "multi_thread")]
async fn boundary_inputs_selection_and_billing_match_node() {
    let openai =
        json!({ "name": "oai", "provider": "openai", "modelId": "text-embedding-3-small" });
    let ollama = json!({ "name": "local", "provider": "ollama", "modelId": "nomic-embed-text", "endpoint": "FAKE/local" });
    let personal = json!({ "name": "personal", "provider": "ollama", "modelId": "nomic-embed-text", "endpoint": "FAKE/personal", "ownerUserId": USER });
    let cases = json!([
        { "name": "empty batch", "texts": [], "topic": "oai", "rows": [openai], "envs": { "OPENAI_API_KEY": "test-fixture" } },
        { "name": "empty string unicode and duplicates", "texts": ["", "Grüße 世界 🦑", "same", "same"], "topic": "oai", "rows": [openai], "envs": { "OPENAI_API_KEY": "test-fixture" } },
        { "name": "explicit model beats topic", "texts": ["local"], "model": "nomic-embed-text", "topic": "oai", "rows": [openai, ollama] },
        { "name": "empty explicit model falls back", "texts": ["local"], "model": "", "topic": "local", "rows": [ollama] },
        { "name": "missing named row falls back", "texts": ["local"], "model": "nomic-embed-text", "rows": [ollama], "context": { "modelConfigName": "missing" } },
        { "name": "named provider unavailable", "texts": ["a"], "model": "nomic-embed-text", "rows": [ollama, { "name": "unknown", "provider": "not-registered", "modelId": "nomic-embed-text" }], "context": { "modelConfigName": "unknown" } },
        { "name": "another unsupported provider", "texts": ["a"], "topic": "a", "rows": [{ "name": "a", "provider": "anthropic", "modelId": "test-model" }] },
        { "name": "empty topic model", "texts": ["a"], "topic": "empty", "rows": [{ "name": "empty", "provider": "openai", "modelId": "" }] },
        { "name": "personal row billed to owner", "texts": ["mine"], "model": "nomic-embed-text", "rows": [ollama, personal], "context": { "userId": USER, "modelConfigName": "personal" } },
        { "name": "personal row billed to sponsor", "texts": ["theirs"], "model": "nomic-embed-text", "rows": [ollama, personal], "context": { "userId": SESSION, "modelConfigName": "personal" } },
        { "name": "invalid user billed unattributed", "texts": ["a"], "topic": "local", "rows": [ollama], "context": { "userId": "not-a-uuid", "accountingMetadata": { "purpose": "qa", "provider": "wrong", "actualModel": "wrong", "requestId": "drop" } } },
        { "name": "gemini missing key", "texts": ["a"], "topic": "g", "rows": [{ "name": "g", "provider": "gemini", "modelId": "test-gemini" }] },
        { "name": "mistral missing key", "texts": ["a"], "topic": "m", "rows": [{ "name": "m", "provider": "mistral", "modelId": "test-mistral" }] },
        { "name": "zai missing key", "texts": ["a"], "topic": "z", "rows": [{ "name": "z", "provider": "zai", "modelId": "test-zai" }] },
        { "name": "batch benchmark", "texts": (0..64).map(|i| format!("text {i}")).collect::<Vec<_>>(), "topic": "local", "rows": [ollama] },
    ]);
    let started = std::time::Instant::now();
    let (node_answers, node_log) = node(&cases).await;
    let node_time = started.elapsed();
    let started = std::time::Instant::now();
    let (rust_answers, rust_log) = rust(&cases).await;
    eprintln!(
        "embedding boundary/64-text batch benchmark: Node {node_time:?}, Rust {:?} (includes fixture startup)",
        started.elapsed()
    );
    assert_eq!(node_answers.as_array().unwrap().len(), 15);
    assert_eq!(f64s(node_answers.clone()), f64s(rust_answers));
    assert_eq!(node_log, rust_log);
    for (i, c) in cases.as_array().unwrap().iter().enumerate() {
        let answer = &node_answers[i];
        if let Some(vectors) = answer["vectors"].as_array() {
            assert_eq!(vectors.len(), c["texts"].as_array().unwrap().len());
            assert_eq!(answer["costRows"].as_array().unwrap().len(), 1);
        } else {
            assert!(answer["error"].is_string(), "{answer}");
            assert_eq!(answer["costRows"], json!([]));
        }
    }
    assert_eq!(
        node_answers[5]["error"],
        "Configured embedding provider is unavailable"
    );
    assert_eq!(node_answers[7]["error"], NO_EMBEDDING_MODEL);
    assert_eq!(node_answers[8]["costRows"][0]["funding"], "own");
    assert_eq!(node_answers[9]["costRows"][0]["funding"], "sponsor");
    assert_eq!(
        node_answers[10]["costRows"][0]["metadata"]["unattributed"],
        true
    );
}
