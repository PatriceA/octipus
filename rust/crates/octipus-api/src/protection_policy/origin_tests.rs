//! What a stored text came from: kept with it when the agent or the chat is
//! gone, and followed by the jobs that read it later.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use octipus_models::content::Content;
use octipus_tools::session_level::SessionLevels;
use serde_json::json;

use super::level_of;
use super::pg_tests::{OPEN, SHUT, USER, WS, World};
use crate::boot_workers::{BacklogTotals, run_index_backlog};
use crate::routes::notes_write::{SaveInput, Saved, Scope, save, text};
use crate::routes::skill_proposals::consolidate;

const LOCAL_EMBEDDER: &str = "UPDATE model_config SET metadata = '{}' WHERE name = 'embedder'";

async fn write(w: &World, title: &str, input: SaveInput<'_>) -> Saved {
    let scope = Scope {
        user: USER,
        ws: Some(WS),
    };
    let input = SaveInput { title, ..input };
    match save(&w.db, scope, input).await {
        Ok(Ok(saved)) => saved,
        _ => panic!("{title} was not saved"),
    }
}

async fn one(w: &World, sql: &str) -> String {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(&w.db)
        .await
        .unwrap()
}

async fn chunks(w: &World, note: &str) -> String {
    let sql = format!("SELECT count(*)::text FROM embeddings WHERE source_id = 'note:{note}'");
    one(w, &sql).await
}

/// An agent's note keeps the level of its chat when the agent's row is removed
/// and when the chat is deleted; it stays in the search index.
#[tokio::test]
async fn a_note_outlives_its_agent_and_its_chat() {
    let w = World::start().await;
    w.exec(&format!(
        "INSERT INTO agents (id, session_id, user_id, status, role, created_at, completed_at) VALUES
           ('ag-open', '{OPEN}', '{USER}', 'completed', 'worker', now() - interval '30 days', now() - interval '30 days')"
    ))
    .await;
    let input = |body, carries| SaveInput {
        body: Some(body),
        created_by_agent_id: Some("ag-open"),
        carries,
        ..SaveInput::default()
    };
    // The agent's row is enough to know the chat.
    let saved = write(
        &w,
        "Worker",
        input("AGENT-NOTE one", Content::unprotected()),
    )
    .await;
    let id = text(&saved.note, "id").to_owned();
    assert!(saved.indexed);
    crate::cron::sweeps::cleanup_agents(&w.db, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(one(&w, "SELECT count(*)::text FROM agents").await, "0");
    let edit = |body: &'static str| SaveInput {
        id: Some(&id),
        ..input(body, Content::unprotected())
    };
    let again = write(&w, "Worker", edit("AGENT-NOTE two")).await;
    assert!(again.indexed, "{:?}", again.not_indexed);
    w.exec(&format!("DELETE FROM sessions WHERE id = '{OPEN}'"))
        .await;
    let again = write(&w, "Worker", edit("AGENT-NOTE three")).await;
    assert!(again.indexed, "{:?}", again.not_indexed);
    assert_eq!(chunks(&w, &id).await, "1");
    assert_eq!(w.models.readers("AGENT-NOTE three"), ["embedder"]);
    // Nobody is shown which chat it was.
    assert!(!again.note.to_string().contains(OPEN), "{}", again.note);
}

/// Saved again and again, a note lists each chat once.
#[tokio::test]
async fn a_chat_is_listed_once() {
    let w = World::start().await;
    let from = |id| SaveInput {
        id,
        body: Some("again"),
        carries: Content::of_session(OPEN).and(Content::of_session(SHUT)),
        ..SaveInput::default()
    };
    let saved = write(&w, "Twice", from(None)).await;
    let id = text(&saved.note, "id").to_owned();
    for _ in 0..3 {
        write(&w, "Twice", from(Some(&id))).await;
    }
    let listed = one(&w, "SELECT cardinality(written_in)::text FROM notes").await;
    assert_eq!(listed, "2");
}

/// A deleted chat keeps its level, also one that rises after it; a chat nobody
/// knows stays unclear.
#[tokio::test]
async fn a_deleted_chat_keeps_its_level() {
    let w = World::start().await;
    let level = async |id: &str| level_of(&w.db, &Content::written_in([id.to_owned()])).await;
    let unknown = "33333333-3333-4333-8333-0000000000ff";
    w.exec("DELETE FROM sessions").await;
    assert_eq!(one(&w, "SELECT count(*)::text FROM sessions").await, "0");
    assert_eq!(
        [level(OPEN).await, level(SHUT).await, level(unknown).await],
        [1, 3, 4]
    );
    SessionLevels::new(w.db.clone(), true).raise(OPEN, Some(3));
    // At once in this process, and kept for the next one.
    assert_eq!(level(OPEN).await, 3);
    let stored = format!(
        "SELECT protection_level::text FROM deleted_session_levels WHERE session_id = '{OPEN}'"
    );
    for _ in 0..80 {
        if one(&w, &stored).await == "3" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the raise after the deletion was lost");
}

/// A note the embedding model may not read keeps its earlier chunks while it
/// has their text, says why, waits without using up its attempts, and is indexed by a local model.
#[tokio::test]
async fn a_refused_note_waits_for_a_local_embedder() {
    let w = World::start().await;
    let saved = write(
        &w,
        "Rules",
        SaveInput {
            body: Some("BACKLOG-OPEN"),
            carries: Content::of_session(OPEN),
            ..SaveInput::default()
        },
    )
    .await;
    let id = text(&saved.note, "id").to_owned();
    let refused = write(
        &w,
        "Rules",
        SaveInput {
            id: Some(&id),
            body: Some("BACKLOG-OPEN"),
            note_kind: Some("lesson"),
            carries: Content::of_session(SHUT),
            ..SaveInput::default()
        },
    )
    .await;
    let why = refused.not_indexed.unwrap_or_default();
    assert!(why.contains("protection level 3"), "{why}");
    assert_eq!(chunks(&w, &id).await, "1");
    // Text taken out of the note is not found any more.
    let edited = write(
        &w,
        "Rules",
        SaveInput {
            id: Some(&id),
            body: Some("BACKLOG-SHUT"),
            carries: Content::unprotected(),
            ..SaveInput::default()
        },
    )
    .await;
    assert!(edited.not_indexed.is_some());
    assert_eq!(chunks(&w, &id).await, "0");
    // Found refused by the catch-up itself: recorded, no attempt used.
    w.exec("UPDATE index_backlog SET metadata = '{}'").await;
    let left = BacklogTotals {
        refused: 1,
        ..BacklogTotals::default()
    };
    assert_eq!(run_index_backlog(&w.db, 25).await.unwrap(), left);
    // And not looked at again while no allowed embedder is there.
    for _ in 0..6 {
        let idle = run_index_backlog(&w.db, 25).await.unwrap();
        assert_eq!(idle, BacklogTotals::default());
    }
    let row = one(
        &w,
        "SELECT attempts || ' ' || (last_error LIKE '%protection level 3%') FROM index_backlog",
    )
    .await;
    assert_eq!(row, "0 true");
    assert_eq!(w.models.readers("BACKLOG-SHUT"), Vec::<String>::new());

    w.exec(LOCAL_EMBEDDER).await;
    let done = run_index_backlog(&w.db, 25).await.unwrap();
    assert_eq!(done.indexed, 1);
    assert_eq!(w.models.readers("BACKLOG-SHUT"), ["embedder"]);
}

/// Two lessons no model may read together stay as they are; the others of the
/// workspace are merged all the same.
#[tokio::test]
async fn a_refused_lesson_pair_does_not_stop_the_others() {
    let w = World::start().await;
    w.exec("UPDATE model_config SET is_enabled = false WHERE name = 'local-chat'")
        .await;
    *w.models.answer.lock().unwrap() =
        json!({"verdict": "merged", "title": "One", "content": "LESSON-MERGED"}).to_string();
    for (title, session, vector, seen) in [
        ("Shut one", SHUT, "[1,0,0]", 9),
        ("Shut two", SHUT, "[1,0,0]", 8),
        ("Open one", OPEN, "[0,1,0]", 2),
        ("Open two", OPEN, "[0,1,0]", 1),
    ] {
        let front = json!({"sightings": seen, "sessions": [session], "kind": "fact"});
        let saved = write(
            &w,
            title,
            SaveInput {
                body: Some(title),
                note_kind: Some("lesson"),
                frontmatter: front.as_object().cloned(),
                carries: Content::of_session(session),
                ..SaveInput::default()
            },
        )
        .await;
        let id = text(&saved.note, "id");
        w.exec(&format!(
            "DELETE FROM embeddings WHERE source_id = 'note:{id}';
             INSERT INTO embeddings (source_id, content, model, embedding, purpose, content_sha256, embedding_version, user_id, workspace_id)
               VALUES ('note:{id}', 'x', 'm', '{vector}', 'lesson', 'x', 'v', '{USER}', '{WS}')"
        ))
        .await;
    }
    let report = consolidate(&w.state, USER).await.unwrap();
    assert_eq!(report.notes_merged, 1);
    let live = one(
        &w,
        "SELECT string_agg(body, ',' ORDER BY title) FROM notes WHERE archived_at IS NULL AND title LIKE 'Shut%'",
    )
    .await;
    assert_eq!(live, "Shut one,Shut two");
    assert_eq!(w.models.readers("Open two"), ["embedder", "remote-chat"]);
}

/// Two proposals no model may read stay open, with both texts.
#[tokio::test]
async fn a_refused_proposal_merge_leaves_both_open() {
    let w = World::start().await;
    w.exec("UPDATE model_config SET is_enabled = false WHERE name = 'local-chat'")
        .await;
    for name in ["shut-one", "shut-two"] {
        w.exec(&format!(
            "INSERT INTO skill_proposals (user_id, fingerprint, name, description, draft_prompt_template, status, source_refs, embedding, last_exemplar_at)
               VALUES ('{USER}', '{name}', '{name}', '{name}', 'PROPOSAL {name}', 'pending', '[\"learning:session:{SHUT}\"]', '[1,0,0]', now())"
        ))
        .await;
    }
    let report = consolidate(&w.state, USER).await.unwrap();
    assert_eq!(report.merged, 0);
    let open = one(
        &w,
        "SELECT string_agg(draft_prompt_template || ' ' || status || ' ' || exemplar_count, ',' ORDER BY name) FROM skill_proposals",
    )
    .await;
    assert_eq!(
        open,
        "PROPOSAL shut-one pending 1,PROPOSAL shut-two pending 1"
    );
}

/// A proposal keeps the highest level it was learned at, whatever its capped
/// refs still name.
#[tokio::test]
async fn capped_references_keep_the_highest_level() {
    let w = World::start().await;
    w.exec(&format!(
        "INSERT INTO skill_proposals (id, user_id, fingerprint, name, description, draft_prompt_template, source_refs, written_in, last_exemplar_at)
           VALUES ('44444444-4444-4444-8444-000000000001', '{USER}', 'f', 'n', 'd', 't', '[\"learning:session:{OPEN}\"]', ARRAY['{SHUT}', '{OPEN}']::uuid[], now())"
    ))
    .await;
    let proposal = "44444444-4444-4444-8444-000000000001";
    let content = crate::routes::skill_proposals::proposal_content(&w.db, proposal).await;
    assert_eq!(level_of(&w.db, &content).await, 3);

    // A lesson seen in a protected chat.
    let front = json!({"sessions": [SHUT]});
    let lesson = write(
        &w,
        "Lesson",
        SaveInput {
            body: Some("LESSON-CAP"),
            note_kind: Some("lesson"),
            frontmatter: front.as_object().cloned(),
            ..SaveInput::default()
        },
    )
    .await;
    let id = text(&lesson.note, "id");
    // As a lesson from before the origins were recorded.
    w.exec("UPDATE notes SET written_level = NULL").await;
    crate::learning::count_sighting(&w.db, id, SHUT, "job")
        .await
        .unwrap();
    // The list has lost it since.
    let note = json!({"id": id, "frontmatter": {"sessions": [OPEN]}});
    let content = crate::note_embed::note_content(&w.db, &note).await;
    assert_eq!(level_of(&w.db, &content).await, 3);
}

/// A lesson lists the last 20 conversations it was seen in, newest last.
#[tokio::test]
async fn a_lesson_lists_its_last_sightings_in_order() {
    let w = World::start().await;
    let lesson = write(
        &w,
        "Lesson",
        SaveInput {
            body: Some("words"),
            note_kind: Some("lesson"),
            carries: Content::unprotected(),
            ..SaveInput::default()
        },
    )
    .await;
    let id = text(&lesson.note, "id");
    let seen: Vec<String> = (0..23)
        .map(|i| format!("55555555-5555-4555-8555-{i:012}"))
        .collect();
    for session in &seen {
        crate::learning::count_sighting(&w.db, id, session, "job")
            .await
            .unwrap();
    }
    let listed = one(&w, "SELECT frontmatter->>'sessions' FROM notes").await;
    let listed: Vec<String> = serde_json::from_str(&listed).unwrap();
    assert_eq!(listed, seen[3..]);
}

/// The level of a deleted conversation goes when nothing names it any more.
#[tokio::test]
async fn levels_nobody_needs_are_cleaned_up() {
    let w = World::start().await;
    let named = "33333333-3333-4333-8333-0000000000f1";
    w.exec(&format!(
        "INSERT INTO skill_proposals (user_id, fingerprint, name, description, draft_prompt_template, source_refs, last_exemplar_at)
           VALUES ('{USER}', 'f', 'n', 'd', 't', '[\"learning:session:{named}\"]', now());
         INSERT INTO deleted_session_levels VALUES ('{named}', 3, now() - interval '2 days');"
    ))
    .await;
    let input = SaveInput {
        body: Some("words"),
        carries: Content::of_session(SHUT),
        ..SaveInput::default()
    };
    write(&w, "Kept", input).await;
    w.exec("DELETE FROM sessions").await;
    let clean = async || {
        crate::cron::sweeps::cleanup_deleted_levels(&w.db)
            .await
            .unwrap()
    };
    // Deleted today: a turn may still store what it learned.
    assert_eq!(clean().await, 0);
    w.exec("UPDATE deleted_session_levels SET deleted_at = now() - interval '2 days'")
        .await;
    assert_eq!(clean().await, 1);
    let left = one(
        &w,
        "SELECT string_agg(session_id::text, ',' ORDER BY session_id) FROM deleted_session_levels",
    )
    .await;
    assert_eq!(left, format!("{SHUT},{named}"));
}

/// A review on a remote model is shown the ordinary lessons, however many
/// protected ones are newer.
#[tokio::test]
async fn protected_lessons_do_not_crowd_out_ordinary_ones() {
    let w = World::start().await;
    let titles: Vec<String> = (0..12).map(|i| format!("Lesson {i}")).collect();
    for (i, title) in titles.iter().enumerate() {
        let session = if i == 0 { OPEN } else { SHUT };
        write(
            &w,
            title,
            SaveInput {
                body: Some("words"),
                note_kind: Some("lesson"),
                carries: Content::of_session(session),
                ..SaveInput::default()
            },
        )
        .await;
    }
    let shown = crate::learning::gather_existing(&w.db, USER, WS, Some(2))
        .await
        .unwrap();
    assert_eq!(shown.notes.len(), 1);
}
