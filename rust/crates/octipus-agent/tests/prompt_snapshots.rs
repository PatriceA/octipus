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

/// Every `group__tool` a prompt names must be a registered tool: a wrong name
/// costs the agent a failed call and a retry.
#[test]
fn prompts_name_registered_tools_only() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap();
    let swarm = read(&root.join("src/service/swarm_tools.json"));
    let registry = read(&root.join("../octipus-api/src/routes/tool_registry.json"))
        + &read(&root.join("src/service/root_tools.json"))
        + &swarm;
    let mut texts = vec![("swarm_tools.json".to_owned(), swarm)];
    let mut dirs = vec![root.join("prompts")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                texts.push((path.display().to_string(), read(&path)));
            }
        }
    }
    let mut unknown = Vec::new();
    for (file, text) in &texts {
        for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')) {
            let named = word.split_once("__").is_some_and(|(group, tool)| {
                !group.is_empty() && tool.starts_with(|c: char| c.is_ascii_lowercase())
            });
            if (named && !registry.contains(&format!("\"name\": \"{word}\"")))
                || word.starts_with("art_toolbox_")
            {
                unknown.push(format!("{file}: {word}"));
            }
        }
    }
    assert!(unknown.is_empty(), "{unknown:#?}");
}
