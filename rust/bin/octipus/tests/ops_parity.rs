//! `octipus start|stop|status|recovery|doctor|setup` against the saved
//! answers of what they replace: `bin/octi` (bash) and `scripts/doctor.ts` /
//! `scripts/setup-wizard.ts` (Node), given the same `HOME`, ports and fake
//! backend. Ports, `HOME` and process ids are masked.
//!
//! `pkill`, `lsof`, `ss` and `fuser` are shimmed on `PATH`, so `stop` can
//! only reach the process the test tracks in `backend.pid`.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::type_complexity
)]

use crate::saved;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// A temporary `HOME`, a project folder and a shim directory first on `PATH`.
struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shims = dir.path().join("shims");
        std::fs::create_dir_all(dir.path().join("home/.octipus")).unwrap();
        std::fs::create_dir_all(&shims).unwrap();
        // Its own project folder: a developer's `.env` must not change answers.
        let personas = dir.path().join("project/personas");
        std::fs::create_dir_all(&personas).unwrap();
        std::fs::write(
            personas.join("octipus.yaml"),
            "name: Octipus\nid: octipus\ntone: dry\n",
        )
        .unwrap();
        // `doctor` says whether bwrap is installed: here it always is.
        for (tool, code) in [
            ("pkill", 1),
            ("lsof", 1),
            ("ss", 1),
            ("fuser", 1),
            ("bwrap", 0),
        ] {
            let path = shims.join(tool);
            std::fs::write(&path, format!("#!/bin/sh\nexit {code}\n")).unwrap();
            Command::new("chmod").arg("+x").arg(&path).status().unwrap();
        }
        Self { dir }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn state(&self, f: &str) -> PathBuf {
        self.home().join(".octipus").join(f)
    }

    fn path(&self) -> String {
        format!(
            "{}:{}",
            self.dir.path().join("shims").display(),
            std::env::var("PATH").unwrap()
        )
    }

    fn base(&self, mut cmd: Command, vars: &[(&str, &str)]) -> Command {
        cmd.env_clear()
            .env("PATH", self.path())
            .env("HOME", self.home())
            .current_dir(self.dir.path().join("project"));
        for (k, v) in vars {
            cmd.env(k, v);
        }
        cmd
    }

    fn rust(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_octipus"));
        cmd.args(args);
        self.base(cmd, vars).output().unwrap()
    }

    /// Exit code and output without what differs between two runs.
    fn answer(&self, o: &Output, api: &str, web: &str) -> Value {
        let text = out(o);
        // Process ids first: a port's digits may be part of one.
        let mut parts = text.split("PID ");
        let mut masked = parts.next().unwrap().to_owned();
        for part in parts {
            masked.push_str("PID <pid>");
            masked.push_str(part.trim_start_matches(|c: char| c.is_ascii_digit()));
        }
        let masked = masked
            .replace(self.home().to_str().unwrap(), "<home>")
            .replace(api, "<api>")
            .replace(web, "<web>");
        // `status` looks at the fixed ports of these two, and a developer's
        // computer may run them.
        let masked = [("Ollama: ", "11434"), ("LiteLLM:", "4000")].iter().fold(
            masked,
            |text, (name, port)| {
                text.replace(
                    &format!("\u{1b}[0;32m✓\u{1b}[0m {name}    reachable (port {port})"),
                    &format!("\u{1b}[1;33m!\u{1b}[0m {name}    not reachable (optional)"),
                )
            },
        );
        json!({ "code": o.status.code(), "stdout": masked })
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// A process in its own group, as `start_detached` leaves the backend.
struct Sleeper(Child);

impl Sleeper {
    fn start() -> Self {
        Self(
            Command::new("sleep")
                .arg("300")
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    }
    fn pid(&self) -> String {
        self.0.id().to_string()
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

type Seen = Arc<Mutex<Vec<(String, String, String, Option<String>)>>>;

/// A one-thread HTTP/1.1 server: `answer(method, path, body)` gives
/// `(status, extra headers, body)`; every request is recorded.
fn serve(
    answer: impl Fn(&str, &str, &str) -> (u16, &'static str, String) + Send + Sync + 'static,
) -> (u16, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (answer, record) = (Arc::clone(&answer), Arc::clone(&record));
            std::thread::spawn(move || handle(&stream, &*answer, &record));
        }
    });
    (port, seen)
}

fn handle(
    stream: &std::net::TcpStream,
    answer: &dyn Fn(&str, &str, &str) -> (u16, &'static str, String),
    record: &Seen,
) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or("").to_owned(),
        parts.next().unwrap_or("").to_owned(),
    );
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_owned());
        }
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|l| l.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    let _ = reader.read_exact(&mut body);
    let body = String::from_utf8_lossy(&body).into_owned();
    let (status, extra, reply) = answer(&method, &path, &body);
    record
        .lock()
        .unwrap()
        .push((method, path, body, headers.get("cookie").cloned()));
    let mut s = stream;
    let _ = write!(
        s,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{reply}",
        reply.len()
    );
}

/// A port nothing listens on.
fn closed_port() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port().to_string()
}

#[test]
fn status_and_recovery_match_bin_octi() {
    let sb = Sandbox::new();
    let (api, _) = serve(|_, path, _| {
        if path == "/api/health" {
            (200, "", "{}".into())
        } else {
            (404, "", "{}".into())
        }
    });
    let api = api.to_string();
    let web = closed_port();
    let vars = [("API_PORT", api.as_str()), ("WEB_PORT", web.as_str())];

    // Nothing running.
    let b = sb.rust(&["status"], &vars);
    assert_eq!(b.status.code(), Some(0));
    assert_eq!(
        sb.answer(&b, &api, &web),
        saved::saved("ops", "status, nothing running")
    );

    // A live backend in recovery mode, a stale web UI PID file.
    let backend = Sleeper::start();
    let stale = Sleeper::start();
    let stale_pid = stale.pid();
    drop(stale);
    let setup = || {
        std::fs::write(sb.state("backend.pid"), format!("{}\n", backend.pid())).unwrap();
        std::fs::write(sb.state("web.pid"), format!("{stale_pid}\n")).unwrap();
        std::fs::write(
            sb.state("supervisor.json"),
            r#"{ "mode": "recovery", "since": 1 }"#,
        )
        .unwrap();
    };
    setup();
    let b = sb.rust(&["status"], &vars);
    assert!(!sb.state("web.pid").exists());
    assert_eq!(
        sb.answer(&b, &api, &web),
        saved::saved("ops", "status, recovery mode")
    );
    assert!(out(&b).contains("RECOVERY MODE"));
    assert!(out(&b).contains(&format!("PID {}", backend.pid())));

    // recovery: token file, then the variable.
    std::fs::write(sb.state("recovery-token"), "tok-123\n").unwrap();
    assert_eq!(
        sb.answer(&sb.rust(&["recovery"], &vars), &api, &web),
        saved::saved("ops", "recovery, token file")
    );
    let with = [
        ("API_PORT", api.as_str()),
        ("WEB_PORT", web.as_str()),
        ("OCTIPUS_RECOVERY_TOKEN", "x"),
    ];
    let b = sb.rust(&["recovery"], &with);
    assert_eq!(
        sb.answer(&b, &api, &web),
        saved::saved("ops", "recovery, token variable")
    );
    assert!(out(&b).contains("set by OCTIPUS_RECOVERY_TOKEN"));
}

#[test]
fn stop_matches_bin_octi() {
    let sb = Sandbox::new();
    let (api, web) = (closed_port(), closed_port());
    let vars = [("API_PORT", api.as_str()), ("WEB_PORT", web.as_str())];
    let run = |stop: &dyn Fn() -> Output| {
        let mut backend = Sleeper::start();
        std::fs::write(sb.state("backend.pid"), format!("{}\n", backend.pid())).unwrap();
        std::fs::write(sb.state("supervisor.json"), "{}").unwrap();
        let o = stop();
        // The tracked group is gone and the state files with it.
        let status = backend.0.wait().unwrap();
        assert!(!status.success(), "the backend was not signalled");
        for f in ["backend.pid", "supervisor.json"] {
            assert!(!sb.state(f).exists(), "{f} left behind");
        }
        assert!(out(&o).contains(&format!("Stopping backend (PID {})...", backend.pid())));
        sb.answer(&o, &api, &web)
    };
    assert_eq!(
        run(&|| sb.rust(&["stop"], &vars)),
        saved::saved("ops", "stop")
    );
    assert_eq!(
        sb.answer(&sb.rust(&["stop"], &vars), &api, &web),
        saved::saved("ops", "stop, nothing running")
    );
}

#[test]
fn start_reports_a_backend_that_dies_and_rejects_unknown_targets() {
    let sb = Sandbox::new();
    let (api, web) = (closed_port(), closed_port());
    let vars = [("API_PORT", api.as_str()), ("WEB_PORT", web.as_str())];
    let b = sb.rust(&["start", "bogus"], &vars);
    assert_eq!(
        sb.answer(&b, &api, &web),
        saved::saved("ops", "start bogus")
    );
    // `serve` with an invalid setting exits at once: start says so.
    let b = sb.rust(&["start"], &[vars[0], vars[1], ("DB_POOL_SIZE", "0")]);
    assert_eq!(b.status.code(), Some(1));
    let text = out(&b);
    assert!(
        text.contains("Backend failed to start. Running diagnostics..."),
        "{text}"
    );
    assert!(text.contains("DB_POOL_SIZE"), "{text}");
    assert!(!sb.state("backend.pid").exists());
}

#[test]
fn doctor_json_matches_node() {
    let sb = Sandbox::new();
    let (api, _) = serve(|_, path, _| match path {
        "/api/health" => (200, "", "{}".into()),
        "/api/health/models" => (401, "", "{}".into()),
        "/api/capabilities" => (
            200,
            "",
            r#"[{"toolId":"browser","available":true},{"toolId":"mcp","available":false}]"#.into(),
        ),
        _ => (404, "", "{}".into()),
    });
    let api = api.to_string();
    let closed = closed_port();
    let ollama = format!("http://127.0.0.1:{closed}");
    let db = format!("postgres://u:p@127.0.0.1:{closed}/db");
    let vars = [
        ("API_PORT", api.as_str()),
        ("PORT", api.as_str()),
        ("OLLAMA_URL", ollama.as_str()),
        ("LITELLM_URL", ollama.as_str()),
        ("DATABASE_URL", db.as_str()),
    ];
    // The checks both have, without what differs between two runs.
    let shared = |o: &Output| -> Value {
        // Node-only checks (see doctor.rs); disk space changes between runs.
        let skip = ["Node runtime", "MCP server", "Local embedding engine"];
        let text = sb.answer(o, &api, &closed)["stdout"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut report: Value = serde_json::from_str(&text).unwrap();
        let checks = report["checks"].as_array_mut().unwrap();
        checks.retain(|c| !skip.contains(&c["name"].as_str().unwrap()));
        for c in checks {
            if c["name"] == "Disk space" {
                c["detail"] = Value::Null;
            }
        }
        json!({ "code": o.status.code(), "ok": report["ok"], "checks": report["checks"] })
    };
    let b = sb.rust(&["doctor", "--json"], &vars);
    // Node defaulted to `SHELL_SANDBOX=off`; since 2026-12-29 unset means
    // `auto`, so that one row is checked on its own and left out of the
    // comparison with the saved answer.
    let sandbox_row = |report: &mut Value| -> Value {
        let checks = report["checks"].as_array_mut().unwrap();
        let at = checks
            .iter()
            .position(|c| c["name"] == "Shell sandbox")
            .unwrap();
        checks.remove(at)
    };
    let (mut rust, mut node) = (shared(&b), saved::saved("ops", "doctor"));
    let row = sandbox_row(&mut rust);
    assert_eq!(
        (&row["status"], &row["detail"]),
        (&json!("ok"), &json!("auto, using bwrap")),
        "{row}"
    );
    assert_eq!(
        sandbox_row(&mut node)["detail"],
        "off — but bwrap is installed, so commands could be confined"
    );
    assert_eq!(rust, node);
    // Unknown positional argument.
    assert_eq!(sb.rust(&["doctor", "x"], &vars).status.code(), Some(2));
}

#[test]
fn remote_setup_sends_what_the_node_wizard_sends() {
    let answer = |method: &str, path: &str, _: &str| -> (u16, &'static str, String) {
        match (method, path) {
            ("GET", "/api/settings/setup-status") => (200, "", r#"{"setupComplete":false}"#.into()),
            ("POST", "/api/auth/register") => (200, "Set-Cookie: sid=abc; Path=/; HttpOnly\r\n", r#"{"user":{"isAdmin":true}}"#.into()),
            ("PUT", "/api/settings/batch") => (200, "", r#"{"updated":["openai.apiKey"]}"#.into()),
            ("POST", "/api/models") => (400, "", r#"{"error":"Model already exists"}"#.into()),
            ("POST", "/api/topics/assign-all") => (200, "", r#"{"topics":["chat","coding"]}"#.into()),
            ("GET", "/api/capabilities") => (
                200,
                "",
                r#"[{"toolId":"browser","available":false,"installerKind":"node-exec"},{"toolId":"gmail","available":false}]"#.into(),
            ),
            ("POST", "/api/capabilities/browser/install") => (200, "", r#"{"ok":true,"detail":"installed"}"#.into()),
            ("GET", "/api/local-engine") => (200, "", r#"{"platform":null,"embeddingBound":null,"models":[]}"#.into()),
            ("GET", "/api/topics") => (200, "", r#"{"topics":[{"value":"image_generation","primaryModel":"old img"}]}"#.into()),
            ("GET", "/api/onboarding") | ("PUT", _) => (200, "", "{}".into()),
            ("POST", "/api/settings/setup-complete") => (200, "", r#"{"success":true}"#.into()),
            _ => (404, "", r#"{"error":"nope"}"#.into()),
        }
    };
    let sb = Sandbox::new();
    let run = || {
        let (port, seen) = serve(answer);
        let url = format!("http://127.0.0.1:{port}");
        let vars = [
            ("OCTIPUS_SETUP_ADMIN_USER", "admin"),
            ("OCTIPUS_SETUP_ADMIN_PASS", "Secret123"),
            ("OCTIPUS_SETUP_PROVIDER", "openai"),
            ("OCTIPUS_SETUP_API_KEY", "sk-test"),
            ("OCTIPUS_SETUP_INSTALL_CAPS", "all"),
            ("OCTIPUS_SETUP_EMBEDDING", "openai"),
            ("OCTIPUS_SETUP_IMAGE_MODEL", "gpt-image-1"),
        ];
        let args = ["--remote", url.as_str(), "--non-interactive"];
        let o = sb.rust(&[&["setup"][..], &args].concat(), &vars);
        assert_eq!(
            o.status.code(),
            Some(0),
            "{}{}",
            out(&o),
            String::from_utf8_lossy(&o.stderr)
        );
        let requests: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(m, p, b, c)| {
                let body = if b.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::from_str(b).unwrap()
                };
                (m.clone(), p.clone(), body, c.clone())
            })
            .collect();
        json!({ "stdout": out(&o).replace(&url, "URL"), "requests": requests })
    };
    let got = run();
    let want = saved::saved("ops", "remote setup");
    assert_eq!(got["requests"], want["requests"]);
    assert_eq!(got["stdout"], want["stdout"]);
    // The session cookie from registration goes along afterwards.
    assert_eq!(
        got["requests"].as_array().unwrap().last().unwrap()[3],
        "sid=abc"
    );
}

#[test]
fn env_file_text_matches_build_env() {
    let node: Vec<String> = serde_json::from_value(saved::saved("ops", "env files")).unwrap();
    let secrets = octipus_cli::setup::Secrets {
        master_key: "M".into(),
        jwt_secret: "J".into(),
        session_secret: "S".into(),
    };
    let cfgs = [
        ("external", "postgres://x/y", "/d", "0.0.0.0", "4000"),
        ("embedded", "", "/home/u/.octipus/data", "127.0.0.1", "3005"),
    ];
    assert_eq!(node.len(), 2);
    for (n, (mode, url, dir, host, port)) in node.iter().zip(cfgs) {
        let cfg = octipus_cli::setup::Bootstrap {
            storage_mode: mode.into(),
            database_url: url.into(),
            data_dir: dir.into(),
            api_host: host.into(),
            api_port: port.into(),
        };
        // The third line carries the time it was written, masked here.
        assert_eq!(&octipus_cli::setup::build_env(&cfg, &secrets, "<time>"), n);
    }
}

#[test]
fn remote_setup_refuses_non_admin_before_any_configuration_write() {
    let sb = Sandbox::new();
    let run = || {
        let (port, seen) = serve(|method, path, _| match (method, path) {
            ("GET", "/api/settings/setup-status") => (200, "", r#"{"setupComplete":true}"#.into()),
            ("POST", "/api/auth/login") => (200, "", r#"{"user":{"isAdmin":false}}"#.into()),
            _ => (500, "", r#"{"error":"unexpected request"}"#.into()),
        });
        let url = format!("http://127.0.0.1:{port}");
        let vars = [
            ("OCTIPUS_SETUP_ADMIN_USER", "fixture-user"),
            ("OCTIPUS_SETUP_ADMIN_PASS", "fixture-password"),
        ];
        let args = ["--remote", url.as_str(), "--non-interactive"];
        let o = sb.rust(&[&["setup"][..], &args].concat(), &vars);
        assert_eq!(o.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("Setup requires an administrator account.")
        );
        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, "GET");
        assert_eq!(requests[0].1, "/api/settings/setup-status");
        assert_eq!(requests[1].0, "POST");
        assert_eq!(requests[1].1, "/api/auth/login");
        json!(requests)
    };
    assert_eq!(run(), saved::saved("ops", "remote setup, not an admin"));
}

#[test]
fn rotation_cli_rejects_invalid_batch_boundaries_before_connecting() {
    let sb = Sandbox::new();
    for cmd in ["rotate-master-key", "rotate-vault-keys"] {
        for batch in ["0", "-1", "4294967296", "bad"] {
            let o = sb.rust(&[cmd, &format!("--batch={batch}")], &[]);
            assert_eq!(o.status.code(), Some(2), "{cmd} --batch={batch}");
            assert!(String::from_utf8_lossy(&o.stderr).contains("invalid value"));
        }
    }
}

#[test]
fn restart_rejects_unknown_target_before_stopping_tracked_backend() {
    let sb = Sandbox::new();
    let mut backend = Sleeper::start();
    let pid = backend.pid();
    std::fs::write(sb.state("backend.pid"), &pid).unwrap();
    let b = sb.rust(&["restart", "bogus"], &[]);
    assert_eq!(
        sb.answer(&b, "<api>", "<web>"),
        saved::saved("ops", "restart bogus")
    );
    assert_eq!(b.status.code(), Some(1));
    assert!(backend.0.try_wait().unwrap().is_none());
    assert_eq!(
        std::fs::read_to_string(sb.state("backend.pid")).unwrap(),
        pid
    );
}

#[test]
fn logs_select_backend_or_web_and_match_missing_file_messages() {
    use std::os::unix::fs::PermissionsExt as _;

    let sb = Sandbox::new();
    let vars = [("LOG_FORMAT", "json")];
    for args in [vec!["logs"], vec!["logs", "--web"], vec!["logs", "-w"]] {
        let key = format!("{}, no file", args.join(" "));
        let b = sb.rust(&args, &vars);
        assert_eq!(
            sb.answer(&b, "<api>", "<web>"),
            saved::saved("ops", &key),
            "{key}"
        );
        assert_eq!(b.status.code(), Some(0));
        assert!(out(&b).contains("No log file found"));
    }
    // Emit one finite snapshot instead of leaving a tail follower running.
    // Real log-file selection remains under test.
    let tail = sb.dir.path().join("shims/tail");
    std::fs::write(
        &tail,
        "#!/bin/sh\nfor last in \"$@\"; do :; done\nexec cat \"$last\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&tail, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(sb.state("backend.log"), "backend-fixture\n").unwrap();
    std::fs::write(sb.state("web.log"), "web-fixture\n").unwrap();
    for (args, expected) in [
        (vec!["logs"], "backend-fixture\n"),
        (vec!["logs", "--web"], "web-fixture\n"),
        (vec!["logs", "-w"], "web-fixture\n"),
    ] {
        let b = sb.rust(&args, &vars);
        assert_eq!((b.status.code(), out(&b)), (Some(0), expected.into()));
    }
}

/// `backup restore --files` reads the backup directory only: no
/// `DATABASE_URL`, no connection. `--database` still requires one.
#[test]
fn file_only_restore_needs_no_database() {
    let sb = Sandbox::new();
    let shim = sb.dir.path().join("shims/pg_restore");
    std::fs::write(
        &shim,
        "#!/bin/sh\necho '1; 0 0 TABLE DATA public vault owner'\n",
    )
    .unwrap();
    Command::new("chmod").arg("+x").arg(&shim).status().unwrap();
    let src = sb.dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("note.txt"), "kept").unwrap();
    let bk = sb.dir.path().join("backup");
    std::fs::create_dir_all(&bk).unwrap();
    std::fs::write(bk.join("database.dump"), "dump").unwrap();
    let tar = Command::new("tar")
        .arg("-czf")
        .arg(bk.join("files-1.tar.gz"))
        .arg("-C")
        .arg(&src)
        .arg(".")
        .status()
        .unwrap();
    assert!(tar.success());
    let sha = |f: &str| {
        let o = Command::new("sha256sum").arg(bk.join(f)).output().unwrap();
        String::from_utf8_lossy(&o.stdout)[..64].to_owned()
    };
    let part = |f: &str, root: Option<&Path>| {
        serde_json::json!({
            "file": f, "kind": "pg_dump", "sha256": sha(f),
            "bytes": std::fs::metadata(bk.join(f)).unwrap().len(),
            "root": root.map(|r| r.display().to_string()),
        })
    };
    let manifest = serde_json::json!({
        "format": 1, "id": "2026-01-01T00-00-00Z", "createdAt": "2026-01-01T00:00:00.000Z",
        "reason": "manual", "octipusVersion": "test", "storageMode": "external",
        "database": part("database.dump", None),
        "vault": {"rows": 0, "keyChecked": false},
        "files": [part("files-1.tar.gz", Some(&src))],
    });
    std::fs::write(bk.join("manifest.json"), manifest.to_string()).unwrap();
    let to = sb.dir.path().join("restored");
    let bk_arg = bk.display().to_string();
    let to_arg = format!("--to={}", to.display());
    let vars = [("MASTER_KEY", "fixture-master-key-of-32-characters")];

    let o = sb.rust(&["backup", "restore", &bk_arg, "--files", &to_arg], &vars);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(
        std::fs::read_to_string(to.join("1-src/note.txt")).unwrap(),
        "kept"
    );
    // A second restore into the now non-empty target is refused and leaves
    // the restored file as it is.
    std::fs::write(to.join("1-src/note.txt"), "edited").unwrap();
    let o = sb.rust(&["backup", "restore", &bk_arg, "--files", &to_arg], &vars);
    assert_ne!(o.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("is not empty"),
        "{o:?}"
    );
    assert_eq!(
        std::fs::read_to_string(to.join("1-src/note.txt")).unwrap(),
        "edited"
    );

    // --force authorizes database replacement only; it must not overwrite
    // existing restored files.
    let o = sb.rust(
        &["backup", "restore", &bk_arg, "--files", "--force", &to_arg],
        &vars,
    );
    assert_ne!(o.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&o.stderr).contains("is not empty"));
    assert_eq!(
        std::fs::read_to_string(to.join("1-src/note.txt")).unwrap(),
        "edited"
    );

    // An existing empty destination is valid, including the numbered root
    // directory created by a previous interrupted restore.
    let empty = sb.dir.path().join("empty-target");
    std::fs::create_dir_all(empty.join("1-src")).unwrap();
    let empty_arg = format!("--to={}", empty.display());
    let o = sb.rust(
        &["backup", "restore", &bk_arg, "--files", &empty_arg],
        &vars,
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(
        std::fs::read_to_string(empty.join("1-src/note.txt")).unwrap(),
        "kept"
    );

    let o = sb.rust(&["backup", "restore", &bk_arg, "--database"], &vars);
    assert_ne!(o.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("DATABASE_URL"),
        "{o:?}"
    );
}
