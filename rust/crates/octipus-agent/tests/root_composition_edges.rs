use octipus_agent::classifier::Classification;
use octipus_agent::service::compose::{
    PromptBuilder, Tier, advertised_root_tools, registered_root_tools, select_lane,
    sticky_core_tool_ids,
};
use serde_json::json;

fn builder(policy: &str, listing: &str) -> PromptBuilder {
    let mut prompt = PromptBuilder::default();
    prompt
        .add(Tier::Install, "role", "role", false)
        .add(Tier::Session, "policy", policy, false)
        .add(Tier::Session, "workspace-listing", listing, true)
        .add(Tier::Turn, "date", "today", false);
    prompt
}

#[test]
fn checkpoint_change_invalidates_frozen_workspace_content() {
    let (frozen, replayed) = builder("policy", "old").freeze_drift(None, "g1", Some("c1"));
    assert!(!replayed);
    let mut same = builder("policy", "new");
    assert!(same.freeze_drift(Some(&frozen), "g1", Some("c1")).1);
    assert_eq!(same.static_text(), "rolepolicyold");
    for checkpoint in [None, Some("c2")] {
        let mut changed = builder("policy", "new");
        let (stored, replayed) = changed.freeze_drift(Some(&frozen), "g1", checkpoint);
        assert!(!replayed);
        assert_eq!(changed.static_text(), "rolepolicynew");
        assert_eq!(stored["drift"]["workspace-listing"], "new");
        assert_eq!(changed.turn_text(), "today");
    }
}

#[test]
fn changed_session_policy_and_malformed_cache_never_restore_old_listing() {
    let (frozen, _) = builder("old-policy", "old").freeze_drift(None, "g1", None);
    let mut changed = builder("new-policy", "new");
    assert!(!changed.freeze_drift(Some(&frozen), "g1", None).1);
    assert_eq!(changed.static_text(), "rolenew-policynew");
    for invalid in [
        json!(null),
        json!([]),
        json!({}),
        json!({"generation": 1}),
        json!({"generation": "g1", "shape": false, "drift": "old"}),
    ] {
        let mut prompt = builder("policy", "new");
        assert!(!prompt.freeze_drift(Some(&invalid), "g1", None).1);
        assert_eq!(prompt.static_text(), "rolepolicynew");
    }
}

#[test]
fn sticky_groups_prune_retired_and_invalid_ids_and_reset_on_checkpoint_change() {
    let core = vec!["filesystem".to_owned(), "shell".to_owned()];
    let selected = vec!["filesystem".to_owned(), "unknown".to_owned()];
    let stored = json!({"generation":"g1", "checkpointId":"c1",
        "ids":["retired", 42, null, "shell"]});
    let (got, changed) = sticky_core_tool_ids(&selected, &core, Some(&stored), "g1", Some("c1"));
    assert_eq!(got, ["shell", "filesystem"]);
    assert!(changed);
    let (got, changed) = sticky_core_tool_ids(&selected, &core, Some(&stored), "g1", Some("c2"));
    assert_eq!(got, ["filesystem"]);
    assert!(changed);
    let stable = json!({"generation":"g1", "checkpointId":"c2", "ids":got});
    assert!(!sticky_core_tool_ids(&selected, &core, Some(&stable), "g1", Some("c2")).1);
}

#[test]
fn lane_confidence_floor_is_inclusive_and_untrusted_numbers_use_heuristics() {
    let mut classification = Classification::fixed("task", 0.375);
    classification.topic = Some("coding");
    assert_eq!(select_lane("hello", &classification), "build");
    for confidence in [0.374_999, 0.0, -1.0, f64::NAN] {
        classification.confidence = confidence;
        assert_eq!(select_lane("hello", &classification), "everyday");
        assert_eq!(select_lane("fix src/main.rs", &classification), "build");
    }
}

#[test]
fn capability_filter_requires_embedding_and_does_not_mutate_registered_catalog() {
    let registered = registered_root_tools(true, &[]);
    let before: Vec<_> = registered.iter().map(|t| t.name.clone()).collect();
    for capabilities in [
        vec![],
        vec!["unknown"],
        vec!["embedding"],
        vec!["embedding", "embedding"],
    ] {
        let shown = advertised_root_tools(&registered, &capabilities);
        assert_eq!(
            shown.iter().any(|t| t.name == "remember_this"),
            capabilities.contains(&"embedding")
        );
        assert!(shown.iter().any(|t| t.name == "codemode"));
        assert!(shown.iter().all(|t| !t.discover_only));
        assert!(shown.iter().all(|t| {
            t.requires
                .iter()
                .all(|r| capabilities.contains(&r.as_str()))
        }));
        let names: std::collections::HashSet<_> = shown.iter().map(|t| &t.name).collect();
        assert_eq!(names.len(), shown.len());
    }
    assert_eq!(
        before,
        registered
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn module_switches_are_turn_local_and_ignore_unknown_or_duplicate_ids() {
    let names = |tools: Vec<octipus_agent::service::compose::CatalogTool>| {
        tools.into_iter().map(|t| t.name).collect::<Vec<_>>()
    };
    for lite in [false, true] {
        let off = names(registered_root_tools(lite, &[]));
        assert_eq!(
            names(registered_root_tools(lite, &["unknown", "ARTIFACTS"])),
            off
        );
        let on = names(registered_root_tools(
            lite,
            &["artifacts", "people", "inbox", "channels"],
        ));
        assert!(on.len() > off.len());
        assert_eq!(
            names(registered_root_tools(
                lite,
                &[
                    "people",
                    "artifacts",
                    "people",
                    "channels",
                    "inbox",
                    "unknown"
                ]
            )),
            on
        );
        let unique: std::collections::HashSet<_> = on.iter().collect();
        assert_eq!(unique.len(), on.len());
        assert!(off.iter().all(|name| unique.contains(name)));
        assert_eq!(names(registered_root_tools(lite, &[])), off);
    }
}
