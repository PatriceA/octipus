//! KI #70: the guarded fetch connects to the very address the egress policy
//! judged. A name resolves once per hop; the policy sees that answer, and the
//! socket is pinned to it, so a listener on that address takes the request
//! while a refused address is never connected. IPv4 rules do not match a
//! plain IPv6 address (Node's blocklist semantics).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use octipus_models::ssrf::{Request, fetch_guarded_response_with};
use octipus_tools::ToolContext;
use octipus_tools::egress_policy::{EgressPolicy, PolicyJudge, hop_refusal};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A one-line HTTP server on `addr`: counts connections, records the Host.
async fn listener(addr: &str) -> Option<(u16, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>)> {
    let l = tokio::net::TcpListener::bind(addr).await.ok()?;
    let port = l.local_addr().ok()?.port();
    let (hits, hosts) = (Arc::new(AtomicUsize::new(0)), Arc::default());
    let (h, rec): (Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) =
        (Arc::clone(&hits), Arc::clone(&hosts));
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            h.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 2048];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let text = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            if let Some(host) = text.lines().find_map(|l| l.strip_prefix("host: ")) {
                rec.lock().unwrap().push(host.trim().to_owned());
            }
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await;
        }
    });
    Some((port, hits, hosts))
}

fn judge(rules: &serde_json::Value) -> PolicyJudge {
    let policy: EgressPolicy =
        serde_json::from_value(json!({ "default": "deny", "rules": rules })).unwrap();
    // The judge's own resolver must not matter: the pinned addresses decide.
    PolicyJudge::active(policy, "web", "fetch", None)
        .unwrap()
        .with_resolver(Box::new(|_| Some(vec!["93.184.216.34".into()])))
}

async fn fetch(
    url: &str,
    answer: IpAddr,
    judge: &PolicyJudge,
) -> (Result<u16, String>, Vec<Vec<IpAddr>>) {
    let judged: Mutex<Vec<Vec<IpAddr>>> = Mutex::default();
    let ctx = ToolContext::default();
    let check = |u: &str, resolved: Option<&[IpAddr]>| {
        if let Some(a) = resolved {
            judged.lock().unwrap().push(a.to_vec());
        }
        hop_refusal(judge, &ctx, "web", u, resolved)
    };
    let req = Request {
        method: "GET".into(),
        headers: Vec::new(),
        body: None,
    };
    let res = fetch_guarded_response_with(
        url,
        &req,
        0,
        &|_| std::future::ready(Ok(vec![answer])),
        |_| false, // loopback stands in for a public address here
        &check,
    )
    .await
    .map(|r| r.status().as_u16());
    (res, judged.into_inner().unwrap())
}

#[tokio::test]
async fn guarded_egress_connects_to_the_judged_pinned_address() {
    let (port, hits, hosts) = listener("127.0.0.1:0").await.unwrap();
    let url = format!("http://pinned.example:{port}/x");
    let v4: IpAddr = "127.0.0.1".parse().unwrap();

    // Allowed: one judgement on the pinned answer, one connection to it.
    let allow = judge(&json!([{ "action": "allow", "cidr": "127.0.0.1/32" }]));
    let (res, judged) = fetch(&url, v4, &allow).await;
    assert_eq!(res, Ok(200));
    assert_eq!(judged, vec![vec![v4]]);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        hosts.lock().unwrap().as_slice(),
        [format!("pinned.example:{port}")]
    );

    // Refused: the pinned address is outside the rule, nothing connects
    // (although the judge's own resolver would have answered an allowed one).
    let other = judge(&json!([{ "action": "allow", "cidr": "93.184.216.0/24" }]));
    let (res, _) = fetch(&url, v4, &other).await;
    let err = res.unwrap_err();
    assert!(err.contains("pinned.example"), "{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // IPv4-only rules do not match a plain IPv6 answer; `::/0` does.
    if let Some((port6, hits6, _)) = listener("[::1]:0").await {
        let url6 = format!("http://pinned.example:{port6}/x");
        let v6: IpAddr = "::1".parse().unwrap();
        let only4 = judge(&json!([{ "action": "allow", "cidr": "0.0.0.0/0" }]));
        assert!(fetch(&url6, v6, &only4).await.0.is_err());
        assert_eq!(hits6.load(Ordering::SeqCst), 0);
        let any6 = judge(&json!([{ "action": "allow", "cidr": "::/0" }]));
        assert_eq!(fetch(&url6, v6, &any6).await.0, Ok(200));
        assert_eq!(hits6.load(Ordering::SeqCst), 1);
    }
}
