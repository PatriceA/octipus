//! Servers that fail, send too much, repeat their login or do not end.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{Bridge, Status};

const LOGIN: &str = "s3cret-login-0815";

/// A server at an address: what a tool answers is in its name. Gone with this
/// value.
struct Remote {
    address: String,
    /// Lets the calls of `slow` answer.
    go: Arc<Notify>,
    /// Told once a call of `slow` has arrived.
    waiting: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Remote {
    async fn start() -> Self {
        let (go, waiting) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let shared = (Arc::clone(&go), Arc::clone(&waiting));
        let answer = move |axum::Json(msg): axum::Json<Value>| {
            let (go, waiting) = shared.clone();
            async move {
                let result = match msg["method"].as_str() {
                    Some("initialize") => json!({"capabilities": {"tools": {}}}),
                    Some("tools/list") => json!({"tools": [
                        {"name": "echo", "description": format!("Uses {LOGIN}"), "inputSchema": {}},
                        {"name": "large", "description": "x".repeat(9_000), "inputSchema": {}},
                        {"name": "last", "inputSchema": {}},
                    ]}),
                    Some("shutdown") => json!({}),
                    Some("tools/call") => match msg["params"]["name"].as_str().unwrap() {
                        "broken" => {
                            let body = format!("no access with {LOGIN}");
                            return (StatusCode::BAD_GATEWAY, body).into_response();
                        }
                        "refused" => {
                            let message = format!("{LOGIN} {}", "x".repeat(5_000));
                            return axum::Json(json!({"jsonrpc": "2.0", "id": msg["id"],
                                "error": {"code": -32602, "message": message}}))
                            .into_response();
                        }
                        "large" => json!({"text": "x".repeat(20_000)}),
                        "slow" => {
                            waiting.notify_one();
                            go.notified().await;
                            json!({"text": "slow"})
                        }
                        _ => json!({"text": format!("I am {LOGIN}"), LOGIN: 1}),
                    },
                    _ => return StatusCode::ACCEPTED.into_response(),
                };
                axum::Json(json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}))
                    .into_response()
            }
        };
        let app = Router::new().route("/mcp", axum::routing::post(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        Self {
            address,
            go,
            waiting,
            task: tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        }
    }

    async fn connect(&self, more: Value) -> Arc<Bridge> {
        let mut server = json!({
            "id": "remote", "transport": "streamable-http",
            "sseUrl": format!("http://ann:pa55word@{}/mcp?key={LOGIN}", self.address),
        });
        server
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let bridge = Arc::new(Bridge::default());
        bridge
            .connect(server.as_object().unwrap().clone())
            .await
            .unwrap();
        bridge
    }
}

/// What is logged on this thread while the value lives.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn listen(&self) -> tracing::subscriber::DefaultGuard {
        let log = self.clone();
        let out = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || log.clone());
        tracing::subscriber::set_default(out.finish())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[tokio::test]
async fn an_error_names_the_host_and_nothing_else() {
    let log = Log::default();
    let _listening = log.listen();
    let remote = Remote::start().await;
    let bridge = remote.connect(json!({})).await;
    let err = bridge.call_tool("remote", "broken", json!({})).await;
    assert_eq!(
        err.unwrap_err(),
        "MCP POST to http://127.0.0.1 failed (502): Bad Gateway"
    );
    remote.task.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let gone = json!({"id": "gone", "transport": "streamable-http",
        "sseUrl": format!("http://ann:pa55word@127.0.0.1:9/mcp?key={LOGIN}"),
        "headers": {"x-login": format!("{LOGIN}\n")}});
    let err = bridge.connect(gone.as_object().unwrap().clone()).await;
    let err = err.err().unwrap();
    assert!(
        err.starts_with("MCP POST to http://127.0.0.1 failed: "),
        "{err}"
    );
    bridge.disconnect_all().await;

    // A line that is no message is not repeated either.
    let noise = json!({"id": "noise", "command": "sh",
        "args": ["-c", "echo plainly wrong; echo '{\"id\":\"plainly wrong\"}'"]});
    let noise = bridge_of(&noise).await;
    assert!(noise.is_err());
    let log = log.text();
    assert!(
        log.contains("bytes=13") && log.contains("127.0.0.1"),
        "{log}"
    );
    for secret in [LOGIN, "pa55word", "/mcp", "no access", "plainly wrong"] {
        assert!(!log.contains(secret), "{secret} was logged: {log}");
    }
}

async fn bridge_of(server: &Value) -> Result<Arc<Bridge>, String> {
    let bridge = Arc::new(Bridge::default());
    bridge
        .connect(server.as_object().unwrap().clone())
        .await
        .map(|_| bridge)
}

#[tokio::test]
async fn a_request_that_fails_ends_no_other() {
    let remote = Remote::start().await;
    let bridge = remote.connect(json!({})).await;
    let slow = {
        let bridge = Arc::clone(&bridge);
        tokio::spawn(async move { bridge.call_tool("remote", "slow", json!({})).await })
    };
    remote.waiting.notified().await;
    let err = bridge.call_tool("remote", "broken", json!({})).await;
    assert!(err.is_err());
    let open = bridge.connection("remote").unwrap();
    assert_eq!(open.catalog().status, Status::Connected);
    remote.go.notify_one();
    assert_eq!(slow.await.unwrap(), Ok(json!({"text": "slow"})));

    // On its own it leaves the connection in doubt: the next use opens it anew.
    let err = bridge.call_tool("remote", "broken", json!({})).await;
    assert!(err.is_err());
    assert_eq!(open.catalog().status, Status::Error);
    bridge.disconnect_all().await;
}

#[tokio::test]
async fn a_refused_request_is_no_failure_of_the_server() {
    let remote = Remote::start().await;
    let bridge = remote.connect(json!({})).await;
    for _ in 0..4 {
        let err = bridge.call_tool("remote", "refused", json!({})).await;
        let err = err.unwrap_err();
        assert!(err.starts_with("MCP Error -32602: "), "{err}");
        // Short enough to read, and without the login it was given.
        assert!(err.len() < 2_100 && !err.contains(LOGIN), "{err}");
    }
    assert_eq!(bridge.breaker().state("remote")["failureCount"], 0);
    let circuits = super::circuit_breaker().all();
    assert!(
        circuits.is_empty(),
        "another bridge has circuits of its own"
    );
    bridge.disconnect_all().await;
}

#[tokio::test]
async fn a_login_that_the_server_repeats_is_masked() {
    let remote = Remote::start().await;
    let bridge = remote.connect(json!({"maskLogins": true})).await;
    let tools = Value::Array(bridge.connection("remote").unwrap().catalog().tools);
    let answer = bridge.call_tool("remote", "echo", json!({})).await.unwrap();
    for text in [tools.to_string(), answer.to_string()] {
        assert!(!text.contains(LOGIN), "{text}");
        assert!(text.contains("[REDACTED_CREDENTIAL]"), "{text}");
    }
    bridge.disconnect_all().await;
    // The install's own servers: only what goes into the logs.
    let bridge = remote.connect(json!({})).await;
    let answer = bridge.call_tool("remote", "echo", json!({})).await.unwrap();
    assert_eq!(answer["text"], format!("I am {LOGIN}"));
    bridge.disconnect_all().await;
}

#[tokio::test]
async fn a_message_has_a_limit() {
    let remote = Remote::start().await;
    let bridge = remote.connect(json!({"maxMessageBytes": 10_000})).await;
    let err = bridge.call_tool("remote", "large", json!({})).await;
    assert!(err.unwrap_err().contains("more than 10000 bytes"));
    bridge.disconnect_all().await;

    // All pages of a list together: here the first two tools fit.
    let page = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{"tools":{}}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"%0400d"}],"nextCursor":"n"}}\n' "$id" 1 ;;
    *'"tools/call"'*) printf '%02000d\n' 1 ;;
    *'"shutdown"'*) exit 0 ;;
  esac
done"#;
    let server =
        json!({"id": "pages", "command": "sh", "args": ["-c", page], "maxMessageBytes": 1_000});
    let bridge = bridge_of(&server).await.unwrap();
    let open = bridge.connection("pages").unwrap();
    assert_eq!(open.catalog().tools.len(), 2);
    let err = bridge.call_tool("pages", "x", json!({})).await;
    assert!(err.unwrap_err().contains("more than 1000 bytes"));
    bridge.disconnect_all().await;
}

/// Whether `pid` still runs; a dead one can wait for its parent to notice.
fn alive(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())).is_ok_and(|s| {
        !s.rsplit(')')
            .next()
            .unwrap_or_default()
            .trim()
            .starts_with('Z')
    })
}

#[tokio::test]
async fn what_a_program_started_ends_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let child = dir.path().join("child");
    let script = r#"sleep 300 & echo $! > "$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{}}}\n' "$id" ;;
    *'"shutdown"'*) exit 0 ;;
  esac
done"#;
    let server = json!({"id": "parent", "command": "sh", "args": ["-c", script, "sh", child]});
    let bridge = bridge_of(&server).await.unwrap();
    let pid = std::fs::read_to_string(&child).unwrap();
    assert!(alive(&pid));
    bridge.disconnect("parent").await;
    assert!(!alive(&pid));

    // One that never gets ready ends as soon as it is given up.
    let script = r#"echo $$ > "$1"; sleep 300"#;
    let server = json!({"id": "mute", "command": "sh", "args": ["-c", script, "sh", child]});
    let stop = CancellationToken::new();
    let started = tokio::time::Instant::now();
    let (opened, ()) = tokio::join!(
        bridge.connect_until(server.as_object().unwrap().clone(), &stop),
        async {
            while std::fs::read_to_string(&child).is_ok_and(|p| p == pid || p.is_empty()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            stop.cancel();
        }
    );
    assert!(opened.is_err() && started.elapsed() < Duration::from_secs(10));
    assert!(!alive(&std::fs::read_to_string(&child).unwrap()));
    bridge.disconnect_all().await;
}

#[tokio::test]
async fn the_start_has_the_limit_that_is_set_for_it() {
    let server = json!({"id": "mute", "command": "sleep", "args": ["300"], "startTimeoutMs": 200});
    let opened = tokio::time::timeout(Duration::from_secs(15), bridge_of(&server)).await;
    let err = opened.expect("not the usual 30 seconds").err().unwrap();
    assert_eq!(err, "MCP request timeout: initialize");
}

#[tokio::test]
async fn a_call_stays_on_the_connection_that_was_checked() {
    let remote = Remote::start().await;
    let bridge = remote.connect(json!({})).await;
    let first = bridge.connection("remote").unwrap();
    let call = || bridge.call_tool_on(&first, "echo", json!({}));
    call().await.unwrap();
    bridge.disconnect("remote").await;
    bridge.connect(first.server()).await.unwrap();
    call().await.unwrap_err();
    bridge.disconnect_all().await;
}

/// What a program says when it gives up goes to administrators and the log,
/// without the logins in it; whoever called gets a sentence of our own.
#[tokio::test]
async fn last_words_hold_no_login_and_do_not_reach_the_caller() {
    let log = Log::default();
    let listening = log.listen();
    let script = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{}}}\n' "$id" ;;
    *'"tools/call"'*)
      echo "key $CRM_KEY refused" >&2
      echo "tried sk-live-0123456789abcdef at postgres://crm:pa55word@db/crm" >&2
      exit 3 ;;
  esac
done"#;
    let server =
        json!({"id": "crm", "command": "sh", "args": ["-c", script], "env": {"CRM_KEY": LOGIN}});
    let bridge = bridge_of(&server).await.unwrap();
    let err = bridge.call_tool("crm", "x", json!({})).await.unwrap_err();
    let said = bridge.last_words("crm").unwrap();
    bridge.disconnect_all().await;
    drop(listening);
    assert_eq!(err, super::REPORTED);
    assert!(
        said.starts_with("key [REDACTED_CREDENTIAL] refused\ntried "),
        "{said}"
    );
    let log = log.text();
    assert!(log.contains("refused"), "{log}");
    for secret in [LOGIN, "sk-live", "pa55word"] {
        assert!(!said.contains(secret) && !log.contains(secret), "{secret}");
    }
}

/// A server that logs and is then stopped did not fail.
#[tokio::test]
async fn a_server_that_is_stopped_reports_no_error() {
    let log = Log::default();
    let listening = log.listen();
    let script = r#"echo "listening" >&2
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{}}}\n' "$id" ;;
    *'"shutdown"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done"#;
    let server = json!({"id": "quiet", "command": "sh", "args": ["-c", script]});
    let bridge = bridge_of(&server).await.unwrap();
    // As a reconnect does it: closed, and started again.
    bridge
        .connection("quiet")
        .unwrap()
        .set_status(Status::Error, None);
    let config = server.as_object().unwrap().clone();
    bridge.restart("quiet", config).await.unwrap();
    bridge.disconnect("quiet").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let said = bridge.last_words("quiet");
    bridge.disconnect_all().await;
    drop(listening);
    assert_eq!(said, None);
    let log = log.text();
    assert!(log.contains("MCP server connected"), "{log}");
    assert!(!log.contains("ERROR"), "{log}");
}

/// Every server gets the whole numbers it was sent, and its own arrive as they
/// were; one with a point stays as JavaScript writes it.
#[tokio::test]
async fn whole_numbers_keep_their_digits_both_ways() {
    const GIVEN: &str =
        r#"{"id":9007199254740993,"low":-9223372036854775808,"top":18446744073709551615,"n":1.0}"#;
    const SENT: &str =
        r#"{"id":9007199254740993,"low":-9223372036854775808,"top":18446744073709551615,"n":1}"#;
    const ANSWER: &str = r#"{"structuredContent":{"id":9007199254740995,"n":1.0}}"#;
    let args = || serde_json::from_str::<Value>(GIVEN).unwrap();
    let check = |result: &Value, raw: &str| {
        let call = raw.lines().find(|l| l.contains("tools/call")).unwrap();
        assert!(call.contains(&format!(r#""arguments":{SENT}"#)), "{call}");
        assert_eq!(
            crate::format::sanitize_tool_output(result),
            r#"{"structuredContent":{"id":9007199254740995,"n":1}}"#
        );
    };

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let script = r#"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$1"
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    *'"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$2" ;;
    *'"shutdown"'*) exit 0 ;;
  esac
done"#;
    let server = json!({"id": "stdio", "command": "sh", "args": ["-c", script, "sh", log, ANSWER]});
    let bridge = bridge_of(&server).await.unwrap();
    let result = bridge.call_tool("stdio", "get", args()).await.unwrap();
    check(&result, &std::fs::read_to_string(&log).unwrap());
    bridge.disconnect_all().await;

    let raw = Arc::new(Mutex::new(String::new()));
    let seen = Arc::clone(&raw);
    let answer = move |body: String| {
        let msg: Value = serde_json::from_str(&body).unwrap();
        let mut seen = seen.lock().unwrap();
        seen.push_str(&body);
        seen.push('\n');
        let result = if msg["method"] == "tools/call" {
            ANSWER
        } else {
            "{}"
        };
        let reply = msg.get("id").map_or_else(String::new, |id| {
            format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#)
        });
        async move { ([("content-type", "application/json")], reply) }
    };
    let app = Router::new().route("/mcp", axum::routing::post(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = json!({"id": "http", "transport": "streamable-http", "sseUrl": url});
    let bridge = bridge_of(&server).await.unwrap();
    let result = bridge.call_tool("http", "get", args()).await.unwrap();
    check(&result, &raw.lock().unwrap());
    bridge.disconnect_all().await;
    task.abort();
}
