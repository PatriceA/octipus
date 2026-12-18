//! Differential tests of `octipus start|stop|status|recovery|doctor|setup`
//! against what they replace: `bin/octi` (bash) and `scripts/doctor.ts` /
//! `scripts/setup-wizard.ts` (Node), run on the same temporary `HOME`,
//! ports and fake backend, outputs compared.
//!
//! `pkill`, `lsof`, `ss` and `fuser` are shimmed on `PATH` for both sides,
//! so `stop` can only reach the process the test tracks in `backend.pid`
//! (`octi stop` also matches `cc.octipus.desktop` machine-wide).
//!
//! Needs bash and the frozen Node reference (conformance/scripts/node-reference.sh).
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::type_complexity
)]

#[path = "../../../crates/octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::sync::{Arc, Mutex};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap()
}

/// A temporary `HOME` and a shim directory first on `PATH`.
struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shims = dir.path().join("shims");
        std::fs::create_dir_all(dir.path().join("home/.octipus")).unwrap();
        std::fs::create_dir_all(&shims).unwrap();
        for tool in ["pkill", "lsof", "ss", "fuser"] {
            let path = shims.join(tool);
            std::fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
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
            .current_dir(repo());
        for (k, v) in vars {
            cmd.env(k, v);
        }
        cmd
    }

    fn octi(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        // The frozen reference's launcher: this checkout's now hands these
        // commands to `octipus` itself.
        let mut cmd = Command::new("bash");
        cmd.arg(node_reference().join("bin/octi")).args(args);
        self.base(cmd, vars).output().unwrap()
    }

    fn rust(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_octipus"));
        cmd.args(args);
        self.base(cmd, vars).output().unwrap()
    }

    fn node(&self, script: &str, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let root = node_reference();
        let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
        cmd.arg("--import")
            .arg(root.join("scripts/md-loader.mjs"))
            .arg(root.join(script))
            .args(args);
        let mut cmd = self.base(cmd, vars);
        cmd.env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"));
        cmd.output().unwrap()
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
    let (a, b) = (sb.octi(&["status"], &vars), sb.rust(&["status"], &vars));
    assert_eq!(b.status.code(), Some(0));
    assert_eq!(out(&b), out(&a));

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
    let a = sb.octi(&["status"], &vars);
    assert!(!sb.state("web.pid").exists());
    setup();
    let b = sb.rust(&["status"], &vars);
    assert!(!sb.state("web.pid").exists());
    assert_eq!(out(&b), out(&a));
    assert!(out(&b).contains("RECOVERY MODE"));

    // recovery: token file, then the variable.
    std::fs::write(sb.state("recovery-token"), "tok-123\n").unwrap();
    assert_eq!(
        out(&sb.rust(&["recovery"], &vars)),
        out(&sb.octi(&["recovery"], &vars))
    );
    let with = [
        ("API_PORT", api.as_str()),
        ("WEB_PORT", web.as_str()),
        ("OCTIPUS_RECOVERY_TOKEN", "x"),
    ];
    let b = sb.rust(&["recovery"], &with);
    assert_eq!(out(&b), out(&sb.octi(&["recovery"], &with)));
    assert!(out(&b).contains("set by OCTIPUS_RECOVERY_TOKEN"));
}

#[test]
fn stop_matches_bin_octi() {
    let sb = Sandbox::new();
    let (api, web) = (closed_port(), closed_port());
    let vars = [("API_PORT", api.as_str()), ("WEB_PORT", web.as_str())];
    let norm = |s: String| {
        s.split("PID ")
            .enumerate()
            .map(|(i, part)| {
                if i == 0 {
                    part.to_owned()
                } else {
                    part.trim_start_matches(|c: char| c.is_ascii_digit())
                        .to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("PID N")
    };
    let mut outputs = Vec::new();
    for rust in [false, true] {
        let backend = Sleeper::start();
        std::fs::write(sb.state("backend.pid"), format!("{}\n", backend.pid())).unwrap();
        std::fs::write(sb.state("supervisor.json"), "{}").unwrap();
        let o = if rust {
            sb.rust(&["stop"], &vars)
        } else {
            sb.octi(&["stop"], &vars)
        };
        assert_eq!(o.status.code(), Some(0));
        // The tracked group is gone and the state files with it.
        let mut backend = backend;
        let status = backend.0.wait().unwrap();
        assert!(!status.success(), "the backend was not signalled");
        for f in ["backend.pid", "supervisor.json"] {
            assert!(!sb.state(f).exists(), "{f} left behind");
        }
        outputs.push(norm(out(&o)));
    }
    assert_eq!(outputs[1], outputs[0]);
    assert!(outputs[1].contains("Stopping backend (PID N)..."));

    // Nothing to stop.
    assert_eq!(
        out(&sb.rust(&["stop"], &vars)),
        out(&sb.octi(&["stop"], &vars))
    );
}

#[test]
fn start_reports_a_backend_that_dies_and_rejects_unknown_targets() {
    let sb = Sandbox::new();
    let (api, web) = (closed_port(), closed_port());
    let vars = [("API_PORT", api.as_str()), ("WEB_PORT", web.as_str())];
    let a = sb.octi(&["start", "bogus"], &vars);
    let b = sb.rust(&["start", "bogus"], &vars);
    assert_eq!((b.status.code(), out(&b)), (a.status.code(), out(&a)));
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
    let parse = |o: &Output| -> serde_json::Value { serde_json::from_str(&out(o)).unwrap() };
    // Node's fixed fetch deadlines otherwise turn host startup contention
    // into different diagnostic answers. Give its formatter an in-memory
    // transport with the same responses Rust reads from the real HTTP fixture.
    // Unexpected hosts, methods, paths or query strings still use real fetch.
    let hook = sb.dir.path().join("doctor-fetch.mjs");
    let calls = sb.dir.path().join("doctor-fetch-calls");
    let fixture = serde_json::json!({
        "/api/health": [200, {}],
        "/api/health/models": [401, {}],
        "/api/capabilities": [200, [
            {"toolId": "browser", "available": true},
            {"toolId": "mcp", "available": false}
        ]]
    });
    let loader = r"
        import { appendFileSync } from 'node:fs';
        const realFetch = globalThis.fetch;
        const fixtures = __FIXTURES__;
        globalThis.fetch = async (input, init) => {
            const u = new URL(input instanceof Request ? input.url : input);
            if (u.hostname === 'localhost' && u.port === '__PORT__' && !u.search
                && (init?.method ?? 'GET') === 'GET'
                && Object.hasOwn(fixtures, u.pathname)) {
                appendFileSync(__CALLS__, u.pathname + '\n');
                const [status, body] = fixtures[u.pathname];
                return new Response(JSON.stringify(body), {
                    status, headers: { 'content-type': 'application/json' }
                });
            }
            return realFetch(input, init);
        };
    "
    .replace("__FIXTURES__", &fixture.to_string())
    .replace("__PORT__", &api)
    .replace(
        "__CALLS__",
        &serde_json::to_string(&calls.to_str().unwrap()).unwrap(),
    );
    std::fs::write(&hook, loader).unwrap();
    let options = format!("--import=\"{}\"", hook.display());
    let mut node_vars = vars.to_vec();
    node_vars.push(("NODE_OPTIONS", options.as_str()));
    let a = sb.node("scripts/doctor.ts", &["--json"], &node_vars);
    let observed = std::fs::read_to_string(calls).unwrap();
    let mut observed: Vec<_> = observed.lines().collect();
    observed.sort_unstable();
    assert_eq!(
        observed,
        ["/api/capabilities", "/api/health", "/api/health/models"]
    );
    let b = sb.rust(&["doctor", "--json"], &vars);
    assert_eq!(b.status.code(), a.status.code());
    let (node, rust) = (parse(&a), parse(&b));
    // Node-only checks (see doctor.rs); disk space changes between runs.
    let skip = ["Node runtime", "MCP server", "Local embedding engine"];
    let shared = |v: &serde_json::Value| -> Vec<serde_json::Value> {
        v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| !skip.contains(&c["name"].as_str().unwrap()))
            .map(|c| {
                let mut c = c.clone();
                if c["name"] == "Disk space" {
                    c["detail"] = serde_json::Value::Null;
                }
                c
            })
            .collect()
    };
    assert_eq!(shared(&rust), shared(&node));
    assert_eq!(rust["ok"], node["ok"]);
    // Unknown positional argument: exit 2 on both.
    assert_eq!(sb.rust(&["doctor", "x"], &vars).status.code(), Some(2));
    assert_eq!(
        sb.node("scripts/doctor.ts", &["x"], &vars).status.code(),
        Some(2)
    );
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
    let mut runs = Vec::new();
    for rust in [false, true] {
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
        let o = if rust {
            sb.rust(&[&["setup"][..], &args].concat(), &vars)
        } else {
            sb.node("scripts/setup-wizard.ts", &args, &vars)
        };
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
        runs.push((out(&o).replace(&url, "URL"), requests));
    }
    assert_eq!(runs[1].1, runs[0].1);
    assert_eq!(runs[1].0, runs[0].0);
    // The session cookie from registration goes along afterwards.
    assert_eq!(runs[1].1.last().unwrap().3.as_deref(), Some("sid=abc"));
}

#[test]
fn env_file_text_matches_build_env() {
    let peer = r"
        const { buildEnv } = await import('./scripts/setup-wizard.ts');
        const s = { masterKey: 'M', jwtSecret: 'J', sessionSecret: 'S' };
        for (const cfg of [
          { storageMode: 'external', databaseUrl: 'postgres://x/y', dataDir: '/d', apiHost: '0.0.0.0', apiPort: '4000' },
          { storageMode: 'embedded', databaseUrl: '', dataDir: '/home/u/.octipus/data', apiHost: '127.0.0.1', apiPort: '3005' },
        ]) {
          console.log(JSON.stringify(buildEnv({ ...cfg, bootstrapProvider: '', bootstrapModel: '', bootstrapApiKey: '', bootstrapBaseUrl: '' }, s)));
        }
        process.exit(0);
    ";
    let sb = Sandbox::new();
    let file = sb.dir.path().join("peer.mts");
    std::fs::write(
        &file,
        peer.replace(
            "./scripts/",
            &format!("{}/scripts/", node_reference().display()),
        ),
    )
    .unwrap();
    let o = sb.node(file.to_str().unwrap(), &[], &[]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let node: Vec<String> = out(&o)
        .lines()
        .filter(|l| l.starts_with('"'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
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
        // The third line carries the time it was written.
        let stamp = n
            .lines()
            .nth(2)
            .unwrap()
            .trim_start_matches("# Generated by `octi setup` on ")
            .trim_end_matches('.');
        assert_eq!(&octipus_cli::setup::build_env(&cfg, &secrets, stamp), n);
    }
}

#[test]
fn remote_setup_refuses_non_admin_before_any_configuration_write() {
    let sb = Sandbox::new();
    let mut runs = Vec::new();
    for rust in [false, true] {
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
        let o = if rust {
            sb.rust(&[&["setup"][..], &args].concat(), &vars)
        } else {
            sb.node("scripts/setup-wizard.ts", &args, &vars)
        };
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
        runs.push(requests);
    }
    assert_eq!(runs[1], runs[0]);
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
    let a = sb.octi(&["restart", "bogus"], &[]);
    let b = sb.rust(&["restart", "bogus"], &[]);
    assert_eq!((b.status.code(), out(&b)), (a.status.code(), out(&a)));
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
        let a = sb.octi(&args, &vars);
        let b = sb.rust(&args, &vars);
        assert_eq!((b.status.code(), out(&b)), (a.status.code(), out(&a)));
        assert_eq!(b.status.code(), Some(0));
        assert!(out(&b).contains("No log file found"));
    }
    // Emit one finite snapshot instead of leaving a tail follower running.
    // Real log-file selection and both CLI wrappers remain under test.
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
        let a = sb.octi(&args, &vars);
        let b = sb.rust(&args, &vars);
        assert_eq!((b.status.code(), out(&b)), (a.status.code(), out(&a)));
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
