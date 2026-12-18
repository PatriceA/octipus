//! Vision parity: the same calls run through Node's `VisionTool`, media
//! normalizer, `resolveMedia('see')` and `completeVision`
//! (tests/vision-peer.test.ts, under vitest) and through
//! `octipus_tools::Vision` + `octipus_models::{media, vision}`, each against
//! a fresh fake provider and image server (tests/fake-vision-provider.py)
//! and the same initial workspace. Answers (results, refusals, errors, usage
//! records, document-pipeline calls), the requests the fake saw and the
//! files left in the workspace must be equal. `fixtures/vision.json` is
//! Node's side, recorded with `RECORD_VISION_FIXTURE=1`; it keeps the check
//! alive once src/ is gone. The live comparison needs the repository's
//! `node_modules` and `python3`.
//!
//! Recorded deviation: sharp and the `image` crate encode the same picture
//! to different bytes. Model-ready copies are compared by name, mode, type
//! and pixel size; image data URLs by type and pixel size (the fake logs
//! them so); the SHA-256 of a crop (which names its cached copy) is
//! `<crop-sha>`. Every other SHA-256 is the source's and compared as is.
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
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octipus_models::image_lane::ModelRow;
use octipus_models::images::{image_dimensions, sniff_image_type};
use octipus_models::js;
use octipus_models::media::sha256_hex;
use octipus_models::vision::{LiteLlmProxy, VisionHost, VisionUsage, default_base_url, usage_json};
use octipus_tools::vision::{FetchedImage, VisionToolHost, reset_view_counts_for_test};
use octipus_tools::{ToolContext, ToolError, ToolGroup, Vision, WorkspaceConfig, call};
use serde_json::{Map, Value, json};

static SERIAL: Mutex<()> = Mutex::new(());
const USER: &str = "11111111-2222-3333-4444-555555555555";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAB4AAAAUCAIAAAAVyRqTAAAACXBIWXMAAAPoAAAD6AG1e1JrAAAAKElEQVQ4jWNgWMVAK8QwajTDaIAwjKaQVaNZhmG0DGEYLVRXDalaBgCsNI6A9GegowAAAABJRU5ErkJggg==";
const JPEG: &str = "/9j/2wBDAAYEBQYFBAYGBQYHBwYIChAKCgkJChQODwwQFxQYGBcUFhYaHSUfGhsjHBYWICwgIyYnKSopGR8tMC0oMCUoKSj/2wBDAQcHBwoIChMKChMoGhYaKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCgoKCj/wAARCAAFAAcDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAb/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFQEBAQAAAAAAAAAAAAAAAAAABQf/xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oADAMBAAIRAxEAPwCWAAqu/9k=";
const BMP: &str = "Qk1OAAAAAAAAADYAAAAoAAAAAwAAAAIAAAABABgAAAAAABgAAAATCwAAEwsAAAAAAAAAAAAAHsgKHsgKHsgKAAAAHsgKHsgKHsgKAAAA";
const GIF: &str = "R0lGODlhBwAFAIAAAExpccwzMyH5BAUAAAAALAAAAAAHAAUAAAIFjI+puwUAOw==";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/vision.json")
}

fn b64(s: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(s).unwrap()
}

fn row(name: &str, provider: &str, model_id: &str, vision: bool) -> Value {
    json!({ "id": format!("id-{name}"), "name": name, "provider": provider, "modelId": model_id, "supportsVision": vision, "metadata": {} })
}

fn lane(name: &str, provider: &str, model_id: &str) -> Value {
    let mut r = row(name, provider, model_id, true);
    r["topicRoles"] = json!({ "vision": "primary" });
    r
}

fn with(mut v: Value, key: &str, value: Value) -> Value {
    v[key] = value;
    v
}

fn view(args: Value, model: Option<&str>, env: Value) -> Value {
    let mut op = json!({ "tool": "view_image", "args": args, "env": env });
    if let Some(m) = model {
        op["model"] = m.into();
    }
    op
}

fn read(args: Value, env: Value) -> Value {
    json!({ "tool": "read_document_text", "args": args, "env": env })
}

fn ops() -> Vec<Value> {
    let rows = json!({
        "seeing": row("seeing", "anthropic", "claude-x", true),
        "blind": row("blind", "openai", "gpt-text", false),
        "mistral": row("mistral", "mistral", "pixtral", true),
        "cli": row("cli", "cli", "claude-code", true),
    });
    let base = json!({ "rows": rows });
    let topic = |r: Value, extra: Value| {
        let mut env = with(base.clone(), "topics", json!({ "vision": r }));
        for (k, v) in extra.as_object().unwrap() {
            env[k] = v.clone();
        }
        env
    };
    let vopenai = lane("vopenai", "openai", "gpt-4o");
    let keyed = topic(
        vopenai.clone(),
        json!({ "secrets": { "openai_api_key": "sk-vault" } }),
    );
    let red = || json!({ "source": "red.png" });
    let ask = |q: &str| json!({ "source": "red.png", "question": q });
    let region = json!({ "x": 0, "y": 0, "width": 10, "height": 10 });
    let url = |p: &str| json!({ "source": format!("<fake>/img/{p}") });
    let mut ops = vec![
        json!({ "tool": "#manifest" }),
        view(json!({}), None, json!({})),
        view(json!({ "source": "   " }), None, json!({})),
        view(json!({ "source": 42 }), None, json!({})),
        view(
            json!({ "source": "red.png", "region": "x" }),
            None,
            json!({}),
        ),
        view(
            json!({ "source": "red.png", "region": { "x": 0, "y": 0, "width": "2", "height": 3 } }),
            None,
            json!({}),
        ),
        view(
            json!({ "source": "red.png", "region": [1, 2] }),
            None,
            json!({}),
        ),
        view(json!({ "source": "../x.png" }), None, json!({})),
        view(json!({ "source": "/etc/hostname" }), None, json!({})),
        view(json!({ "source": "link.png" }), None, json!({})),
        view(json!({ "source": "nofile.png" }), None, json!({})),
        view(json!({ "source": "adir" }), None, json!({})),
        view(json!({ "source": "big.png" }), None, json!({})),
        view(json!({ "source": "notimage.txt" }), None, json!({})),
        // A model shown images after a tool result gets the pixels.
        view(red(), Some("seeing"), base.clone()),
        view(
            json!({ "source": " red.png ", "region": { "x": 0, "y": 0, "width": 10, "height": 10, "extra": true } }),
            Some("seeing"),
            base.clone(),
        ),
        view(
            json!({ "source": "red.png", "region": { "x": 25, "y": 0, "width": 10, "height": 5 } }),
            Some("seeing"),
            base.clone(),
        ),
        view(
            json!({ "source": "red.png", "region": { "x": -0.4, "y": 0.5, "width": 10.5, "height": 3 } }),
            Some("seeing"),
            base.clone(),
        ),
        view(
            json!({ "source": "noise.png" }),
            Some("seeing"),
            base.clone(),
        ),
        view(
            json!({ "source": "alpha.png" }),
            Some("seeing"),
            base.clone(),
        ),
        view(
            json!({ "source": "anim.gif" }),
            Some("seeing"),
            base.clone(),
        ),
        view(json!({ "source": "pic.bmp" }), Some("seeing"), base.clone()),
        view(
            json!({ "source": "photo.jpg" }),
            Some("seeing"),
            base.clone(),
        ),
        // A CLI agent gets the file (the copy when cropped).
        view(red(), Some("cli"), base.clone()),
        view(
            json!({ "source": "red.png", "region": region }),
            Some("cli"),
            base.clone(),
        ),
        // Nobody can look.
        view(
            red(),
            Some("seeing"),
            with(base.clone(), "imageInput", json!("describe")),
        ),
        view(red(), Some("mistral"), base.clone()),
        view(red(), Some("blind"), base.clone()),
        view(
            red(),
            Some("blind"),
            with(
                base.clone(),
                "default",
                row("dcli", "cli", "claude-code", true),
            ),
        ),
        view(
            red(),
            Some("blind"),
            with(
                base.clone(),
                "topics",
                json!({ "vision": row("unbound", "openai", "gpt-4o", true) }),
            ),
        ),
        // The default model reads images.
        view(
            ask("What colour?"),
            Some("blind"),
            with(
                with(
                    base.clone(),
                    "default",
                    row("dvis", "openai", "gpt-4o-mini", true),
                ),
                "envs",
                json!({ "OPENAI_API_KEY": "sk-env" }),
            ),
        ),
        // The Vision lane answers.
        view(ask("What colour?"), Some("blind"), keyed.clone()),
        view(ask("Any text?"), None, keyed.clone()),
        view(ask("   "), Some("blind"), keyed.clone()),
        view(
            json!({ "source": "red.png", "question": 42 }),
            Some("blind"),
            keyed.clone(),
        ),
        view(ask("think first"), Some("blind"), keyed.clone()),
        view(ask("say empty"), Some("blind"), keyed.clone()),
        view(ask("nochoices"), Some("blind"), keyed.clone()),
        view(ask("fail"), Some("blind"), keyed.clone()),
        view(ask("reasoning"), Some("blind"), keyed.clone()),
        view(
            ask("Which?"),
            Some("seeing"),
            with(keyed.clone(), "imageInput", json!("describe")),
        ),
        view(ask("Which?"), Some("mistral"), keyed.clone()),
        view(
            json!({ "source": "red.png", "region": region }),
            Some("blind"),
            keyed.clone(),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(
                with(
                    lane("vrouter", "openrouter", "qwen/qwen-vl"),
                    "apiKeyRef",
                    json!("router_key"),
                ),
                json!({ "secrets": { "router_key": "sk-or-row" } }),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(
                with(
                    lane("vollama", "ollama", "llava"),
                    "endpoint",
                    json!("<fake>/own"),
                ),
                json!({}),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(lane("vollama2", "ollama", "llava"), json!({})),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(
                with(
                    lane("vollama3", "ollama", "llava"),
                    "apiKeyRef",
                    json!("ollama_key"),
                ),
                json!({ "secrets": { "ollama_key": "ol-secret" } }),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(
                lane("vanthropic", "anthropic", "claude-vision"),
                json!({ "envs": { "ANTHROPIC_API_KEY": "ak-env" } }),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(
                lane("vgem", "gemini", "gemini-2.5-flash"),
                json!({ "secrets": { "gemini_api_key": "g-vault" } }),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(
                with(
                    lane("vdeep", "deepseek", "deepseek-vl"),
                    "apiKeyRef",
                    json!("missing_ref"),
                ),
                json!({ "secrets": { "deepseek_api_key": "ds-vault" } }),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(
                lane("vzai", "zai", "glm-4.5v"),
                json!({ "envs": { "ZAI_API_KEY": "z-env", "ZAI_BASE_URL": "<fake>/zai" } }),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(lane("vmoon", "moonshot", "moonshot-v1-vision"), json!({})),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(
                lane("vmistral", "mistral", "pixtral"),
                json!({ "secrets": { "mistral_api_key": "m-vault" } }),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(lane("vgroq", "groq", "llama-vision"), json!({})),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            topic(lane("vlite", "litellm", "proxy-vision"), json!({})),
        ),
        view(
            ask("nochoices"),
            Some("blind"),
            topic(lane("vlite", "litellm", "proxy-vision"), json!({})),
        ),
        // Protection routing.
        view(
            ask("Which?"),
            Some("blind"),
            with(
                keyed.clone(),
                "localInstead",
                json!({ "vopenai": with(lane("vlocal", "ollama", "llava-local"), "endpoint", json!("<fake>/local")) }),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            with(
                keyed.clone(),
                "localError",
                json!(
                    "This content is at protection level 3: no local model that reads images is bound."
                ),
            ),
        ),
        view(
            ask("Which?"),
            Some("blind"),
            with(
                keyed.clone(),
                "leaveError",
                json!("Level 4 content may not leave this install."),
            ),
        ),
        // http(s) sources.
        view(url("red.png"), Some("seeing"), base.clone()),
        view(
            json!({ "source": "HTTP://<fakehost>/img/red.png" }),
            Some("seeing"),
            base.clone(),
        ),
        view(url("missing"), Some("seeing"), base.clone()),
        view(url("declared-big"), Some("seeing"), base.clone()),
        view(url("chunked-big"), Some("seeing"), base.clone()),
        view(url("text"), Some("seeing"), base.clone()),
        view(url("red.png"), Some("cli"), base.clone()),
        view(
            json!({ "source": "<fake>/img/red.png", "region": region }),
            Some("cli"),
            base.clone(),
        ),
        view(
            json!({ "source": "<fake>/img/red.png", "question": "From the web?" }),
            Some("blind"),
            keyed.clone(),
        ),
        // read_document_text.
        read(json!({}), json!({})),
        read(json!({ "path": "  " }), json!({})),
        read(json!({ "path": 7 }), json!({})),
        read(json!({ "path": "../x.pdf" }), json!({})),
        read(json!({ "path": "nofile.pdf" }), json!({})),
        read(json!({ "path": "adir" }), json!({})),
        read(
            json!({ "path": " doc.pdf " }),
            json!({ "docText": "  # Invoice\nTotal 42 \n" }),
        ),
        read(json!({ "path": "Scan.JPG" }), json!({ "docText": " \n " })),
        read(json!({ "path": "notes" }), json!({ "docText": "plain" })),
        read(
            json!({ "path": "doc.pdf" }),
            json!({ "docError": "OCR lane failed: nothing bound" }),
        ),
    ];
    // One run looks at the same image at most three times.
    let counted = view(json!({ "source": "photo.jpg" }), Some("seeing"), base);
    for agent in ["counter", "counter", "counter", "counter", "other"] {
        ops.push(with(counted.clone(), "agent", json!(agent)));
    }
    // Every other op runs as its own agent, so its views are its own.
    for (i, op) in ops.iter_mut().enumerate() {
        if op.get("agent").is_none() && op["tool"] != "#manifest" {
            op["agent"] = format!("agent-{i}").into();
        }
    }
    ops
}

/// The ops with the fake's address in place of `<fake>` / `<fakehost>`.
fn bind(ops: &[Value], fake: &str) -> Vec<Value> {
    let host = fake.trim_start_matches("http://");
    let text = Value::Array(ops.to_vec())
        .to_string()
        .replace("<fakehost>", host)
        .replace("<fake>", fake);
    serde_json::from_str::<Vec<Value>>(&text).unwrap()
}

/// The services of an op's `env` (see the peer).
struct Host {
    env: Value,
    fake: String,
    usage: Arc<Mutex<Vec<Value>>>,
    extract: Arc<Mutex<Vec<Value>>>,
}

fn model_row(v: &Value) -> Option<ModelRow> {
    let s = |k: &str| v[k].as_str().map(str::to_owned);
    v.is_object().then(|| ModelRow {
        id: s("id").unwrap_or_default(),
        name: s("name").unwrap_or_default(),
        provider: s("provider").unwrap_or_default(),
        model_id: s("modelId").unwrap_or_default(),
        supports_vision: v["supportsVision"].as_bool().unwrap_or(false),
        endpoint: s("endpoint"),
        api_key_ref: s("apiKeyRef"),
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
        owner_user_id: None,
    })
}

impl VisionHost for Host {
    async fn topic_row(&self, lane: &str) -> Option<ModelRow> {
        model_row(&self.env["topics"][lane])
    }
    async fn default_row(&self) -> Option<ModelRow> {
        model_row(&self.env["default"])
    }
    async fn local_row_instead(
        &self,
        row: &ModelRow,
        _session_id: Option<&str>,
        _user_id: Option<&str>,
    ) -> Result<Option<ModelRow>, String> {
        if let Some(e) = self.env["localError"].as_str() {
            return Err(e.into());
        }
        Ok(model_row(&self.env["localInstead"][&row.name]))
    }
    async fn assert_may_leave(&self, _row: &ModelRow, _s: Option<&str>) -> Result<(), String> {
        self.env["leaveError"]
            .as_str()
            .map_or(Ok(()), |e| Err(e.into()))
    }
    async fn secret(&self, name: &str) -> Option<String> {
        self.env["secrets"][name].as_str().map(Into::into)
    }
    fn env(&self, name: &str) -> Option<String> {
        self.env["envs"][name].as_str().map(Into::into)
    }
    fn ollama_url(&self) -> Option<String> {
        Some(format!("{}/ollama", self.fake))
    }
    fn base_url(&self, provider: &str) -> Option<String> {
        // The peer's fetch wrapper sends the providers' fixed hosts to the fake.
        default_base_url(provider, |n| self.env(n)).map(|u| {
            let rest = u
                .strip_prefix("https://")
                .map_or(u.as_str(), |r| r.find('/').map_or("", |i| &r[i..]));
            if u.starts_with("https://") {
                format!("{}{rest}", self.fake)
            } else {
                u.clone()
            }
        })
    }
    fn litellm(&self) -> LiteLlmProxy {
        LiteLlmProxy {
            url: format!("{}/litellm", self.fake),
            api_key: None,
            timeout: Duration::from_mins(2),
            max_retries: 3,
        }
    }
    async fn record_usage(&self, r: VisionUsage) {
        let mut entry = json!({
            "model": r.model, "modelConfigName": r.model_config_name, "requestType": "vision", "provider": r.provider,
            "mimeType": r.mime_type, "responseModel": r.response_model, "requestId": r.request_id, "usage": usage_json(&r.usage),
            "userId": r.user_id, "sessionId": r.session_id, "agentId": r.agent_id, "workspaceId": r.workspace_id, "funding": r.funding,
            "failed": r.failed,
        });
        // JSON.stringify drops undefined fields.
        entry.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        self.usage.lock().unwrap().push(entry);
    }
}

impl VisionToolHost for Host {
    async fn agent_row(&self, model_name: &str) -> Option<ModelRow> {
        model_row(&self.env["rows"][model_name])
    }
    fn image_input(&self) -> Option<String> {
        self.env["imageInput"].as_str().map(Into::into)
    }
    async fn fetch_image(
        &self,
        url: &str,
        max: u64,
        egress: &octipus_models::ssrf::HopCheck<'_>,
    ) -> Result<FetchedImage, String> {
        // The peer resolves nothing: only the name-only precheck applies.
        egress(url, None)?;
        // The peer's fetchGuarded is plain fetch (the fake is on loopback).
        let mut res = reqwest::Client::new()
            .get(url)
            .header("accept", "image/*")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = res.status().as_u16();
        let declared_length = res
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .map_or(0.0, |v| v.trim().parse::<f64>().unwrap_or(f64::NAN));
        #[allow(clippy::cast_precision_loss)]
        if !res.status().is_success() || declared_length > max as f64 {
            return Ok(FetchedImage {
                status,
                declared_length,
                body: None,
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > max {
                return Ok(FetchedImage {
                    status,
                    declared_length,
                    body: None,
                });
            }
        }
        Ok(FetchedImage {
            status,
            declared_length,
            body: Some(body),
        })
    }
    async fn extract_text(
        &self,
        _path: &str,
        mime_type: &str,
        name: &str,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        self.extract.lock().unwrap().push(json!({ "mimeType": mime_type, "name": name, "ctx": { "sessionId": ctx.session_id, "userId": ctx.user_id } }));
        if let Some(e) = self.env["docError"].as_str() {
            return Err(e.into());
        }
        Ok(self.env["docText"].as_str().unwrap_or_default().into())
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
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-vision-provider.py"))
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
            std::thread::sleep(Duration::from_millis(25));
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

/// A 1000×1000 PNG of noise (keeps PNG by size, too heavy: ends as JPEG).
fn noise_png() -> Vec<u8> {
    let mut seed: u32 = 12_345;
    let img = image::RgbImage::from_fn(1000, 1000, |_, _| {
        let mut px = [0u8; 3];
        for c in &mut px {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *c = seed.to_be_bytes()[1];
        }
        image::Rgb(px)
    });
    encode(
        &image::DynamicImage::ImageRgb8(img),
        image::ImageFormat::Png,
    )
}

fn encode(img: &image::DynamicImage, format: image::ImageFormat) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, format).unwrap();
    out.into_inner()
}

impl World {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("octipus-vis-")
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

    fn sources() -> Vec<(&'static str, Vec<u8>)> {
        let alpha = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            50,
            40,
            image::Rgba([0, 90, 200, 120]),
        ));
        vec![
            ("red.png", b64(PNG)),
            ("photo.jpg", b64(JPEG)),
            ("anim.gif", b64(GIF)),
            ("noise.png", noise_png()),
            ("alpha.png", encode(&alpha, image::ImageFormat::Png)),
            // sharp does not read BMP: Node refuses it after sniffing, as Rust does.
            ("pic.bmp", b64(BMP)),
        ]
    }

    /// The same starting workspace for each side.
    fn reset(&self) {
        let _ = std::fs::remove_dir_all(self.d.join("ws"));
        let f = self.files();
        std::fs::create_dir_all(f.join("adir")).unwrap();
        for (name, bytes) in Self::sources() {
            std::fs::write(f.join(name), bytes).unwrap();
        }
        std::fs::write(f.join("notimage.txt"), "plain text").unwrap();
        std::fs::write(f.join("doc.pdf"), "%PDF-1.4 fake").unwrap();
        // Keep in step with `known_shas`.
        std::fs::write(f.join("Scan.JPG"), b64(JPEG)).unwrap();
        std::fs::write(f.join("notes"), "no extension").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", f.join("link.png")).unwrap();
        let big = std::fs::File::create(f.join("big.png")).unwrap();
        big.set_len(25 * 1024 * 1024 + 1).unwrap();
    }

    /// The SHA-256 of every starting file (any other is a crop's).
    fn known_shas() -> HashSet<String> {
        let others: [&[u8]; 3] = [b"plain text", b"%PDF-1.4 fake", b"no extension"];
        Self::sources()
            .iter()
            .map(|(_, b)| sha256_hex(b))
            .chain(others.iter().map(|b| sha256_hex(b)))
            .collect()
    }

    /// Every file left in the workspace: path and mode; sources by SHA-256,
    /// model-ready copies by type and pixel size.
    fn snapshot(&self) -> Value {
        use std::os::unix::fs::PermissionsExt as _;
        fn walk(root: &Path, dir: &Path, out: &mut Vec<Value>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            entries.sort();
            for p in entries {
                let meta = std::fs::symlink_metadata(&p).unwrap();
                if meta.is_dir() {
                    walk(root, &p, out);
                } else if meta.is_file() && p.file_name().is_some_and(|n| n != "big.png") {
                    let bytes = std::fs::read(&p).unwrap();
                    let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                    let mode = format!("{:o}", meta.permissions().mode() & 0o777);
                    out.push(if rel.starts_with(".octipus/media/cache/") {
                        json!({ "path": rel, "mode": mode, "type": sniff_image_type(&bytes), "size": image_dimensions(&bytes) })
                    } else {
                        json!({ "path": rel, "mode": mode, "sha256": sha256_hex(&bytes) })
                    });
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.files(), &self.files(), &mut out);
        Value::Array(out)
    }
}

/// The workspace root and the fake's address as placeholders; a crop's SHA-256 as `<crop-sha>`.
fn normalize(v: Value, world: &World, fake: &str, known: &HashSet<String>) -> Value {
    match v {
        Value::String(s) => {
            let s = s
                .replace(&world.d.to_string_lossy().into_owned(), "<root>")
                .replace(fake, "<fake>")
                .replace(fake.trim_start_matches("http://"), "<fakehost>");
            Value::String(replace_crop_shas(&s, known))
        }
        Value::Array(a) => Value::Array(
            a.into_iter()
                .map(|x| normalize(x, world, fake, known))
                .collect(),
        ),
        Value::Object(o) => Value::Object(
            o.into_iter()
                .map(|(k, x)| (k, normalize(x, world, fake, known)))
                .collect(),
        ),
        other => js::normalize(other),
    }
}

fn replace_crop_shas(s: &str, known: &HashSet<String>) -> String {
    let b = s.as_bytes();
    let hex = |c: &u8| c.is_ascii_digit() || (b'a'..=b'f').contains(c);
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        if s.is_char_boundary(i)
            && b.len() >= i + 64
            && b[i..i + 64].iter().all(hex)
            && !b.get(i + 64).is_some_and(hex)
            && (i == 0 || !hex(&b[i - 1]))
        {
            let sha = &s[i..i + 64];
            out.push_str(if known.contains(sha) {
                sha
            } else {
                "<crop-sha>"
            });
            i += 64;
        } else {
            let c = s[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

fn node(world: &World, ops: &[Value]) -> (Value, Value, Value) {
    world.reset();
    let fake = Fake::start(&world.d, "node");
    let root = node_reference();
    let ops_file = world.d.join("ops.json");
    let out_file = world.d.join("node-answers.json");
    std::fs::write(&ops_file, Value::Array(bind(ops, &fake.url)).to_string()).unwrap();
    let out = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/vision.vitest.config.ts",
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
        .env("VISION_OPS", &ops_file)
        .env("VISION_OUT", &out_file)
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
        "vision peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    let url = fake.url.clone();
    let requests = Value::Array(fake.requests());
    drop(fake);
    let known = World::known_shas();
    (
        normalize(answers, world, &url, &known),
        normalize(requests, world, &url, &known),
        normalize(world.snapshot(), world, &url, &known),
    )
}

type Logs = (Arc<Mutex<Vec<Value>>>, Arc<Mutex<Vec<Value>>>);

fn answer(group: &Vision<Host>, op: &Value, logs: &Logs) -> Value {
    let tool = op["tool"].as_str().unwrap();
    if tool == "#manifest" {
        return group.handlers().iter().map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action })).collect();
    }
    let args = op["args"].as_object().cloned().unwrap();
    let ctx = ToolContext {
        agent_id: op["agent"].as_str().unwrap_or("agent-1").into(),
        user_id: USER.into(),
        session_id: "s1".into(),
        role: "general".into(),
        funding: op["funding"].as_str().map(Into::into),
        model_name: op["model"].as_str().map(Into::into),
        ..ToolContext::default()
    };
    logs.0.lock().unwrap().clear();
    logs.1.lock().unwrap().clear();
    let action = group
        .handlers()
        .iter()
        .find(|h| h.name == tool)
        .map(|h| h.permission_action);
    let mut a = Map::new();
    a.insert("action".into(), action.into());
    match call(group, tool, &args, &ctx) {
        Ok(r) => a.insert("result".into(), r),
        Err(ToolError::NotExecuted(m)) => a.insert("notExecuted".into(), m.into()),
        Err(ToolError::Failed(m)) => a.insert("error".into(), m.into()),
    };
    if a.get("result").is_some_and(|r| r.get("error").is_some()) {
        // A required-parameter answer (Node's peer answers before running).
        return Value::Object(a);
    }
    a.insert("usage".into(), Value::Array(logs.0.lock().unwrap().clone()));
    a.insert(
        "extract".into(),
        Value::Array(logs.1.lock().unwrap().clone()),
    );
    Value::Object(a)
}

fn rust(world: &World, ops: &[Value]) -> (Value, Value, Value) {
    world.reset();
    reset_view_counts_for_test();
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
    let logs: Logs = (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let answers: Vec<Value> = bind(ops, &fake.url)
        .iter()
        .map(|op| {
            let host = Host {
                env: op["env"].clone(),
                fake: fake.url.clone(),
                usage: logs.0.clone(),
                extract: logs.1.clone(),
            };
            answer(&Vision::new(host, config.clone()), op, &logs)
        })
        .collect();
    let url = fake.url.clone();
    let requests = Value::Array(fake.requests());
    drop(fake);
    let known = World::known_shas();
    (
        normalize(Value::Array(answers), world, &url, &known),
        normalize(requests, world, &url, &known),
        normalize(world.snapshot(), world, &url, &known),
    )
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/vision.json (record with RECORD_VISION_FIXTURE=1)"),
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
        assert_eq!(g, w, "fake request {i} differs from {what}");
    }
    assert_eq!(
        got_requests.len(),
        want_requests.len(),
        "fake request counts differ from {what}"
    );
    assert_eq!(files, want["files"], "workspace files differ from {what}");
}

fn compact(op: &Value) -> String {
    let s = op.to_string();
    match s.char_indices().nth(300) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s,
    }
}

/// Node and Rust give equal answers, fake requests and workspace files;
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
    if std::env::var_os("RECORD_VISION_FIXTURE").is_some() {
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

/// Invalid crops do not spend a view or pay a provider. Paths with identical
/// source bytes share the cap; crops and another agent have independent caps.
#[test]
fn crop_boundaries_and_alias_view_caps_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = json!({
        "rows": { "blind": row("blind", "openai", "gpt-text", false) },
        "topics": { "vision": lane("vopenai", "openai", "gpt-4o") },
        "secrets": { "openai_api_key": "sk-vault" },
    });
    let mut ops = Vec::new();
    for (x, y, width, height) in [
        (-0.5001, 0.0, 1.0, 1.0),
        (0.0, -0.5001, 1.0, 1.0),
        (0.0, 0.0, 0.4999, 1.0),
        (0.0, 0.0, 1.0, 0.4999),
        (6.5, 0.0, 1.0, 1.0),
        (0.0, 4.5, 1.0, 1.0),
    ] {
        ops.push(with(
            view(
                json!({ "source": "photo.jpg", "region": {
            "x": x, "y": y, "width": width, "height": height,
        } }),
                Some("blind"),
                env.clone(),
            ),
            "agent",
            json!("boundary"),
        ));
    }
    for source in ["photo.jpg", "Scan.JPG", "./photo.jpg", "Scan.JPG"] {
        ops.push(with(
            view(json!({ "source": source }), Some("blind"), env.clone()),
            "agent",
            json!("boundary"),
        ));
    }
    // A crop at the last pixel fits exactly. Repeating it hits its own cap.
    for _ in 0..4 {
        ops.push(with(
            view(
                json!({ "source": "photo.jpg", "region": {
            "x": 6, "y": 4, "width": 1, "height": 1,
        } }),
                Some("blind"),
                env.clone(),
            ),
            "agent",
            json!("boundary"),
        ));
    }
    ops.push(with(
        view(json!({ "source": "photo.jpg" }), Some("blind"), env),
        "agent",
        json!("other"),
    ));
    let world = World::new();
    let (answers, requests, files) = node(&world, &ops);
    let expected = json!({ "answers": answers, "requests": requests, "files": files });
    assert_side(&ops, &expected, rust(&world, &ops), "Node boundary cases");
    let answers = expected["answers"].as_array().unwrap();
    for (i, answer) in answers.iter().enumerate() {
        let refused = i < 6 || i == 9 || i == 13;
        assert_eq!(
            answer["notExecuted"].is_string(),
            refused,
            "op {i}: {answer}"
        );
        assert_eq!(
            answer["usage"].as_array().unwrap().len(),
            usize::from(!refused),
            "op {i}"
        );
        assert_eq!(answer["extract"], json!([]));
    }
    assert_eq!(expected["requests"].as_array().unwrap().len(), 7);
}

/// Switching delivery paths must not reset an agent's cap. OCR remains usable
/// after that cap, and a failed extraction must not poison the next request.
#[test]
fn mixed_vision_paths_share_the_view_cap_without_blocking_ocr() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = json!({
        "rows": {
            "seeing": row("seeing", "anthropic", "claude-x", true),
            "cli": row("cli", "cli", "claude-code", true),
            "blind": row("blind", "openai", "gpt-text", false),
        },
        "topics": { "vision": lane("vopenai", "openai", "gpt-4o") },
        "secrets": { "openai_api_key": "sk-vault" },
    });
    let mut ops = Vec::new();
    for model in ["seeing", "cli", "blind", "seeing"] {
        ops.push(view(
            json!({ "source": "photo.jpg" }),
            Some(model),
            env.clone(),
        ));
    }
    ops.extend([
        read(
            json!({ "path": "doc.pdf" }),
            json!({ "docError": "OCR lane failed: retryable" }),
        ),
        read(
            json!({ "path": "doc.pdf" }),
            json!({ "docText": "Recovered invoice text" }),
        ),
        read(json!({ "path": "../outside.pdf" }), json!({})),
    ]);
    for op in &mut ops {
        op["agent"] = json!("mixed-paths");
    }
    let world = World::new();
    let (answers, requests, files) = node(&world, &ops);
    let expected = json!({ "answers": answers, "requests": requests, "files": files });
    assert_side(&ops, &expected, rust(&world, &ops), "Node mixed paths");
    let answers = expected["answers"].as_array().unwrap();
    for (i, answer) in answers.iter().enumerate().take(3) {
        assert!(answer.get("result").is_some(), "op {i}: {answer}");
        assert_eq!(
            answer["usage"].as_array().unwrap().len(),
            usize::from(i == 2)
        );
    }
    assert_eq!(
        answers[3]["notExecuted"],
        "You have looked at this image 3 times in this run. Work with what you saw, or ask about a region."
    );
    assert!(
        answers[4]
            .to_string()
            .contains("OCR lane failed: retryable")
    );
    assert!(answers[5].to_string().contains("Recovered invoice text"));
    for answer in &answers[4..6] {
        assert_eq!(answer["extract"].as_array().unwrap().len(), 1);
        assert_eq!(answer["usage"], json!([]));
    }
    assert!(answers[6]["notExecuted"].is_string());
    assert_eq!(answers[6]["extract"], json!([]));
    assert_eq!(expected["requests"].as_array().unwrap().len(), 1);
}

/// Everything refused (a `notExecuted` answer) reached no provider, read no
/// document and recorded no usage; the refusals of the item's acceptance
/// (bad region, path outside, missing, too large, not an image, the per-run
/// cap, an unreachable or oversized download) are all among them.
#[test]
fn refusals_reach_no_provider() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let recorded = recorded();
    let answers = recorded["answers"].as_array().unwrap();
    let mut refused = Vec::new();
    for (i, a) in answers.iter().enumerate() {
        if let Some(m) = a["notExecuted"].as_str() {
            assert_eq!(a["usage"], json!([]), "op {i} refused but recorded usage");
            assert_eq!(
                a["extract"],
                json!([]),
                "op {i} refused but read a document"
            );
            refused.push(m.to_owned());
        }
    }
    for want in [
        "source is required",
        "region needs numeric x, y, width and height in pixels of the original image.",
        "Path '../x.png' is outside allowed workspace directories",
        "Path 'link.png' is outside allowed workspace directories",
        "No image at 'nofile.png'.",
        "The image is 25 MB; the limit is 25 MB.",
        "'notimage.txt' is not an image this install can read (PNG, JPEG, GIF, WebP, BMP, TIFF, HEIC or AVIF).",
        "The region is outside the image, which is 30×20 pixels.",
        "You have looked at this image 3 times in this run. Work with what you saw, or ask about a region.",
        "Could not fetch the image: HTTP 404",
        "The image is larger than 25 MB.",
        "path is required",
        "No file at 'adir'.",
    ] {
        assert!(refused.iter().any(|m| m == want), "missing refusal: {want}");
    }
    // The fake saw exactly one POST per answer that recorded usage.
    let posts = recorded["requests"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["method"] == "POST")
        .count();
    let usage = answers
        .iter()
        .map(|a| a["usage"].as_array().map_or(0, Vec::len))
        .sum::<usize>();
    let unrecorded_failures = answers
        .iter()
        .filter(|a| a["error"].as_str().is_some_and(|e| e.starts_with("400 ")))
        .count();
    assert_eq!(
        posts,
        usage + unrecorded_failures,
        "a POST without a usage record"
    );
}
