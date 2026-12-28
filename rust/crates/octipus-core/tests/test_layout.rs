//! With `autotests = false` cargo no longer finds a new `tests/*.rs` file on
//! its own: it compiles only when the crate's tests/main.rs declares it.
#![allow(clippy::unwrap_used)]

use std::path::Path;

#[test]
fn every_test_file_is_a_module_of_its_crates_one_binary() {
    let rust = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut missing = Vec::new();
    for group in ["crates", "bin"] {
        for krate in std::fs::read_dir(rust.join(group)).unwrap() {
            let dir = krate.unwrap().path();
            let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
            if !manifest.contains("autotests = false") {
                continue;
            }
            let main = std::fs::read_to_string(dir.join("tests/main.rs")).unwrap();
            for file in std::fs::read_dir(dir.join("tests")).unwrap() {
                let name = file.unwrap().file_name().into_string().unwrap();
                let Some(module) = name.strip_suffix(".rs") else {
                    continue;
                };
                if module != "main" && !main.lines().any(|l| declares(l, module)) {
                    missing.push(dir.join("tests").join(&name));
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "not declared in tests/main.rs: {missing:?}"
    );
}

/// `mod x;`, `pub mod x;`, `pub(crate) mod x; // note`: whether the line declares `module`.
fn declares(line: &str, module: &str) -> bool {
    let line = line.split("//").next().unwrap().trim();
    let line = line.strip_prefix("pub").map_or(line, |rest| {
        rest.trim_start()
            .strip_prefix('(')
            .map_or(rest, |r| r.split_once(')').map_or(r, |(_, t)| t))
    });
    line.trim_start()
        .strip_prefix("mod ")
        .and_then(|r| r.trim().strip_suffix(';'))
        .is_some_and(|name| name.trim() == module)
}

#[test]
fn declarations_are_matched_tolerantly() {
    for line in [
        "mod a;",
        "pub mod a;",
        "pub(crate) mod a;",
        "  mod  a ; // x",
        "pub(super) mod a;",
    ] {
        assert!(declares(line, "a"), "{line}");
    }
    for line in ["mod ab;", "// mod a;", "use a;", "mod a {"] {
        assert!(!declares(line, "a"), "{line}");
    }
}
