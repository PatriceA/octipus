//! Uploaded documents, as text.

use octipus_hostile::{check, text};

#[test]
fn documents() {
    let sample = "# One\n\nText\n\n```rust\nfn a() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
    let pieces = [
        "#", "# ", "```", "~~~", "|", "|-", "- ", "1. ", "> ", "    ", "---", "\r\n", "word ", ".",
    ];
    check(text(&pieces, &[sample]), |t| {
        let _ = crate::chunk_markdown(&t);
        let _ = crate::looks_like_markdown(&t, None);
    });
}
