//! The report gate, the quiet-hours hold and the post against a migrated Postgres.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use super::*;

const U: &str = "aaaaaaaa-0000-4000-8000-0000000000c1";
const W: &str = "aaaaaaaa-0000-4000-8000-0000000000c2";
const S: &str = "aaaaaaaa-0000-4000-8000-0000000000c3";
const OTHER: &str = "aaaaaaaa-0000-4000-8000-0000000000c4";

fn report(matter: &str, impact: &str, message: &str) -> Value {
    json!({ "matter": matter, "impact": impact, "evidence": "strong", "message": message })
}

async fn file_at(db: &PgPool, raw: &Value, now: DateTime<Utc>) -> Value {
    let scope = Scope {
        user_id: U.into(),
        workspace_id: W.into(),
    };
    file_report_with(db, &scope, S, raw, now, true)
        .await
        .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario against one database
async fn reports_are_gated_held_and_posted() {
    let (pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('{U}', 'reporter');
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{W}', '{U}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, workspace_id, context)
           VALUES ('{S}', '{U}', 'webchat', 'sup', '{W}', '{{\"companionSupervisor\": true}}'),
                  ('{OTHER}', '{U}', 'webchat', 'other', '{W}', '{{}}');
         INSERT INTO companion_settings (user_id, workspace_id, enabled, supervisor_session_id, options)
           VALUES ('{U}', '{W}', true, '{S}', '{{\"quietHoursStart\": 12, \"quietHoursEnd\": 14, \"timezone\": \"UTC\"}}');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let noon = "2026-12-22T12:30:00Z".parse::<DateTime<Utc>>().unwrap();
    let morning = "2026-12-22T09:00:00Z".parse::<DateTime<Utc>>().unwrap();

    // Only the supervisor conversation may be reported to.
    let scope = Scope {
        user_id: U.into(),
        workspace_id: W.into(),
    };
    let refused = file_report_with(
        &db,
        &scope,
        OTHER,
        &report("m", "normal", "x"),
        morning,
        true,
    )
    .await
    .unwrap();
    assert_eq!(refused["error"], NOT_SUPERVISOR);

    // Outside quiet hours a new strong matter becomes a visible message.
    let sent = file_at(
        &db,
        &report("deploy", "normal", "Deploy is blocked"),
        morning,
    )
    .await;
    assert_eq!(sent["delivered"], true, "{sent}");
    let (content, meta, count): (String, String, i32) = sqlx::query_as(
        "SELECT m.content, m.metadata::text, s.message_count FROM messages m JOIN sessions s ON s.id = m.session_id WHERE m.session_id = $1::uuid",
    )
    .bind(S)
    .fetch_one(&db)
    .await
    .unwrap();
    let meta: Value = serde_json::from_str(&meta).unwrap();
    assert_eq!(content, "Deploy is blocked");
    assert_eq!(meta["companionReport"]["id"], sent["reportId"]);
    assert!(meta.get("visibility").is_none());
    assert_eq!(count, 1);

    // The same words again are not repeated.
    let again = file_at(
        &db,
        &report("deploy", "normal", "deploy is  BLOCKED"),
        morning,
    )
    .await;
    assert_eq!(again["delivered"], false);
    assert_eq!(again["reason"], "The owner already has this exact report.");

    // In quiet hours a report is held to their end, not dropped, and goes out after.
    let held = file_at(&db, &report("review", "normal", "Review is ready"), noon).await;
    assert_eq!(held["delivered"], false, "{held}");
    let due: Option<i64> = sqlx::query_scalar(
        "SELECT (extract(epoch FROM deferred_until) * 1000)::int8 FROM companion_reports WHERE id = $1::uuid",
    )
    .bind(held["reportId"].as_str().unwrap())
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        due,
        "2026-12-22T14:00:00Z".parse::<DateTime<Utc>>().ok().map(ms)
    );
    let still = "2026-12-22T13:00:00Z".parse::<DateTime<Utc>>().unwrap();
    deliver_due(&db, still).await.unwrap();
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM companion_reports WHERE decision = 'recorded' AND deferred_until IS NOT NULL",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(open, 1);
    let after = "2026-12-22T14:05:00Z".parse::<DateTime<Utc>>().unwrap();
    deliver_due(&db, after).await.unwrap();
    let decision: String =
        sqlx::query_scalar("SELECT decision FROM companion_reports WHERE id = $1::uuid")
            .bind(held["reportId"].as_str().unwrap())
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(decision, "delivered");

    // The daily cap stops all but high impact.
    sqlx::query(
        "INSERT INTO companion_reports (user_id, workspace_id, matter_key, impact, evidence, material_change, message, text_hash, decision, reason, delivered_at)
         SELECT $1::uuid, $2::uuid, 'fill:' || g, 'normal', 'strong', 'none', 'm', 'h' || g, 'delivered', 'seed', now() FROM generate_series(1, 12) g",
    )
    .bind(U)
    .bind(W)
    .execute(&db)
    .await
    .unwrap();
    let today = Utc::now();
    let capped = file_at(&db, &report("late", "normal", "One more"), today).await;
    assert_eq!(capped["delivered"], false);
    let high = file_at(&db, &report("late", "high", "One more, urgent"), today).await;
    assert!(
        high["delivered"] == json!(true)
            || high["reason"]
                .as_str()
                .is_some_and(|r| r.starts_with("Held")),
        "{high}"
    );
    db.close().await;
    drop(pg);
}

#[tokio::test]
async fn briefing_is_queued_once_and_refused_for_created_sessions() {
    use crate::companion_supervisor::briefing;
    let (pg, _url, db) = common::start_pg().await;
    let (goal, adopted, created) = (
        "aaaaaaaa-0000-4000-8000-0000000000d1",
        "aaaaaaaa-0000-4000-8000-0000000000d2",
        "aaaaaaaa-0000-4000-8000-0000000000d3",
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('{U}', 'briefer');
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{W}', '{U}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, workspace_id)
           VALUES ('{adopted}', '{U}', 'webchat', 'a', '{W}'), ('{created}', '{U}', 'webchat', 'c', '{W}');
         INSERT INTO companion_settings (user_id, workspace_id, enabled, model_name) VALUES ('{U}', '{W}', true, 'some-model');
         INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome, acceptance_criteria, state)
           VALUES ('{goal}', '{U}', '{W}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active');
         INSERT INTO companion_session_links (goal_id, session_id, purpose, origin)
           VALUES ('{goal}', '{adopted}', 'p', 'adopted'), ('{goal}', '{created}', 'p', 'created');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let key = || uuid::Uuid::new_v4().to_string();
    let ask = |session: &'static str, key: String, refresh| {
        let db = db.clone();
        async move {
            briefing::request(&db, U, W, goal, session, &key, refresh, None)
                .await
                .unwrap()
        }
    };
    let first = ask(adopted, key(), false).await.unwrap();
    assert_eq!(first["kind"], "request_briefing");
    assert_eq!(first["status"], "queued");
    // Another key while one is pending answers the pending one.
    assert_eq!(ask(adopted, key(), false).await.unwrap()["id"], first["id"]);
    // Companion's own sessions are never briefed.
    assert!(ask(created, key(), false).await.is_err());
    // Once completed the saved report is reused; refresh asks again.
    sqlx::query(
        "UPDATE companion_actions SET status = 'completed', result = 'done' WHERE id = $1::uuid",
    )
    .bind(first["id"].as_str().unwrap())
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(ask(adopted, key(), false).await.unwrap()["id"], first["id"]);
    assert_ne!(ask(adopted, key(), true).await.unwrap()["id"], first["id"]);
    // The scope and authority are re-checked inside the request's transaction.
    let settings: String =
        sqlx::query_scalar("SELECT id::text FROM companion_settings WHERE user_id = $1::uuid")
            .bind(U)
            .fetch_one(&db)
            .await
            .unwrap();
    let stale = briefing::Authority {
        settings_id: settings,
        revision: 99,
    };
    let refused = briefing::request(&db, U, W, goal, adopted, &key(), true, Some(&stale))
        .await
        .unwrap();
    assert!(refused.unwrap_err().contains("authority changed"));
    sqlx::query("UPDATE workspaces SET archived_at = now() WHERE id = $1::uuid")
        .bind(W)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        ask(adopted, key(), true)
            .await
            .unwrap_err()
            .contains("personal workspace")
    );
    db.close().await;
    drop(pg);
}

#[tokio::test]
async fn a_held_report_keeps_its_no_external_decision_and_ends_with_its_supervisor() {
    let (pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('{U}', 'reporter');
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{W}', '{U}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, workspace_id, context)
           VALUES ('{S}', '{U}', 'webchat', 'sup', '{W}', '{{\"companionSupervisor\": true}}');
         INSERT INTO companion_settings (user_id, workspace_id, enabled, supervisor_session_id, options)
           VALUES ('{U}', '{W}', true, '{S}', '{{\"notifyChats\": true, \"quietHoursStart\": 12, \"quietHoursEnd\": 14, \"timezone\": \"UTC\"}}');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let noon = "2026-12-22T12:30:00Z".parse::<DateTime<Utc>>().unwrap();
    let after = "2026-12-22T14:05:00Z".parse::<DateTime<Utc>>().unwrap();
    let scope = Scope {
        user_id: U.into(),
        workspace_id: W.into(),
    };
    let held = |matter: &'static str, external: bool| {
        let (db, scope) = (db.clone(), scope.clone());
        async move {
            let r = file_report_with(
                &db,
                &scope,
                S,
                &report(matter, "normal", matter),
                noon,
                external,
            )
            .await
            .unwrap();
            r["reportId"].as_str().unwrap().to_owned()
        }
    };
    let (internal, external) = (held("a", false).await, held("b", true).await);
    let (_, _, _, _, _, notify) = claim_held(&db, &internal, after).await.unwrap().unwrap();
    assert!(
        !notify,
        "a report filed without external chats stays internal"
    );
    let (_, _, _, _, _, notify) = claim_held(&db, &external, after).await.unwrap().unwrap();
    assert!(notify);

    // The supervisor is gone: the hold ends instead of retrying forever.
    let gone = held("c", true).await;
    sqlx::query("UPDATE sessions SET context = '{}' WHERE id = $1::uuid")
        .bind(S)
        .execute(&db)
        .await
        .unwrap();
    assert!(claim_held(&db, &gone, after).await.unwrap().is_none());
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM companion_reports WHERE id = $1::uuid AND deferred_until IS NOT NULL",
    )
    .bind(&gone)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(open, 0);
    drop(pg);
}
