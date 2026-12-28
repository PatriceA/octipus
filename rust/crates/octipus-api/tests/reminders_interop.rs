//! Plan item 3d-5: the cron tick's follow-up sweep
//! ([`octipus_api::reminders`]).
//!
//! - One sweep: notifications, the tasks (the new occurrences, their steps,
//!   stars and note links) and the reminder stamps come out as the old
//!   backend left them for the same seed (`fixtures/reminders.json`).
//! - Four concurrent sweeps file each reminder once and make each next
//!   occurrence once.
//!
//! Needs Docker; containers carry the label `octipus-rust-test=1` and are
//! removed on drop.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::type_complexity
)]

use crate::common;

use std::time::Instant;

use chrono::{DateTime, Utc};
use common::start_pg;
use octipus_api::reminders;
use sqlx::PgPool;

const U: &str = "00000000-0000-4000-8000-0000000035a1";
const U2: &str = "00000000-0000-4000-8000-0000000035a2";
const GUEST: &str = "00000000-0000-4000-8000-0000000035a3";
const OUTSIDER: &str = "00000000-0000-4000-8000-0000000035a4";
const SPACE: &str = "00000000-0000-4000-8000-0000000035b1";

fn id(n: u32) -> String {
    format!("00000000-0000-4000-8000-00000035{n:04}")
}

async fn exec(db: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(db)
        .await
        .unwrap_or_else(|e| panic!("{e}: {sql}"));
}

/// Users, a space, the reminder scenarios and the series scenarios.
async fn seed(db: &PgPool) {
    exec(
        db,
        &format!(
            "INSERT INTO users (id, username, preferences) VALUES
               ('{U}', 'rem-u', '{{\"timezone\": \"Europe/Berlin\"}}'),
               ('{U2}', 'rem-u2', '{{}}'), ('{GUEST}', 'rem-guest', '{{}}'),
               ('{OUTSIDER}', 'rem-out', '{{}}');
             INSERT INTO workspaces (id, slug, name, files_dir, kind)
               VALUES ('{SPACE}', 'rem-space', 'Rem space', 'rem-space', 'shared');
             INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES
               ('{SPACE}', '{U}', 'owner', NULL), ('{SPACE}', '{U2}', 'editor', NULL),
               ('{SPACE}', '{GUEST}', 'guest', '{{}}');
             INSERT INTO cases (id, user_id, title) VALUES ('{c}', '{U}', 'Case A');",
            c = id(900)
        ),
    )
    .await;
    // (n, owner, space, title, status, assignee user, remind_at, reminded, due)
    let reminders: &[(
        u32,
        &str,
        bool,
        &str,
        &str,
        Option<&str>,
        &str,
        bool,
        Option<&str>,
    )] = &[
        (
            1,
            U,
            false,
            "R1 open",
            "open",
            None,
            "2026-11-01T10:00:00.500Z",
            false,
            Some("2026-12-24T17:00:00.123Z"),
        ),
        (
            2,
            U,
            false,
            "R2 assigned",
            "in_progress",
            Some(U2),
            "2026-11-01T09:00:00Z",
            false,
            None,
        ),
        (
            3,
            U,
            false,
            "R3 done",
            "done",
            None,
            "2026-11-01T10:00:00.500Z",
            false,
            None,
        ),
        (
            4,
            U,
            false,
            "R4 later",
            "open",
            None,
            "2099-01-01T00:00:00Z",
            false,
            None,
        ),
        (
            5,
            U,
            false,
            "R5 reminded",
            "open",
            None,
            "2026-11-01T10:00:00.500Z",
            true,
            None,
        ),
        (
            6,
            U,
            true,
            "R6 guest assignee",
            "open",
            Some(GUEST),
            "2026-10-31T08:00:00.001Z",
            false,
            None,
        ),
        (
            7,
            OUTSIDER,
            true,
            "R7 nobody",
            "open",
            None,
            "2026-11-01T10:00:00.500Z",
            false,
            None,
        ),
        (
            8,
            U2,
            true,
            "R8 space assignee",
            "open",
            Some(U2),
            "2026-10-30T08:00:00Z",
            false,
            None,
        ),
        (
            9,
            U,
            false,
            "R9 \"quoted\" case",
            "open",
            None,
            "2026-10-29T08:00:00Z",
            false,
            None,
        ),
    ];
    for (n, owner, space, title, status, assignee, remind, reminded, due) in reminders {
        sqlx::query(
            "INSERT INTO tasks (id, user_id, workspace_id, title, status, assignee_kind, assignee_ref,
                                remind_at, reminded_at, due_at, sort_order)
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8::timestamptz,
                     CASE WHEN $9 THEN now() END, $10::timestamptz, -100)",
        )
        .bind(id(*n))
        .bind(owner)
        .bind(space.then_some(SPACE))
        .bind(title)
        .bind(status)
        .bind(assignee.map(|_| "user"))
        .bind(assignee)
        .bind(remind)
        .bind(reminded)
        .bind(due)
        .execute(db)
        .await
        .unwrap();
    }
    exec(
        db,
        &format!(
            "INSERT INTO case_links (case_id, entity_type, entity_id) VALUES ('{}', 'task', '{}')",
            id(900),
            id(9)
        ),
    )
    .await;
    // (n, title, status, repeat, due, remind, updated ago, repeat_next_id set)
    let series: &[(
        u32,
        &str,
        &str,
        &str,
        Option<&str>,
        Option<&str>,
        &str,
        bool,
    )] = &[
        (
            20,
            "S1 daily Berlin",
            "done",
            r#"{"unit":"day","interval":1,"tz":"Europe/Berlin"}"#,
            Some("2026-10-20T07:00:00.250Z"),
            Some("2026-10-20T06:00:00.250Z"),
            "1 hour",
            false,
        ),
        (
            21,
            "S2 monthly 31st",
            "archived",
            r#"{"unit":"month","interval":1,"anchorDay":31}"#,
            None,
            Some("2026-01-31T08:30:00Z"),
            "1 day",
            false,
        ),
        (
            22,
            "S3 biweekly",
            "done",
            r#"{"unit":"week","interval":2,"weekdays":[4,2,2]}"#,
            Some("2026-03-28T23:59:59.999Z"),
            None,
            "2 days",
            false,
        ),
        (
            23,
            "S4 stale",
            "done",
            r#"{"unit":"day","interval":1}"#,
            None,
            None,
            "10 days",
            false,
        ),
        (
            24,
            "S5 bad rule",
            "done",
            r#"{"unit":"hour"}"#,
            None,
            None,
            "1 hour",
            false,
        ),
        (
            25,
            "S6 already made",
            "done",
            r#"{"unit":"day","interval":1}"#,
            None,
            None,
            "1 hour",
            true,
        ),
        (
            26,
            "S7 still open",
            "open",
            r#"{"unit":"day","interval":1}"#,
            None,
            None,
            "1 hour",
            false,
        ),
        (
            27,
            "S8 yearly preset",
            "done",
            r#""yearly""#,
            Some("2024-02-29T12:00:00Z"),
            None,
            "1 hour",
            false,
        ),
    ];
    for (n, title, status, repeat, due, remind, ago, linked) in series {
        sqlx::query(
            "INSERT INTO tasks (id, user_id, title, status, notes, priority, category, estimate, repeat,
                                due_at, remind_at, repeat_next_id, source, source_ref, sort_order,
                                updated_at)
             VALUES ($1::uuid, $2::uuid, $3, $4, 'notes', 2, 'House', 'M', $5::jsonb,
                     $6::timestamptz, $7::timestamptz, CASE WHEN $8 THEN $1::uuid END, 'agent',
                     '{\"url\": \"x\"}', -1234.5, now() - $9::interval)",
        )
        .bind(id(*n))
        .bind(U)
        .bind(title)
        .bind(status)
        .bind(repeat)
        .bind(due)
        .bind(remind)
        .bind(linked)
        .bind(ago)
        .execute(db)
        .await
        .unwrap();
    }
    // S1's steps (one done, one deleted), stars and note links.
    exec(
        db,
        &format!(
            "INSERT INTO tasks (id, user_id, title, status, parent_id, sort_order) VALUES
               ('{s1}', '{U}', 'step done', 'done', '{p}', 1),
               ('{s2}', '{U}', 'step deleted', 'archived', '{p}', 2);
             INSERT INTO task_user_state (task_id, user_id, important, sort_order)
               VALUES ('{p}', '{U}', true, 7), ('{p}', '{U2}', false, NULL);
             INSERT INTO notes (id, user_id, slug, title, body_sha256) VALUES
               ('{n1}', '{U}', 'n1', 'N1', 'x'), ('{n2}', '{U}', 'n2', 'N2', 'y');
             INSERT INTO task_note_links (task_id, note_id, anchor, created_by) VALUES
               ('{p}', '{n1}', NULL, '{U}'), ('{p}', '{n2}', 'line-1', '{U}');",
            p = id(20),
            s1 = id(30),
            s2 = id(31),
            n1 = id(40),
            n2 = id(41),
        ),
    )
    .await;
}

/// Everything the sweep may write, without ids or clock values.
async fn snapshot(db: &PgPool) -> Vec<String> {
    let mut out: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' | ', 'notification', user_id, workspace_id, type, title, body, metadata::text)
           FROM notifications",
    )
    .fetch_all(db)
    .await
    .unwrap();
    // A task by its title and its parent's, so random ids drop out.
    let tasks: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' | ', 'task', t.title, p.title, t.user_id, t.workspace_id, t.status, t.notes,
                t.priority, t.category, t.estimate, t.repeat::text, t.due_at, t.remind_at,
                t.reminded_at IS NOT NULL, t.repeat_next_id IS NOT NULL, n.title, t.source,
                t.source_ref::text, t.sort_order, t.assignee_kind, t.assignee_ref)
           FROM tasks t LEFT JOIN tasks p ON p.id = t.parent_id
           LEFT JOIN tasks n ON n.id = t.repeat_next_id AND n.id <> t.id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    out.extend(tasks);
    let states: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' | ', 'star', t.title, t.status, s.user_id, s.important, s.sort_order)
           FROM task_user_state s JOIN tasks t ON t.id = s.task_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    out.extend(states);
    let links: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' | ', 'link', t.title, t.status, l.note_id, l.anchor, l.created_by)
           FROM task_note_links l JOIN tasks t ON t.id = l.task_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    out.extend(links);
    for (token, at) in next_dates(db).await {
        for row in &mut out {
            *row = row.replace(&at, &token);
        }
    }
    out.sort();
    out
}

/// The dates the healed series must get, which move with today: worked out
/// here in SQL, apart from the code under test. A row keeps any other date,
/// so a wrong one fails the comparison with the recorded rows.
async fn next_dates(db: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as(
        "WITH t AS (SELECT (now() AT TIME ZONE 'Europe/Berlin')::date AS today),
              s1 AS (SELECT (today + time '09:00:00.25') AT TIME ZONE 'Europe/Berlin' AS due FROM t)
         SELECT '<S1 due>', due::text FROM s1
         UNION ALL SELECT '<S1 remind>', (due - interval '1 hour')::text FROM s1
         -- The 31st, or the last day of a shorter month: the reminder's next
         -- one, and without a due date one step on from today.
         UNION ALL SELECT '<S2 due>', ((date_trunc('month', today) + interval '2 months - 1 day')::date
                    + time '23:59:59.999') AT TIME ZONE 'Europe/Berlin' || '' FROM t
         UNION ALL SELECT '<S2 remind>', ((date_trunc('month', today) + interval '1 month - 1 day')::date
                    + time '09:30') AT TIME ZONE 'Europe/Berlin' || '' FROM t
         -- Tuesdays and Thursdays of every second week.
         UNION ALL (SELECT '<S3 due>', (d::date + time '00:59:59.999') AT TIME ZONE 'Europe/Berlin' || ''
                    FROM t, generate_series(date '2026-04-07', today + 14, interval '1 day') d
                    WHERE d::date >= today AND extract(dow FROM d) IN (2, 4)
                      AND (d::date - date '2026-04-06') / 7 % 2 = 0
                    ORDER BY d LIMIT 1)
         UNION ALL (SELECT '<S8 due>', (d + time '13:00') AT TIME ZONE 'Europe/Berlin' || ''
                    FROM t, generate_series(2025, 2125) y, make_date(y, 2, 28) d
                    WHERE d >= today ORDER BY d LIMIT 1)",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Notifications and next occurrences the seed's sweep makes.
const NOTIFICATIONS: i64 = 5;
const MADE: i64 = 4;

async fn counts(db: &PgPool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM notifications),
                (SELECT count(*) FROM tasks WHERE repeat IS NOT NULL AND parent_id IS NULL
                   AND status = 'open' AND title <> 'S7 still open')",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sweep_leaves_the_recorded_rows() {
    let (_pg, _url, db) = start_pg().await;
    seed(&db).await;

    let sent = reminders::fire_due_reminders(&db, Utc::now(), reminders::REMINDERS_PER_TICK)
        .await
        .unwrap();
    let made = reminders::heal_series(&db).await.unwrap();
    assert_eq!(
        (i64::try_from(sent).unwrap(), i64::try_from(made).unwrap()),
        (NOTIFICATIONS, MADE)
    );

    let rows = snapshot(&db).await;
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/reminders.json");
    let recorded: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let only = |a: &[String], b: &[String]| -> Vec<String> {
        a.iter().filter(|r| !b.contains(r)).cloned().collect()
    };
    assert_eq!(
        rows,
        recorded,
        "only here: {:#?}\nonly recorded: {:#?}",
        only(&rows, &recorded),
        only(&recorded, &rows)
    );
    // Spot checks that the recording saw the work.
    let joined = rows.join("\n");
    for needle in [
        "Follow-up: R9 \"quoted\" case",
        &format!("\"caseIds\": [\"{}\"]", id(900)),
        "Due 2026-12-24T17:00:00.123Z",
        "link | S1 daily Berlin | open",
        "step done | S1 daily Berlin",
    ] {
        assert!(joined.contains(needle), "{needle} missing in\n{joined}");
    }
    assert!(!joined.contains("Follow-up: R7"), "{joined}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_sweeps_fire_each_reminder_once() {
    let (_pg, _url, db) = start_pg().await;
    seed(&db).await;

    // Phases are joined so the totals do not depend on timing: a healed
    // occurrence's reminder may already be due (S1 daily: today 06:00 UTC),
    // and a run that fires after another run healed would claim it.
    let now = Utc::now();
    let fire = |at: DateTime<Utc>| {
        let runs: Vec<_> = (0..4)
            .map(|_| {
                let db = db.clone();
                tokio::spawn(async move {
                    reminders::fire_due_reminders(&db, at, reminders::REMINDERS_PER_TICK)
                        .await
                        .unwrap()
                })
            })
            .collect();
        async move {
            let mut sent = 0;
            for run in runs {
                sent += run.await.unwrap();
            }
            sent
        }
    };
    assert_eq!(fire(now).await, 5);
    let heals: Vec<_> = (0..4)
        .map(|_| {
            let db = db.clone();
            tokio::spawn(async move { reminders::heal_series(&db).await.unwrap() })
        })
        .collect();
    let mut made = 0;
    for heal in heals {
        made += heal.await.unwrap();
    }
    assert_eq!(made, 4);

    // Reminders of the new occurrences that are already due fire once too.
    let later = Utc::now();
    let healed_due: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tasks WHERE reminded_at IS NULL AND remind_at <= timestamptz 'epoch' + $1::bigint * interval '1 millisecond'
            AND id IN (SELECT repeat_next_id FROM tasks)",
    )
    .bind(later.timestamp_millis())
    .fetch_one(&db)
    .await
    .unwrap();
    assert!((0..=2).contains(&healed_due), "{healed_due}");
    assert_eq!(i64::try_from(fire(later).await).unwrap(), healed_due);

    let check = || async {
        let per_task: Vec<(String, i64)> = sqlx::query_as(
            "SELECT metadata->>'taskId', count(*) FROM notifications GROUP BY 1 ORDER BY 1",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert!(per_task.iter().all(|(_, n)| *n == 1), "{per_task:?}");
        assert_eq!(counts(&db).await, (NOTIFICATIONS + healed_due, MADE));
    };
    check().await;

    // A later sweep finds nothing.
    assert!(reminders::sweep(&db, later).await);
    check().await;
}

#[tokio::test]
async fn reminder_cutoff_limit_and_invalid_limit_preserve_pending_rows() {
    let (_pg, _url, db) = start_pg().await;
    exec(
        &db,
        &format!("INSERT INTO users (id, username) VALUES ('{U}', 'cutoff')"),
    )
    .await;
    let now: DateTime<Utc> = "2026-03-29T01:00:00.123Z".parse().unwrap();
    for (n, delta) in [(100, -1_i64), (101, 0), (102, 1)] {
        sqlx::query(
            "INSERT INTO tasks (id, user_id, title, remind_at)
             VALUES ($1::uuid, $2::uuid, $1, $3::timestamptz)",
        )
        .bind(id(n))
        .bind(U)
        .bind((now + chrono::Duration::milliseconds(delta)).to_rfc3339())
        .execute(&db)
        .await
        .unwrap();
    }
    assert_eq!(reminders::fire_due_reminders(&db, now, 0).await.unwrap(), 0);
    assert!(reminders::fire_due_reminders(&db, now, -1).await.is_err());
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks WHERE reminded_at IS NULL")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(pending, 3);

    assert_eq!(reminders::fire_due_reminders(&db, now, 1).await.unwrap(), 1);
    let claimed: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM tasks WHERE reminded_at IS NOT NULL")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(
        claimed,
        vec![id(100)],
        "oldest eligible reminder must claim first"
    );
    assert_eq!(
        reminders::fire_due_reminders(&db, now, 100).await.unwrap(),
        1
    );
    assert_eq!(
        reminders::fire_due_reminders(&db, now, 100).await.unwrap(),
        0
    );
    assert_eq!(
        reminders::fire_due_reminders(&db, now + chrono::Duration::milliseconds(1), 100)
            .await
            .unwrap(),
        1
    );
    let counts: (i64, i64) =
        sqlx::query_as("SELECT count(*), count(DISTINCT metadata->>'taskId') FROM notifications")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(counts, (3, 3));
}

#[tokio::test]
async fn series_batch_bound_and_failed_spawn_are_recoverable() {
    let (_pg, _url, db) = start_pg().await;
    exec(
        &db,
        &format!("INSERT INTO users (id, username) VALUES ('{U}', 'batch')"),
    )
    .await;
    // Future dates remove dependence on the day this test runs.
    sqlx::query(
        "INSERT INTO tasks (user_id, title, status, repeat, due_at)
         SELECT $1::uuid, 'batch-' || n, 'done', '{\"unit\":\"day\"}'::jsonb,
                '2099-01-01T10:00:00Z'::timestamptz
         FROM generate_series(1, 51) n",
    )
    .bind(U)
    .execute(&db)
    .await
    .unwrap();
    // Force insertion failure after claiming repeat_next_id. Transaction must
    // roll back the claim so a later tick can heal the same finished rows.
    exec(
        &db,
        "ALTER TABLE tasks ADD CONSTRAINT qa_reject_spawn CHECK (status <> 'open') NOT VALID",
    )
    .await;
    assert_eq!(reminders::heal_series(&db).await.unwrap(), 0);
    let claimed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tasks WHERE repeat_next_id IS NOT NULL")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        claimed, 0,
        "failed insert must roll back repeat_next_id claim"
    );
    exec(&db, "ALTER TABLE tasks DROP CONSTRAINT qa_reject_spawn").await;
    let started = Instant::now();
    assert_eq!(reminders::heal_series(&db).await.unwrap(), 50);
    eprintln!(
        "heal_series benchmark: 50 occurrences in {:?}",
        started.elapsed()
    );
    assert_eq!(reminders::heal_series(&db).await.unwrap(), 1);
    assert_eq!(reminders::heal_series(&db).await.unwrap(), 0);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT repeat_next_id) FROM tasks WHERE status = 'done'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(counts, (51, 51));
}
