//! The models a personal workspace sets for its work, against a real
//! database: what comes first, what falls back to the general setting, and
//! what fails with the model's name.
//! Needs Docker; the container is removed on drop.
#![allow(clippy::unwrap_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use octipus_models::registry::ModelRegistry;
use octipus_models::resolve::{Requester, resolve_by_topic};
use octipus_models::workspace::{ResolveError, Slot, workspace_setting};
use sqlx::PgPool;

const ANN: &str = "11111111-1111-4111-8111-111111111111";
const BEN: &str = "22222222-2222-4222-8222-222222222222";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const OTHER: &str = "aaaaaaaa-0000-4000-8000-0000000000aa";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn world() -> (common::Pg, PgPool) {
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
            r#"INSERT INTO users (id, username) VALUES ('{ANN}', 'ann'), ('{BEN}', 'ben');
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
               ('{WS}', '{ANN}', 'one', 'One', 'one', 'personal'),
               ('{OTHER}', '{ANN}', 'two', 'Two', 'two', 'personal');
             INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
             INSERT INTO model_config (name, provider, model_id, is_enabled, is_default, topic_roles, owner_user_id) VALUES
               ('house-build', 'openai', 'gpt-build', true, false, '{{"build": "primary"}}', NULL),
               ('house-spare', 'openai', 'gpt-spare', true, false, '{{"build": "backup"}}', NULL),
               ('house-default', 'openai', 'gpt-default', true, true, '{{}}', NULL),
               ('house-eyes', 'openai', 'gpt-eyes', true, false, '{{"vision": "primary"}}', NULL),
               ('big', 'openai', 'gpt-big', true, false, '{{}}', NULL),
               ('small', 'openai', 'gpt-small', true, false, '{{}}', NULL),
               ('off', 'openai', 'gpt-off', false, false, '{{}}', NULL),
               ('vectors', 'openai', 'text-embedding-3', true, false, '{{"embedding": "primary"}}', NULL),
               ('u/ann/mine', 'openai', 'gpt-ann', true, false, '{{}}', '{ANN}'),
               ('u/ben/his', 'openai', 'gpt-ben', true, false, '{{}}', '{BEN}');
             INSERT INTO user_model_bindings (user_id, topic, model_name) VALUES ('{ANN}', 'build', 'u/ann/mine');"#
        ),
    )
    .await;
    (pg, pool)
}

async fn set(pool: &PgPool, ws: &str, scope: &str, name: &str, slot: &str, model: &str) {
    sqlx::query(
        "INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) VALUES ($1::uuid, $2, $3, $4, $5)
         ON CONFLICT (workspace_id, scope, name, slot) DO UPDATE SET model_name = EXCLUDED.model_name",
    )
    .bind(ws)
    .bind(scope)
    .bind(name)
    .bind(slot)
    .bind(model)
    .execute(pool)
    .await
    .unwrap();
}

fn who<'a>(user: &'a str, workspace: &'a str, role: Option<&'a str>) -> Requester<'a> {
    Requester {
        user_id: Some(user),
        workspace: Some(workspace),
        role,
        ..Requester::default()
    }
}

/// The model's name, with `*` when the workspace set it, or the error.
async fn runs(pool: &PgPool, who: Requester<'_>, topic: &str, backup: bool) -> String {
    let registry = ModelRegistry::new(pool.clone());
    match resolve_by_topic(&registry, &|_| false, who, topic, backup, true).await {
        Ok(Some(row)) => format!("{}{}", row.name, if row.from_workspace { "*" } else { "" }),
        Ok(None) => "none".to_owned(),
        Err(e @ ResolveError::Workspace(_)) => e.to_string(),
        Err(ResolveError::Db(e)) => panic!("{e}"),
    }
}

#[tokio::test]
async fn a_workspace_comes_before_the_users_own_and_the_general_bindings() {
    let (pg, pool) = world().await;
    let ann = who(ANN, WS, Some("coding"));
    // Nothing is set: as before.
    assert_eq!(runs(&pool, ann, "build", false).await, "u/ann/mine");
    assert_eq!(runs(&pool, ann, "build", true).await, "house-spare");
    assert_eq!(runs(&pool, ann, "everyday", false).await, "house-default");

    // The next lookup sees each change; the other fields keep the general one.
    set(&pool, WS, "topic", "build", "primary", "big").await;
    assert_eq!(runs(&pool, ann, "build", false).await, "big*");
    assert_eq!(runs(&pool, ann, "build", true).await, "house-spare");
    assert_eq!(runs(&pool, ann, "everyday", false).await, "house-default");
    set(&pool, WS, "topic", "build", "backup", "small").await;
    assert_eq!(runs(&pool, ann, "build", true).await, "small*");

    // A role's model is the more exact choice: it wins over the topic in every
    // topic, and leaves the backup alone.
    set(&pool, WS, "role", "coding", "primary", "house-default").await;
    assert_eq!(runs(&pool, ann, "build", false).await, "house-default*");
    assert_eq!(runs(&pool, ann, "research", false).await, "house-default*");
    assert_eq!(runs(&pool, ann, "build", true).await, "small*");
    for role in [None, Some("review")] {
        assert_eq!(
            runs(&pool, who(ANN, WS, role), "build", false).await,
            "big*"
        );
    }
    // Background jobs have no role; an agent that works there has.
    let job = who(ANN, WS, None);
    assert_eq!(
        runs(&pool, ann, "background", false).await,
        "house-default*"
    );
    assert_eq!(runs(&pool, job, "background", false).await, "house-default");
    set(&pool, WS, "topic", "background", "primary", "small").await;
    for topic in ["background", "memory_extraction"] {
        assert_eq!(runs(&pool, job, topic, false).await, "small*");
    }
    assert_eq!(runs(&pool, job, "everyday", false).await, "house-default");
    // A topic that does not chat has a model of another kind.
    assert_eq!(runs(&pool, ann, "vision", false).await, "house-eyes");

    exec(&pool, "DELETE FROM workspace_models").await;
    assert_eq!(runs(&pool, ann, "build", false).await, "u/ann/mine");
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn settings_hold_for_the_owner_in_that_workspace_only() {
    let (pg, pool) = world().await;
    for ws in [WS, SPACE] {
        set(&pool, ws, "topic", "build", "primary", "big").await;
        set(&pool, ws, "topic", "build", "executor", "small").await;
    }
    assert_eq!(
        runs(&pool, who(ANN, WS, None), "build", false).await,
        "big*"
    );
    for (user, ws, model) in [
        (ANN, OTHER, "u/ann/mine"),
        (ANN, SPACE, "u/ann/mine"),
        (BEN, WS, "house-build"),
        (ANN, "", "u/ann/mine"),
    ] {
        assert_eq!(
            runs(&pool, who(user, ws, None), "build", false).await,
            model
        );
    }
    let registry = ModelRegistry::new(pool.clone());
    for (user, ws, found) in [
        (Some(ANN), Some(WS), true),
        (Some(ANN), Some(SPACE), false),
        (Some(BEN), Some(WS), false),
        (Some("system"), Some(WS), false),
        (None, Some(WS), false),
        (Some(ANN), None, false),
    ] {
        let set = workspace_setting(&registry, ws, user, "build", None, Slot::Executor)
            .await
            .unwrap();
        assert_eq!(set.map(|s| s.model_name), found.then(|| "small".to_owned()));
    }
    pool.close().await;
    drop(pg);
}

/// Never another model instead: the turn fails with the name of the one that
/// is set, also where a general one would do.
#[tokio::test]
async fn a_model_that_cannot_be_used_is_an_error_with_its_name() {
    let (pg, pool) = world().await;
    let ann = who(ANN, WS, Some("coding"));
    for (model, why) in [
        ("gone", "was removed or is not available to you"),
        ("u/ben/his", "was removed or is not available to you"),
        ("off", "is turned off"),
        ("vectors", "cannot chat"),
    ] {
        set(&pool, WS, "topic", "build", "primary", model).await;
        set(&pool, WS, "topic", "build", "backup", model).await;
        for (backup, what) in [
            (false, "the topic 'build'"),
            (true, "the backup of the topic 'build'"),
        ] {
            assert_eq!(
                runs(&pool, ann, "build", backup).await,
                format!(
                    "This workspace uses the model '{model}' for {what}, but it {why}. Choose another one in the workspace's setup."
                )
            );
        }
    }
    // It worked when it was chosen.
    set(&pool, WS, "role", "coding", "primary", "big").await;
    assert_eq!(runs(&pool, ann, "build", false).await, "big*");
    exec(
        &pool,
        "UPDATE model_config SET is_enabled = false WHERE name = 'big'",
    )
    .await;
    assert_eq!(
        runs(&pool, ann, "build", false).await,
        "This workspace uses the model 'big' for the role 'coding', but it is turned off. Choose another one in the workspace's setup."
    );
    exec(&pool, "DELETE FROM model_config WHERE name = 'big'").await;
    assert!(
        runs(&pool, ann, "build", false)
            .await
            .contains("'big' for the role 'coding', but it was removed")
    );
    pool.close().await;
    drop(pg);
}
