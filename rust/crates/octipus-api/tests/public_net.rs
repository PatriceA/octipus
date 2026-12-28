//! Cross-process ownership regression for 9d5f3d08. Needs host Docker.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const CHILD: &str = "OCTIPUS_PUBLIC_NET_TEST_CHILD";

// Closing stdin asks the child to drop its network, including on assertion
// failure. Wait before returning so teardown cannot outlive this test.
struct Owner(Child);

impl Drop for Owner {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        if let Err(error) = self.0.wait() {
            eprintln!("waiting for public-network owner: {error}");
        }
    }
}

fn exists(name: &str) -> bool {
    // A daemon failure must fail the test, not masquerade as successful cleanup.
    common::docker(&[
        "network",
        "ls",
        "--filter",
        &format!("name={name}"),
        "--format",
        "{{.Name}}",
    ])
    .lines()
    .any(|network| network == name)
}

#[test]
fn public_network_owners_are_isolated() {
    if let Some(ready) = std::env::var_os(CHILD) {
        let net = common::PublicNet::create(240);
        let ready = std::path::PathBuf::from(ready);
        let pending = ready.with_extension("pending");
        std::fs::write(&pending, format!("{} {}", net.name, net.gateway)).unwrap();
        std::fs::rename(pending, ready).unwrap();
        std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
        drop(net);
        return;
    }

    let work = tempfile::tempdir().unwrap();
    let ready = work.path().join("owner-ready");
    let first = common::PublicNet::create(240);
    let first_name = first.name.clone();
    let mut second = Owner(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &common::test_name(module_path!(), "public_network_owners_are_isolated"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, &ready)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_mins(2);
    while !ready.exists() {
        assert!(
            second.0.try_wait().unwrap().is_none(),
            "owner exited before ready"
        );
        assert!(Instant::now() < deadline, "owner not ready within 120 s");
        std::thread::sleep(Duration::from_millis(10));
    }
    let line = std::fs::read_to_string(ready).unwrap();
    let mut fields = line.split_whitespace();
    let second_name = fields.next().unwrap();
    let second_gateway = fields.next().unwrap();
    assert_ne!(first_name, second_name);
    assert_ne!(
        first.gateway.to_string(),
        second_gateway,
        "subnet fallback must isolate owners"
    );
    assert!(exists(&first_name));
    assert!(exists(second_name));

    drop(first);
    assert!(!exists(&first_name), "first owner's network leaked");
    assert!(exists(second_name), "first owner removed sibling's network");

    drop(second.0.stdin.take());
    assert!(second.0.wait().unwrap().success());
    assert!(!exists(second_name), "second owner's network leaked");
}
