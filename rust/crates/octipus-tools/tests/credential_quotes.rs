//! Known issue #83 through the real tool middleware (`dispatch`) on a
//! throwaway Postgres: plan item prose (title, detail, acceptance criteria,
//! notes) may quote the vault placeholder syntax and is stored as written,
//! while a shell argument holding it is still refused and the refusal names
//! the argument. Needs Docker (label `octipus-rust-test=1`, removed on drop).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use octipus_tools::middleware::{CREDENTIAL_REFUSAL, Caller, DispatchError, dispatch};
use octipus_tools::permissions::Rules;
use octipus_tools::{Plan, Shell, ShellConfig, ToolContext, ToolGroup, WorkspaceConfig};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const S1: &str = "55555555-5555-4555-8555-555555555555";
const P1: &str = "66666666-6666-4666-8666-666666666666";

const SEED: &str = r"
INSERT INTO users (id, username, preferences) VALUES ('11111111-1111-4111-8111-111111111111', 'u1', '{}');
INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES
  ('55555555-5555-4555-8555-555555555555', '11111111-1111-4111-8111-111111111111', 'webchat', 'c1');
INSERT INTO pipelines (id, root_agent_id, session_id, user_id, title, type, description, status) VALUES
  ('66666666-6666-4666-8666-666666666666', 'root', '55555555-5555-4555-8555-555555555555',
   '11111111-1111-4111-8111-111111111111', 'Run', 'general', 'd', 'running');
INSERT INTO skill_permissions (id, user_id, skill_id, action, level, conditions) VALUES
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', '11111111-1111-4111-8111-111111111111', 'plan', 'write', 'ALLOW', '[]');
";

fn caller() -> Caller {
    Caller {
        agent_id: "agent-1".into(),
        user_id: U1.into(),
        session_id: S1.into(),
        workspace_id: None,
        role: "general".into(),
        root: false,
        attended: Some(false),
        trigger: "user".into(),
        metadata: Map::new(),
        companion_maintenance: None,
        flow: None,
        environment: None,
        environment_now: None,
        space: None,
        permissions: None,
    }
}

fn ctx() -> ToolContext {
    ToolContext {
        agent_id: "agent-1".into(),
        user_id: U1.into(),
        session_id: S1.into(),
        role: "general".into(),
        pipeline_id: Some(P1.into()),
        node_key: Some("plan".into()),
        ..ToolContext::default()
    }
}

async fn run(
    db: &PgPool,
    group: &Arc<dyn ToolGroup>,
    name: &str,
    args: Value,
) -> Result<Value, DispatchError> {
    let args = args.as_object().cloned().unwrap();
    dispatch(
        db,
        &Rules::defaults(),
        group,
        name,
        &args,
        &caller(),
        &ctx(),
    )
    .await
}

fn refusal(r: Result<Value, DispatchError>) -> String {
    match r {
        Err(DispatchError::NotExecuted(m)) => m,
        Ok(v) => panic!("ran: {v}"),
        Err(DispatchError::Failed(m)) => panic!("failed: {m}"),
        Err(DispatchError::ApprovalBlocked(m) | DispatchError::RecoveryReview(m)) => {
            panic!("not the credential refusal: {m}")
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_prose_may_quote_vault_syntax_but_shell_arguments_may_not() {
    let (pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(SEED).execute(&db).await.unwrap();
    let plan: Arc<dyn ToolGroup> = Arc::new(Plan::new(db.clone()));

    // Accepted: plan item title, detail, acceptance criteria and notes.
    let detail = "Never write `${vault.api_token}` in a command; use a connection.";
    let criterion = "Docs explain why `{{ secret:key }}` is refused in shell arguments";
    let added = run(
        &db,
        &plan,
        "add_items",
        json!({ "items": [{
            "title": "Quote `{{secret:x}}` in the docs",
            "detail": detail,
            "acceptance": [criterion],
            "notes": "see `${vault.k}`",
        }] }),
    )
    .await
    .unwrap();
    assert_eq!(added["added"], json!(1), "{added}");
    let id = added["items"][0]["id"].as_str().unwrap().to_owned();
    let updated = run(
        &db,
        &plan,
        "update_item",
        json!({ "id": id, "detail": format!("{detail} Updated: `{{{{secret:y}}}}`.") }),
    )
    .await
    .unwrap();
    assert_eq!(updated["id"], json!(id), "{updated}");
    let (title, stored, acceptance): (String, String, String) = sqlx::query_as(
        "SELECT title, detail, acceptance::text FROM plan_items WHERE id = $1::uuid",
    )
    .bind(&id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(title, "Quote `{{secret:x}}` in the docs");
    assert_eq!(stored, format!("{detail} Updated: `{{{{secret:y}}}}`."));
    assert_eq!(
        serde_json::from_str::<Value>(&acceptance).unwrap(),
        json!([criterion])
    );

    // Refused: plan fields that are handed on, naming the field.
    let m = refusal(
        run(
            &db,
            &plan,
            "add_items",
            json!({ "items": [{ "title": "t", "touches": ["{{secret:k}}/**"] }] }),
        )
        .await,
    );
    assert_eq!(
        m,
        format!("{CREDENTIAL_REFUSAL} Matched argument: items[0].touches[0].")
    );

    // Refused: shell arguments, naming the argument; nothing ran.
    let dir = tempfile::tempdir().unwrap();
    let shell: Arc<dyn ToolGroup> = Arc::new(Shell::new(ShellConfig {
        workspace: WorkspaceConfig {
            root_path: dir.path().to_string_lossy().into_owned(),
            additional_paths: Vec::new(),
            session_folders: true,
        },
        sandbox_mode: octipus_tools::shell::sandbox::SandboxMode::Off,
        ssh_agent: false,
        cli_runtimes: Vec::new(),
        heavy: octipus_tools::heavy::HeavyLimits::default(),
    }));
    let marker = dir.path().join("ran");
    for (args, field) in [
        (
            json!({ "command": format!("touch {} {{{{secret:k}}}}", marker.display()) }),
            "command",
        ),
        (
            json!({ "command": format!("touch {}", marker.display()), "env": { "TOKEN": "${vault.api}" } }),
            "env.TOKEN",
        ),
    ] {
        let m = refusal(run(&db, &shell, "run", args).await);
        assert_eq!(
            m,
            format!("{CREDENTIAL_REFUSAL} Matched argument: {field}.")
        );
    }
    assert!(!marker.exists(), "a refused command ran");
    db.close().await;
    drop(pg);
}
