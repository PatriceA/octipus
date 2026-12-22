//! Egress policy parity: one corpus of policies, subjects, targets and
//! resolved addresses (drawn from src/security/egress-policy.test.ts and
//! src/shared/egress-policy.ts, plus the edges between them) judged by Node's
//! `evaluateEgress` (tests/egress-policy-peer.ts) and by
//! [`octipus_tools::egress_policy::evaluate_egress`]; host and address
//! spellings through `canonicalHost` / `canonicalAddress`. Decisions
//! (allowed, host, port, scheme, rule, provisional) must be equal.
//! `fixtures/egress-policy.json` is Node's side, recorded with
//! `RECORD_EGRESS_POLICY_FIXTURE=1`, so the check outlives src/.
//!
//! The audit check runs git-remote refusals through Node's
//! `enforceGitRemotes` and through [`octipus_tools::Git`] with a
//! [`PolicyJudge`], each against the same database (Docker, label
//! `octipus-rust-test=1`, removed on drop), and compares the error messages
//! and the `audit_log` rows they leave.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use octipus_tools::egress_policy::{
    EgressPolicy, EgressSubject, PolicyJudge, canonical_address, canonical_host, evaluate_egress,
};
use octipus_tools::git::{EgressJudge, EgressTarget};
use octipus_tools::{Git, ToolContext, ToolError, call, egress_role_chain};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/egress-policy.json")
}

fn case(
    policy: &Value,
    subject: Value,
    host: &str,
    port: u32,
    scheme: &str,
    resolved: Option<&[&str]>,
) -> Value {
    let mut c = json!({ "policy": policy, "subject": subject, "target": { "host": host, "port": port, "scheme": scheme } });
    if let Some(r) = resolved {
        c["resolved"] = json!(r);
    }
    c
}

fn corpus() -> Value {
    let ws = || json!({ "tool": "websearch" });
    let addr: &[&str] = &["93.184.216.34"];
    let deny_by_default = json!({
        "default": "deny",
        "rules": [
            { "action": "allow", "host": "api.example.com" },
            { "action": "allow", "host": "*.docs.example.com", "ports": [443], "schemes": ["https"] },
            { "action": "deny", "host": "secret.docs.example.com", "note": "internal docs" },
        ],
    });
    let mut cases = Vec::new();
    macro_rules! https {
        ($policy:expr, $subject:expr, $host:expr, $resolved:expr $(,)?) => {
            cases.push(case($policy, $subject, $host, 443, "https", $resolved))
        };
    }
    // Exact and suffix matches, look-alikes, the default, name-only checks.
    for host in [
        "api.example.com",
        "v2.docs.example.com",
        "docs.example.com",
        "evildocs.example.com",
        "api.example.com.evil.net",
        "other.net",
        "secret.docs.example.com",
        "API.Example.COM.",
    ] {
        https!(&deny_by_default, ws(), host, Some(addr));
        https!(&deny_by_default, ws(), host, None);
    }
    let dodge = json!({ "rules": [{ "action": "deny", "host": "evil.com" }, { "action": "deny", "host": "*.bücher.example" }] });
    for host in [
        "EVIL.com",
        "evil.com.",
        "evil.com...",
        "ev%69l.com",
        "evil。com",
        "ＥＶＩＬ.com",
        "shop.xn--bcher-kva.example",
        "shop.BÜCHER.example",
        "good.com",
    ] {
        https!(&dodge, ws(), host, Some(addr));
    }
    let by_cidr = json!({ "rules": [{ "action": "deny", "cidr": "93.184.216.0/24", "note": "that provider" }] });
    https!(
        &by_cidr,
        ws(),
        "innocent.example",
        Some(&["1.1.1.1", "93.184.216.34"]),
    );
    https!(&by_cidr, ws(), "innocent.example", Some(&["1.1.1.1"]));
    https!(
        &by_cidr,
        ws(),
        "innocent.example",
        Some(&["::ffff:93.184.216.1"]),
    );
    https!(&by_cidr, ws(), "innocent.example", None);
    let by_ip = json!({ "rules": [{ "action": "deny", "host": "93.184.216.34" }] });
    https!(&by_ip, ws(), "rebound.example", Some(addr));
    https!(&by_ip, ws(), "rebound.example", Some(&["93.184.216.35"]));
    let literals = json!({ "rules": [{ "action": "deny", "host": "8.8.8.8" }, { "action": "deny", "cidr": "2001:4860::/32" }] });
    for host in [
        "8.8.8.8",
        "0x08080808",
        "134744072",
        "8.8.8.8.",
        "010.010.010.010",
        "8.8.2056",
        "::ffff:8.8.8.8",
        "[::ffff:808:808]",
        "2001:4860:4860::8888",
        "[2001:4860:4860:0:0:0:0:8888]",
        "2001:4860:4860:0000:0000:0000:0000:8888",
        "2001:4861::1",
        "8.8.8.9",
    ] {
        https!(&literals, ws(), host, None);
    }
    let allow_cidr =
        json!({ "default": "deny", "rules": [{ "action": "allow", "cidr": "93.184.216.0/24" }] });
    https!(&allow_cidr, ws(), "a.example", Some(addr));
    https!(
        &allow_cidr,
        ws(),
        "a.example",
        Some(&["93.184.216.34", "1.1.1.1"]),
    );
    https!(&allow_cidr, ws(), "a.example", Some(&[]));
    https!(&allow_cidr, ws(), "a.example", None);
    https!(&allow_cidr, ws(), "a.example", Some(&["1.1.1.1"]));
    let provisional = json!({ "default": "deny", "rules": [{ "action": "allow", "host": "good.com" }, { "action": "deny", "cidr": "203.0.113.0/24" }] });
    https!(&provisional, ws(), "good.com", None);
    https!(&provisional, ws(), "evil.com", None);
    https!(&provisional, ws(), "good.com", Some(&["203.0.113.9"]));
    https!(&provisional, ws(), "good.com", Some(&["1.1.1.1"]));
    let star = json!({ "rules": [{ "action": "deny", "host": "*" }, { "action": "allow", "host": "never.example" }] });
    https!(&star, ws(), "evil.com", Some(&["1.1.1.1"]));
    https!(&star, ws(), "1.1.1.1", None);
    https!(&star, ws(), "never.example", None);
    let star_443 =
        json!({ "default": "deny", "rules": [{ "action": "allow", "host": "*", "ports": [443] }] });
    https!(&star_443, ws(), "any.example", Some(&["1.1.1.1"]));
    cases.push(case(
        &star_443,
        ws(),
        "any.example",
        80,
        "http",
        Some(&["1.1.1.1"]),
    ));
    let six = json!({ "rules": [{ "action": "deny", "cidr": "8.8.8.0/24" }] });
    https!(&six, ws(), "2002:808:808::1", None);
    https!(&six, ws(), "::8.8.8.8", None);
    https!(&six, ws(), "name.example", Some(&["2002:808:801::"]));
    https!(&six, ws(), "name.example", Some(&["::1"]));
    let mapped = json!({ "rules": [{ "action": "deny", "cidr": "::ffff:203.0.113.0/120" }] });
    https!(&mapped, ws(), "x.example", Some(&["203.0.113.7"]));
    https!(&mapped, ws(), "x.example", Some(&["::ffff:203.0.113.7"]));
    https!(&mapped, ws(), "x.example", Some(&["203.0.114.7"]));
    // Node's BlockList checks an IPv4 address against an IPv6 range as
    // `::ffff:a.b.c.d`: `::/0` and `::ffff:0:0/96`-wide ranges cover IPv4.
    let any6 = json!({ "rules": [{ "action": "deny", "cidr": "::/0" }, { "action": "deny", "cidr": "2002::/16" }] });
    https!(&any6, ws(), "x.example", Some(&["1.2.3.4"]));
    https!(&any6, ws(), "x.example", Some(&["2001:db8::1"]));
    let narrow6 = json!({ "default": "deny", "rules": [{ "action": "allow", "cidr": "2001:db8::/32" }, { "action": "allow", "cidr": "::/80" }] });
    https!(&narrow6, ws(), "x.example", Some(&["2001:db8::1"]));
    https!(&narrow6, ws(), "x.example", Some(&["2001:db9::1"]));
    https!(&narrow6, ws(), "x.example", Some(&["1.2.3.4"]));
    let scopes = json!({
        "default": "allow",
        "rules": [{ "action": "deny", "host": "blocked.example" }],
        "tools": { "shell": { "default": "deny", "rules": [{ "action": "allow", "host": "registry.npmjs.org" }] } },
        "roles": {
            "research": { "default": "allow", "rules": [{ "action": "deny", "host": "*.social.example" }] },
            "coding": { "default": "deny" },
        },
    });
    for (subject, host) in [
        (json!({ "tool": "shell" }), "registry.npmjs.org"),
        (json!({ "tool": "shell" }), "pypi.org"),
        (json!({ "tool": "shell", "role": "research" }), "pypi.org"),
        (
            json!({ "tool": "websearch", "role": "research" }),
            "x.social.example",
        ),
        (json!({ "tool": "websearch", "role": "coding" }), "pypi.org"),
        (
            json!({ "tool": "websearch", "role": "research" }),
            "pypi.org",
        ),
        (
            json!({ "tool": "websearch", "role": "constructor" }),
            "pypi.org",
        ),
        (
            json!({ "tool": "websearch", "role": "" }),
            "blocked.example",
        ),
        // A spawn chain: allowed only when every role allows.
        (
            json!({ "tool": "websearch", "role": "research", "roles": ["coding"] }),
            "pypi.org",
        ),
        (
            json!({ "tool": "websearch", "role": "coding", "roles": ["research"] }),
            "pypi.org",
        ),
        (
            json!({ "tool": "websearch", "role": "research", "roles": ["research", "nobody"] }),
            "x.social.example",
        ),
        (json!({}), "blocked.example"),
    ] {
        https!(&scopes, subject.clone(), host, Some(addr));
        https!(&scopes, subject, host, None);
    }
    let chain = json!({ "rules": [{ "action": "deny", "cidr": "203.0.113.0/24" }], "roles": { "a": { "rules": [{ "action": "allow", "host": "x.example" }] }, "b": { "default": "allow" } } });
    https!(
        &chain,
        json!({ "tool": "t", "role": "b", "roles": ["a"] }),
        "x.example",
        None,
    );
    let global_wins = json!({ "rules": [{ "action": "deny", "host": "x.example" }], "tools": { "shell": { "rules": [{ "action": "allow", "host": "x.example" }] } } });
    https!(
        &global_wins,
        json!({ "tool": "shell" }),
        "x.example",
        Some(addr),
    );
    let schemes = json!({ "default": "deny", "rules": [
        { "action": "allow", "host": "git.example", "schemes": ["ssh"], "ports": [22, 2222] },
        { "action": "deny", "host": "*.example", "schemes": ["http", "https"], "note": "" },
    ] });
    cases.push(case(
        &schemes,
        json!({ "tool": "git" }),
        "git.example",
        22,
        "ssh",
        None,
    ));
    cases.push(case(
        &schemes,
        json!({ "tool": "git" }),
        "git.example",
        2222,
        "ssh",
        None,
    ));
    cases.push(case(
        &schemes,
        json!({ "tool": "git" }),
        "git.example",
        2200,
        "ssh",
        None,
    ));
    cases.push(case(
        &schemes,
        json!({ "tool": "git" }),
        "git.example",
        443,
        "https",
        None,
    ));
    let empty = json!({});
    https!(&empty, ws(), "user@host", None);
    cases.push(case(&empty, ws(), "example.com", 0, "https", None));
    cases.push(case(&empty, ws(), "example.com", 65536, "https", None));
    cases.push(case(&empty, ws(), "example.com", 65535, "https", None));
    https!(&empty, ws(), "example.com", Some(&["not-an-ip"]));
    https!(
        &empty,
        ws(),
        "example.com",
        Some(&["1.2.3.4", "fe80::1%eth0"]),
    );
    https!(&empty, ws(), "example.com", None);
    https!(&empty, ws(), "", None);

    let hosts = [
        "EXAMPLE.COM",
        "example.com.",
        "example.com..",
        "bücher.example",
        "ex%41mple.com",
        "example。com",
        "ＥＸＡＭＰＬＥ.com",
        "0x08080808",
        "134744072",
        "0177.0.0.1",
        "1.2.3",
        "192.168.0.1.",
        "[2001:4860:4860:0:0:0:0:8888]",
        "2001:4860:4860::8888",
        "::FFFF:808:808",
        "[::1]",
        "user@example.com",
        "example.com/path",
        "exa mple.com",
        "fe80::1%eth0",
        "example.com:80",
        "a..b.com",
        ".a.com",
        "\u{feff}a.com\u{a0}",
        "%2e",
        "[",
        "",
        "xn--bcher-kva.example",
        "a_b.example",
        "1e100.example",
    ];
    let addresses = [
        "::ffff:8.8.8.8",
        "[::FFFF:808:808]",
        "::1",
        "::8.8.8.8",
        "::0.0.0.5",
        "2002:808:801::",
        "2001:db8::1",
        "8.8.8.8",
        "not-an-ip",
    ];
    json!({ "cases": cases, "hosts": hosts, "addresses": addresses })
}

fn rust_side(corpus: &Value) -> Value {
    let decisions: Vec<Value> = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let policy: EgressPolicy = serde_json::from_value(c["policy"].clone()).unwrap();
            let s = &c["subject"];
            let subject = EgressSubject {
                tool: s["tool"].as_str().map(str::to_owned),
                role: s["role"].as_str().map(str::to_owned),
                roles: s["roles"]
                    .as_array()
                    .map(|r| {
                        r.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            let t = &c["target"];
            let target = EgressTarget {
                host: t["host"].as_str().unwrap().to_owned(),
                port: u32::try_from(t["port"].as_u64().unwrap()).unwrap(),
                scheme: match t["scheme"].as_str().unwrap() {
                    "http" => "http",
                    "ssh" => "ssh",
                    _ => "https",
                },
            };
            let resolved: Option<Vec<String>> = c["resolved"]
                .as_array()
                .map(|r| r.iter().map(|v| v.as_str().unwrap().to_owned()).collect());
            serde_json::to_value(evaluate_egress(
                &policy,
                &subject,
                &target,
                resolved.as_deref(),
            ))
            .unwrap()
        })
        .collect();
    let strings = |k: &str, f: fn(&str) -> Option<String>| -> Value {
        corpus[k]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| json!(f(v.as_str().unwrap())))
            .collect()
    };
    json!({
        "decisions": decisions,
        "hosts": strings("hosts", canonical_host),
        "addresses": strings("addresses", canonical_address),
    })
}

fn peer(mode: &str, input: &Value, database: Option<&str>) -> Value {
    let root = common::node_reference();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    cmd.arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/egress-policy-peer.ts"))
        .arg(mode)
        .arg(input.to_string())
        .current_dir(&root)
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal");
    if let Some(url) = database {
        cmd.env("STORAGE_MODE", "external").env("DATABASE_URL", url);
    }
    let out = cmd
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "egress policy peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/egress-policy.json (record with RECORD_EGRESS_POLICY_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_same(got: &Value, want: &Value, corpus: &Value, what: &str) {
    for (k, inputs) in [
        ("decisions", "cases"),
        ("hosts", "hosts"),
        ("addresses", "addresses"),
    ] {
        let (g, w) = (got[k].as_array().unwrap(), want[k].as_array().unwrap());
        assert_eq!(g.len(), w.len(), "{k} counts differ from {what}");
        for (i, input) in corpus[inputs].as_array().unwrap().iter().enumerate() {
            assert_eq!(g[i], w[i], "{k} {i} differs from {what}: {input}");
        }
    }
}

/// Node and Rust decide alike; Node's side is still the fixture.
#[test]
fn rust_matches_node() {
    let corpus = corpus();
    let node = peer("eval", &corpus, None);
    assert_same(&rust_side(&corpus), &node, &corpus, "Node");
    if std::env::var_os("RECORD_EGRESS_POLICY_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        node,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

#[test]
fn spawn_role_metadata_keeps_order_and_drops_only_non_strings() {
    for value in [
        Value::Null,
        json!(false),
        json!(7),
        json!("operator"),
        json!({}),
    ] {
        let metadata = json!({ "egressRoleChain": value });
        assert!(egress_role_chain(metadata.as_object().unwrap()).is_empty());
    }
    assert!(egress_role_chain(&serde_json::Map::new()).is_empty());
    let metadata = json!({
        "egressRoleChain": ["root", null, "worker", 1, false, {}, [], "root", "", "审阅者"]
    });
    assert_eq!(
        egress_role_chain(metadata.as_object().unwrap()),
        ["root", "worker", "root", "", "审阅者"]
    );
    // Parsing one context must not retain roles from an earlier context.
    assert!(egress_role_chain(json!({ "egressRoleChain": [] }).as_object().unwrap()).is_empty());
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let corpus = corpus();
    assert_same(&rust_side(&corpus), &recorded(), &corpus, "the fixture");
}

/// ECMAScript whitespace differs from Unicode `White_Space`. Keep both host
/// parsing and decisions equal, including characters IDNA rejects or removes.
#[test]
fn unicode_host_boundaries_match_node() {
    let mut hosts = Vec::new();
    for c in [
        '\u{85}', '\u{a0}', '\u{1680}', '\u{180e}', '\u{200b}', '\u{2028}', '\u{2029}', '\u{feff}',
    ] {
        hosts.push(format!("{c}example.com{c}"));
        hosts.push(format!("ex{c}ample.com"));
    }
    let mut cases = Vec::new();
    for policy in [
        json!({}),
        json!({"rules": [{"action": "deny", "host": "example.com"}]}),
        json!({"default": "deny", "rules": [{"action": "allow", "host": "example.com"}]}),
    ] {
        for host in &hosts {
            cases.push(case(
                &policy,
                json!({"tool": "git"}),
                host,
                443,
                "https",
                None,
            ));
        }
    }
    let corpus = json!({"cases": cases, "hosts": hosts, "addresses": []});
    assert_same(
        &rust_side(&corpus),
        &peer("eval", &corpus, None),
        &corpus,
        "Node Unicode boundaries",
    );
}

#[test]
fn precheck_refuses_before_dns_and_uses_context_role() {
    let policy = serde_json::from_value(json!({
        "roles": {"restricted": {"default": "deny"}}
    }))
    .unwrap();
    let judge = PolicyJudge::active(policy, "git", "git", None)
        .unwrap()
        .with_resolver(Box::new(|_| panic!("name refusal must not resolve DNS")));
    let ctx = ToolContext {
        role: "restricted".into(),
        ..ToolContext::default()
    };
    let target = EgressTarget {
        host: "example.com".into(),
        port: 443,
        scheme: "https",
    };
    let refusal = judge.refuses(&ctx, &target).unwrap();
    assert_eq!(refusal.host, "example.com");
    assert_eq!(refusal.rule, "role restricted default (deny)");
    assert_eq!(judge.role(&ctx).as_deref(), Some("restricted"));
}

#[test]
fn dns_results_cannot_hide_denied_or_malformed_addresses() {
    let policy: EgressPolicy = serde_json::from_value(json!({
        "rules": [{"action": "deny", "cidr": "203.0.113.0/24"}]
    }))
    .unwrap();
    let target = EgressTarget {
        host: "example.com".into(),
        port: 443,
        scheme: "https",
    };
    for (addresses, denied) in [
        (vec!["198.51.100.1"], false),
        (vec!["198.51.100.1", "203.0.113.255"], true),
        (vec!["203.0.113.0", "198.51.100.1"], true),
        (vec!["::ffff:203.0.113.1"], true),
        (vec!["198.51.100.1", "not-an-address"], true),
    ] {
        let addresses = addresses.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let judge = PolicyJudge::active(policy.clone(), "git", "git", None)
            .unwrap()
            .with_resolver(Box::new(move |_| Some(addresses.clone())));
        assert_eq!(
            judge.refuses(&ToolContext::default(), &target).is_some(),
            denied
        );
    }
}

#[test]
fn port_boundaries_and_literal_hosts_do_not_trust_dns() {
    let policy: EgressPolicy = serde_json::from_value(json!({
        "default": "deny", "rules": [{"action": "allow", "cidr": "203.0.113.0/24"}]
    }))
    .unwrap();
    for (port, allowed) in [(0, false), (1, true), (65535, true), (65536, false)] {
        let target = EgressTarget {
            host: "203.0.113.255".into(),
            port,
            scheme: "https",
        };
        let resolved = vec!["198.51.100.1".into()];
        let decision =
            evaluate_egress(&policy, &EgressSubject::default(), &target, Some(&resolved));
        assert_eq!(decision.allowed, allowed, "port {port}");
        assert!(!decision.provisional);
    }
}

/// Observational benchmark: assert decisions, never a wall-clock threshold.
#[test]
fn benchmark_isolated_policy_evaluations() {
    let policy: EgressPolicy = serde_json::from_value(json!({
        "default": "deny", "rules": [{"action": "allow", "host": "example.com"}]
    }))
    .unwrap();
    let target = EgressTarget {
        host: "example.com".into(),
        port: 443,
        scheme: "https",
    };
    let subject = EgressSubject::default();
    let started = Instant::now();
    for _ in 0..1000 {
        assert!(std::hint::black_box(evaluate_egress(&policy, &subject, &target, None)).allowed);
    }
    eprintln!("1000 isolated policy evaluations: {:?}", started.elapsed());
}

const USER: &str = "11111111-1111-4111-8111-111111111111";
const SESSION: &str = "22222222-2222-4222-8222-222222222222";

fn refusals() -> Vec<Value> {
    let deny_host =
        json!({ "rules": [{ "action": "deny", "host": "denied.example", "note": "no" }] });
    let deny_range = json!({ "rules": [{ "action": "deny", "cidr": "203.0.113.0/24" }] });
    let subject = json!({ "tool": "git", "role": "coding", "userId": USER, "sessionId": SESSION });
    vec![
        json!({ "policy": deny_host, "subject": subject, "url": "https://Denied.Example/r.git" }),
        json!({ "policy": deny_host, "subject": subject, "url": "git://x.example/r" }),
        json!({ "policy": deny_range, "subject": subject, "url": "ssh://git@resolves.example:2222/r", "resolved": ["203.0.113.4"] }),
        json!({ "policy": deny_range, "subject": { "tool": "git" }, "url": "https://203.0.113.9/r.git" }),
        // An ancestor's role refuses what the agent's own role allows
        // (`egressRoleChain`, item 7f62d278).
        json!({
            "policy": { "roles": { "general": { "rules": [{ "action": "deny", "host": "chain.example" }] } } },
            "subject": { "tool": "git", "role": "coding", "roles": ["general"], "userId": USER, "sessionId": SESSION },
            "url": "https://chain.example/r.git",
        }),
    ]
}

async fn audit_rows(db: &PgPool) -> Vec<Value> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT json_build_object('userId', user_id, 'action', action::text, 'resourceType', resource_type,
                'resourceId', resource_id, 'sessionId', session_id::text, 'details', details)::text
         FROM audit_log WHERE resource_type = 'egress' ORDER BY resource_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(v,)| serde_json::from_str(&v).unwrap())
        .collect()
}

async fn wait_for_rows(db: &PgPool, n: usize) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let rows = audit_rows(db).await;
        if rows.len() >= n || Instant::now() > deadline {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Rust's refusals of git remotes give Node's messages and write the audit
/// rows Node writes (`reportEgressDenial`: `permission_denied` on `egress`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_writes_the_audit_row_node_writes() {
    let (_pg, url, db) = common::start_pg().await;
    let refusals = refusals();
    let node_messages = peer("audit", &Value::Array(refusals.clone()), Some(&url));
    let node_rows = audit_rows(&db).await;
    sqlx::query("DELETE FROM audit_log")
        .execute(&db)
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mut rust_messages = Vec::new();
    for r in &refusals {
        let policy: EgressPolicy = serde_json::from_value(r["policy"].clone()).unwrap();
        let resolved: Option<Vec<String>> = r["resolved"]
            .as_array()
            .map(|a| a.iter().map(|v| v.as_str().unwrap().to_owned()).collect());
        let judge = PolicyJudge::active(policy, "git", "git", Some(db.clone()))
            .unwrap()
            .with_resolver(Box::new(move |_| resolved.clone()));
        let s = &r["subject"];
        let ctx = ToolContext {
            user_id: s["userId"].as_str().unwrap_or_default().into(),
            session_id: s["sessionId"].as_str().unwrap_or_default().into(),
            role: s["role"].as_str().unwrap_or_default().into(),
            egress_role_chain: s
                .as_object()
                .map(|o| {
                    let metadata = Map::from_iter([(
                        "egressRoleChain".to_owned(),
                        o.get("roles").cloned().unwrap_or_default(),
                    )]);
                    egress_role_chain(&metadata)
                })
                .unwrap_or_default(),
            ..ToolContext::default()
        };
        let mut args = Map::new();
        args.insert("url".into(), r["url"].clone());
        args.insert("path".into(), json!(dir.path().join("c").to_string_lossy()));
        let answer = match call(&Git::with_egress(Arc::new(judge)), "clone", &args, &ctx) {
            Err(ToolError::Failed(m) | ToolError::NotExecuted(m))
                if m.contains("egress policy") =>
            {
                json!(m)
            }
            _ => json!("allowed"),
        };
        rust_messages.push(answer);
    }
    assert_eq!(Value::Array(rust_messages), node_messages);
    let want = node_rows.len();
    assert_eq!(want, 5, "Node wrote one row per refusal: {node_rows:?}");
    let rust_rows = wait_for_rows(&db, want).await;
    assert_eq!(rust_rows, node_rows);
}

/// Intentional deviation (known-issue candidate, item 6fac04c9): a tool call
/// over `/api/tools` has the session id `''`. Node passes it on as the audit
/// row's `session_id` (`'' ?? null`), the uuid insert fails and the refusal
/// is lost from the audit log; Rust writes the row with no session. This is
/// why the `shell-native` scenario refuses through the private-address guard
/// (no audit row on either side), not through a policy deny.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_session_refusal_is_audited_where_node_loses_it() {
    let (_pg, url, db) = common::start_pg().await;
    let refusal = json!({
        "policy": { "rules": [{ "action": "deny", "host": "denied.example" }] },
        "subject": { "tool": "git", "userId": USER, "sessionId": "" },
        "url": "https://denied.example/r.git",
    });
    let node_messages = peer("audit", &json!([refusal.clone()]), Some(&url));
    assert!(
        audit_rows(&db).await.is_empty(),
        "Node now audits an empty-session refusal: drop this deviation"
    );

    let policy: EgressPolicy = serde_json::from_value(refusal["policy"].clone()).unwrap();
    let judge = PolicyJudge::active(policy, "git", "git", Some(db.clone())).unwrap();
    let ctx = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let mut args = Map::new();
    args.insert("url".into(), refusal["url"].clone());
    args.insert("path".into(), json!(dir.path().join("c").to_string_lossy()));
    let answer = match call(&Git::with_egress(Arc::new(judge)), "clone", &args, &ctx) {
        Err(ToolError::Failed(m) | ToolError::NotExecuted(m)) => json!(m),
        other => panic!("not refused: {other:?}"),
    };
    assert_eq!(json!([answer]), node_messages);
    let rows = wait_for_rows(&db, 1).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["sessionId"], Value::Null);
    assert_eq!(rows[0]["resourceId"], "denied.example:443");
    assert_eq!(rows[0]["userId"], USER);
}
