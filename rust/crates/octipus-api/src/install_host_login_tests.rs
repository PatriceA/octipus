//! KI #67: the install host resolves a saved browser Login natively
//! (`getLoginAuthorized`): only for its own origin, the browser tool, an
//! admitted agent, and never in a space. Before, every Login use was refused.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::collections::HashMap;

use octipus_tools::ToolContext;
use octipus_tools::browser::BrowserHost;

use crate::AppState;
use crate::pipeline::Native;
use crate::routes::vault::{LoginInput, LoginOptions, save_login};

const USER: &str = "7d000000-0000-4000-8000-000000000001";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_logins_resolve_for_their_origin_tool_and_agent() {
    let (_pg, _, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username) VALUES ($1::uuid, 'u')")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    let native = Native::new(
        db.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    );
    let save = |name: &'static str, tools: Option<Vec<String>>, agents: Option<Vec<String>>| {
        let native = &native;
        async move {
            save_login(
                native,
                USER,
                &LoginInput {
                    name: Some(name),
                    username: Some("ann"),
                    password: Some("s3cret"),
                    domain: "https://app.example.org",
                    insecure: None,
                },
                LoginOptions {
                    tools,
                    agents,
                    ..LoginOptions::default()
                },
            )
            .await
            .map_err(|_| "save")
            .unwrap();
        }
    };
    save("site", None, None).await;
    save("other-tool", Some(vec!["browser-ext".into()]), None).await;
    save("agent-only", None, Some(vec!["agent-7".into()])).await;
    let state = AppState::new(None, None).unwrap().with_native(native);
    let host = crate::install_host::InstallHost::load(&state)
        .await
        .unwrap();
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let origin = "https://app.example.org";

    let l = host.login(&ctx, "site", origin).await.unwrap().unwrap();
    assert_eq!(
        (l.username.as_str(), l.password.as_str()),
        ("ann", "s3cret")
    );
    // Another origin, a Login limited to another tool or agent: none.
    assert!(
        host.login(&ctx, "site", "https://evil.example")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        host.login(&ctx, "other-tool", origin)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        host.login(&ctx, "agent-only", origin)
            .await
            .unwrap()
            .is_none()
    );
    let agent7 = ToolContext {
        agent_id: "agent-7".into(),
        ..ctx.clone()
    };
    assert!(
        host.login(&agent7, "agent-only", origin)
            .await
            .unwrap()
            .is_some()
    );
    // Never in a space.
    let space = ToolContext {
        in_space: true,
        ..ctx.clone()
    };
    assert!(host.login(&space, "site", origin).await.unwrap().is_none());
    db.close().await;
}
