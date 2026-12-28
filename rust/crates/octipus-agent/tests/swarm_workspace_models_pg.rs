//! A child agent runs on the models its conversation's workspace sets: the
//! role's or the lane's, the executor for planned work and the backup when
//! the model is away. Against a real database.
//! Needs Docker; the container is removed on drop.
#![allow(clippy::unwrap_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use futures_util::future::BoxFuture;
use octipus_agent::swarm::{
    BackupResolver, ChildRoute, PreSpawn, RegistryBackup, Requester, RouteHost,
    resolve_child_model, route_refusal,
};
use octipus_models::BreakerStatus;
use octipus_models::registry::ModelRegistry;
use sqlx::PgPool;

const ANN: &str = "11111111-1111-4111-8111-111111111111";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";

/// No CLI is installed, and the general executor of every lane is `house-exec`.
struct Host;

impl RouteHost for Host {
    fn cli_binary(&self, model_id: &str) -> Option<String> {
        model_id.starts_with("cli/").then(|| "absent".to_owned())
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
        Some("house-exec".to_owned())
    }
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// What the workspace sets, as `(scope, name, slot, model)`.
async fn set(pool: &PgPool, models: &[[&str; 4]]) {
    exec(pool, "DELETE FROM workspace_models").await;
    for [scope, name, slot, model] in models {
        exec(
            pool,
            &format!("INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) VALUES ('{WS}', '{scope}', '{name}', '{slot}', '{model}')"),
        )
        .await;
    }
}

fn who(workspace: Option<&str>) -> Requester {
    Requester {
        user_id: Some(ANN.to_owned()),
        workspace_id: workspace.map(str::to_owned),
        role: Some("coding".to_owned()),
        ..Requester::default()
    }
}

async fn child(
    pool: &PgPool,
    workspace: Option<&str>,
    planned: bool,
) -> Result<ChildRoute, String> {
    let registry = ModelRegistry::new(pool.clone());
    let pre_spawn = PreSpawn {
        allow_backup: true,
        skip: false,
    };
    resolve_child_model(
        &registry,
        &Host,
        &who(workspace),
        "coding",
        planned,
        None,
        pre_spawn,
    )
    .await
}

fn name(route: &ChildRoute) -> (&str, bool) {
    (&route.model.name, route.model.from_workspace)
}

#[tokio::test]
async fn a_child_runs_on_the_models_of_its_workspace() {
    let pg = common::Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let dir = common::repo_root().join(octipus_db::MIGRATIONS_DIR);
    let migrations = octipus_db::read_migrations(&dir).unwrap();
    let mut conn = pool.acquire().await.unwrap();
    octipus_db::migrate(&mut conn, &migrations).await.unwrap();
    drop(conn);
    exec(
        &pool,
        &format!(
            r#"INSERT INTO users (id, username) VALUES ('{ANN}', 'ann');
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES ('{WS}', '{ANN}', 'one', 'One', 'one', 'personal');
             INSERT INTO model_config (name, provider, model_id, is_enabled, topic_roles) VALUES
               ('house-build', 'openai', 'gpt-build', true, '{{"build": "primary"}}'),
               ('house-spare', 'openai', 'gpt-spare', true, '{{"build": "backup"}}'),
               ('house-exec', 'openai', 'gpt-exec', true, '{{}}'),
               ('big', 'openai', 'gpt-big', true, '{{}}'),
               ('small', 'openai', 'gpt-small', true, '{{}}'),
               ('spare', 'openai', 'gpt-other', true, '{{}}'),
               ('off', 'openai', 'gpt-off', false, '{{}}'),
               ('absent-cli', 'cli', 'cli/codex', true, '{{}}');"#
        ),
    )
    .await;

    // Nothing is set: the general primary, and the general executor for a plan.
    let route = child(&pool, Some(WS), false).await.unwrap();
    assert_eq!(name(&route), ("house-build", false));
    let route = child(&pool, Some(WS), true).await.unwrap();
    assert_eq!(
        (name(&route), route.via_executor),
        (("house-exec", false), true)
    );

    // A role's model replaces the primary; planned work stays with an executor.
    set(
        &pool,
        &[
            ["topic", "build", "primary", "small"],
            ["role", "coding", "primary", "big"],
        ],
    )
    .await;
    let route = child(&pool, Some(WS), false).await.unwrap();
    assert_eq!(name(&route), ("big", true));
    let route = child(&pool, Some(WS), true).await.unwrap();
    assert_eq!(name(&route), ("house-exec", false));
    // The refusal of another model for it names the lane's primary, not the
    // model of the role.
    let (registry, asks) = (ModelRegistry::new(pool.clone()), who(Some(WS)));
    let refused = route_refusal(&registry, &Host, &asks, &route, Some("big")).await;
    let refused = refused.unwrap();
    assert!(
        refused
            .contains("run on its executor 'house-exec (gpt-exec)' (primary 'small (gpt-small)')"),
        "{refused}"
    );
    // Work of no workspace is not touched.
    let route = child(&pool, None, false).await.unwrap();
    assert_eq!(name(&route), ("house-build", false));

    set(&pool, &[["topic", "build", "executor", "small"]]).await;
    let route = child(&pool, Some(WS), true).await.unwrap();
    assert_eq!(
        (name(&route), route.via_executor, route.has_executor),
        (("small", true), true, true)
    );
    let route = child(&pool, Some(WS), false).await.unwrap();
    assert_eq!(
        (name(&route), route.has_executor),
        (("house-build", false), true)
    );

    // The model is away before the child starts: the workspace's backup, and
    // the general one where it sets none.
    let away = ["topic", "build", "primary", "absent-cli"];
    set(&pool, &[away, ["topic", "build", "backup", "spare"]]).await;
    let route = child(&pool, Some(WS), false).await.unwrap();
    assert_eq!(name(&route), ("spare", true));
    assert_eq!(
        (route.routed.name.as_str(), route.routed.from_workspace),
        ("absent-cli", true)
    );
    assert!(
        route
            .fallback_reason
            .unwrap()
            .contains("'absent' not installed")
    );
    set(&pool, &[away]).await;
    let route = child(&pool, Some(WS), false).await.unwrap();
    assert_eq!(name(&route), ("house-spare", false));

    // The same backup for a run that failed.
    set(&pool, &[["topic", "build", "backup", "spare"]]).await;
    let (registry, who) = (ModelRegistry::new(pool.clone()), who(Some(WS)));
    let backup = RegistryBackup {
        registry: &registry,
        host: &Host,
        who: &who,
    };
    let found = backup.backup_for("coding").await.unwrap().unwrap();
    assert_eq!((found.name.as_str(), found.from_workspace), ("spare", true));

    // One that cannot be used is named, never replaced.
    let unusable = |what: &str| {
        format!(
            "This workspace uses the model 'off' for {what}, but it is turned off. Choose another one in the workspace's setup."
        )
    };
    set(
        &pool,
        &[
            ["role", "coding", "primary", "off"],
            ["topic", "build", "backup", "spare"],
        ],
    )
    .await;
    assert_eq!(
        child(&pool, Some(WS), false).await.unwrap_err(),
        unusable("the role 'coding'")
    );
    set(&pool, &[["topic", "build", "executor", "off"]]).await;
    assert_eq!(
        child(&pool, Some(WS), true).await.unwrap_err(),
        unusable("the executor of the topic 'build'")
    );
    assert!(
        child(&pool, Some(WS), false).await.is_ok(),
        "only planned work needs it"
    );
    set(&pool, &[away, ["topic", "build", "backup", "off"]]).await;
    let route = child(&pool, Some(WS), false).await.unwrap();
    assert!(
        route
            .unavailable
            .unwrap()
            .ends_with(&unusable("the backup of the topic 'build'"))
    );
    assert_eq!(
        backup.backup_for("coding").await.unwrap_err().to_string(),
        unusable("the backup of the topic 'build'")
    );
    pool.close().await;
    drop(pg);
}
