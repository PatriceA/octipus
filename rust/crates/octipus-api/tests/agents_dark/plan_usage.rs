//! The plan windows a CLI reports while it runs reach the status panel.
use super::chat_qa::setting;
use super::*;

/// A `claude` that answers "done" after the events in `events`.
const CLAUDE: &str = r#"#!/bin/sh
dir=$(dirname "$0")
[ "$1" = "--version" ] && { echo 2.0.0; exit 0; }
echo '{"type":"system","subtype":"init","session_id":"11111111-1111-4111-8111-111111111111"}'
cat "$dir/events"
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done"}'
"#;

#[tokio::test]
async fn a_runs_plan_usage_reaches_the_status_panel() {
    use std::os::unix::fs::PermissionsExt;
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let bin = tempfile::tempdir().unwrap();
    let claude = bin.path().join("claude");
    std::fs::write(&claude, CLAUDE).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let report = |windows: Value| {
        let event = json!({"type": "rate_limit_event",
            "rate_limit_info": {"status": "allowed", "unifiedWindows": windows}});
        std::fs::write(bin.path().join("events"), event.to_string() + "\n").unwrap();
    };
    setting(
        &pool,
        "cliModels.claudeCode.binaryPath",
        claude.to_str().unwrap(),
        "string",
    )
    .await;
    let root = tempfile::tempdir().unwrap();
    setting(
        &pool,
        "workspace.rootPath",
        root.path().to_str().unwrap(),
        "string",
    )
    .await;
    exec(
        &pool,
        "INSERT INTO model_config (name, provider, model_id, is_enabled, is_default, supports_tools)
         VALUES ('claude-cli', 'cli', 'cli/claude', true, true, true)",
    )
    .await;
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into(), "gateway".into()])
            .with_native(Native::new(pool.clone(), Env::default())),
    ));
    let say = async || {
        let body = json!({"message": "Summarise the release notes for me please",
            "sessionId": CHAT, "channel": "webchat"});
        let reply = send(&app, "POST", "/api/chat", "alice", body).await.1;
        assert!(reply.to_string().contains("done"), "{reply}");
    };
    let at = chrono::Utc::now() + chrono::Duration::hours(3);
    let (soon, past) = (at.timestamp(), at.timestamp() - 86_400);
    report(json!({
        "five_hour": {"utilization": 0.2, "resetsAt": soon},
        "seven_day": {"utilization": 0.41, "resetsAt": soon},
        "seven_day_overage_included": {"utilization": 0.99, "resetsAt": past},
    }));
    say().await;
    // The next run names one window; the other keeps its number.
    report(json!({"five_hour": {"utilization": 0.85, "resetsAt": soon}}));
    say().await;

    let (status, body) = send(&app, "GET", "/api/models/cli/status", "admin", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tool = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "Claude Code")
        .unwrap();
    let windows: Vec<(&str, f64)> = tool["planUsage"]["windows"]
        .as_array()
        .unwrap_or_else(|| panic!("no plan usage: {tool}"))
        .iter()
        .map(|w| {
            assert!(w["at"].is_string() && w["resetsAt"].is_string(), "{w}");
            (
                w["label"].as_str().unwrap(),
                w["usedPercent"].as_f64().unwrap(),
            )
        })
        .collect();
    // Fullest first; the window that has reset is gone.
    assert_eq!(windows, [("5-hour limit", 85.0), ("Weekly limit", 41.0)]);
    assert!(tool["planUsage"]["checkedAt"].is_string(), "{tool}");
}
