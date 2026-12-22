//! Prompt composition snapshots (plan §6 layer 4): any change to the role
//! templates, the guidance blocks or the turn's volatile tier shows up as a
//! snapshot diff in review. Update with `INSTA_UPDATE=always cargo test`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use chrono::{TimeZone, Utc};
use octipus_agent::prompt::{
    ROOT_ROLE, assemble_system_prompt, build_pre_hook_volatile_parts, build_topic_hint,
    format_critical_rules, role_prompt,
};

/// `roles/general/config.ts` `criticalRules`.
const GENERAL_RULES: &[&str] = &[
    "Ask clarifying questions when the request is ambiguous rather than guessing",
    "Provide sources or reasoning for factual claims",
    "Clearly state when you are uncertain or speculating",
    "Keep responses focused and proportional to the question complexity",
    "Respect the user's stated preferences and context",
];

#[test]
fn root_role_prompt() {
    insta::assert_snapshot!("general_full", role_prompt(ROOT_ROLE, false).unwrap());
    insta::assert_snapshot!("general_lite", role_prompt(ROOT_ROLE, true).unwrap());
}

#[test]
fn root_turn_composition() {
    let now = Utc.with_ymd_and_hms(2026, 11, 26, 7, 25, 0).unwrap();
    let lite = role_prompt(ROOT_ROLE, true).unwrap();
    let static_parts = vec![lite, format_critical_rules(GENERAL_RULES)];
    let mut volatile = build_pre_hook_volatile_parts(
        now,
        "\n\n# Learned Skills\n- deploy-checklist: steps for a release",
        &["prompt_extraction", "secret_fishing"],
    );
    volatile.push(build_topic_hint(true, Some("coding"), 0.856));
    let prompt = assemble_system_prompt(&static_parts, &volatile);
    // Only the volatile tier is snapshotted; the static tier is general_lite plus the rules.
    let tier = prompt
        .split_once("\n\nCURRENT DATE & TIME")
        .map(|(_, v)| v)
        .unwrap();
    insta::assert_snapshot!(
        "root_turn_volatile_tier",
        format!("CURRENT DATE & TIME{tier}")
    );
    insta::assert_snapshot!(
        "general_critical_rules",
        format_critical_rules(GENERAL_RULES)
    );
}

#[test]
fn quiet_turn_has_only_the_date_stamp() {
    let now = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
    insta::assert_snapshot!(
        "quiet_turn_volatile_tier",
        build_pre_hook_volatile_parts(now, "", &[]).concat()
    );
}
