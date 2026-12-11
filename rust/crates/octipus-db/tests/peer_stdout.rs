//! Node parity peers must not exit before their stdout has drained.
//!
//! Under a full workspace run the per-user pipe quota is exhausted and the
//! kernel gives new pipes 8 KiB. `console.log(big); process.exit(0)` then
//! writes 8192 bytes, queues the rest and exits, so the Rust side parses a
//! truncated JSON line ("EOF while parsing … column 8192"). Peers exit with
//! `process.stdout.write('', () => process.exit(0))` instead.

use std::path::Path;

#[test]
fn peers_drain_stdout_before_exiting() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut offenders = Vec::new();
    for krate in std::fs::read_dir(&crates).unwrap() {
        let tests = krate.unwrap().path().join("tests");
        let Ok(entries) = std::fs::read_dir(&tests) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let ext = path.extension().and_then(|e| e.to_str());
            if !name.contains("peer") || !matches!(ext, Some("ts" | "mjs")) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = text.lines().map(str::trim).collect();
            for (i, line) in lines.iter().enumerate() {
                // A bare exit is fine only right after an explicit drain.
                let drained = i > 0 && lines[i - 1].contains("process.stdout.write('',");
                if *line == "process.exit(0);" && !drained {
                    offenders.push(format!("{}:{}", path.display(), i + 1));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "bare process.exit(0) after output: {offenders:?}"
    );
}
