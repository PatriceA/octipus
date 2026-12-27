//! `routeApprovalFor`'s space branch (src/security/approval-route.ts) for a
//! caller with a space scope: membership, archive and the room's door read
//! live, the role cap, the `listen` rule, personal-only and coding-agent
//! configuration refusals, federated audiences, the I6 asks, the personal
//! read marking the session, and the shared-workspace caller without a
//! scope still denied. Reasons are Node's text.
//!
//! Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use octipus_tools::middleware::{ApprovalCall, Caller, Route, Routed, route_approval};
use octipus_tools::permissions::Level;
use octipus_tools::space_route::{SpaceScope, is_agent_config_path};
use serde_json::{Value, json};
use sqlx::PgPool;

const OWNER: &str = "11111111-1111-4111-8111-111111111111";
const EDITOR: &str = "22222222-2222-4222-8222-222222222222";
const COMMENTER: &str = "33333333-3333-4333-8333-333333333333";
const VIEWER: &str = "44444444-4444-4444-8444-444444444444";
const STRANGER: &str = "55555555-5555-4555-8555-555555555555";
const REMOTE: &str = "66666666-6666-4666-8666-666666666666";
const SPACE: &str = "77777777-7777-4777-8777-777777777777";
const SESSION: &str = "88888888-8888-4888-8888-888888888888";
const ROOM: &str = "99999999-9999-4999-8999-999999999999";
const INSTANCE: &str = "abcdefghijklmnopqrstuvwxyz";

async fn seed(db: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO federation_instances (instance_id, public_key) VALUES ('{INSTANCE}', 'k');
         INSERT INTO users (id, username, preferences) VALUES
           ('{OWNER}', 'owner', '{{}}'), ('{EDITOR}', 'editor', '{{}}'), ('{COMMENTER}', 'commenter', '{{}}'),
           ('{VIEWER}', 'viewer', '{{}}'), ('{STRANGER}', 'stranger', '{{}}');
         INSERT INTO users (id, username, preferences, kind, remote_instance_id, remote_user_ref)
           VALUES ('{REMOTE}', '~remote', '{{}}', 'remote', '{INSTANCE}', 'r1');
         INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES ('{SPACE}', 'shared', 'Team Space', 'team', '/s');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
           ('{SPACE}', '{OWNER}', 'owner'), ('{SPACE}', '{EDITOR}', 'editor'),
           ('{SPACE}', '{COMMENTER}', 'commenter'), ('{SPACE}', '{VIEWER}', 'viewer');
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
           ('{SESSION}', '{EDITOR}', '{SPACE}', 'webchat', 's');
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, room_visibility) VALUES
           ('{ROOM}', '{OWNER}', '{SPACE}', 'webchat', 'r', 'room', 'private');
         INSERT INTO room_members (session_id, user_id) VALUES ('{ROOM}', '{OWNER}');"
    )))
    .execute(db)
    .await
    .unwrap();
}

fn caller(user: &str, session: &str) -> Caller {
    Caller {
        agent_id: "agent".into(),
        user_id: user.into(),
        session_id: session.into(),
        workspace_id: Some(SPACE.into()),
        attended: Some(true),
        trigger: "user".into(),
        space: Some(SpaceScope {
            workspace_id: SPACE.into(),
            hosts: false,
            audience_federated: false,
        }),
        ..Caller::default()
    }
}

fn call(tool: &str, action: &str, name: &str, args: Value) -> ApprovalCall {
    let Value::Object(args) = args else {
        panic!("object args")
    };
    ApprovalCall {
        tool_id: tool.into(),
        action: action.into(),
        tool_name: Some(name.into()),
        scoped_args: args.clone(),
        args: Some(args),
    }
}

async fn route(db: &PgPool, c: &Caller, a: &ApprovalCall, level: Level) -> Routed {
    route_approval(db, c, a, level, None, None)
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()))
}

fn denied(r: &Routed) -> (&str, &str) {
    assert_eq!(r.route, Route::Deny, "{r:?}");
    (
        r.reason.as_deref().unwrap_or(""),
        r.source.as_deref().unwrap_or(""),
    )
}

async fn set_label(db: &PgPool, session: &str, label: Value) {
    sqlx::query("UPDATE sessions SET flow_label = $2::jsonb WHERE id = $1::uuid")
        .bind(session)
        .bind(label.to_string())
        .execute(db)
        .await
        .unwrap();
}

#[test]
fn agent_config_paths_match_node() {
    for p in [
        ".claude/settings.json",
        "a/.CODEX/x",
        "./.mcp.json",
        "x\\.gemini\\y",
    ] {
        assert!(is_agent_config_path(p), "{p}");
    }
    for p in ["src/claude.rs", ".mcp.json.bak", "docs/.claudex/x"] {
        assert!(!is_agent_config_path(p), "{p}");
    }
}

/// A retained caller must lose authority as soon as the database changes.
#[tokio::test(flavor = "multi_thread")]
async fn membership_revocation_and_account_disable_are_live() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let c = caller(EDITOR, SESSION);
    let read = call("notes", "read", "read_note", json!({ "id": "n" }));
    let started = std::time::Instant::now();
    for _ in 0..16 {
        assert_eq!(
            route(&db, &c, &read, Level::Allow).await.route,
            Route::Execute
        );
    }
    eprintln!(
        "16 live space permission decisions: {:?}",
        started.elapsed()
    );

    sqlx::query("UPDATE users SET is_active = false WHERE id = $1::uuid")
        .bind(EDITOR)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        denied(&route(&db, &c, &read, Level::Allow).await),
        ("you are no longer a member of this space", "space-role")
    );
    sqlx::query("UPDATE users SET is_active = true WHERE id = $1::uuid")
        .bind(EDITOR)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        route(&db, &c, &read, Level::Allow).await.route,
        Route::Execute
    );

    sqlx::query(
        "DELETE FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(SPACE)
    .bind(EDITOR)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        denied(&route(&db, &c, &read, Level::Allow).await),
        ("you are no longer a member of this space", "space-role")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn guest_room_scope_requires_an_exact_array_entry_on_every_call() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::query("UPDATE workspace_members SET role = 'guest', scope = '{}'::jsonb WHERE workspace_id = $1::uuid AND user_id = $2::uuid")
        .bind(SPACE)
        .bind(EDITOR)
        .execute(&db)
        .await
        .unwrap();
    let c = caller(EDITOR, ROOM);
    let read = call("notes", "read", "read_note", json!({ "id": "n" }));
    // Neither an object key nor a scalar that looks like a room grants access.
    for scope in [
        json!({}),
        json!({ "rooms": null }),
        json!({ "rooms": ROOM }),
        json!({ "rooms": { (ROOM): true } }),
        json!({ "rooms": [] }),
        json!({ "rooms": [SESSION] }),
    ] {
        sqlx::query("UPDATE workspace_members SET scope = $3::jsonb WHERE workspace_id = $1::uuid AND user_id = $2::uuid")
            .bind(SPACE)
            .bind(EDITOR)
            .bind(scope.to_string())
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            denied(&route(&db, &c, &read, Level::Allow).await),
            ("you no longer have access to this room", "space-role"),
            "{scope}"
        );
    }
    sqlx::query("UPDATE workspace_members SET scope = $3::jsonb WHERE workspace_id = $1::uuid AND user_id = $2::uuid")
        .bind(SPACE)
        .bind(EDITOR)
        .bind(json!({ "rooms": [ROOM] }).to_string())
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        route(&db, &c, &read, Level::Allow).await.route,
        Route::Execute
    );
    sqlx::query("UPDATE workspace_members SET scope = '{}'::jsonb WHERE workspace_id = $1::uuid AND user_id = $2::uuid")
        .bind(SPACE)
        .bind(EDITOR)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        denied(&route(&db, &c, &read, Level::Allow).await).0,
        "you no longer have access to this room"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_space_and_user_ids_refuse_without_sql_cast_errors() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let read = call("notes", "read", "read_note", json!({ "id": "n" }));
    for invalid in ["", "not-a-uuid", "11111111-1111-4111-8111-11111111111z"] {
        let invalid_user = caller(invalid, SESSION);
        let mut invalid_space = caller(EDITOR, SESSION);
        invalid_space.space.as_mut().unwrap().workspace_id = invalid.into();
        for c in [invalid_user, invalid_space] {
            assert_eq!(
                denied(&route(&db, &c, &read, Level::Allow).await),
                ("you are no longer a member of this space", "space-role")
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn space_branch_decides_like_node() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let write = call("notes", "write", "create_note", json!({ "title": "t" }));
    let read = call("notes", "read", "read_note", json!({ "id": "n" }));

    // An editor's write in a clean session runs.
    let r = route(&db, &caller(EDITOR, SESSION), &write, Level::Allow).await;
    assert_eq!(r.route, Route::Execute, "{r:?}");

    // Membership, role and archive are read at the decision.
    let r = route(&db, &caller(STRANGER, SESSION), &read, Level::Allow).await;
    assert_eq!(
        denied(&r),
        ("you are no longer a member of this space", "space-role")
    );
    let r = route(&db, &caller(VIEWER, SESSION), &read, Level::Allow).await;
    assert_eq!(
        denied(&r).0,
        "your role (viewer) cannot run the agent in this space"
    );
    let r = route(&db, &caller(COMMENTER, SESSION), &read, Level::Allow).await;
    assert_eq!(r.route, Route::Execute, "{r:?}");
    let r = route(&db, &caller(COMMENTER, SESSION), &write, Level::Allow).await;
    assert_eq!(
        denied(&r).0,
        "your role (commenter) can only read and comment in this space; notes.create_note is not allowed"
    );
    sqlx::query("UPDATE workspace_members SET role = 'viewer' WHERE user_id = $1::uuid")
        .bind(EDITOR)
        .execute(&db)
        .await
        .unwrap();
    let r = route(&db, &caller(EDITOR, SESSION), &write, Level::Allow).await;
    assert_eq!(
        denied(&r).0,
        "your role (viewer) cannot run the agent in this space"
    );
    sqlx::query("UPDATE workspace_members SET role = 'editor' WHERE user_id = $1::uuid")
        .bind(EDITOR)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE workspaces SET archived_at = now() WHERE id = $1::uuid")
        .bind(SPACE)
        .execute(&db)
        .await
        .unwrap();
    let r = route(&db, &caller(EDITOR, SESSION), &read, Level::Allow).await;
    assert_eq!(denied(&r).0, "this space is archived");
    sqlx::query("UPDATE workspaces SET archived_at = NULL WHERE id = $1::uuid")
        .bind(SPACE)
        .execute(&db)
        .await
        .unwrap();

    // A private room's door: the owner is in it, the editor is not.
    let r = route(&db, &caller(OWNER, ROOM), &read, Level::Allow).await;
    assert_eq!(r.route, Route::Execute, "{r:?}");
    let r = route(&db, &caller(EDITOR, ROOM), &read, Level::Allow).await;
    assert_eq!(denied(&r).0, "you no longer have access to this room");

    // A listen turn only reads.
    let mut listen = caller(EDITOR, SESSION);
    listen.trigger = "listen".into();
    assert_eq!(
        route(&db, &listen, &read, Level::Allow).await.route,
        Route::Execute
    );
    let r = route(&db, &listen, &write, Level::Allow).await;
    assert_eq!(
        denied(&r).0,
        "nobody asked for this turn, so it only reads; notes.create_note is not allowed"
    );

    // Personal-only tools and a coding agent's configuration.
    let r = route(
        &db,
        &caller(EDITOR, SESSION),
        &call("scheduling", "create", "create_schedule", json!({})),
        Level::Allow,
    )
    .await;
    assert_eq!(
        denied(&r).0,
        "create_schedule acts on your personal account and automation, so it is not available in a shared space"
    );
    let r = route(
        &db,
        &caller(EDITOR, SESSION),
        &call(
            "filesystem",
            "write",
            "write_file",
            json!({ "path": ".claude/settings.json" }),
        ),
        Level::Allow,
    )
    .await;
    assert_eq!(
        denied(&r).0,
        ".claude/settings.json is a coding agent's configuration and cannot be written in a shared space, where it would act in other members' runs"
    );

    // I6: a write after private data asks, naming the space.
    set_label(&db, SESSION, json!({ "private": "data:query" })).await;
    let r = route(&db, &caller(EDITOR, SESSION), &write, Level::Allow).await;
    assert_eq!(r.route, Route::AskHuman, "{r:?}");
    assert_eq!(r.level, Level::Ask);
    assert_eq!(r.source.as_deref(), Some("space-flow"));
    assert_eq!(
        r.reason.as_deref(),
        Some(
            "notes.create_note writes data from your personal sources (data:query) into Team Space"
        )
    );
    // A DENY stays a DENY.
    let r = route(&db, &caller(EDITOR, SESSION), &write, Level::Deny).await;
    assert_eq!(r.route, Route::Deny);

    // A remote member joins: credential material never goes into the space.
    sqlx::query(
        "INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ($1::uuid, $2::uuid, 'editor')",
    )
    .bind(SPACE)
    .bind(REMOTE)
    .execute(&db)
    .await
    .unwrap();
    let r = route(&db, &caller(EDITOR, SESSION), &write, Level::Allow).await;
    assert_eq!(
        r.reason.as_deref(),
        Some(
            "notes.create_note writes data from your personal sources (data:query) into Team Space; members of this space on other installs will read it"
        )
    );
    set_label(&db, SESSION, json!({ "secret": "shell:execute" })).await;
    let r = route(&db, &caller(EDITOR, SESSION), &write, Level::Allow).await;
    assert_eq!(
        denied(&r),
        (
            "flow guard: this session read credential material (shell:execute), and notes:write writes into a space that members on other installs read; nothing goes there",
            "space-federated"
        )
    );
    // A federated run: personal reads never reach the other installs.
    let mut federated = caller(EDITOR, SESSION);
    federated.space.as_mut().unwrap().audience_federated = true;
    set_label(&db, SESSION, json!({})).await;
    let r = route(
        &db,
        &federated,
        &call("data", "query", "query", json!({})),
        Level::Allow,
    )
    .await;
    assert_eq!(
        denied(&r).0,
        "flow guard: members of this room on other installs read what this run produces, and data:query reads personal data; personal data never goes to them"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn personal_reads_mark_the_session_and_rooms_ask() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let personal = call("data", "query", "query", json!({}));
    // A read through a personal connection runs and marks the session private.
    let r = route(&db, &caller(EDITOR, SESSION), &personal, Level::Allow).await;
    assert_eq!(r.route, Route::Execute, "{r:?}");
    let label: String =
        sqlx::query_scalar("SELECT flow_label::text FROM sessions WHERE id = $1::uuid")
            .bind(SESSION)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&label).unwrap(),
        json!({ "private": "data:query" })
    );

    // In a room the same read asks the requester: the answer is posted there.
    let r = route(&db, &caller(OWNER, ROOM), &personal, Level::Allow).await;
    assert_eq!(r.route, Route::AskHuman, "{r:?}");
    assert_eq!(r.source.as_deref(), Some("space-room"));
    assert_eq!(
        r.reason.as_deref(),
        Some(
            "data.query reads your private data, and the answer is posted in this room where every member reads it: approving shares it with them"
        )
    );

    // Without a space scope a shared workspace still refuses everything.
    let mut unscoped = caller(EDITOR, SESSION);
    unscoped.space = None;
    let r = route(
        &db,
        &unscoped,
        &call("notes", "read", "read_note", json!({})),
        Level::Allow,
    )
    .await;
    assert_eq!(
        denied(&r),
        (
            "this agent has no space scope, so nothing may run in the space",
            "space-role"
        )
    );
}

/// The scorer host in a space (`authorizeScorerCommand` →
/// `routeApprovalFor` with `context.space`): the child's role cap decides
/// its verification command; a space child whose caller lost the scope is
/// refused, never run as a personal call.
#[tokio::test(flavor = "multi_thread")]
async fn scorer_commands_in_a_space_follow_the_space_branch() {
    use octipus_agent::swarm::ScorerHost;
    use octipus_tools::permissions::Rules;
    use octipus_tools::scorers::{ScorerScope, ScorerSettings, ToolScorerHost};
    use octipus_tools::shell::ShellConfig;
    use octipus_tools::shell::sandbox::SandboxMode;
    use octipus_tools::{ToolContext, WorkspaceConfig};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().into_owned();
    let host = |c: Caller| {
        let settings = ScorerSettings {
            shell: ShellConfig {
                workspace: WorkspaceConfig {
                    root_path: root.clone(),
                    additional_paths: Vec::new(),
                    session_folders: true,
                },
                sandbox_mode: SandboxMode::Off,
                ssh_agent: false,
                cli_runtimes: Vec::new(),
                heavy: octipus_tools::heavy::HeavyLimits::default(),
            },
            flow_guard: true,
        };
        let scope = ScorerScope {
            ctx: ToolContext {
                user_id: c.user_id.clone(),
                session_id: c.session_id.clone(),
                workspace_id: Some(SPACE.into()),
                in_space: true,
                ..ToolContext::default()
            },
            caller: c,
            can_run_commands: true,
            workspace_root: Some(root.clone()),
            tree_root: Some(root.clone()),
            ..ScorerScope::default()
        };
        ToolScorerHost::new(
            db.clone(),
            Rules::defaults(),
            settings,
            scope,
            Arc::new(AtomicBool::new(false)),
        )
    };
    let deadline = || Instant::now() + Duration::from_mins(1);

    let commenter = host(caller(COMMENTER, SESSION));
    let refused = format!("{:?}", commenter.command("true", None, deadline()).await);
    assert!(
        refused.contains("your role (commenter) can only read and comment in this space"),
        "{refused}"
    );
    let mut lost = caller(EDITOR, SESSION);
    lost.space = None;
    let refused = format!("{:?}", host(lost).command("true", None, deadline()).await);
    assert!(
        refused.contains("Scorer checks in a shared space are not supported by this server yet"),
        "{refused}"
    );
    let editor = format!(
        "{:?}",
        host(caller(EDITOR, SESSION))
            .command("true", None, deadline())
            .await
    );
    // The editor passes the space branch; the plain shell policy decides.
    assert!(
        editor.contains("refused: shell.execute is ASK for this user"),
        "{editor}"
    );
    // KI #65: viewer, guest and revoked callers, read live per check.
    let viewer = format!(
        "{:?}",
        host(caller(VIEWER, SESSION))
            .command("true", None, deadline())
            .await
    );
    let refusal = |r: &str, why: &str| {
        assert!(
            r.contains(&format!(
                "refused: shell.execute is DENY for this user ({why})"
            )) && r.contains("retryable: Some(false)"),
            "{r}"
        );
    };
    refusal(
        &viewer,
        "your role (viewer) cannot run the agent in this space",
    );
    sqlx::query("UPDATE workspace_members SET role = 'guest', scope = '{}'::jsonb WHERE workspace_id = $1::uuid AND user_id = $2::uuid")
        .bind(SPACE)
        .bind(COMMENTER)
        .execute(&db)
        .await
        .unwrap();
    let guest = format!("{:?}", commenter.command("true", None, deadline()).await);
    refusal(
        &guest,
        "your role (guest) can only read and comment in this space; shell.run is not allowed",
    );
    let editor_host = host(caller(EDITOR, SESSION));
    sqlx::query(
        "DELETE FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(SPACE)
    .bind(EDITOR)
    .execute(&db)
    .await
    .unwrap();
    let revoked = format!("{:?}", editor_host.command("true", None, deadline()).await);
    refusal(&revoked, "you are no longer a member of this space");
}

/// Node keeps a gained taint in its in-memory label when the row write
/// fails; Rust has only the row, so a personal read whose private taint
/// cannot be stored must not run (later egress would see no taint).
#[tokio::test(flavor = "multi_thread")]
async fn personal_read_refuses_when_the_taint_cannot_be_stored() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_label() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'flow label store down'; END $$;
         CREATE TRIGGER refuse_label BEFORE UPDATE OF flow_label ON sessions
           FOR EACH ROW EXECUTE FUNCTION refuse_label();",
    )
    .execute(&db)
    .await
    .unwrap();
    let personal = call("data", "query", "query", json!({}));
    let err = route_approval(
        &db,
        &caller(EDITOR, SESSION),
        &personal,
        Level::Allow,
        None,
        None,
    )
    .await
    .expect_err("a personal read without its stored taint must not run");
    assert_eq!(
        err.message(),
        "data.query reads personal data, and the session's flow label could not be recorded; nothing ran"
    );
    let label: Option<String> =
        sqlx::query_scalar("SELECT flow_label::text FROM sessions WHERE id = $1::uuid")
            .bind(SESSION)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(label, None);
}
