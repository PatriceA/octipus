//! What a browser sends while people edit together.

use octipus_hostile::{bytes, check, text};

use crate::{Document, awareness, text_merge};

#[test]
fn updates_and_state_vectors() {
    let mut doc = Document::new("First line\nSecond \u{1f600} line\n");
    let edit = doc.replace_text("First\nThird line\n").unwrap();
    check(bytes(vec![doc.state(), edit, doc.state_vector()]), |b| {
        let mut other = Document::new("First line\n");
        let _ = other.checked_update(&b, 10_000);
        let _ = other.update_since(&b);
        let _ = awareness::decode(&b);
    });
}

#[test]
fn merges() {
    let base = "a\nb\nc\n";
    check(
        (text(&["a\n", "b\n"], &[base]), text(&["a\n", "c"], &[base])),
        |(one, two)| {
            let _ = text_merge::merge3(base, &one, &two);
            let _ = text_merge::text_edits(&one, &two);
        },
    );
}
