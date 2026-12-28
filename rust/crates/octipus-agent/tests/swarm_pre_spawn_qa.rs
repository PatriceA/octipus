//! Isolated pre-spawn checks: backup lookup has no side effects until needed.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use futures_util::future::BoxFuture;
use octipus_agent::swarm::{
    MAX_REASON_CHARS, ModelChoice, PreSpawnRoute, RouteHost, RoutedBy, Target, as_lane,
    route_around_unavailable, route_mismatch_message,
};
use octipus_models::BreakerStatus;
use octipus_models::workspace::ResolveError;

struct Host;

impl RouteHost for Host {
    fn cli_binary(&self, id: &str) -> Option<String> {
        (id == "missing").then(|| "absent-cli".to_owned())
    }
    fn cli_space_mode(&self, _: &str) -> bool {
        false
    }
    fn cli_installed<'a>(&'a self, _: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn breaker(&self, _: &str) -> Option<BreakerStatus> {
        None
    }
    fn extension_provider_key(&self, _: &str) -> Option<String> {
        None
    }
    fn executor_model(&self, _: &str) -> Option<String> {
        None
    }
}

fn target(id: &str, name: &str, provider: Option<&str>) -> Target {
    Target {
        model_id: id.to_owned(),
        name: name.to_owned(),
        provider: provider.map(str::to_owned),
        from_workspace: false,
    }
}

fn down(why: &str) -> ResolveError {
    sqlx::Error::Protocol(why.to_owned()).into()
}

#[tokio::test]
async fn healthy_primary_does_not_poll_backup_lookup() {
    let calls = AtomicUsize::new(0);
    let primary = target("healthy", "healthy", None);
    let result = route_around_unavailable(&Host, "build", &primary, true, async {
        calls.fetch_add(1, Ordering::SeqCst);
        Err(down("must not query registry"))
    })
    .await;
    assert_eq!(result, PreSpawnRoute::Primary);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn disabled_backup_does_not_poll_lookup_even_when_primary_is_missing() {
    let calls = AtomicUsize::new(0);
    let primary = target("missing", "primary", None);
    let result = route_around_unavailable(&Host, "verify", &primary, false, async {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(target("healthy", "backup", None)))
    })
    .await;
    assert_eq!(result, PreSpawnRoute::Deny(
        "lane 'verify' model primary (missing) unavailable: CLI 'absent-cli' not installed; backup disabled by routePolicy".to_owned()
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_error_and_identical_backup_have_same_refusal() {
    let primary = target("missing", "primary", None);
    for answer in [
        Ok(None),
        Err(down("registry down")),
        Ok(Some(primary.clone())),
    ] {
        let result =
            route_around_unavailable(&Host, "build", &primary, true, async { answer }).await;
        assert_eq!(result, PreSpawnRoute::Deny(
            "lane 'build' model primary (missing) unavailable: CLI 'absent-cli' not installed; no backup bound".to_owned()
        ));
    }
}

#[tokio::test]
async fn another_named_row_of_same_model_can_be_available_on_another_provider() {
    let primary = target("missing", "primary", Some("cli"));
    let backup = target("missing", "backup", Some("openai"));
    let result = route_around_unavailable(&Host, "build", &primary, true, async {
        Ok(Some(backup.clone()))
    })
    .await;
    assert_eq!(
        result,
        PreSpawnRoute::Backup {
            target: backup,
            reason:
                "lane 'build' model primary (missing) unavailable: CLI 'absent-cli' not installed"
                    .to_owned(),
        }
    );
}

/// A backup the workspace sets but nobody can use is not "no backup".
#[tokio::test]
async fn an_unusable_workspace_backup_is_named() {
    let primary = target("missing", "primary", None);
    let result = route_around_unavailable(&Host, "build", &primary, true, async {
        Err(ResolveError::Workspace(
            "the backup 'gone' was removed".to_owned(),
        ))
    })
    .await;
    assert_eq!(result, PreSpawnRoute::Deny(
        "lane 'build' model primary (missing) unavailable: CLI 'absent-cli' not installed; the backup 'gone' was removed".to_owned()
    ));
}

#[test]
fn lane_inputs_reject_invalid_values_and_keep_aliases_case_sensitive() {
    for invalid in [
        None,
        Some(""),
        Some("BUILD"),
        Some(" build"),
        Some("background"),
        Some("unknown"),
    ] {
        assert_eq!(as_lane(invalid), None);
    }
    for (input, lane) in [
        ("coding", "build"),
        ("qa", "verify"),
        ("chat", "everyday"),
        ("research", "research"),
    ] {
        assert_eq!(as_lane(Some(input)), Some(lane));
    }
}

#[test]
fn refusal_reasons_keep_exact_limit_and_truncate_only_above_it() {
    let resolved = ModelChoice {
        model_id: "id".to_owned(),
        name: "row".to_owned(),
        from_workspace: false,
    };
    let base = route_mismatch_message("", "build", &resolved, RoutedBy::Lane);
    let remaining = MAX_REASON_CHARS - base.len();
    let exact = route_mismatch_message(&"x".repeat(remaining), "build", &resolved, RoutedBy::Lane);
    assert_eq!(exact.len(), MAX_REASON_CHARS);
    assert!(!exact.ends_with('…'));
    let over = route_mismatch_message(
        &"x".repeat(remaining + 1),
        "build",
        &resolved,
        RoutedBy::Lane,
    );
    assert_eq!(over.encode_utf16().count(), MAX_REASON_CHARS);
    assert!(over.ends_with('…'));
}

#[tokio::test]
async fn benchmark_one_thousand_isolated_pre_spawn_routes() {
    let start = Instant::now();
    for _ in 0..1000 {
        let primary = target("missing", "primary", None);
        let backup = target("healthy", "backup", None);
        let result =
            route_around_unavailable(&Host, "build", &primary, true, async { Ok(Some(backup)) })
                .await;
        assert!(matches!(result, PreSpawnRoute::Backup { .. }));
    }
    eprintln!(
        "1000 isolated pre-spawn routes: {:?} (observational)",
        start.elapsed()
    );
}
