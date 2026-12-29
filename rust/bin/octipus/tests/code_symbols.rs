//! The code of a repository is read by a process of its own, which is ended
//! when a file keeps it busy.

use std::time::{Duration, Instant};

use octipus_tools::repos::{index_repo_symbols, symbol_reader};

#[test]
fn a_file_that_keeps_the_parser_busy_is_skipped() {
    symbol_reader::read_with(env!("CARGO_BIN_EXE_octipus").into());
    let repo = tempfile::tempdir().unwrap();
    let file = |name: &str, text: &str| std::fs::write(repo.path().join(name), text).unwrap();
    file("a.rs", "pub fn first() {}");
    file("b.rs", &"*+return ".repeat(11_000));
    file("c.py", "def last():\n    pass\n");
    let start = Instant::now();
    let index = index_repo_symbols(repo.path().to_str().unwrap()).unwrap();
    let took = start.elapsed();
    assert!(took < Duration::from_secs(20), "{took:?}");
    assert_eq!(index["fileCount"], 2, "{index}");
    assert_eq!(index["skippedFiles"], 1);
    let names = |n: usize| index["files"][n]["symbols"][0]["name"].clone();
    assert_eq!((names(0), names(1)), ("first".into(), "last".into()));
}

/// An index of nothing would replace the one a repository has.
#[test]
fn without_the_program_there_is_no_index() {
    const APART: &str = "OCTIPUS_TEST_NO_PROGRAM";
    // The program is set once per process.
    if std::env::var_os(APART).is_none() {
        let name = "code_symbols::without_the_program_there_is_no_index";
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact"])
            .env(APART, "1")
            .status();
        assert!(run.unwrap().success());
        return;
    }
    symbol_reader::read_with("/nowhere/octipus".into());
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join("a.rs"), "pub fn first() {}").unwrap();
    assert!(index_repo_symbols(repo.path().to_str().unwrap()).is_none());
}
