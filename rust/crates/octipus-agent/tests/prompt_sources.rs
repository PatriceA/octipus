//! The prompt constants are copies of Node template literals; this fails when
//! a Node source changes and the copy does not follow.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;

use octipus_agent::prompt::{
    OUTPUT_FORMATTING_RULES, SECURITY_PREAMBLE, UNTRUSTED_CONTENT_GUIDANCE, VAULT_USAGE_GUIDANCE,
};

/// The value of `export const <name> = `...`;` in `file` (escapes and the
/// one interpolation these literals use resolved).
fn literal(file: &str, name: &str) -> String {
    let path = node_reference().join(file);
    let src = std::fs::read_to_string(&path).unwrap();
    let needle = format!("export const {name} = `");
    let start = src.find(&needle).unwrap() + needle.len();
    let mut out = String::new();
    let mut chars = src[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next().unwrap()),
            '`' => break,
            c => out.push(c),
        }
    }
    out.replace("${UNTRUSTED_TAG}", "untrusted_tool_result")
}

#[test]
fn constants_match_the_node_sources() {
    assert_eq!(
        SECURITY_PREAMBLE,
        literal("src/core/agent/roles.ts", "SECURITY_PREAMBLE")
    );
    assert_eq!(
        OUTPUT_FORMATTING_RULES,
        literal("src/core/agent/roles.ts", "OUTPUT_FORMATTING_RULES")
    );
    assert_eq!(
        UNTRUSTED_CONTENT_GUIDANCE,
        literal(
            "src/security/untrusted-envelope.ts",
            "UNTRUSTED_CONTENT_GUIDANCE"
        )
    );
    assert_eq!(
        VAULT_USAGE_GUIDANCE,
        literal("src/core/agent/vault-guidance.ts", "VAULT_USAGE_GUIDANCE")
    );
}
