//! The collaboration wire format against Yjs: documents, updates, admission
//! and text merges must read and answer as Node's Yjs and hub did (saved
//! answers, `fixtures/node-yjs-v1.json` included), so existing documents and
//! browsers keep working.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use octipus_collab::Document;
use serde_json::{Value, json};
use yrs::StateVector;
use yrs::updates::decoder::Decode;

fn fixtures() -> Value {
    serde_json::from_str(include_str!("fixtures/node-yjs-v1.json")).unwrap()
}

fn bytes(value: &Value) -> Vec<u8> {
    STANDARD
        .decode(value.as_str().expect("base64 string"))
        .expect("decode base64")
}

#[test]
fn admission_matches_node_on_hidden_content_and_plain_text() {
    let cases = saved::saved("wire", "admission");
    for case in cases.as_array().unwrap() {
        let problem = octipus_collab::wire::text_only_update_problem(&bytes(&case["update"]));
        assert_eq!(
            serde_json::to_value(problem).unwrap(),
            case["problem"],
            "{}",
            case["name"]
        );
    }
}

#[test]
fn text_merge_and_splices_match_node_on_repeated_lines_unicode_and_conflicts() {
    let bases = [
        "a\nb\nc\n",
        "one two three\n",
        "x\nx\nx\n",
        "🦀 🐙\nsecond\n",
        "",
    ];
    let mut cases = Vec::new();
    for base in bases {
        let variants = [
            base.to_owned(),
            format!("head\n{base}"),
            format!("{base}tail\n"),
            base.replacen('x', "y", 1),
            base.replacen('o', "O", 1),
            base.replacen('b', "B", 1),
            String::new(),
        ];
        for current in &variants {
            for next in &variants {
                cases.push(json!({"base":base, "current":current, "next":next}));
            }
        }
    }
    let mut random = 9376_u64;
    let mut draw = |bound: usize| {
        random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::from(random.to_le_bytes()[7]) % bound
    };
    for _ in 0..512 {
        let base: String = (0..12).map(|_| ['a', 'b', ' ', '\n'][draw(4)]).collect();
        let mut current = base.clone();
        let mut next = base.clone();
        for text in [&mut current, &mut next] {
            for _ in 0..3 {
                let at = draw(text.len() + 1);
                if at < text.len() && draw(2) == 0 {
                    text.remove(at);
                } else {
                    text.insert(at, ['a', 'b', ' ', '\n'][draw(4)]);
                }
            }
        }
        cases.push(json!({"base":base, "current":current, "next":next}));
    }
    for (base, current, next) in [
        ("one two three\n", "ONE two three\n", "one two THREE\n"),
        ("one two three\n", "one TWO three\n", "one too three\n"),
        ("a\u{85}b\n", "A\u{85}b\n", "a\u{85}B\n"),
        ("a\u{feff}b\n", "A\u{feff}b\n", "a\u{feff}B\n"),
        ("🦀 🐙\n", "🦞 🐙\n", "🦀 🦐\n"),
    ] {
        cases.push(json!({"base":base, "current":current, "next":next}));
    }
    let expected = saved::saved("wire", "merge");
    assert_eq!(expected.as_array().unwrap().len(), cases.len());
    for (input, output) in cases.iter().zip(expected.as_array().unwrap()) {
        let base = input["base"].as_str().unwrap();
        let current = input["current"].as_str().unwrap();
        let next = input["next"].as_str().unwrap();
        let merged = octipus_collab::text_merge::merge3(base, current, next);
        assert_eq!(json!(merged), output["merged"], "{input}");
        let edits = octipus_collab::text_merge::text_edits(current, next).unwrap();
        let actual: Vec<Value> = edits
            .iter()
            .map(|e| json!({"index":e.index,"remove":e.remove,"insert":e.insert}))
            .collect();
        assert_eq!(json!(actual), output["edits"], "{input}");
    }
}

#[test]
fn updates_arriving_last_first_merge_as_in_node() {
    let fixtures = fixtures();
    let mut rust = Document::new("");
    rust.apply_update(&bytes(&fixtures["seed"]["state"]))
        .unwrap();
    for key in ["second", "concurrent", "first"] {
        rust.apply_update(&bytes(&fixtures[key])).unwrap();
    }
    assert_eq!(rust.body(), fixtures["merged"]["body"].as_str().unwrap());
    assert_eq!(
        StateVector::decode_v1(&rust.state_vector()).unwrap(),
        StateVector::decode_v1(&bytes(&fixtures["merged"]["vector"])).unwrap(),
    );
}

#[test]
fn node_seed_is_read_and_written_back_as_node_read_it() {
    let fixtures = fixtures();
    let mut rust = Document::new("");
    rust.apply_update(&bytes(&fixtures["seed"]["state"]))
        .expect("Node seed");
    assert_eq!(rust.body(), fixtures["seed"]["body"].as_str().unwrap());
    // Node read exactly these bytes.
    let node = saved::saved("wire", "state Node read");
    assert_eq!(rust.state(), bytes(&node["state"]));
    assert_eq!(node["body"], fixtures["seed"]["body"]);
    assert_eq!(bytes(&node["vector"]), rust.state_vector());
}

#[test]
fn node_concurrent_updates_converge_in_both_arrival_orders_and_replay_is_idempotent() {
    let fixtures = fixtures();
    for order in [
        ["first", "second", "concurrent"],
        ["concurrent", "second", "first"],
    ] {
        let mut rust = Document::new("");
        rust.apply_update(&bytes(&fixtures["seed"]["state"]))
            .expect("seed");
        for name in order {
            rust.apply_update(&bytes(&fixtures[name]))
                .expect("peer update");
        }
        assert_eq!(rust.body(), fixtures["merged"]["body"].as_str().unwrap());
        for name in order {
            rust.apply_update(&bytes(&fixtures[name]))
                .expect("duplicate");
        }
        assert_eq!(rust.body(), fixtures["merged"]["body"].as_str().unwrap());
        assert_eq!(
            StateVector::decode_v1(&rust.state_vector()).unwrap(),
            StateVector::decode_v1(&bytes(&fixtures["merged"]["vector"])).unwrap(),
        );
    }
}

#[test]
fn pending_node_update_waits_for_missing_predecessor() {
    let fixtures = fixtures();
    let mut rust = Document::new("");
    rust.apply_update(&bytes(&fixtures["second"]))
        .expect("out of order");
    assert_eq!(rust.body(), "");
    rust.apply_update(&bytes(&fixtures["first"]))
        .expect("first");
    rust.apply_update(&bytes(&fixtures["seed"]["state"]))
        .expect("seed last");
    rust.apply_update(&bytes(&fixtures["concurrent"]))
        .expect("concurrent");
    assert_eq!(rust.body(), fixtures["merged"]["body"].as_str().unwrap());
}

/// A document seeded by Rust, edited by Node: Rust reads the edit, and sends
/// a reconnecting Node the bytes that Node read back to the same text.
#[test]
fn node_edits_rust_seed_with_utf16_offsets_and_rust_reconnect_delta_applies_in_node() {
    const TEXT: &str = "start 🦀 end\r\nnext\rline";
    let saved = saved::saved("wire", "edit");
    let mut rust = Document::new("");
    rust.apply_update(&bytes(&saved["seed"])).unwrap();
    let vector = rust.state_vector();

    // A new seed has the saved one's bytes, but for its random client id:
    // the vector is one client, its id and its clock (one byte here).
    let without = |state: &[u8], vector: &[u8]| {
        let id = &vector[1..vector.len() - 1];
        let at = state.windows(id.len()).position(|w| w == id).unwrap();
        [&state[..at], &state[at + id.len()..]].concat()
    };
    let fresh = Document::new(TEXT);
    assert_eq!(
        without(&fresh.state(), &fresh.state_vector()),
        without(&bytes(&saved["seed"]), &vector)
    );

    rust.apply_update(&bytes(&saved["nodeDelta"]))
        .expect("Node edit");
    assert_eq!(rust.body(), "start 🐙 end\nnext\nline");
    assert_eq!(rust.body(), saved["body"].as_str().unwrap());
    let delta = rust.update_since(&vector).expect("reconnect vector");
    assert_eq!(delta, bytes(&saved["rustDelta"]));
    assert_eq!(rust.state_vector(), bytes(&saved["vector"]));
}

#[test]
fn current_peer_receives_empty_delta_and_empty_documents_sync() {
    let rust = Document::new("");
    assert_eq!(rust.state(), vec![0, 0]);
    assert_eq!(rust.state_vector(), vec![0]);
    assert_eq!(rust.update_since(&rust.state_vector()).unwrap(), vec![0, 0]);
}

#[test]
fn malformed_wire_values_return_errors_without_hiding_failure() {
    let mut rust = Document::new("safe 🦀");
    for update in [&[][..], &[255][..], &[1, 1, 1][..]] {
        assert!(rust.apply_update(update).is_err());
        assert_eq!(rust.body(), "safe 🦀");
    }
    assert!(rust.update_since(&[]).is_err());
    assert!(rust.update_since(&[255]).is_err());
}
