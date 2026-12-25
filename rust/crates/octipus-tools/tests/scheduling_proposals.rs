//! `scheduling__propose_schedule`: an offer is stored switched off, tied to
//! its conversation, and there is no way around the user's answer.
//! Needs Docker (label `octipus-rust-test=1`, removed on drop).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use octipus_tools::{Scheduling, ToolContext, ToolGroup, call};
use serde_json::{Value, json};

const USER: &str = "11111111-1111-4111-8111-111111111111";
const CHAT: &str = "cccccccc-0000-4000-8000-000000000001";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // one proposal from offer to acceptance
async fn a_proposal_waits_for_the_user() {
    let (_pg, _url, pool) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username) VALUES ($1::uuid, 'u1')")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    let group: Arc<dyn ToolGroup> = Arc::new(Scheduling::new(pool.clone()));
    let run = async |tool: &'static str, root: bool, session: String, args: Value| {
        let ctx = ToolContext {
            user_id: USER.into(),
            session_id: session,
            root,
            ..ToolContext::default()
        };
        let (group, args) = (Arc::clone(&group), args.as_object().cloned().unwrap());
        tokio::task::spawn_blocking(move || call(group.as_ref(), tool, &args, &ctx))
            .await
            .unwrap()
            .unwrap()
    };
    let propose = async |root: bool, session: String, args: Value| {
        run("propose_schedule", root, session, args).await
    };
    let weekly = json!({"name": "Report", "kind": "agent", "text": "Write it", "reason": "Every Monday",
        "cron_expression": "0 9 * * 1"});
    let with = |key: &str, value: Value| {
        let mut args = weekly.clone();
        args[key] = value;
        args
    };

    // Refused: another agent, no conversation, no or two times, a past time.
    let mut both = weekly.clone();
    both["at"] = json!("2099-01-01T09:00:00Z");
    let mut past = both.clone();
    past.as_object_mut().unwrap().remove("cron_expression");
    past["at"] = json!("2020-01-01T09:00:00Z");
    for (root, session, args) in [
        (false, CHAT, weekly.clone()),
        (true, "", weekly.clone()),
        (true, CHAT, both),
        (true, CHAT, past),
        (true, CHAT, with("cron_expression", json!("tomorrow"))),
        (true, CHAT, with("kind", json!("webhook"))),
        (true, CHAT, with("text", json!(" "))),
    ] {
        let answer = propose(root, session.into(), args.clone()).await;
        assert!(answer["error"].is_string(), "{args}: {answer}");
    }

    let answer = propose(true, CHAT.into(), weekly.clone()).await;
    assert_eq!(answer["proposed"], true, "{answer}");
    let row: (String, bool, String, String) = sqlx::query_as(
        "SELECT id::text, is_enabled, trigger_config::text, action_config::text FROM hooks",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let json = |text: &str| serde_json::from_str::<Value>(text).unwrap();
    assert!(!row.1, "a proposal is switched off");
    assert_eq!(
        json(&row.2),
        json!({"cronExpression": "0 9 * * 1", "proposal": {"sessionId": CHAT, "reason": "Every Monday"}})
    );
    assert_eq!(json(&row.3)["agentPrompt"], "Write it");

    // One open proposal per conversation, ten for the user.
    let again = propose(true, CHAT.into(), weekly.clone()).await;
    assert!(again["error"].is_string(), "{again}");
    let once = json!({"name": "Trip", "kind": "reminder", "text": "Pack", "reason": "Your trip",
        "at": "2099-01-01T09:00:00+01:00"});
    let mut offered = 0;
    for n in 2..=12 {
        let session = format!("cccccccc-0000-4000-8000-0000000000{n:02}");
        let answer = propose(true, session, once.clone()).await;
        offered += i32::from(answer["proposed"] == true);
    }
    assert_eq!(offered, 9);
    let max: Option<i32> =
        sqlx::query_scalar("SELECT max_executions FROM hooks WHERE name = 'Trip' LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(max, Some(1), "a one-time job runs once");

    // Accepted a day late: the missed run does not fire, the next one is waited
    // for. A one-time job keeps its time.
    let late =
        "UPDATE hooks SET next_run_at = now() - interval '1 day' WHERE name IN ('Report', 'Trip')";
    sqlx::query(late).execute(&pool).await.unwrap();
    let trip: String = sqlx::query_scalar("SELECT id::text FROM hooks WHERE name = 'Trip' LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    run(
        "toggle_hook",
        true,
        CHAT.into(),
        json!({"id": trip, "enabled": true}),
    )
    .await;
    // Switched on, it is an ordinary schedule and frees the conversation.
    let toggle = json!({"id": row.0, "enabled": true});
    run("toggle_hook", true, CHAT.into(), toggle).await;
    let config: String = sqlx::query_scalar(
        "SELECT trigger_config::text FROM hooks WHERE id = $1::uuid AND is_enabled",
    )
    .bind(&row.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(json(&config), json!({"cronExpression": "0 9 * * 1"}));
    let waits = "SELECT next_run_at > now() FROM hooks WHERE id = $1::uuid";
    for (id, later) in [(&row.0, true), (&trip, false)] {
        let next: bool = sqlx::query_scalar(waits)
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(next, later, "{id}");
    }
}
