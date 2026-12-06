#![allow(clippy::unwrap_used, clippy::expect_used)]

use octipus_collab::awareness::{self, Entry};
use serde_json::json;

#[test]
fn awareness_roundtrip_preserves_unicode_and_null_tombstones() {
    let entries = vec![
        Entry {
            client_id: 4242,
            clock: 1,
            state: Some(
                json!({"cursor": {"anchor": 2}, "user": {"name": "🦀"}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        },
        Entry {
            client_id: 4243,
            clock: 99,
            state: None,
        },
    ];
    assert_eq!(
        awareness::decode(&awareness::encode(&entries).unwrap()).unwrap(),
        entries
    );
}

#[test]
fn awareness_rejects_truncation_trailing_bytes_scalar_array_and_unsafe_integers() {
    for frame in [
        vec![],
        vec![128],
        vec![1, 0, 0, 1, b'1'],
        vec![1, 0, 0, 2, b'[', b']'],
        vec![0, 0],
        vec![1, 0, 0, 1, 255],
    ] {
        assert!(awareness::decode(&frame).is_err(), "{frame:?}");
    }
    assert!(
        awareness::encode(&[Entry {
            client_id: 1 << 53,
            clock: 0,
            state: None
        }])
        .is_err()
    );
    assert!(
        awareness::encode(&[Entry {
            client_id: 1,
            clock: 1 << 53,
            state: None
        }])
        .is_err()
    );
}
