//! Client message validation parity: a corpus generated from the 26
//! client → server schemas of `contract/ws-messages.schema.json` (a valid
//! full and minimal message of each type, and for every field: removal, each
//! wrong JSON type, length, enum, format, integer and array-size boundaries,
//! unknown keys, and pairs of bad fields for the first-issue order) runs
//! through Node's `parseClientMessage` (`tests/gateway_protocol_peer.ts`) and
//! through `octipus_api::gateway::protocol`. Accept/reject, the
//! `INVALID_MESSAGE` text and the parsed message must be equal.
//! `gateway_protocol_fixture.json` is Node's answer, recorded with
//! `RECORD_GATEWAY_PROTOCOL_FIXTURE=1`; it keeps the check alive once src/ is
//! gone.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;

use common::{node_command, repo_root};
use octipus_api::gateway::protocol::{CLIENT_MESSAGE_TYPES, parse_client_message};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const U: &str = "123e4567-e89b-12d3-a456-426614174000";

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/gateway_protocol_fixture.json")
}

fn contract() -> Value {
    let text =
        std::fs::read_to_string(repo_root().join("contract/ws-messages.schema.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn is_record(s: &Value) -> bool {
    s.get("propertyNames").is_some() && s.get("properties").is_none()
}

/// A valid value of `s`; `full` also fills optional properties.
fn valid(s: &Value, full: bool) -> Value {
    if let Some(c) = s.get("const") {
        return c.clone();
    }
    if let Some(e) = s.get("enum") {
        return e[0].clone();
    }
    if let Some(any) = s.get("anyOf") {
        return valid(&any[0], full);
    }
    match s["type"].as_str() {
        Some("string") => {
            if s.get("format").is_some_and(|f| f == "uuid") {
                return json!(U);
            }
            match s.get("pattern").and_then(Value::as_str) {
                Some(p) if p.contains("A-Za-z0-9+/") => return json!("QUJD"),
                Some(p) if p.starts_with("^[a-z]+:") => return json!("artifact:abc"),
                _ => {}
            }
            let min = s["minLength"].as_u64().unwrap_or(1).max(1);
            json!("a".repeat(usize::try_from(min).unwrap()))
        }
        Some("boolean") => json!(true),
        Some("integer" | "number") => json!(1),
        Some("array") => json!([valid(&s["items"], full)]),
        Some("object") if is_record(s) => match s["additionalProperties"].get("type") {
            Some(_) => json!({"k": "v"}),
            None => json!({"k": 1}),
        },
        Some("object") => {
            let required: Vec<&str> = s["required"]
                .as_array()
                .map(|r| r.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut out = Map::new();
            for (k, p) in s["properties"].as_object().unwrap() {
                if full || required.contains(&k.as_str()) {
                    out.insert(k.clone(), valid(p, full));
                }
            }
            Value::Object(out)
        }
        other => panic!("schema type {other:?}"),
    }
}

/// Bad replacements of a value of `s`.
fn bad(s: &Value) -> Vec<Value> {
    let mut out = vec![
        json!(null),
        json!(5),
        json!(1.5),
        json!("x"),
        json!(""),
        json!(true),
        json!([]),
        json!({}),
    ];
    if s.get("enum").is_some() {
        out.push(json!("nope"));
    }
    let len = |key: &str| {
        s.get(key)
            .and_then(Value::as_u64)
            .map(|n| usize::try_from(n).unwrap())
    };
    if s["type"] == "string" {
        if let Some(max) = len("maxLength").filter(|m| *m <= 300_000) {
            out.push(json!("a".repeat(max + 1)));
            out.push(json!("😀".repeat(max)));
            out.push(json!("😀".repeat(max + 1)));
        }
        if let Some(min) = len("minLength").filter(|m| *m > 0) {
            out.push(json!("a".repeat(min - 1)));
        }
        out.push(json!("not-a-uuid"));
        out.push(json!("123e4567-e89b-02d3-a456-426614174000"));
        out.push(json!("123E4567-E89B-12D3-A456-426614174000"));
        out.push(json!("00000000-0000-0000-0000-000000000000"));
        out.push(json!("a=b"));
        out.push(json!("QUJD==="));
        out.push(json!("Ab:x"));
        out.push(json!(format!("ab:{}", "x".repeat(129))));
    }
    if s["type"] == "integer" {
        out.extend([json!(-1), json!(1_000_001), json!(-1.5)]);
    }
    if s["type"] == "array"
        && let Some(max) = len("maxItems").filter(|m| *m <= 60)
    {
        out.push(Value::Array(vec![valid(&s["items"], false); max + 1]));
        let mut over = vec![valid(&s["items"], false); max + 1];
        over[max] = json!(7);
        out.push(Value::Array(over));
    }
    if s.get("anyOf").is_some() {
        out.extend([json!(0), json!(4), json!(4.0), json!(5), json!("1")]);
    }
    out
}

/// Every mutation below `value` (schema `s`) at `path`.
fn mutate(
    s: &Value,
    value: &Value,
    path: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, Option<Value>)>,
) {
    if path.len() > 6 {
        return;
    }
    match s["type"].as_str() {
        Some("object") if !is_record(s) => {
            let props = s["properties"].as_object().unwrap();
            let required: Vec<&str> = s["required"]
                .as_array()
                .map(|r| r.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            for (k, p) in props {
                path.push(k.clone());
                if required.contains(&k.as_str()) && k != "type" {
                    out.push((path.clone(), None));
                }
                if k != "type" || path.len() > 1 {
                    for b in bad(p) {
                        out.push((path.clone(), Some(b)));
                    }
                }
                if let Some(v) = value.get(k) {
                    mutate(p, v, path, out);
                }
                path.pop();
            }
            path.push("zz".into());
            out.push((path.clone(), Some(json!(1))));
            path.pop();
        }
        Some("object") => {
            path.push("2".into());
            out.push((path.clone(), Some(json!(3))));
            path.pop();
            path.push("k".into());
            out.push((path.clone(), Some(json!(3))));
            path.pop();
        }
        Some("array") => {
            if let Some(first) = value.get(0) {
                path.push("0".into());
                for b in bad(&s["items"]) {
                    out.push((path.clone(), Some(b)));
                }
                mutate(&s["items"], first, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

/// `root` with `path` set to `to` (`None`: removed).
fn apply(root: &Value, path: &[String], to: Option<&Value>) -> Value {
    let mut root = root.clone();
    let mut cur = &mut root;
    for key in &path[..path.len() - 1] {
        cur = match cur {
            Value::Array(a) => &mut a[key.parse::<usize>().unwrap()],
            other => other
                .as_object_mut()
                .unwrap()
                .entry(key.clone())
                .or_insert(json!({})),
        };
    }
    let last = path.last().unwrap();
    match (cur, to) {
        (Value::Array(a), Some(v)) => a[last.parse::<usize>().unwrap()] = v.clone(),
        (Value::Object(m), Some(v)) => {
            m.insert(last.clone(), v.clone());
        }
        (Value::Object(m), None) => {
            m.shift_remove(last);
        }
        _ => {}
    }
    root
}

fn corpus() -> Vec<String> {
    let schema = contract();
    let messages = &schema["x-messages"]["clientToServer"];
    let mut frames: Vec<String> = [
        "", "{x", "null", "[]", "1", "\"x\"", "true", "{}", r#"{"type":5}"#, r#"{"type":"nope"}"#,
        r#"{"type":null}"#, r#"{"type":"ping","type":"auth"}"#, r#"{"type":"ping"} "#,
        r#"{"type":"subscribe","patterns":["a"],"patterns":[]}"#,
        r#"{"type":"command","name":"x","args":{"b":"1","2":"x","1":"y","a":"z"}}"#,
        r#"{"type":"command","name":"x","args":{"b":1,"2":2}}"#,
        r#"{"type":"room.post","roomId":"123e4567-e89b-12d3-a456-426614174000","content":"a","inlineUi":{"b":1,"a":2,"action":{"blockId":"123e4567-e89b-12d3-a456-426614174000","name":"a","componentId":"b","context":{}}}}"#,
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    for kind in CLIENT_MESSAGE_TYPES {
        let s = &messages[kind];
        assert!(s.is_object(), "contract lacks {kind}");
        let full = valid(s, true);
        let minimal = valid(s, false);
        frames.push(full.to_string());
        frames.push(minimal.to_string());
        for base in [&full, &minimal] {
            let mut muts = vec![];
            mutate(s, base, &mut vec![], &mut muts);
            for (path, to) in &muts {
                frames.push(apply(base, path, to.as_ref()).to_string());
            }
        }
        // Two bad top-level fields: which one zod names first.
        let keys: Vec<&String> = s["properties"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| *k != "type")
            .collect();
        for a in &keys {
            for b in &keys {
                if a != b {
                    let mut m = full.as_object().unwrap().clone();
                    m.insert((*a).clone(), json!(null));
                    m.insert((*b).clone(), json!(5));
                    frames.push(Value::Object(m).to_string());
                }
            }
        }
    }
    frames
}

fn digest(text: String) -> String {
    if text.len() <= 2000 {
        text
    } else {
        format!("sha256:{}", hex(&Sha256::digest(text.as_bytes())))
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn run_rust(frames: &[String]) -> Vec<Value> {
    frames
        .iter()
        .map(|raw| match parse_client_message(raw) {
            Ok(m) => json!({"ok": true, "message": digest(m.to_string())}),
            Err(e) => json!({"ok": false, "error": e}),
        })
        .collect()
}

fn node(frames: &[String]) -> Vec<Value> {
    let mut child = node_command(
        "postgres://unused@127.0.0.1:1/unused",
        &repo_root().join("rust/crates/octipus-api/tests/gateway_protocol_peer.ts"),
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let input = serde_json::to_string(frames).unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "gateway protocol peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("gateway_protocol_fixture.json (record with RECORD_GATEWAY_PROTOCOL_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_equal(got: &[Value], want: &[Value], frames: &[String], what: &str) {
    assert_eq!(got.len(), frames.len(), "{what} and corpus out of step");
    assert_eq!(want.len(), frames.len(), "{what} and corpus out of step");
    let mut diffs = vec![];
    for (i, frame) in frames.iter().enumerate() {
        if got[i] != want[i] {
            let mut shown = frame.clone();
            shown.truncate(300);
            diffs.push(format!(
                "#{i} {shown}\n  rust: {}\n  {what}: {}",
                got[i], want[i]
            ));
        }
    }
    assert!(
        diffs.is_empty(),
        "{} of {} frames differ:\n{}",
        diffs.len(),
        frames.len(),
        diffs
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// Node and Rust give equal answers; Node's answer is still the fixture.
#[test]
fn rust_matches_node() {
    let frames = corpus();
    let from_node = node(&frames);
    assert_equal(&run_rust(&frames), &from_node, &frames, "node");
    if std::env::var_os("RECORD_GATEWAY_PROTOCOL_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let frames = corpus();
    assert_equal(&run_rust(&frames), &recorded(), &frames, "fixture");
}

/// The corpus reaches every message type, accepted and refused.
#[test]
fn corpus_covers_all_26_types_both_ways() {
    let frames = corpus();
    let results = run_rust(&frames);
    for kind in CLIENT_MESSAGE_TYPES {
        let of_kind = |ok: bool| {
            frames.iter().zip(&results).any(|(f, r)| {
                r["ok"] == ok && serde_json::from_str::<Value>(f).is_ok_and(|v| v["type"] == kind)
            })
        };
        // `ping` has no field to get wrong (unknown keys are stripped).
        assert!(
            of_kind(true) && (kind == "ping" || of_kind(false)),
            "{kind}"
        );
    }
}
