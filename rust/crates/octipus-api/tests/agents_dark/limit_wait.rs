//! A usage limit of the conversation's CLI: it waits, wakes after the reset
//! and continues, without a user message.
use super::chat_qa::setting;
use super::*;

/// A `claude` that answers "done", or its usage limit while `limited` exists.
const CLAUDE: &str = r#"#!/bin/sh
dir=$(dirname "$0")
echo run >> "$dir/runs"
echo '{"type":"system","subtype":"init","session_id":"11111111-1111-4111-8111-111111111111"}'
if [ -e "$dir/limited" ]; then
  cat "$dir/limited"
  echo '{"type":"result","subtype":"success","is_error":true,"num_turns":1,"result":"You have hit your session limit"}'
  exit 1
fi
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done"}'
"#;

type Wait = (String, String, i64);

/// The conversation's waits, oldest first: status, name, minutes to go.
async fn waits(pool: &PgPool) -> Vec<Wait> {
    sqlx::query_as(
        "SELECT status, name, (extract(epoch FROM next_check_at - now()) / 60)::bigint
           FROM monitors WHERE source ? 'usageLimit' ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn statuses(waits: &[Wait]) -> Vec<&str> {
    waits.iter().map(|w| w.0.as_str()).collect()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one conversation from the limit to the end
async fn a_usage_limit_waits_for_its_reset_and_continues() {
    use std::os::unix::fs::PermissionsExt;
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let bin = tempfile::tempdir().unwrap();
    let claude = bin.path().join("claude");
    std::fs::write(&claude, CLAUDE).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let limited = bin.path().join("limited");
    let limit = |resets: i64| {
        let event = json!({"type": "rate_limit_event", "rate_limit_info":
            {"status": "rejected", "resetsAt": resets, "rateLimitType": "five_hour"}});
        std::fs::write(&limited, event.to_string() + "\n").unwrap();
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
    let start = || {
        Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_dark_groups(vec!["agents".into(), "chat".into(), "gateway".into()])
                .with_native(Native::new(pool.clone(), Env::default())),
        )
    };
    let app = router(start());
    let say = async |channel: &str| {
        let body = json!({"message": "Summarise the release notes for me please",
            "sessionId": CHAT, "channel": channel});
        send(&app, "POST", "/api/chat", "alice", body)
            .await
            .1
            .to_string()
    };

    // An API caller has its own retry.
    limit((chrono::Utc::now() + chrono::Duration::hours(3)).timestamp());
    let reply = say("api").await;
    assert!(reply.contains("Quota exhausted"), "{reply}");
    assert!(waits(&pool).await.is_empty(), "{reply}");
    // The owner's chat waits, once, until shortly after the reset.
    let reply = say("webchat").await;
    assert!(reply.contains("continues here by itself"), "{reply}");
    say("webchat").await;
    let armed = waits(&pool).await;
    assert_eq!(statuses(&armed), ["armed"]);
    assert!((180..=182).contains(&armed[0].2), "{armed:?}");

    // The next working turn ends the wait.
    std::fs::remove_file(&limited).unwrap();
    exec(&pool, "DELETE FROM kv_store WHERE key LIKE 'quota:%'").await;
    let reply = say("webchat").await;
    assert!(reply.contains("done"), "{reply}");
    let ended = async |want: &[&str]| {
        for _ in 0..300 {
            if statuses(&waits(&pool).await) == want {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("want {want:?}, got {:?}", waits(&pool).await);
    };
    ended(&["cancelled"]).await;

    // Another limit without a reset time. After a restart the wake still
    // comes; the limit is still there, so it waits again.
    std::fs::write(&limited, "").unwrap();
    let reply = say("webchat").await;
    assert!(reply.contains("tries again at"), "{reply}");
    let due = async || {
        exec(&pool, "DELETE FROM kv_store WHERE key LIKE 'quota:%'").await;
        exec(
            &pool,
            "UPDATE monitors SET next_check_at = now(), source = source || jsonb_build_object('at', now())
              WHERE status = 'armed'",
        )
        .await;
    };
    due().await;
    let state = start();
    let _router = router(Arc::clone(&state));
    let tasks = octipus_api::boot_workers::start(&state);
    ended(&["cancelled", "completed", "armed"]).await;
    // The limit is over: the wake does the work.
    std::fs::remove_file(&limited).unwrap();
    due().await;
    ended(&["cancelled", "completed", "completed"]).await;
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    let last: String = sqlx::query_scalar(
        "SELECT content FROM messages WHERE session_id = $1::uuid AND role = 'assistant'
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(CHAT)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(last.contains("done"), "{last}");
}
