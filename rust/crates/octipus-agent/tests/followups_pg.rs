//! The queued-message store (steering v2, S5/S6) on Postgres: a throwaway
//! database migrated with the repository's migrations (Docker; labelled
//! `octipus-rust-test=1`, removed when the test ends, also on panic).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::many_single_char_names
)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use common::{Pg, repo_root};
use octipus_agent::service::followups::{Answer, Claim, FollowupStatus, NewFollowup};
use octipus_agent::service::{FollowupStore, PgFollowups};
use sqlx::PgPool;

const U: &str = "6f1d3a52-6a35-4a8c-9a59-0c3b0c7a9e11";
const OTHER: &str = "9a3b5c71-1e2d-4f60-8a7b-2c4d6e8f0a13";
const W: &str = "7a2e4b63-7b46-4b9d-8a6a-1d4c1d8b0f22";
const S: &str = "0d9c7b6e-2f5c-4d1a-8b3e-7a6f5e4d3c2b";

fn new(owner: &str, content: &str) -> NewFollowup {
    NewFollowup {
        session_id: S.into(),
        owner_id: owner.into(),
        content: content.into(),
        mode: "auto".into(),
        turn_id: Some(format!("turn-{content}")),
        output_mode: Some("inline".into()),
        source: "webchat".into(),
        workspace_id: Some(W.into()),
        notify: true,
        ..NewFollowup::default()
    }
}

#[tokio::test]
async fn queued_messages_keep_their_order_edits_and_state_across_a_restart() {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email) VALUES ('{U}', 'u', 'u@example.test'), ('{OTHER}', 'o', 'o@example.test');
         INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{W}', '{U}', 'personal', 'A', 'a', '/w/a');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, workspace_id, title, status)
              VALUES ('{S}', '{U}', 'api', 'api', '{W}', 'api conversation', 'active');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let store = PgFollowups(pool.clone());

    // Positions are per session, across owners.
    let a = store.add(&new(U, "a")).await.unwrap();
    let theirs = store.add(&new(OTHER, "theirs")).await.unwrap();
    let b = store.add(&new(U, "b")).await.unwrap();
    let c = store.add(&new(U, "c")).await.unwrap();
    assert_eq!(
        (a.position, theirs.position, b.position, c.position),
        (1, 2, 3, 4)
    );
    assert_eq!(a.turn_id.as_deref(), Some("turn-a"));
    assert_eq!(a.output_mode.as_deref(), Some("inline"));
    assert_eq!(a.workspace_id.as_deref(), Some(W));
    assert!(a.notify);
    assert_eq!(a.status, FollowupStatus::Pending);

    // Another owner's row is missing to this one.
    assert_eq!(store.hold(&theirs.id, U).await.unwrap(), Answer::Missing);
    assert_eq!(
        store.cancel(&theirs.id, U).await.unwrap().0,
        Answer::Missing
    );
    assert_eq!(store.hold("not-a-uuid", U).await.unwrap(), Answer::Missing);

    // c first, then the rest in order, on the same positions.
    assert!(
        store
            .reorder(S, U, std::slice::from_ref(&c.id))
            .await
            .unwrap()
    );
    let order: Vec<_> = store
        .list(S, U)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.content, r.position))
        .collect();
    assert_eq!(
        order,
        [
            ("c".to_owned(), 1),
            ("a".to_owned(), 3),
            ("b".to_owned(), 4)
        ]
    );

    // A held head holds the claim; saving releases it with the new text.
    assert_eq!(store.hold(&c.id, U).await.unwrap(), Answer::Done);
    let Claim::Held(left) = store.claim_next(S, U, 0).await.unwrap() else {
        panic!("held");
    };
    assert!(left.as_secs() <= 120 && left.as_secs() > 100);
    assert!(store.list(S, U).await.unwrap()[0].held_until.is_some());
    assert_eq!(
        store.release(&c.id, U, Some("c, edited")).await.unwrap(),
        Answer::Done
    );
    let Claim::Row(first) = store.claim_next(S, U, 0).await.unwrap() else {
        panic!("claimed");
    };
    assert_eq!(
        (first.content.as_str(), first.status),
        ("c, edited", FollowupStatus::Dispatching)
    );
    store.dispatched(&first.id).await.unwrap();
    assert_eq!(
        store.release(&c.id, U, Some("late")).await.unwrap(),
        Answer::Dispatched
    );

    // A promotion claims by id, and a refused one puts it back.
    let Ok(promoted) = store.claim(&b.id, U).await.unwrap() else {
        panic!("claimed by id");
    };
    assert_eq!(promoted.content, "b");
    assert_eq!(
        store.claim(&b.id, U).await.unwrap(),
        Err(Answer::Dispatched)
    );
    store.unclaim(&b.id).await.unwrap();

    // A parked row is not taken under edit (S5 point 5); once saved it is.
    assert_eq!(store.hold(&b.id, U).await.unwrap(), Answer::Done);
    assert_eq!(
        store.claim_unheld(&b.id, U).await.unwrap(),
        Err(Answer::Done)
    );
    assert_eq!(store.release(&b.id, U, None).await.unwrap(), Answer::Done);
    let Ok(joined) = store.claim_unheld(&b.id, U).await.unwrap() else {
        panic!("claimed once the edit ended");
    };
    assert_eq!(joined.status, FollowupStatus::Dispatching);
    store.unclaim(&b.id).await.unwrap();

    // The fence: rows up to it are not claimed, and a stop cancels them.
    let Claim::Row(after) = store.claim_next(S, U, 3).await.unwrap() else {
        panic!("b is after the fence");
    };
    assert_eq!(after.content, "b");
    // a is running when the process stops.
    let Claim::Row(running) = store.claim_next(S, U, 0).await.unwrap() else {
        panic!("a");
    };
    assert_eq!(running.content, "a");
    let d = store.add(&new(U, "d")).await.unwrap();
    store.dispatched(&after.id).await.unwrap();

    // A restart: the running one is interrupted, the waiting ones kept, the
    // hold forgotten.
    store.hold(&d.id, U).await.unwrap();
    sqlx::query(
        "UPDATE session_followups SET updated_at = now() - interval '2 days' WHERE id = $1::uuid",
    )
    .bind(&first.id)
    .execute(&pool)
    .await
    .unwrap();
    let recovered = store.recover().await.unwrap();
    assert_eq!(recovered.interrupted, 1);
    let pending: Vec<_> = recovered
        .pending
        .iter()
        .map(|r| (r.owner_id.as_str(), r.content.as_str(), r.held_until))
        .collect();
    assert_eq!(pending, [(OTHER, "theirs", None), (U, "d", None)]);
    let gone: Option<String> =
        sqlx::query_scalar("SELECT status FROM session_followups WHERE id = $1::uuid")
            .bind(&first.id)
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(gone, None, "a day-old sent row is forgotten");
    let listed: Vec<_> = store
        .list(S, U)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.content, r.status))
        .collect();
    assert_eq!(
        listed,
        [
            ("a".to_owned(), FollowupStatus::Interrupted),
            ("d".to_owned(), FollowupStatus::Pending),
        ]
    );
    // An interrupted row cannot be promoted, only dropped.
    assert_eq!(store.claim(&a.id, U).await.unwrap(), Err(Answer::Missing));

    // `/stop` cancels the owner's waiting rows up to its fence only.
    let e = store.add(&new(U, "e")).await.unwrap();
    let dropped = store.cancel_pending(S, U, d.position).await.unwrap();
    assert_eq!(
        dropped
            .iter()
            .map(|r| r.content.as_str())
            .collect::<Vec<_>>(),
        ["d"]
    );
    assert_eq!(dropped[0].status, FollowupStatus::Cancelled);
    let (answer, row) = store.cancel(&a.id, U).await.unwrap();
    assert_eq!(
        (answer, row.map(|r| r.content)),
        (Answer::Done, Some("a".into()))
    );
    let listed: Vec<_> = store
        .list(S, U)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.content)
        .collect();
    assert_eq!(listed, [e.content]);
    // Theirs is untouched.
    assert_eq!(store.list(S, OTHER).await.unwrap().len(), 1);

    // Its workspace is deleted, before or after it was kept: the message
    // still names it, so a command in it is not run anywhere else.
    sqlx::query("DELETE FROM workspaces WHERE id = $1::uuid")
        .bind(W)
        .execute(&pool)
        .await
        .unwrap();
    store.add(&new(U, "f")).await.unwrap();
    let named: Vec<_> = store
        .list(S, U)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.content, r.workspace_id))
        .collect();
    assert_eq!(
        named,
        [
            ("e".to_owned(), Some(W.to_owned())),
            ("f".to_owned(), Some(W.to_owned())),
        ]
    );

    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn an_unread_steer_goes_back_before_what_was_kept_after_it() {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email) VALUES ('{U}', 'u', 'u@example.test');
         INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{W}', '{U}', 'personal', 'A', 'a', '/w/a');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, workspace_id, title, status)
              VALUES ('{S}', '{U}', 'api', 'api', '{W}', 'api conversation', 'active');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let store = PgFollowups(pool.clone());
    let before = store.add(&new(U, "before")).await.unwrap();
    // Between the two rows, as the database clock sees them.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let sent_at = chrono::Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let after = store.add(&new(U, "after")).await.unwrap();
    let steer = store.add_at(&new(U, "steer"), sent_at).await.unwrap();
    let rows = store.list(S, U).await.unwrap();
    let order: Vec<_> = rows.iter().map(|r| r.content.as_str()).collect();
    assert_eq!(order, ["before", "steer", "after"]);
    assert_eq!(
        steer.created_at.timestamp_millis(),
        sent_at.timestamp_millis()
    );
    assert_eq!(before.position, 1);
    assert_eq!(steer.position, 2);
    assert!(steer.notify);
    assert_eq!(rows[2].id, after.id);
    assert_eq!(rows[2].position, 3);
    // Nothing kept after it: at the end.
    let last = store
        .add_at(
            &new(U, "late"),
            chrono::Utc::now() + chrono::Duration::seconds(5),
        )
        .await
        .unwrap();
    assert_eq!(last.position, 4);
    let Claim::Row(first) = store.claim_next(S, U, 0).await.unwrap() else {
        panic!("nothing claimed");
    };
    assert_eq!(first.content, "before");
    pool.close().await;
    drop(pg);
}
