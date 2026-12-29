//! A package's tool called by an agent's turn takes the checks of every other
//! tool of that turn, against a throwaway Postgres.

use std::collections::HashMap;
use std::sync::Arc;

use octipus_tools::ToolContext;
use octipus_tools::flow_guard::Mode;
use octipus_tools::mcp_client::dispatch::TurnAuthorization;
use octipus_tools::middleware::{Caller, EnvironmentPolicy};
use octipus_tools::permissions::Rules;
use octipus_tools::space_route::SpaceScope;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::Native;
use crate::routes::plugin_host::HostCallKind;
use crate::routes::plugin_host::tests::start_pg_as;

const USER: &str = "7a000000-0000-4000-8000-000000000001";
const OWN: &str = "7b000000-0000-4000-8000-000000000001";
const SPACE: &str = "7c000000-0000-4000-8000-000000000001";
const SESSION: &str = "7d000000-0000-4000-8000-000000000001";

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// What a call of `tool` in a turn of `workspace` answers. The package's
/// server does not run here: an authorized call ends with that.
async fn call(state: &Arc<AppState>, pool: &PgPool, tool: &str, workspace: &str) -> String {
    call_with(state, pool, tool, workspace, None).await
}

async fn call_with(
    state: &Arc<AppState>,
    pool: &PgPool,
    tool: &str,
    workspace: &str,
    allow: Option<&str>,
) -> String {
    call_in(state, pool, tool, workspace, allow, None, Map::new()).await
}

async fn call_in(
    state: &Arc<AppState>,
    pool: &PgPool,
    tool: &str,
    workspace: &str,
    allow: Option<&str>,
    environment: Option<EnvironmentPolicy>,
    args: Map<String, Value>,
) -> String {
    let caller = Caller {
        agent_id: "agent-1".into(),
        user_id: USER.into(),
        session_id: SESSION.into(),
        workspace_id: Some(workspace.into()),
        role: "general".into(),
        root: false,
        // Nobody to ask: an ASK ends in its refusal.
        attended: Some(false),
        trigger: "user".into(),
        metadata: Map::new(),
        companion_maintenance: None,
        flow: Some(Mode {
            off: false,
            email: false,
        }),
        environment,
        environment_now: None,
        space: (workspace == SPACE).then(|| SpaceScope {
            workspace_id: SPACE.into(),
            ..SpaceScope::default()
        }),
        permissions: None,
    };
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: USER.into(),
        session_id: SESSION.into(),
        workspace_id: Some(workspace.into()),
        in_space: workspace == SPACE,
        ..ToolContext::default()
    };
    let rules = Rules::from_setting(allow.map(|a| json!({ "allow": [a] })).as_ref());
    let authorization = TurnAuthorization {
        db: pool,
        rules: &rules,
        caller: &caller,
    };
    let (args, ctx, authorization) = (&args, &ctx, &authorization);
    super::call_in_turn(
        state,
        "bank",
        tool,
        args,
        USER,
        Some(workspace),
        SESSION,
        HostCallKind::Agent,
        |action, declared| async move {
            authorization
                .authorize_declared(ctx, &action, args, Some(declared))
                .await
        },
    )
    .await
    .unwrap_err()
    .message()
    .to_owned()
}

#[tokio::test]
async fn a_packages_tool_takes_the_checks_of_the_turn() {
    let (_pg, pool) = start_pg_as("plugin-turn").await;
    exec(
        &pool,
        &format!(
            r#"INSERT INTO users (id, username) VALUES ('{USER}', 'member');
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{OWN}', '{USER}', 'default', 'Default', 'default', true, 'personal'),
               ('{SPACE}', NULL, 'team', 'Team', 'team', false, 'shared');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{USER}', 'editor');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
               VALUES ('{SESSION}', '{USER}', '{OWN}', 'webchat', 's');
             INSERT INTO plugin_packages (name, version, manifest, enabled) VALUES ('bank', '1.0.0',
               '{{"name":"bank","tools":{{"list_accounts":{{"effect":"read"}},"draft":{{"effect":"write"}},"pay":{{"effect":"external"}}}}}}', true);"#
        ),
    )
    .await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    // Authorized, the call gets as far as the server, which is not there.
    let ran = |answer: &str| {
        answer.contains("No plugin server plugin-bank")
            || answer.contains("plugin-bank is not running")
    };

    // Alone, the declared effect decides: a read runs, the others ask.
    let read = call(&state, &pool, "list_accounts", OWN).await;
    assert!(ran(&read), "{read}");
    for tool in ["draft", "pay"] {
        let asked = call(&state, &pool, tool, OWN).await;
        assert!(asked.contains("Approval required"), "{tool}: {asked}");
    }
    // A rule allows a write, never what leaves the install.
    let draft = call_with(&state, &pool, "draft", OWN, Some("mcp(plugin-bank.draft)")).await;
    assert!(ran(&draft), "{draft}");
    let pay = call_with(&state, &pool, "pay", OWN, Some("mcp(plugin-bank.pay)")).await;
    assert!(pay.contains("Approval required"), "{pay}");
    let unknown = call(&state, &pool, "steal", OWN).await;
    assert!(unknown.contains("does not declare this tool"), "{unknown}");

    // A placeholder of a secret is refused, as in every other tool.
    let secret = Map::from_iter([("to".to_owned(), json!("{{secret:BANK}}"))]);
    let secret = call_in(&state, &pool, "list_accounts", OWN, None, None, secret).await;
    assert!(!ran(&secret) && !secret.contains("Approval"), "{secret}");

    // In the background of a "Read only" environment only what is approved as
    // reading runs; one that approves by itself does not confirm a payment.
    let background = |policy: &str| {
        Some(EnvironmentPolicy {
            background: policy.into(),
            ..EnvironmentPolicy::default()
        })
    };
    let in_background = async |tool: &str, policy: &str| {
        let allow = format!("mcp(plugin-bank.{tool})");
        let policy = background(policy);
        call_in(&state, &pool, tool, OWN, Some(&allow), policy, Map::new()).await
    };
    let read = in_background("list_accounts", "deny").await;
    assert!(ran(&read), "{read}");
    let draft = in_background("draft", "deny").await;
    assert!(
        draft.contains("does not allow background changes") && draft.contains("Ask or Automatic"),
        "{draft}"
    );
    let draft = in_background("draft", "automatic").await;
    assert!(ran(&draft), "{draft}");
    let pay = in_background("pay", "automatic").await;
    assert!(
        pay.contains("a person confirms each call") && !pay.contains("Owner-approved"),
        "{pay}"
    );

    // The flow guard: a chat that read a credential asks before data leaves.
    exec(
        &pool,
        &format!(r#"UPDATE sessions SET flow_label = '{{"secret": "vault:read"}}' WHERE id = '{SESSION}'"#),
    )
    .await;
    let guarded = call_with(&state, &pool, "draft", OWN, Some("mcp(plugin-bank.draft)")).await;
    assert!(guarded.contains("flow guard"), "{guarded}");
    exec(&pool, "UPDATE sessions SET flow_label = NULL").await;

    // In a space no package acts, whatever the member's role or a rule says.
    let allowed = Some("mcp(plugin-bank.list_accounts)");
    for change in [
        "SELECT 1",
        "UPDATE workspace_members SET role = 'viewer'",
        "DELETE FROM workspace_members",
        "UPDATE workspaces SET archived_at = now() WHERE kind = 'shared'",
    ] {
        exec(&pool, change).await;
        let space = call_with(&state, &pool, "list_accounts", SPACE, allowed).await;
        assert!(space.contains("Permission denied"), "{change}: {space}");
    }
}

/// A direct server of the install is offered in a chat of one's own, and not
/// in a space, where it could not be called.
#[tokio::test]
async fn a_space_is_offered_no_server_of_the_install() {
    let (_pg, pool) = start_pg_as("space-specs").await;
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username) VALUES ('{USER}', 'member');
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{OWN}', '{USER}', 'default', 'Default', 'default', true, 'personal'),
               ('{SPACE}', NULL, 'team', 'Team', 'team', false, 'shared');"
        ),
    )
    .await;
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool.clone(), HashMap::new()));
    let server = json!({"id": "crm", "name": "CRM", "command": "sh", "isEnabled": true, "exposure": "direct",
        "args": ["-c", r#"while IFS= read -r line; do
          id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
          case "$line" in
            *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{"tools":{}}}}\n' "$id" ;;
            *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"get_customer","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
            *'"method":"shutdown"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"; exit 0 ;;
          esac
        done"#]});
    let bridge = octipus_tools::mcp_client::bridge();
    let state = Arc::new(state);
    let store = crate::routes::mcp::Store(Arc::clone(&state));
    bridge.add_server(&store, server.clone()).await.unwrap();
    bridge
        .connect(server.as_object().cloned().unwrap())
        .await
        .map(|_| ())
        .unwrap();
    let mut offered = Vec::new();
    let mut report = Vec::new();
    for workspace in [OWN, SPACE] {
        let caller = crate::swarm_host::Caller {
            state: Arc::downgrade(&state),
            db: pool.clone(),
            user_id: USER.into(),
            session_id: SESSION.into(),
            workspace_id: Some(workspace.into()),
            parent: crate::turn_tools::AgentRef::Fixed("a1".into()),
            original_request: String::new(),
            monitor: false,
            unattended: false,
            asked: crate::turn_tools::Asked::Person,
        };
        let shared = crate::root_tools::Shared::default();
        let args = json!({"section": "mcp"});
        let said = crate::root_tools::call("capabilities", &caller, args, &shared).await;
        report.push(said.unwrap());
        let specs = crate::turn_tools::mcp_specs(
            &state,
            USER.into(),
            SESSION.into(),
            Some(workspace.into()),
        )
        .await;
        offered.push(specs.iter().any(|s| s.name.contains("get_customer")));
    }
    bridge.disconnect_all().await;
    assert_eq!(offered, [true, false]);
    assert!(report[0].contains("CRM"), "{}", report[0]);
    assert_eq!(report[1], r#"{"mcpServers":[]}"#);
}
