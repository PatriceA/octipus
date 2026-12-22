//! Regression for Node parity peers exiting before asynchronous stdout drains.
//! Run the real egress peer with writes deferred by one event-loop turn, so
//! truncation is reproducible without host load, sleeps, or a timing threshold.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::process::{Command, Output};
use std::time::Instant;

use serde_json::{Value, json};

fn peer(input: &str) -> Output {
    let root = node_reference();
    Command::new("node")
        .args(["--import", "tsx", "--import"])
        .arg(root.join("scripts/md-loader.mjs"))
        .args(["--input-type=module", "--eval"])
        .arg(
            r"
import { pathToFileURL } from 'node:url';
const mode = process.argv[1];
const count = mode === 'large' ? 16384 : 0;
const corpus = {
  cases: [],
  hosts: Array.from({ length: count }, (_, i) => i % 2 ? 'bücher.example' : 'EXAMPLE.COM.'),
  addresses: [],
};
const input = mode === 'invalid' ? '{invalid' : JSON.stringify(corpus);
const peer = pathToFileURL(`${process.cwd()}/rust/crates/octipus-tools/tests/egress-policy-peer.ts`);
process.argv = [process.execPath, peer.pathname, 'eval', input];
const write = process.stdout.write.bind(process.stdout);
process.stdout.write = (...args) => {
  setImmediate(() => write(...args));
  return false;
};
await import(peer.href);
",
        )
        .arg(input)
        .current_dir(&root)
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .output()
        .expect("Node and repository tsx dependencies are required")
}

#[test]
fn peer_flushes_empty_and_large_unicode_json_before_exit() {
    for mode in ["empty", "large"] {
        let started = Instant::now();
        let output = peer(mode);
        assert!(
            output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.last(), Some(&b'\n'));
        assert_eq!(String::from_utf8_lossy(&output.stdout).lines().count(), 1);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let expected_hosts: Vec<_> = (0..if mode == "large" { 16384 } else { 0 })
            .map(|i| {
                if i % 2 == 0 {
                    "example.com"
                } else {
                    "xn--bcher-kva.example"
                }
            })
            .collect();
        assert_eq!(
            value,
            json!({"decisions": [], "hosts": expected_hosts, "addresses": []})
        );
        if mode == "large" {
            assert!(output.stdout.len() > 262_144);
        }
        eprintln!(
            "{mode}: {} stdout bytes, {:?} (observational benchmark)",
            output.stdout.len(),
            started.elapsed()
        );
    }
}

#[test]
fn peer_rejects_invalid_json_without_success_output() {
    let output = peer("invalid");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("SyntaxError"));
}
