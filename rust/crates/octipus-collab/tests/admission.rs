#![allow(clippy::unwrap_used, clippy::expect_used)]
use octipus_collab::{Document, wire};

#[test]
fn pending_structs_are_bounded_before_their_predecessor_arrives() {
    let mut remote = Document::new("");
    let first = remote.replace_text("x").unwrap();
    let pending = remote.replace_text(&"q".repeat(200)).unwrap();
    let mut server = Document::new("");
    assert!(server.checked_update(&pending, 100).is_err());
    assert_eq!(server.body(), "");
    server.checked_update(&first, 100).unwrap();
    assert_eq!(server.body(), "x");
}

#[test]
fn state_cap_uses_nodes_binary_float_rounding() {
    let mut remote = Document::new("");
    let update = remote.replace_text(&"x".repeat(45)).unwrap();
    let error = Document::new("").checked_update(&update, 45).unwrap_err();
    assert_eq!(
        error.to_string(),
        "The note's editing state would pass 62 bytes"
    );
}

#[test]
fn unsafe_client_ids_and_clock_overflow_are_refused_before_yrs_decode() {
    fn uint(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        while value > 127 {
            bytes.push(value.to_le_bytes()[0] | 128);
            value >>= 7;
        }
        bytes.push(value.to_le_bytes()[0]);
        bytes
    }
    let mut client = vec![1, 1];
    client.extend(uint(1 << 53));
    client.extend([0, 4, 1, 4, b'b', b'o', b'd', b'y', 1, b'x', 0]);
    assert!(wire::text_only_update_problem(&client).is_some());
    let mut vector = vec![1];
    vector.extend(uint(1 << 53));
    vector.push(0);
    assert!(Document::new("").update_since(&vector).is_err());
    let mut clock = vec![1, 1, 1];
    clock.extend(uint(u64::from(u32::MAX)));
    clock.extend([4, 1, 4, b'b', b'o', b'd', b'y', 1, b'x', 0]);
    assert!(wire::text_only_update_problem(&clock).is_some());
}

#[test]
fn arbitrary_short_wire_inputs_are_refused_without_panics_or_mutation() {
    let mut state = 0x0093_76fd_u64;
    let mut doc = Document::new("");
    for length in 0..64 {
        for _ in 0..128 {
            let bytes: Vec<_> = (0..length)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1);
                    state.to_le_bytes()[7]
                })
                .collect();
            let _ = doc.checked_update(&bytes, 100);
            assert_eq!(doc.body(), "");
        }
    }
}
