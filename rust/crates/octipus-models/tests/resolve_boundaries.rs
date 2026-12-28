//! Resolver policy boundaries, independent of the database and Node peer.
use std::time::Instant;

use octipus_models::registry::{ModelConfigRow, Sponsor};
use octipus_models::resolve::{
    Requester, SpaceRole, canonical_topic, is_personal_bindable_topic, is_registered_model,
    personal_row_allowed, resolve_by_name, resolve_by_topic, topic_kind, usable_in_space,
};
use octipus_models::workspace::ResolveError;
use serde_json::{Value, json};

fn row(provider: &str, owner: Option<&str>, metadata: Value) -> ModelConfigRow {
    ModelConfigRow {
        id: "fixture".into(),
        name: "u/owner/model".into(),
        provider: provider.into(),
        model_id: "cli/codex".into(),
        endpoint: None,
        api_key_ref: None,
        org_id: None,
        owner_user_id: owner.map(str::to_owned),
        max_tokens: 1024,
        context_window: 4096,
        supports_vision: false,
        supports_audio_input: false,
        supports_tools: true,
        supports_streaming: true,
        default_temperature: None,
        default_top_p: None,
        default_max_tokens: None,
        topics: None,
        priority: 0,
        topic_roles: json!({}),
        cost_per_input_token: 0.0,
        cost_per_output_token: 0.0,
        is_enabled: true,
        is_default: false,
        metadata,
        from_workspace: false,
    }
}

#[test]
fn sponsor_requires_owner_and_exact_allowlist_but_never_lends_cli_credentials() {
    let sponsor = Sponsor {
        user_id: "owner".into(),
        models: vec!["u/owner/model".into()],
    };
    let api = row("openai", Some("owner"), json!({}));
    assert!(personal_row_allowed(
        &api,
        Some("requester"),
        Some(&sponsor)
    ));
    assert!(personal_row_allowed(&api, Some("owner"), None));
    assert!(!personal_row_allowed(&api, None, None));
    assert!(!personal_row_allowed(&api, Some("requester"), None));
    for models in [vec![], vec!["U/owner/model".into()], vec!["model".into()]] {
        let denied = Sponsor {
            models,
            ..sponsor.clone()
        };
        assert!(!personal_row_allowed(&api, Some("owner"), Some(&denied)));
    }
    let other_owner = row("openai", Some("other"), json!({}));
    assert!(!personal_row_allowed(
        &other_owner,
        Some("other"),
        Some(&sponsor)
    ));
    let cli = row("cli", Some("owner"), json!({}));
    assert!(!personal_row_allowed(
        &cli,
        Some("requester"),
        Some(&sponsor)
    ));
    assert!(!personal_row_allowed(&cli, None, Some(&sponsor)));
    assert!(personal_row_allowed(&cli, Some("owner"), Some(&sponsor)));
    assert!(personal_row_allowed(
        &row("cli", None, json!({})),
        None,
        Some(&sponsor)
    ));
}

#[test]
fn shared_cli_requires_literal_true_adapter_and_write_role() {
    for metadata in [
        Value::Null,
        json!({}),
        json!({"cliAgent": null}),
        json!({"cliAgent": {"sharedUse": false}}),
        json!({"cliAgent": {"sharedUse": "true"}}),
        json!({"cliAgent": {"sharedUse": 1}}),
    ] {
        assert!(!usable_in_space(
            &row("cli", None, metadata),
            Some(SpaceRole::Owner),
            &|_| true
        ));
    }
    let shared = row("cli", None, json!({"cliAgent": {"sharedUse": true}}));
    for role in [None, Some(SpaceRole::Owner), Some(SpaceRole::Editor)] {
        assert!(usable_in_space(&shared, role, &|id| id == "cli/codex"));
        assert!(!usable_in_space(&shared, role, &|_| false));
    }
    for role in [SpaceRole::Commenter, SpaceRole::Viewer, SpaceRole::Guest] {
        assert!(!usable_in_space(&shared, Some(role), &|_| true));
        assert!(!usable_in_space(
            &row("cli", Some("owner"), json!({})),
            Some(role),
            &|_| true
        ));
        assert!(usable_in_space(
            &row("openai", None, Value::Null),
            Some(role),
            &|_| panic!("API rows must not consult CLI adapters")
        ));
    }
    assert!(usable_in_space(
        &row("cli", Some("owner"), Value::Null),
        Some(SpaceRole::Editor),
        &|_| true
    ));
}

#[test]
fn unknown_and_malformed_topics_and_roles_do_not_gain_privileges() {
    for topic in ["", "BUILD", " build", "build ", "unknown", "🔥", "build\0"] {
        assert_eq!(canonical_topic(topic), topic);
        assert_eq!(topic_kind(topic), "text");
        assert!(!is_personal_bindable_topic(topic));
    }
    for role in [
        "", "Owner", " editor", "editor ", "admin", "system", "owner\0",
    ] {
        assert_eq!(SpaceRole::parse(role), None);
    }
    for (name, role) in [
        ("owner", SpaceRole::Owner),
        ("editor", SpaceRole::Editor),
        ("commenter", SpaceRole::Commenter),
        ("viewer", SpaceRole::Viewer),
        ("guest", SpaceRole::Guest),
    ] {
        assert_eq!(SpaceRole::parse(name), Some(role));
    }
}

#[test]
fn benchmark_space_policy_without_timing_threshold() {
    let shared = row("cli", None, json!({"cliAgent": {"sharedUse": true}}));
    let started = Instant::now();
    for _ in 0..100_000 {
        assert!(std::hint::black_box(usable_in_space(
            std::hint::black_box(&shared),
            Some(SpaceRole::Editor),
            &|_| true
        )));
    }
    eprintln!(
        "100000 isolated CLI space-policy checks: {:?} (observational)",
        started.elapsed()
    );
}

#[tokio::test]
async fn reserved_namespace_needs_no_database_but_other_queries_propagate_failure() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/model-resolver-test")
        .unwrap();
    pool.close().await;
    let registry = octipus_models::registry::ModelRegistry::new(pool);
    for name in ["u/", "u/missing/model", "u/another-owner/private"] {
        assert!(is_registered_model(&registry, name, "").await.unwrap());
    }
    for name in ["", "U/owner/model", "u", "install-model"] {
        assert!(matches!(
            is_registered_model(&registry, name, "").await,
            Err(sqlx::Error::PoolClosed)
        ));
    }
    assert!(matches!(
        resolve_by_topic(
            &registry,
            &|_| false,
            Requester::default(),
            "build",
            false,
            false
        )
        .await,
        Err(ResolveError::Db(sqlx::Error::PoolClosed))
    ));
    assert!(matches!(
        resolve_by_name(
            &registry,
            &|_| false,
            Requester::default(),
            "00000000-0000-0000-0000-000000000001",
            "install-model"
        )
        .await,
        Err(sqlx::Error::PoolClosed)
    ));
}
