//! A wasm plugin builds to the same bytes every time (plan §5a: the store
//! rebuilds a submitted package and compares it with what was signed): two
//! clean builds of the Reader into separate target directories.
#![allow(clippy::unwrap_used)] // test helpers outside #[test] fns

use crate::common;

use octipus_plugins::build::build;
use sha2::{Digest, Sha256};

#[test]
fn two_clean_builds_are_byte_identical() {
    let dir = common::workspace().join("plugins/reader");
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let first = std::fs::read(build(&dir, "reader", a.path()).unwrap()).unwrap();
    let second = std::fs::read(build(&dir, "reader", b.path()).unwrap()).unwrap();
    assert!(first.len() > 1000);
    assert_eq!(
        Sha256::digest(&first),
        Sha256::digest(&second),
        "two builds differ"
    );
    // No absolute build path leaks into the artefact.
    let home = std::env::var("HOME").unwrap();
    for leak in [dir.to_string_lossy().as_ref(), home.as_str()] {
        assert!(
            !first.windows(leak.len()).any(|w| w == leak.as_bytes()),
            "{leak} is in the binary"
        );
    }
}
