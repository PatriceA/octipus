//! The email channel on a real Postgres (Docker, label `octipus-rust-test=1`,
//! removed on drop), draft mode, no SMTP or IMAP server and no Node: the
//! mail sync is not due (`last_sync_at` is now), received mail is seeded as
//! the sync stores it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::Arc;

use octipus_core::config::Env;
use sqlx::PgPool;

use super::{Config, EmailChannel, Outcome, STALE_CLAIM_MS, Turn, now_ms};
use crate::AppState;
use crate::pipeline::Native;
use crate::routes::channels::registry::{Channel, Outbound};

const ADMIN: &str = "11111111-1111-4111-8111-111111111111";
const MEMBER: &str = "33333333-3333-4333-8333-333333333333";
const ACCOUNT: &str = "44444444-4444-4444-8444-444444444444";
const OTHER: &str = "55555555-5555-4555-8555-555555555555";
const AUTH: &str = "mx.channel.test";

async fn seed(db: &PgPool) {
    for (id, name, admin) in [(ADMIN, "admin", true), (MEMBER, "ann", false)] {
        sqlx::query("INSERT INTO users (id, username, email, is_admin) VALUES ($1::uuid, $2, $2 || '@example.test', $3)")
            .bind(id)
            .bind(name)
            .bind(admin)
            .execute(db)
            .await
            .unwrap();
    }
    let server = r#"{"host":"127.0.0.1","port":1,"security":"none","username":"bot"}"#;
    for (id, owner) in [(ACCOUNT, ADMIN), (OTHER, MEMBER)] {
        sqlx::query(
            "INSERT INTO mail_accounts (id, user_id, label, address, protocol, incoming, outgoing, last_sync_at)
             VALUES ($1::uuid, $2::uuid, 'bot', 'bot@octipus.test', 'imap', $3::jsonb, $3::jsonb, now())",
        )
        .bind(id)
        .bind(owner)
        .bind(server)
        .execute(db)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, verified_at)
         VALUES ($1::uuid, 'email', 'ann@example.test', now())",
    )
    .bind(MEMBER)
    .execute(db)
    .await
    .unwrap();
}

/// A received mail as the sync stores it; its `id`.
async fn receive(db: &PgPool, account: &str, raw: &str, age_ms: i64) -> String {
    let id: String = sqlx::query_scalar(
        "INSERT INTO mail_messages (account_id, user_id, status, date, size)
         SELECT $1::uuid, user_id, 'received', now() - $2 * interval '1 millisecond', $3 FROM mail_accounts WHERE id = $1::uuid
         RETURNING id::text",
    )
    .bind(account)
    .bind(age_ms)
    .bind(i32::try_from(raw.len()).unwrap())
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO mail_raw (message_id, raw) VALUES ($1::uuid, $2)")
        .bind(&id)
        .bind(raw.as_bytes())
        .execute(db)
        .await
        .unwrap();
    id
}

fn mail(from: &str, id: &str, subject: &str, extra: &str, body: &str) -> String {
    format!(
        "Authentication-Results: {AUTH}; dmarc=pass header.from=example.test\r\nFrom: {from}\r\nTo: bot@octipus.test\r\nMessage-ID: {id}\r\nSubject: {subject}\r\n{extra}Content-Type: text/plain\r\n\r\n{body}\r\n"
    )
}

async fn record(db: &PgPool, mail: &str) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT status, reason FROM email_channel_messages WHERE mail_message_id = $1::uuid",
    )
    .bind(mail)
    .fetch_one(db)
    .await
    .unwrap()
}

fn cfg() -> Config {
    Config {
        enabled: true,
        send: false,
        account_id: ACCOUNT.into(),
        allowed_senders: vec!["Ann@Example.test".into()],
        trusted_authserv_ids: vec![AUTH.into()],
        poll_seconds: 60,
        max_message_bytes: 4096,
        max_per_sender_per_hour: 3,
    }
}

#[tokio::test]
async fn inbound_queue_reply_drafts_and_isolation() {
    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let ch = EmailChannel::new(Arc::downgrade(&state));

    // Only an active admin's personal mailbox can serve.
    assert!(
        !ch.open(Config {
            account_id: OTHER.into(),
            ..cfg()
        })
        .await
    );
    assert!(!ch.connected());
    assert!(ch.open(cfg()).await);
    assert!(ch.connected());

    // A turn, then a reply in draft mode, threaded under it.
    let first = receive(
        &db,
        ACCOUNT,
        &mail(
            "Ann <ann@example.test>",
            "<m1@example.test>",
            "Plan my week",
            "",
            "Please.",
        ),
        0,
    )
    .await;
    let forged = receive(
        &db,
        ACCOUNT,
        &mail("ann@example.test", "<m2@example.test>", "x", "", "x").replace(AUTH, "evil.test"),
        0,
    )
    .await;
    let bounce = receive(
        &db,
        ACCOUNT,
        &mail(
            "ann@example.test",
            "<m3@example.test>",
            "x",
            "Auto-Submitted: auto-replied\r\n",
            "x",
        ),
        0,
    )
    .await;
    let old = receive(
        &db,
        ACCOUNT,
        &mail("ann@example.test", "<m4@example.test>", "x", "", "x"),
        super::LOOKBACK_MS + 60_000,
    )
    .await;
    let stranger = receive(
        &db,
        ACCOUNT,
        &mail("bob@example.test", "<m5@example.test>", "x", "", "x"),
        0,
    )
    .await;
    let elsewhere = receive(
        &db,
        OTHER,
        &mail("ann@example.test", "<m6@example.test>", "x", "", "x"),
        0,
    )
    .await;
    let turns: Vec<Turn> = ch.check_once(now_ms()).await.unwrap();
    assert_eq!(turns.len(), 1, "{turns:?}");
    let t = &turns[0];
    assert_eq!(
        (t.user_id.as_str(), t.address.as_str()),
        (MEMBER, "ann@example.test")
    );
    assert_eq!(t.content, "Plan my week\n\nPlease.");
    assert_eq!(record(&db, &first).await, ("accepted".into(), None));
    assert_eq!(
        record(&db, &forged).await,
        ("dropped".into(), Some("unauthenticated".into()))
    );
    assert_eq!(
        record(&db, &bounce).await,
        ("dropped".into(), Some("auto_submitted".into()))
    );
    assert_eq!(
        record(&db, &old).await,
        ("dropped".into(), Some("too_old".into()))
    );
    assert_eq!(
        record(&db, &stranger).await,
        ("dropped".into(), Some("not_allowed".into()))
    );
    // Mailbox isolation: another account's mail is never read.
    let none: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM email_channel_messages WHERE mail_message_id = $1::uuid",
    )
    .bind(&elsewhere)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(none, 0);
    // Durable queue: a second check finds nothing new.
    assert!(ch.check_once(now_ms()).await.unwrap().is_empty());

    let draft = ch
        .send(
            "ann@example.test",
            &Outbound {
                content: "Done.".into(),
                thread_id: None,
                reply_to: None,
                attachments: Vec::new(),
            },
        )
        .await
        .unwrap();
    let (to, subject, in_reply_to, refs, status): (String, String, Option<String>, Option<String>, String) = sqlx::query_as(
        "SELECT to_addresses::text, subject, in_reply_to, \"references\", status FROM mail_messages WHERE id = $1::uuid",
    )
    .bind(&draft)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(to, r#"[{"address": "ann@example.test"}]"#);
    assert_eq!(
        (subject.as_str(), status.as_str()),
        ("Re: Plan my week", "draft")
    );
    assert_eq!(in_reply_to.as_deref(), Some("<m1@example.test>"));
    assert_eq!(refs.as_deref(), Some("<m1@example.test>"));
    let out: (String, Option<String>) = sqlx::query_as(
        "SELECT status, mail_message_id::text FROM email_channel_messages WHERE direction = 'out'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(out, ("drafted".into(), Some(draft.clone())));

    // A reply to our reply continues the conversation; the same Message-ID again is a duplicate.
    let follow = receive(
        &db,
        ACCOUNT,
        &mail(
            "ann@example.test",
            "<m7@example.test>",
            "Re: Plan my week",
            "In-Reply-To: <m1@example.test>\r\n",
            "And Friday?",
        ),
        0,
    )
    .await;
    let again = receive(
        &db,
        ACCOUNT,
        &mail(
            "ann@example.test",
            "<m7@example.test>",
            "Re: Plan my week",
            "",
            "And Friday?",
        ),
        0,
    )
    .await;
    let turns = ch.check_once(now_ms()).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].thread_key, t.thread_key);
    assert_eq!(turns[0].in_reply_to.as_deref(), Some("<m1@example.test>"));
    assert_eq!(turns[0].content, "And Friday?");
    assert_eq!(record(&db, &follow).await.0, "accepted");
    assert_eq!(
        record(&db, &again).await,
        ("dropped".into(), Some("duplicate".into()))
    );

    // An oversize mail gets a notice (a draft), no turn.
    let big = receive(
        &db,
        ACCOUNT,
        &mail(
            "ann@example.test",
            "<m8@example.test>",
            "Big",
            "",
            &"x".repeat(5000),
        ),
        0,
    )
    .await;
    assert!(ch.check_once(now_ms()).await.unwrap().is_empty());
    assert_eq!(
        record(&db, &big).await,
        ("answered".into(), Some("too_large".into()))
    );

    // Unlinked since: no answer goes out.
    sqlx::query("DELETE FROM channel_identities")
        .execute(&db)
        .await
        .unwrap();
    let err = ch
        .send(
            &t.thread_key,
            &Outbound {
                content: "Late".into(),
                thread_id: None,
                reply_to: None,
                attachments: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    assert!(err.contains("no longer linked"), "{err}");

    // Resume: a claim a dead process left is recorded, never answered late.
    let stuck = receive(
        &db,
        ACCOUNT,
        &mail("ann@example.test", "<m9@example.test>", "x", "", "x"),
        0,
    )
    .await;
    sqlx::query(
        "INSERT INTO email_channel_messages (account_id, mail_message_id, direction, status, created_at)
         VALUES ($1::uuid, $2::uuid, 'in', 'processing', now() - $3 * interval '1 millisecond')",
    )
    .bind(ACCOUNT)
    .bind(&stuck)
    .bind(STALE_CLAIM_MS + 1000)
    .execute(&db)
    .await
    .unwrap();
    assert!(ch.check_once(now_ms()).await.unwrap().is_empty());
    assert_eq!(
        record(&db, &stuck).await,
        ("dropped".into(), Some("error".into()))
    );

    // A mailbox that can no longer serve stops the channel.
    sqlx::query("UPDATE mail_accounts SET enabled = false WHERE id = $1::uuid")
        .bind(ACCOUNT)
        .execute(&db)
        .await
        .unwrap();
    assert!(ch.check_once(now_ms()).await.unwrap().is_empty());
    assert!(!ch.connected());
    let _ = Outcome::ClaimedElsewhere;
    drop(pg);
}

/// A draft sent by hand gets its `Message-ID` then; the answer to it still
/// continues the session the draft spoke for.
#[tokio::test]
async fn an_answer_to_a_sent_draft_continues_its_session() {
    use crate::routes::channels::continues::{self, ReplyTarget};

    let (pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let ch = EmailChannel::new(Arc::downgrade(&state));
    assert!(ch.open(cfg()).await);
    receive(
        &db,
        ACCOUNT,
        &mail("ann@example.test", "<m1@example.test>", "Hello", "", "Hi."),
        0,
    )
    .await;
    assert_eq!(ch.check_once(now_ms()).await.unwrap().len(), 1);
    let session: String = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, channel_type, channel_id, title)
         VALUES ($1::uuid, 'hook', 'h1', 'Routine') RETURNING id::text",
    )
    .bind(MEMBER)
    .fetch_one(&db)
    .await
    .unwrap();

    // What a routine's result does: a draft to the linked address.
    let draft = ch
        .send("ann@example.test", &Outbound::text("The brief."))
        .await
        .unwrap();
    continues::remember(
        &db,
        "email",
        MEMBER,
        "ann@example.test",
        std::slice::from_ref(&draft),
        &session,
    )
    .await
    .unwrap();
    // A person sends it from Mail: `finish_send`'s row.
    sqlx::query(
        "UPDATE mail_messages SET status = 'sent', message_id_header = '<sent-1@octipus.test>'
          WHERE id = $1::uuid",
    )
    .bind(&draft)
    .execute(&db)
    .await
    .unwrap();

    receive(
        &db,
        ACCOUNT,
        &mail(
            "ann@example.test",
            "<m2@example.test>",
            "Re: Hello",
            "In-Reply-To: <sent-1@octipus.test>\r\nReferences: <m1@example.test> <sent-1@octipus.test>\r\n",
            "Go on.",
        ),
        0,
    )
    .await;
    let turns = ch.check_once(now_ms()).await.unwrap();
    assert_eq!(turns.len(), 1, "{turns:?}");
    let replied = turns[0].in_reply_to.as_deref().unwrap();
    assert_eq!(
        continues::session(&db, "email", MEMBER, &turns[0].thread_key, replied)
            .await
            .unwrap(),
        Some(ReplyTarget::Active(session))
    );
    drop(pg);
}
