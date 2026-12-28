//! Node's saved answers in `tests/fixtures/node-answers/`: one file per tool,
//! one entry per test case.
//!
//! They were recorded twice, with equal results, from the last commit that
//! carried the Node backend (`1375058221fc9d4b766ced6450cf7d1bac20226f`) on
//! Node 26.15.1, and Rust gave the same answers live. They are now Octipus'
//! own expected answers: where Rust changes on purpose, edit the entry and say
//! why in its test. "The peer" in these tests is the program that ran Node's
//! side of a case.
#![allow(dead_code, clippy::unwrap_used)]

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};
use sha1::Digest as _;

/// The answer saved for case `key` in `<file>.json`.
pub fn saved(file: &str, key: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/node-answers")
        .join(format!("{file}.json"));
    let all: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    all.get(key)
        .unwrap_or_else(|| panic!("{} has no {key:?}", path.display()))
        .clone()
}

/// `v` as the saved answers hold it: `root` as `<root>`, a session folder's
/// date as `<date>`, and a text over 4,000 bytes as its size, SHA-1 and start.
pub fn stable(v: &Value, root: &str) -> Value {
    let date = regex::Regex::new(r"/sessions/\d{4}-\d\d-\d\d-").unwrap();
    let text = |s: &str| {
        date.replace_all(&s.replace(root, "<root>"), "/sessions/<date>-")
            .into_owned()
    };
    match v {
        Value::String(s) => {
            let s = text(s);
            if s.len() <= 4000 {
                return s.into();
            }
            let sha1 = sha1::Sha1::digest(s.as_bytes())
                .iter()
                .fold(String::new(), |mut hex, b| {
                    let _ = write!(hex, "{b:02x}");
                    hex
                });
            let start: String = s.chars().take(200).collect();
            json!({ "bytes": s.len(), "sha1": sha1, "start": start })
        }
        Value::Array(a) => a.iter().map(|x| stable(x, root)).collect(),
        Value::Object(o) => o.iter().map(|(k, x)| (text(k), stable(x, root))).collect(),
        other => other.clone(),
    }
}
