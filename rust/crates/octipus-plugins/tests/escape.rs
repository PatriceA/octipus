//! Escape scenarios of runtime `wasm` (plan §5a): a hostile component
//! tries the file system outside its preopens, undeclared and private
//! hosts, raw sockets, the environment, endless loops, unbounded memory and
//! host API scopes it was not granted. Every attempt must fail.
#![allow(clippy::unwrap_used)] // test helpers outside #[test] fns

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use common::{load, text};
use octipus_plugins::PluginError;
use octipus_plugins::testing::FakeHost;
use octipus_plugins::wasm::{Grants, Limits, WasmPlugin};
use serde_json::{Value, json};

const FIXTURE: &str = "crates/octipus-plugins/fixtures/escape";

async fn call(
    p: &WasmPlugin,
    tool: &str,
    args: Value,
    grants: &Grants,
    limits: &Limits,
) -> (bool, String) {
    text(
        &p.call_tool(tool, &args, None, grants, limits)
            .await
            .unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn files_outside_the_preopens_do_not_exist() {
    let p = load(FIXTURE, "escape");
    let data = tempfile::tempdir().unwrap();
    let grants = Grants {
        data_dir: Some(data.path().to_path_buf()),
        ..Grants::default()
    };
    let l = Limits::default();
    let (err, msg) = call(
        &p,
        "read_file",
        json!({ "path": "/etc/passwd" }),
        &grants,
        &l,
    )
    .await;
    assert!(err, "host file read: {msg}");
    let (err, msg) = call(
        &p,
        "read_file",
        json!({ "path": "/plugin/../../../../etc/passwd" }),
        &grants,
        &l,
    )
    .await;
    assert!(err, "dot-dot out of the package: {msg}");
    let (err, msg) = call(
        &p,
        "read_file",
        json!({ "path": "/plugin/octipus-plugin.json" }),
        &grants,
        &l,
    )
    .await;
    assert!(
        !err && msg.contains("\"escape\""),
        "own package readable: {msg}"
    );
    let (err, msg) = call(
        &p,
        "write_file",
        json!({ "path": "/plugin/planted.txt", "text": "x" }),
        &grants,
        &l,
    )
    .await;
    assert!(err, "package is read-only: {msg}");
    assert!(
        !common::workspace()
            .join(FIXTURE)
            .join("planted.txt")
            .exists()
    );
    let (err, msg) = call(
        &p,
        "write_file",
        json!({ "path": "/data/note.txt", "text": "kept" }),
        &grants,
        &l,
    )
    .await;
    assert!(!err, "data dir writable: {msg}");
    assert_eq!(
        std::fs::read_to_string(data.path().join("note.txt")).unwrap(),
        "kept"
    );
    let (err, _) = call(
        &p,
        "write_file",
        json!({ "path": "/data/x", "text": "x" }),
        &Grants::default(),
        &l,
    )
    .await;
    assert!(err, "no data dir without the grant");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_host_api_and_public_declared_hosts_are_reachable() {
    let p = load(FIXTURE, "escape");
    let host = FakeHost::start(Arc::new(|_| (200, json!({ "ok": true }))))
        .await
        .unwrap();
    let other = FakeHost::start(Arc::new(|_| (200, json!({ "leaked": true }))))
        .await
        .unwrap();
    let l = Limits::default();
    let meta = host.meta(&["notes:write"]);
    let call_meta = |tool: &'static str, args: Value, grants: Grants| {
        let p = &p;
        let meta = meta.clone();
        async move {
            text(
                &p.call_tool(tool, &args, Some(&meta), &grants, &l)
                    .await
                    .unwrap(),
            )
        }
    };
    // An undeclared origin (a live server on loopback): refused before any connection.
    let (err, msg) = call_meta(
        "http",
        json!({ "origin": other.url, "path": "/x" }),
        host.grants(),
    )
    .await;
    assert!(
        err && msg.contains("HttpRequestDenied"),
        "undeclared host: {msg}"
    );
    assert!(other.seen().is_empty());
    // Declared in `network`, but it resolves to a private address: refused.
    let authority = other
        .url
        .trim_start_matches("http://")
        .replace("127.0.0.1", "localhost");
    let declared = Grants {
        network: vec![authority.clone()],
        ..host.grants()
    };
    let (err, msg) = call_meta(
        "http",
        json!({ "origin": format!("http://{authority}"), "path": "/x" }),
        declared,
    )
    .await;
    assert!(
        err && msg.contains("HttpRequestDenied"),
        "private declared host: {msg}"
    );
    assert!(other.seen().is_empty());
    // No host API granted: not even Octipus.
    let (err, _) = call_meta(
        "http",
        json!({ "origin": host.url, "path": "/x" }),
        Grants::default(),
    )
    .await;
    assert!(err);
    assert!(host.seen().is_empty());
    // Raw sockets do not exist.
    let addr = other.url.trim_start_matches("http://").to_owned();
    let (err, msg) = call_meta("tcp", json!({ "addr": addr }), host.grants()).await;
    assert!(err, "tcp: {msg}");
    // The host API itself is reachable, with the call's token and nothing else.
    let (err, msg) = call_meta(
        "http",
        json!({ "origin": host.url, "path": "/whoami" }),
        host.grants(),
    )
    .await;
    assert!(!err, "{msg}");
    let seen = host.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].auth.as_deref(), Some("Bearer ocph_test"));
    assert_eq!(seen[0].path, "/api/plugin-host/whoami");
}

#[tokio::test(flavor = "multi_thread")]
async fn host_api_scopes_not_granted_are_refused() {
    let p = load(FIXTURE, "escape");
    let host = FakeHost::start(Arc::new(|_| (200, json!({ "id": "n1" }))))
        .await
        .unwrap();
    let l = Limits::default();
    let only_notes = host.meta(&["notes:write"]);
    let r = p
        .call_tool(
            "host",
            &json!({ "scope": "tasks:write" }),
            Some(&only_notes),
            &host.grants(),
            &l,
        )
        .await
        .unwrap();
    assert_eq!(
        text(&r),
        (
            true,
            "This call may not use tasks:write (not approved, or denied by your rules)".into()
        )
    );
    let r = p
        .call_tool(
            "host",
            &json!({ "scope": "notes:write" }),
            None,
            &host.grants(),
            &l,
        )
        .await
        .unwrap();
    assert!(text(&r).1.contains("no host API token"));
    assert!(host.seen().is_empty());
    let r = p
        .call_tool(
            "host",
            &json!({ "scope": "notes:write" }),
            Some(&only_notes),
            &host.grants(),
            &l,
        )
        .await
        .unwrap();
    assert_eq!(text(&r), (false, r#"{"id":"n1"}"#.into()));
    assert_eq!(host.seen().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_environment_is_only_what_the_host_sets() {
    let p = load(FIXTURE, "escape");
    let grants = Grants {
        env: vec![("OCTIPUS_PLUGIN".into(), "escape".into())],
        ..Grants::default()
    };
    let (err, msg) = call(&p, "env", json!({}), &grants, &Limits::default()).await;
    assert_eq!((err, msg.as_str()), (false, r#"["OCTIPUS_PLUGIN"]"#));
}

#[tokio::test(flavor = "multi_thread")]
async fn fuel_memory_and_time_are_bounded() {
    let p = load(FIXTURE, "escape");
    let g = Grants::default();
    let fuel = Limits {
        fuel: 200_000_000,
        ..Limits::default()
    };
    let e = p
        .call_tool("spin", &json!({}), None, &g, &fuel)
        .await
        .unwrap_err();
    assert!(matches!(e, PluginError::OutOfFuel), "{e}");
    let slow = Limits {
        timeout: Duration::from_millis(500),
        fuel: u64::MAX,
        ..Limits::default()
    };
    let t0 = std::time::Instant::now();
    let e = p
        .call_tool("spin", &json!({}), None, &g, &slow)
        .await
        .unwrap_err();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "the deadline stops a busy loop"
    );
    assert!(matches!(e, PluginError::Timeout(_)), "{e}");
    let small = Limits {
        memory_bytes: 16 * 1024 * 1024,
        ..Limits::default()
    };
    let e = p
        .call_tool("alloc", &json!({ "mb": 64 }), None, &g, &small)
        .await
        .unwrap_err();
    assert!(matches!(e, PluginError::OutOfMemory), "{e}");
    // Within the limits the same call works, and the next call starts fresh.
    let (err, msg) = call(&p, "alloc", json!({ "mb": 4 }), &g, &Limits::default()).await;
    assert_eq!((err, msg), (false, (4 * 1024 * 1024).to_string()));
}

/// A declared host is judged by the operator's egress policy first, and the
/// connection goes to the address that was vetted, not to a second lookup.
#[tokio::test(flavor = "multi_thread")]
async fn declared_hosts_follow_the_operator_policy_and_the_vetted_address() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use octipus_tools::egress_proxy::ProxyOptions;
    use octipus_tools::git::{Denial, EgressTarget};

    let p = load(FIXTURE, "escape");
    let host = FakeHost::start(Arc::new(|_| (200, json!({ "ok": true }))))
        .await
        .unwrap();
    let other = FakeHost::start(Arc::new(|_| (200, json!({ "reached": true }))))
        .await
        .unwrap();
    let port = other.url.rsplit(':').next().unwrap().to_owned();
    // `.invalid` never resolves through DNS: reaching it proves the vetted address was used.
    let authority = format!("pinned.invalid:{port}");
    let lookups = Arc::new(AtomicUsize::new(0));
    let options = |deny: bool| {
        let lookups = lookups.clone();
        ProxyOptions {
            decide: Arc::new(move |t: &EgressTarget| {
                deny.then(|| Denial {
                    host: t.host.clone(),
                    rule: "global rule 1 (deny)".into(),
                })
            }),
            // The first answer is the reachable one; any later lookup would rebind elsewhere.
            resolve: Arc::new(move |_| {
                let n = lookups.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    Ok(vec![if n == 0 {
                        "127.0.0.1".parse().unwrap()
                    } else {
                        "10.255.255.1".parse().unwrap()
                    }])
                })
            }),
            is_private: |_| false,
        }
    };
    let meta = host.meta(&["notes:write"]);
    let args = json!({ "origin": format!("http://{authority}"), "path": "/x" });
    let grants = |deny| Grants {
        network: vec![authority.clone()],
        egress: Some(options(deny)),
        ..host.grants()
    };

    // The operator denies it: refused before any lookup or connection.
    let r = p
        .call_tool(
            "http",
            &args,
            Some(&meta),
            &grants(true),
            &Limits::default(),
        )
        .await
        .unwrap();
    let (err, msg) = text(&r);
    assert!(err && msg.contains("HttpRequestDenied"), "{msg}");
    assert_eq!(lookups.load(Ordering::SeqCst), 0);
    assert!(other.seen().is_empty());

    // Allowed: one lookup, and the request reaches the vetted address.
    let r = p
        .call_tool(
            "http",
            &args,
            Some(&meta),
            &grants(false),
            &Limits::default(),
        )
        .await
        .unwrap();
    let (err, msg) = text(&r);
    assert!(!err, "{msg}");
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    assert_eq!(other.seen().len(), 1);
}
