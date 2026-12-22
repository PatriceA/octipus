//! Image generation parity: the same calls run through Node's `ImageGenTool`,
//! image lane and providers (tests/imagegen-peer.test.ts, under vitest) and
//! through `octipus_tools::ImageGen` + `octipus_models::image_lane`, each
//! against a fresh fake provider (tests/fake-image-provider.py) and the same
//! initial workspace. Answers (results, refusals, errors, usage records,
//! turn media), the requests the provider saw and the files left in the
//! workspace must be equal. `fixtures/imagegen.json` is Node's side,
//! recorded with `RECORD_IMAGEGEN_FIXTURE=1`; it keeps the check alive once
//! src/ is gone. The live comparison needs the repository's `node_modules`
//! and `python3`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::zombie_processes,
    clippy::format_collect
)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};

use octipus_models::image_lane::{LaneContext, LaneError, LaneHost, ModelRow, UsageRecord};
use octipus_models::images::ImageBackend;
use octipus_models::js;
use octipus_tools::{ImageGen, ToolContext, ToolError, ToolGroup, WorkspaceConfig, call};
use serde_json::{Map, Value, json};

static SERIAL: Mutex<()> = Mutex::new(());
const USER: &str = "11111111-2222-3333-4444-555555555555";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAB4AAAAUCAIAAAAVyRqTAAAACXBIWXMAAAPoAAAD6AG1e1JrAAAAKElEQVQ4jWNgWMVAK8QwajTDaIAwjKaQVaNZhmG0DGEYLVRXDalaBgCsNI6A9GegowAAAABJRU5ErkJggg==";
const JPEG: &str = "/9j/2wBDAAYEBQYFBAYGBQYHBwYIChAKCgkJChQODwwQFxQYGBcUFhYaHSUfGhsjHBYWICwgIyYnKSopGR8tMC0oMCUoKSj/2wBDAQcHBwoIChMKChMoGhYaKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCj/wAARCAAFAAcDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAb/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFQEBAQAAAAAAAAAAAAAAAAAABQf/xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oADAMBAAIRAxEAPwCWAAqu/9k=";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/imagegen.json")
}

fn row(name: &str, provider: &str, model_id: &str) -> Value {
    json!({ "name": name, "provider": provider, "modelId": model_id, "topicRoles": { "image_generation": "primary" }, "metadata": {} })
}

fn with(mut v: Value, key: &str, value: Value) -> Value {
    v[key] = value;
    v
}

fn op(args: Value, env: Value) -> Value {
    json!({ "tool": "generate_image", "args": args, "env": env })
}

fn ops() -> Vec<Value> {
    let gpt = row("gpt", "openai", "gpt-image-1");
    let keyed = |primary: &Value| json!({ "primary": primary, "keys": { "gpt": "sk-row", "dalle": "sk-dalle", "router": "sk-or", "gem": "g-key", "imagen": "g-key", "proxy": "sk-proxy-row" } });
    let env = keyed(&gpt);
    let dalle = row("dalle", "openai", "dall-e-3");
    let router = row("router", "openrouter", "google/gemini-2.5-flash-image");
    let gem = row("gem", "gemini", "models/gemini-2.5-flash-image");
    let imagen = row("imagen", "gemini", "imagen-4.0-fast-generate-001");
    let proxy = row("proxy", "litellm", "flux-dev");
    let mut env_backup = keyed(&gpt);
    env_backup["backup"] = with(
        router.clone(),
        "topicRoles",
        json!({ "image_generation": "backup" }),
    );
    vec![
        json!({ "tool": "#manifest" }),
        op(json!({}), env.clone()),
        op(json!({ "prompt": "   " }), env.clone()),
        op(json!({ "prompt": "x".repeat(4001) }), env.clone()),
        op(json!({ "prompt": "😀".repeat(2001) }), env.clone()),
        op(json!({ "prompt": 42 }), json!({})),
        op(
            json!({ "prompt": "a cat" }),
            json!({ "primary": with(gpt.clone(), "topicRoles", json!({})) }),
        ),
        // The primary draws: two images, landscape, a revised prompt, turn media.
        with(
            op(
                json!({ "prompt": "  revise a sign that says \"OPEN\" ", "aspect_ratio": "landscape", "n": 2 }),
                env.clone(),
            ),
            "runId",
            json!("run_one"),
        ),
        op(
            json!({ "prompt": "cat", "output_path": "art/cat.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "output_path": "art/cat.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "output_path": "../x.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "output_path": "/etc/x.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "dog", "n": 2, "output_path": "dog.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "n": 2, "output_path": " pics/./cat.png " }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "n": 3, "output_path": "pics/noext" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "n": 2, "output_path": ".hidden" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "output_path": "adir" }),
            env.clone(),
        ),
        op(json!({ "prompt": "cat", "output_path": "" }), env.clone()),
        // References: refused before paying.
        op(
            json!({ "prompt": "cat", "reference_images": ["a", "b", "c", "d", "e"] }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["ref.png"] }),
            keyed(&dalle),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["ref.png"] }),
            keyed(&with(
                gpt.clone(),
                "metadata",
                json!({ "imageGeneration": { "references": false } }),
            )),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["missing.png"] }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["big.png"] }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["notimage.txt"] }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["../outside.png"] }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["adir"] }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": "ref.png" }),
            keyed(&dalle),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["", null, "ref.png"] }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "output_path": "dog-2.png", "reference_images": ["missing.png"] }),
            env.clone(),
        ),
        // Edits over multipart.
        op(
            json!({ "prompt": "edit it", "n": 2, "reference_images": ["ref.png", "ref.jpg"] }),
            env.clone(),
        ),
        // DALL·E 3: one per call, base64 asked for.
        op(
            json!({ "prompt": "jpeg sunset", "n": 3, "aspect_ratio": "portrait" }),
            keyed(&dalle),
        ),
        op(
            json!({ "prompt": "webp cat", "aspect_ratio": "wide", "n": "abc" }),
            keyed(&row("dalle", "openai", "dall-e-2")),
        ),
        op(json!({ "prompt": "gif cat", "n": 99 }), env.clone()),
        // Failures, retries and the backup.
        op(json!({ "prompt": "fail400 cat" }), env_backup.clone()),
        op(json!({ "prompt": "failtext cat" }), env.clone()),
        op(json!({ "prompt": "retry cat" }), env.clone()),
        op(json!({ "prompt": "empty cat" }), env.clone()),
        op(
            json!({ "prompt": "cat" }),
            with(
                env_backup.clone(),
                "keys",
                json!({ "gpt": { "error": "vault locked" }, "router": "sk-or" }),
            ),
        ),
        op(
            json!({ "prompt": "cat" }),
            keyed(&row("claude", "anthropic", "claude-image")),
        ),
        op(
            json!({ "prompt": "cat" }),
            json!({ "primary": gpt, "backup": gpt, "keys": { "gpt": "sk-row" } }),
        ),
        // LiteLLM answers by URL (same server only; the proxy's own key).
        op(json!({ "prompt": "url cat", "n": 4 }), keyed(&proxy)),
        // OpenRouter chat modality: one call per image, provider cost.
        op(
            json!({ "prompt": "talk cat", "n": 2, "aspect_ratio": "portrait", "reference_images": ["ref.png"] }),
            keyed(&router),
        ),
        op(json!({ "prompt": "nocost cat" }), keyed(&router)),
        op(json!({ "prompt": "empty cat" }), keyed(&router)),
        op(json!({ "prompt": "fail400 cat" }), keyed(&router)),
        // Gemini: Imagen and image models.
        op(
            json!({ "prompt": "lake", "n": 3, "aspect_ratio": "landscape" }),
            keyed(&imagen),
        ),
        op(
            json!({ "prompt": "lake", "reference_images": ["ref.png"] }),
            keyed(&imagen),
        ),
        op(
            json!({ "prompt": "lake", "reference_images": ["ref.png"] }),
            keyed(&with(
                imagen.clone(),
                "metadata",
                json!({ "imageGeneration": { "references": true } }),
            )),
        ),
        op(json!({ "prompt": "filtered lake" }), keyed(&imagen)),
        op(json!({ "prompt": "fail400 lake" }), keyed(&imagen)),
        op(json!({ "prompt": "failcode lake" }), keyed(&imagen)),
        op(
            json!({ "prompt": "noshape lake", "n": 2, "aspect_ratio": "landscape", "reference_images": ["ref.png"] }),
            keyed(&gem),
        ),
        op(json!({ "prompt": "snake lake" }), keyed(&gem)),
        op(json!({ "prompt": "filtered lake" }), keyed(&gem)),
        op(
            json!({ "prompt": "fail400 lake", "aspect_ratio": "portrait" }),
            keyed(&gem),
        ),
        // Protection levels: a local-only conversation reaches only a local row.
        op(
            json!({ "prompt": "cat" }),
            with(
                with(
                    with(env_backup.clone(), "localOnly", json!(3)),
                    "local",
                    json!(["router"]),
                ),
                "keys",
                json!({ "gpt": "sk-row", "router": "sk-or" }),
            ),
        ),
        op(
            json!({ "prompt": "cat" }),
            with(env_backup.clone(), "localOnly", json!(4)),
        ),
        // Spend budgets: checked with a funding, before paying.
        with(
            op(
                json!({ "prompt": "cat" }),
                with(env.clone(), "spend", json!("over")),
            ),
            "funding",
            json!("install"),
        ),
        op(
            json!({ "prompt": "cat" }),
            with(env.clone(), "spend", json!("over")),
        ),
        with(
            op(json!({ "prompt": "cat" }), env.clone()),
            "funding",
            json!("install"),
        ),
        // Prices: the row's own, and a local row's (free).
        op(
            json!({ "prompt": "cat" }),
            keyed(&with(
                gpt.clone(),
                "metadata",
                json!({ "pricing": { "perImage": 0.5 } }),
            )),
        ),
        op(
            json!({ "prompt": "cat" }),
            with(keyed(&gpt), "local", json!(["gpt"])),
        ),
        op(json!({ "prompt": "y".repeat(4000) }), env.clone()),
    ]
}

/// The lane services of an op's `env` (see the peer).
struct Host {
    env: Value,
    fake: String,
    usage: Arc<Mutex<Vec<Value>>>,
}

fn model_row(v: &Value) -> Option<ModelRow> {
    v.is_object().then(|| ModelRow {
        name: v["name"].as_str().unwrap_or_default().into(),
        provider: v["provider"].as_str().unwrap_or_default().into(),
        model_id: v["modelId"].as_str().unwrap_or_default().into(),
        owner_user_id: v["ownerUserId"].as_str().map(Into::into),
        topics: v["topics"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(Into::into))
                    .collect()
            })
            .unwrap_or_default(),
        topic_roles: v["topicRoles"].as_object().cloned(),
        metadata: v["metadata"].clone(),
        ..ModelRow::default()
    })
}

impl LaneHost for Host {
    async fn topic_rows(&self) -> (Option<ModelRow>, Option<ModelRow>) {
        (
            model_row(&self.env["primary"]),
            model_row(&self.env["backup"]),
        )
    }
    async fn local_only_level(&self, _session_id: Option<&str>) -> Option<u8> {
        self.env["localOnly"]
            .as_u64()
            .map(|l| u8::try_from(l).unwrap())
    }
    async fn runs_locally(&self, row: &ModelRow) -> bool {
        self.env["local"]
            .as_array()
            .is_some_and(|a| a.iter().any(|n| n == row.name.as_str()))
    }
    async fn check_spend(&self, _ctx: &LaneContext) -> Result<(), LaneError> {
        if self.env["spend"].is_string() {
            return Err(LaneError::SpendExceeded("Spend budget exceeded for user (per day): $5.00/$5.00. Agents are paused until the period rolls over. Ask an admin to raise the limit or clear the pause in Settings → System → Administration → Quotas & budgets (/admin/quotas; API: /api/admin/spend-budgets).".into()));
        }
        Ok(())
    }
    async fn resolve_key(
        &self,
        row: &ModelRow,
        _user_id: Option<&str>,
    ) -> Result<Option<String>, String> {
        match &self.env["keys"][&row.name] {
            Value::String(k) => Ok(Some(k.clone())),
            Value::Object(e) => Err(e["error"].as_str().unwrap_or_default().into()),
            _ => Ok(None),
        }
    }
    fn backend(&self, provider: &str) -> Option<ImageBackend> {
        let f = &self.fake;
        match provider {
            "openai" => Some(ImageBackend::openai(&format!("{f}/v1"), None)),
            "openrouter" => Some(ImageBackend::openrouter(&format!("{f}/api/v1"), None)),
            "gemini" => Some(ImageBackend::gemini(&format!("{f}/v1beta/models"), None)),
            "litellm" => Some(ImageBackend::litellm(&format!("{f}/litellm"), None)),
            _ => None,
        }
    }
    async fn record_usage(&self, r: UsageRecord) {
        let mut meta = Map::new();
        meta.insert("images".into(), r.images.into());
        if let Some(s) = r.cost_source {
            meta.insert("imageCostSource".into(), s.into());
        }
        let mut entry = json!({
            "model": r.model, "modelConfigName": r.model_config_name, "requestType": "image_generation", "provider": r.provider,
            "userId": r.user_id, "sessionId": r.session_id, "agentId": r.agent_id, "workspaceId": r.workspace_id, "funding": r.funding,
            "accountingMetadata": meta, "reportedCost": r.reported_cost, "failed": r.failed,
        });
        // JSON.stringify drops undefined fields.
        entry.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        self.usage.lock().unwrap().push(entry);
    }
}

struct Fake {
    child: Child,
    url: String,
    log: PathBuf,
}

impl Fake {
    fn start(d: &Path, side: &str) -> Self {
        let port_file = d.join(format!("{side}-port"));
        let log = d.join(format!("{side}-requests.jsonl"));
        let child = Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-image-provider.py"))
            .arg(&port_file)
            .arg(&log)
            .spawn()
            .expect("python3 is required for the fake provider");
        for _ in 0..200 {
            if let Ok(port) = std::fs::read_to_string(&port_file)
                && !port.is_empty()
            {
                return Self {
                    child,
                    url: format!("http://127.0.0.1:{port}"),
                    log,
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("fake provider did not start");
    }

    fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct World {
    _dir: tempfile::TempDir,
    d: PathBuf,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("octipus-img-")
            .tempdir()
            .unwrap();
        let d = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(d.join("home")).unwrap();
        Self { _dir: dir, d }
    }

    fn files(&self) -> PathBuf {
        self.d
            .join(format!("ws/users/{USER}/workspaces/default/files"))
    }

    /// The same starting workspace for each side.
    fn reset(&self) {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD;
        let _ = std::fs::remove_dir_all(self.d.join("ws"));
        let f = self.files();
        std::fs::create_dir_all(f.join("adir")).unwrap();
        std::fs::write(f.join("ref.png"), b64.decode(PNG).unwrap()).unwrap();
        std::fs::write(f.join("ref.jpg"), b64.decode(JPEG).unwrap()).unwrap();
        std::fs::write(f.join("notimage.txt"), "plain text").unwrap();
        std::fs::write(f.join("dog-2.png"), "taken").unwrap();
        let big = std::fs::File::create(f.join("big.png")).unwrap();
        big.set_len(25 * 1024 * 1024 + 1).unwrap();
    }

    /// Every file left in the workspace: path, mode and SHA-256.
    fn snapshot(&self) -> Value {
        use sha2::Digest as _;
        use std::os::unix::fs::PermissionsExt as _;
        fn walk(root: &Path, dir: &Path, out: &mut Vec<Value>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            entries.sort();
            for p in entries {
                if p.is_dir() {
                    walk(root, &p, out);
                } else if p.file_name().is_some_and(|n| n != "big.png") {
                    let digest = sha2::Sha256::digest(std::fs::read(&p).unwrap());
                    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                    let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                    out.push(json!({ "path": p.strip_prefix(root).unwrap().to_string_lossy(), "mode": format!("{mode:o}"), "sha256": hex }));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.files(), &self.files(), &mut out);
        // Generated names are random: compare them by count and content.
        Value::Array(out)
    }
}

/// UUIDs, the workspace root and the fake's port as placeholders.
fn normalize(v: Value, world: &World, fake: &str) -> Value {
    match v {
        Value::String(s) => {
            let s = s
                .replace(&world.d.to_string_lossy().into_owned(), "<root>")
                .replace(fake, "<fake>");
            let port = fake.rsplit(':').next().unwrap_or_default();
            Value::String(replace_uuids(
                &s.replace(&format!("127.0.0.2:{port}"), "127.0.0.2:<port>"),
            ))
        }
        Value::Array(a) => Value::Array(a.into_iter().map(|x| normalize(x, world, fake)).collect()),
        Value::Object(o) => Value::Object(
            o.into_iter()
                .map(|(k, x)| (k, normalize(x, world, fake)))
                .collect(),
        ),
        other => js::normalize(other),
    }
}

/// Every `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` (lowercase hex) as `<uuid>`.
fn replace_uuids(s: &str) -> String {
    let b = s.as_bytes();
    let is_uuid = |i: usize| {
        b.len() >= i + 36
            && b[i..i + 36].iter().enumerate().all(|(j, c)| match j {
                8 | 13 | 18 | 23 => *c == b'-',
                _ => c.is_ascii_digit() || (b'a'..=b'f').contains(c),
            })
    };
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        if s.is_char_boundary(i) && is_uuid(i) && &s[i..i + 36] != USER {
            out.push_str("<uuid>");
            i += 36;
        } else {
            let c = s[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

/// Generated file names are random: sort the snapshot by placeholder path then digest.
fn sorted_snapshot(v: Value) -> Value {
    let mut a = v.as_array().cloned().unwrap();
    a.sort_by_key(|e| format!("{}{}", e["path"], e["sha256"]));
    Value::Array(a)
}

fn node(world: &World, ops: &[Value]) -> (Value, Value, Value) {
    world.reset();
    let fake = Fake::start(&world.d, "node");
    let root = node_reference();
    let ops_file = world.d.join("ops.json");
    let out_file = world.d.join("node-answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let out = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/imagegen.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", world.d.join("home"))
        .env("TMPDIR", "/tmp")
        .env("TZ", "UTC")
        .env("WORKSPACE_PATH", world.d.join("ws"))
        .env("LITELLM_URL", format!("{}/litellm", fake.url))
        .env("FAKE_PROVIDER", &fake.url)
        .env("IMAGEGEN_OPS", &ops_file)
        .env("IMAGEGEN_OUT", &out_file)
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
        "imagegen peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    let url = fake.url.clone();
    let requests = Value::Array(fake.requests());
    drop(fake);
    (
        normalize(answers, world, &url),
        normalize(requests, world, &url),
        sorted_snapshot(normalize(world.snapshot(), world, &url)),
    )
}

fn answer(group: &ImageGen<Host>, op: &Value, usage: &Arc<Mutex<Vec<Value>>>) -> Value {
    let tool = op["tool"].as_str().unwrap();
    if tool == "#manifest" {
        return group.handlers().iter().map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action })).collect();
    }
    let args = op["args"].as_object().cloned().unwrap();
    let run_id = op["runId"].as_str().unwrap_or("run_parity").to_owned();
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: USER.into(),
        session_id: "s1".into(),
        role: "general".into(),
        run_id: Some(run_id.clone()),
        funding: op["funding"].as_str().map(Into::into),
        ..ToolContext::default()
    };
    usage.lock().unwrap().clear();
    let mut a = Map::new();
    a.insert("action".into(), "generate".into());
    match call(group, tool, &args, &ctx) {
        Ok(r) => a.insert("result".into(), r),
        Err(ToolError::NotExecuted(m)) => a.insert("notExecuted".into(), m.into()),
        Err(ToolError::Failed(m)) => a.insert("error".into(), m.into()),
    };
    if a.get("result").is_some_and(|r| r.get("error").is_some()) {
        // A required-parameter answer: no lane call, no media (Node's peer answers before running).
        return Value::Object(a);
    }
    a.insert("usage".into(), Value::Array(usage.lock().unwrap().clone()));
    let media: Vec<Value> = octipus_tools::turn_media::take_turn_media(Some(&run_id))
        .into_iter()
        .map(|m| {
            let mut v = json!({ "kind": m.kind, "path": m.path, "mimeType": m.mime_type, "deliver": m.deliver });
            if let Some(f) = m.filename {
                v["filename"] = f.into();
            }
            v
        })
        .collect();
    a.insert("media".into(), Value::Array(media));
    Value::Object(a)
}

fn rust(world: &World, ops: &[Value]) -> (Value, Value, Value) {
    world.reset();
    let fake = Fake::start(&world.d, "rust");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let config = WorkspaceConfig {
        root_path: world.d.join("ws").to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: true,
    };
    let usage = Arc::new(Mutex::new(Vec::new()));
    let answers: Vec<Value> = ops
        .iter()
        .map(|op| {
            let host = Host {
                env: op["env"].clone(),
                fake: fake.url.clone(),
                usage: usage.clone(),
            };
            answer(&ImageGen::new(host, config.clone()), op, &usage)
        })
        .collect();
    let url = fake.url.clone();
    let requests = Value::Array(fake.requests());
    drop(fake);
    (
        normalize(Value::Array(answers), world, &url),
        normalize(requests, world, &url),
        sorted_snapshot(normalize(world.snapshot(), world, &url)),
    )
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/imagegen.json (record with RECORD_IMAGEGEN_FIXTURE=1)"),
    )
    .unwrap()
}

fn assert_side(ops: &[Value], want: &Value, got: (Value, Value, Value), what: &str) {
    let (answers, requests, files) = got;
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            answers[i],
            want["answers"][i],
            "op {i} differs from {what}: {}",
            compact(op)
        );
    }
    let want_requests = want["requests"].as_array().unwrap();
    let got_requests = requests.as_array().unwrap();
    for (i, (g, w)) in got_requests.iter().zip(want_requests).enumerate() {
        assert_eq!(g, w, "provider request {i} differs from {what}");
    }
    assert_eq!(
        got_requests.len(),
        want_requests.len(),
        "provider request counts differ from {what}"
    );
    assert_eq!(files, want["files"], "workspace files differ from {what}");
}

fn compact(op: &Value) -> String {
    let s = op.to_string();
    if s.len() > 300 {
        format!(
            "{}…",
            &s[..s.char_indices().nth(300).map_or(s.len(), |(i, _)| i)]
        )
    } else {
        s
    }
}

/// Node and Rust give equal answers, provider requests and workspace files;
/// Node's side is still the fixture.
#[test]
fn rust_matches_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = ops();
    let world = World::new();
    let (answers, requests, files) = node(&world, &ops);
    let node_side = json!({ "answers": answers, "requests": requests, "files": files });
    assert_side(&ops, &node_side, rust(&world, &ops), "Node");
    if std::env::var_os("RECORD_IMAGEGEN_FIXTURE").is_some() {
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
    let recorded = recorded();
    assert_eq!(
        recorded["answers"].as_array().unwrap().len(),
        ops.len(),
        "fixture and ops out of step"
    );
    let world = World::new();
    assert_side(&ops, &recorded, rust(&world, &ops), "the fixture");
}

/// Everything refused before paying (a `notExecuted` answer) reaches no
/// provider and records no usage.
#[test]
fn refusals_reach_no_provider() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    world.reset();
    let fake = Fake::start(&world.d, "refusals");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let config = WorkspaceConfig {
        root_path: world.d.join("ws").to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: true,
    };
    let usage = Arc::new(Mutex::new(Vec::new()));
    let mut refused = 0;
    for op in ops() {
        let before = fake.requests().len();
        let files_before = world.snapshot();
        let host = Host {
            env: op["env"].clone(),
            fake: fake.url.clone(),
            usage: usage.clone(),
        };
        let a = answer(&ImageGen::new(host, config.clone()), &op, &usage);
        if a.get("notExecuted").is_some() {
            refused += 1;
            assert_eq!(
                fake.requests().len(),
                before,
                "a refusal reached the provider: {}",
                compact(&op)
            );
            assert_eq!(a["usage"], json!([]), "a refusal was recorded as usage");
            assert_eq!(a["media"], json!([]), "a refusal attached turn media");
            assert_eq!(
                world.snapshot(),
                files_before,
                "a refusal changed workspace files: {}",
                compact(&op)
            );
        }
    }
    assert!(refused >= 20, "only {refused} refusals exercised");
}

/// Exercise inclusive boundaries and coercion against the live Node peer,
/// without replacing the independently recorded fixture.
#[test]
fn boundary_cases_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = ops()[1]["env"].clone();
    let cases = vec![
        // A later output collision must reject before creating the first file.
        op(
            json!({ "prompt": "cat", "n": 4, "output_path": "dog.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["ref.png", "ref.jpg", "ref.png", "ref.jpg"], "output_path": "four-refs.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "reference_images": ["ref.png", "ref.png", "ref.png", "ref.png", "ref.png"] }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "😀".repeat(2000), "output_path": "unicode-limit.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": format!("{}x", "😀".repeat(2000)) }),
            env.clone(),
        ),
        op(
            json!({ "prompt": format!("\u{feff}{}\u{feff}", "x".repeat(4000)), "output_path": "trim-limit.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "n": 0, "output_path": "zero.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "n": -2, "output_path": "negative.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "n": 2.9, "output_path": "fraction.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "n": "2.9", "output_path": "string-fraction.png" }),
            env.clone(),
        ),
        op(
            json!({ "prompt": "cat", "n": null, "output_path": "null.png" }),
            env,
        ),
    ];
    let world = World::new();
    let started = std::time::Instant::now();
    let (answers, requests, files) = node(&world, &cases);
    let node_elapsed = started.elapsed();
    assert_eq!(
        answers[0]["notExecuted"],
        "'dog-2.png' already exists; generate_image writes new files only."
    );
    assert_eq!(answers[2]["notExecuted"], "At most 4 reference images.");
    assert_eq!(
        answers[4]["notExecuted"],
        "prompt is 4001 characters; at most 4000."
    );
    for (index, count) in [
        (1, 1),
        (3, 1),
        (5, 1),
        (6, 1),
        (7, 1),
        (8, 2),
        (9, 2),
        (10, 1),
    ] {
        assert_eq!(
            answers[index]["result"]["images"].as_array().unwrap().len(),
            count
        );
    }
    assert!(
        files
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["path"] != "dog.png")
    );
    let want = json!({ "answers": answers, "requests": requests, "files": files });
    let started = std::time::Instant::now();
    let actual = rust(&world, &cases);
    let rust_elapsed = started.elapsed();
    assert_side(&cases, &want, actual, "Node boundary cases");
    eprintln!(
        "11 boundary flows (includes workspace reset and fake-provider startup; Node also starts Vitest): Node {node_elapsed:?}, Rust {rust_elapsed:?}; observational, no timing threshold"
    );
}
