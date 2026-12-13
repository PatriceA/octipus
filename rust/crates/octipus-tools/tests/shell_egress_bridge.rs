//! The egress policy on a sandboxed shell command, for real (Linux, bwrap),
//! against src/security/shell-egress.linux.e2e.test.ts and the bridge cases
//! of shell-egress.test.ts: a `network: true` shell-tool command under
//! `security.shellSandbox: required` runs through the bridge launcher
//! (`CARGO_BIN_EXE_octipus-egress-bridge`, the same code as
//! `octipus __egress-bridge`). From inside the namespace it sees only the
//! bridge's proxy variables, a denied host is refused at the proxy (and
//! audited as `shell-proxy`), a private address stays refused, and the
//! host's loopback cannot be reached directly. Skipped where bwrap is
//! missing or cannot start a sandbox, as Node skips.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use octipus_tools::egress_policy::{EgressPolicy, PolicyJudge};
use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::shell::bridge::SANDBOX_LOOPBACK;
use octipus_tools::shell::sandbox::SandboxMode;
use octipus_tools::shell::tool::{Shell, ShellConfig};
use octipus_tools::{ToolContext, ToolGroup, WorkspaceConfig};
use serde_json::{Map, json};
use tokio::io::AsyncWriteExt as _;

fn bwrap_usable() -> bool {
    std::path::Path::new("/usr/bin/bwrap").exists()
        && Command::new("/usr/bin/bwrap")
            .args(["--ro-bind", "/", "/", "--unshare-net", "--", "/bin/true"])
            .status()
            .is_ok_and(|s| s.success())
}

struct Recorder(Mutex<Vec<String>>, PolicyJudge);

impl EgressJudge for Recorder {
    fn refuses(&self, ctx: &ToolContext, t: &EgressTarget) -> Option<Denial> {
        self.1.refuses(ctx, t)
    }
    fn require_enforcement(&self) -> bool {
        self.1.require_enforcement()
    }
    fn report_as(
        &self,
        path: &'static str,
        _: &ToolContext,
        tool: &str,
        host: &str,
        _: u32,
        _: &str,
        _: &str,
    ) {
        self.0.lock().unwrap().push(format!("{path} {tool} {host}"));
    }
}

/// One line per probe, `key=value`.
const PROBE: &str = r#"
echo "proxy=$HTTP_PROXY"
echo "no_proxy=$NO_PROXY"
echo "leaked=${OCTIPUS_BRIDGE_TOKEN:+token}${OCTIPUS_BRIDGE_NO_PROXY:+noproxy}"
echo "denied=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 http://denied.test:$UP/)"
echo "private=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 -x "$HTTP_PROXY" --noproxy '' http://127.0.0.1:$UP/)"
curl -s -o /dev/null --max-time 5 --noproxy '*' http://127.0.0.1:$UP/; echo "direct=$?"
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_sandboxed_command_reaches_the_network_only_through_the_bridged_proxy() {
    if !bwrap_usable() || !std::path::Path::new("/usr/bin/curl").exists() {
        eprintln!("[shell egress bridge] bwrap or curl unusable here, skipping");
        return;
    }
    // The host's upstream: reachable from the host, never from the sandbox.
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = upstream.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        while let Ok((mut s, _)) = upstream.accept().await {
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\nupstream-ok")
                .await;
        }
    });

    let policy: EgressPolicy = serde_json::from_value(json!({
        "rules": [{ "action": "deny", "host": "denied.test", "note": "e2e deny" }],
    }))
    .unwrap();
    let judge = Arc::new(Recorder(
        Mutex::new(Vec::new()),
        PolicyJudge::active(policy, "shell", "shell", None).unwrap(),
    ));
    // Under $HOME, as Node's e2e (firejail hides the host's /tmp).
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    let root = tempfile::Builder::new()
        .prefix(".octipus-shell-egress-")
        .tempdir_in(&home)
        .unwrap();
    let launcher = PathBuf::from(env!("CARGO_BIN_EXE_octipus-egress-bridge"));
    let shell = Arc::new(
        Shell::new(ShellConfig {
            workspace: WorkspaceConfig {
                root_path: root
                    .path()
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                additional_paths: Vec::new(),
                session_folders: false,
            },
            sandbox_mode: SandboxMode::Required,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
        })
        .with_egress(judge.clone())
        .with_bridge_launcher(launcher),
    );
    let ctx = ToolContext {
        user_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1".into(),
        ..ToolContext::default()
    };
    let mut args = Map::new();
    args.insert("command".into(), json!(format!("UP={up}\n{PROBE}")));
    args.insert("useShell".into(), json!(true));
    args.insert("network".into(), json!(true));
    let out = tokio::task::spawn_blocking(move || shell.run("run", &args, &ctx))
        .await
        .unwrap()
        .unwrap();
    server.abort();

    let stdout = out["stdout"].as_str().unwrap_or_default();
    let field = |k: &str| {
        stdout
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .unwrap_or_else(|| panic!("no {k} in {out}"))
            .to_owned()
    };
    let proxy = field("proxy");
    assert!(proxy.starts_with("http://127.0.0.1:"), "{out}");
    assert_ne!(proxy, format!("http://127.0.0.1:{up}"));
    assert_eq!(field("no_proxy"), SANDBOX_LOOPBACK);
    assert_eq!(
        field("leaked"),
        "",
        "the bridge's variables reach the command"
    );
    assert_eq!(field("denied"), "403", "{out}");
    assert_eq!(field("private"), "403", "{out}");
    assert_ne!(
        field("direct"),
        "0",
        "the host loopback was reachable: {out}"
    );
    assert_eq!(*judge.0.lock().unwrap(), ["shell-proxy shell denied.test"]);

    // The proxy and its socket directory are gone with the command.
    let parent = PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap_or_default())
        .join("octipus-shell-egress");
    let own = format!("egress-{}-", std::process::id());
    let left: Vec<_> = std::fs::read_dir(&parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&own))
        .collect();
    assert!(left.is_empty(), "socket directories left: {left:?}");
}
