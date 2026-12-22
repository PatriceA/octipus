#![allow(clippy::unwrap_used, clippy::expect_used)]

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::future::BoxFuture;
use octipus_collab::hub::*;
use octipus_collab::{Document, awareness};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct MemoryHost {
    now: AtomicU64,
    version: AtomicU64,
    loads: AtomicUsize,
    fail: AtomicBool,
    fail_index: AtomicBool,
    rows: Mutex<HashMap<String, StoredNote>>,
    members: Mutex<HashMap<String, Member>>,
    revisions: Mutex<Vec<Revision>>,
    events: Mutex<Vec<(String, Value)>>,
    resources: Mutex<HashSet<(String, String)>>,
    indexes: AtomicUsize,
    ticks: Mutex<Vec<String>>,
}
impl Host for MemoryHost {
    fn now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
    fn membership_version(&self, _workspace: &str, _user: &str) -> u64 {
        self.version.load(Ordering::SeqCst)
    }
    fn load<'a>(&'a self, note: &'a str) -> BoxFuture<'a, Result<Option<StoredNote>, String>> {
        Box::pin(async move {
            self.loads.fetch_add(1, Ordering::SeqCst);
            Ok(self.rows.lock().unwrap().get(note).cloned())
        })
    }
    fn membership<'a>(
        &'a self,
        user: &'a str,
        _workspace: &'a str,
        _note: &'a str,
    ) -> BoxFuture<'a, Result<Option<Member>, String>> {
        Box::pin(async move { Ok(self.members.lock().unwrap().get(user).cloned()) })
    }
    fn persist<'a>(
        &'a self,
        expected: &'a str,
        rev: &'a Revision,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            if self.fail.load(Ordering::SeqCst) {
                return Err("storage unavailable".into());
            }
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.get_mut(&rev.note_id).filter(|r| r.sha256 == expected) else {
                return Ok(None);
            };
            row.body.clone_from(&rev.body);
            row.sha256.clone_from(&rev.sha256);
            let mut revisions = self.revisions.lock().unwrap();
            revisions.push(rev.clone());
            Ok(Some(format!("revision-{}", revisions.len())))
        })
    }
    fn reindex<'a>(
        &'a self,
        note: &'a str,
        _user: &'a str,
        _previous: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            if self.fail_index.load(Ordering::SeqCst) {
                return Err("index unavailable".into());
            }
            self.indexes.fetch_add(1, Ordering::SeqCst);
            Ok(self.rows.lock().unwrap().get(note).map(|r| r.body.clone()))
        })
    }
    fn send(&self, conn: &str, message: Value) {
        self.events.lock().unwrap().push((conn.into(), message));
    }
    fn resource(&self, conn: &str, note: &str, on: bool) {
        let key = (conn.into(), note.into());
        let mut r = self.resources.lock().unwrap();
        if on {
            r.insert(key);
        } else {
            r.remove(&key);
        }
    }
    fn peers_changed(&self, _workspace: &str) {}
    fn ticks(&self, _note: &str, _workspace: &str, user: &str, _before: &str, _after: &str) {
        self.ticks.lock().unwrap().push(user.into());
    }
}
fn limits() -> Limits {
    Limits {
        note_max_bytes: 10_000,
        updates_per_second: 100,
        persist_debounce_ms: 10,
        reindex_ms: 1000,
        base_ttl_ms: 5000,
        keep_warm_ms: 60_000,
    }
}
fn setup(body: &str) -> (Arc<MemoryHost>, DocumentHub<MemoryHost>) {
    let h = Arc::new(MemoryHost::default());
    h.now.store(1_000_000, Ordering::SeqCst);
    h.rows.lock().unwrap().insert(
        "n".into(),
        StoredNote {
            id: "n".into(),
            workspace_id: "space".into(),
            body: body.into(),
            sha256: sha256(body),
            space_archived: false,
            note_archived: false,
        },
    );
    for (user, role) in [
        ("a", Role::Owner),
        ("b", Role::Editor),
        ("v", Role::Viewer),
        ("g", Role::Guest),
    ] {
        h.members.lock().unwrap().insert(
            user.into(),
            Member {
                role,
                name: format!("name-{user}"),
                audience: None,
            },
        );
    }
    let hub = DocumentHub::new(h.clone(), limits(), 20_000).unwrap();
    (h, hub)
}
fn last(h: &MemoryHost, conn: &str, kind: &str) -> Value {
    h.events
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(c, m)| c == conn && m["type"] == kind)
        .map(|(_, m)| m.clone())
        .expect("expected event")
}
fn client(h: &MemoryHost, conn: &str) -> (Document, String) {
    let sync = last(h, conn, "doc.sync");
    let mut d = Document::new("");
    d.apply_update(&STANDARD.decode(sync["state"].as_str().unwrap()).unwrap())
        .unwrap();
    (d, sync["epoch"].as_str().unwrap().into())
}
async fn edit(hub: &DocumentHub<MemoryHost>, h: &MemoryHost, conn: &str, user: &str, text: &str) {
    let (mut client, epoch) = client(h, conn);
    let update = client.replace_text(text).unwrap();
    hub.update(conn, user, "n", &epoch, &update).await.unwrap();
}
fn origin(user: &str) -> Origin {
    Origin {
        user_id: user.into(),
        kind: RevisionKind::External,
        on_behalf_of_user_id: None,
        restored_from: None,
    }
}

#[tokio::test]
async fn benchmark_edit_broadcast_and_flush_with_replayed_updates() {
    let (h, hub) = setup(&"x".repeat(4096));
    hub.join("ca", "a", "n", None, None).await.unwrap();
    hub.join("cb", "b", "n", None, None).await.unwrap();
    let (mut peer, epoch) = client(&h, "ca");
    let (mut observer, _) = client(&h, "cb");
    let mut expected = peer.body();
    h.events.lock().unwrap().clear();
    let started = std::time::Instant::now();
    for _ in 0..128 {
        expected.push('y');
        let update = peer.replace_text(&expected).unwrap();
        hub.update("ca", "a", "n", &epoch, &update).await.unwrap();
        let broadcast = last(&h, "cb", "doc.update");
        observer
            .apply_update(
                &STANDARD
                    .decode(broadcast["update"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap();
        // Duplicate transport delivery must not duplicate text or dirty revisions.
        hub.update("ca", "a", "n", &epoch, &update).await.unwrap();
        h.now.fetch_add(1000, Ordering::SeqCst);
    }
    hub.flush_all().await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(observer.body(), expected);
    assert_eq!(hub.read_live("n").await.unwrap().text, expected);
    assert_eq!(h.rows.lock().unwrap()["n"].body, expected);
    assert_eq!(h.revisions.lock().unwrap().len(), 1);
    assert!(
        h.events
            .lock()
            .unwrap()
            .iter()
            .all(|(_, m)| m["type"] != "doc.error")
    );
    // Informational benchmark: no machine-speed threshold in correctness tests.
    eprintln!(
        "collab benchmark: 128 edits + 128 replays, 4KiB seed, broadcast + flush: {elapsed:?}"
    );
    hub.connection_closed("ca").await.unwrap();
    hub.connection_closed("cb").await.unwrap();
    assert!(h.resources.lock().unwrap().is_empty());
}

#[tokio::test]
async fn malformed_frame_does_not_poison_next_valid_edit_or_create_revision() {
    let (h, hub) = setup("seed");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    hub.join("cb", "b", "n", None, None).await.unwrap();
    let (mut peer, epoch) = client(&h, "ca");
    let (mut observer, _) = client(&h, "cb");
    h.events.lock().unwrap().clear();
    hub.update("ca", "a", "n", &epoch, &[255]).await.unwrap();
    assert_eq!(last(&h, "ca", "doc.error")["code"], "INVALID_UPDATE");
    assert_eq!(hub.read_live("n").await.unwrap().text, "seed");
    hub.flush_all().await.unwrap();
    assert!(h.revisions.lock().unwrap().is_empty());
    assert!(h.events.lock().unwrap().iter().all(|(c, _)| c != "cb"));

    let update = peer.replace_text("seed recovered").unwrap();
    hub.update("ca", "a", "n", &epoch, &update).await.unwrap();
    let broadcast = last(&h, "cb", "doc.update");
    observer
        .apply_update(
            &STANDARD
                .decode(broadcast["update"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
    assert_eq!(observer.body(), "seed recovered");
    assert_eq!(hub.read_live("n").await.unwrap().text, "seed recovered");
    hub.flush_all().await.unwrap();
    assert_eq!(h.revisions.lock().unwrap().len(), 1);
    assert_eq!(h.revisions.lock().unwrap()[0].authors, ["a"]);
    hub.connection_closed("ca").await.unwrap();
    hub.connection_closed("cb").await.unwrap();
    assert!(h.resources.lock().unwrap().is_empty());
}

#[tokio::test]
async fn update_rate_window_resets_at_exact_boundary_and_disconnect_clears_bucket() {
    let (h, _) = setup("");
    let mut config = limits();
    config.updates_per_second = 1;
    let hub = DocumentHub::new(h.clone(), config, 20_000).unwrap();
    hub.join("ca", "a", "n", None, None).await.unwrap();
    let (mut peer, epoch) = client(&h, "ca");
    hub.update("ca", "a", "n", &epoch, &[0, 0]).await.unwrap();
    let update = peer.replace_text("accepted").unwrap();
    h.now.fetch_add(999, Ordering::SeqCst);
    hub.update("ca", "a", "n", &epoch, &update).await.unwrap();
    assert_eq!(last(&h, "ca", "doc.error")["code"], "RATE_LIMITED");
    assert_eq!(hub.read_live("n").await.unwrap().text, "");
    h.now.fetch_add(1, Ordering::SeqCst);
    hub.update("ca", "a", "n", &epoch, &update).await.unwrap();
    assert_eq!(hub.read_live("n").await.unwrap().text, "accepted");

    hub.connection_closed("ca").await.unwrap();
    hub.join("ca", "a", "n", None, None).await.unwrap();
    let (mut peer, epoch) = client(&h, "ca");
    let update = peer.replace_text("reconnected").unwrap();
    hub.update("ca", "a", "n", &epoch, &update).await.unwrap();
    assert_eq!(hub.read_live("n").await.unwrap().text, "reconnected");
    hub.connection_closed("ca").await.unwrap();
    assert!(h.resources.lock().unwrap().is_empty());
}

#[tokio::test]
async fn debounce_and_cursor_expiry_fire_at_exact_deadlines() {
    let (h, hub) = setup("");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    hub.join("cb", "b", "n", None, None).await.unwrap();
    edit(&hub, &h, "ca", "a", "saved at deadline").await;
    let frame = awareness::encode(&[awareness::Entry {
        client_id: 42,
        clock: 1,
        state: Some(json!({"cursor": 1}).as_object().unwrap().clone()),
    }])
    .unwrap();
    hub.awareness("ca", "a", "n", &frame).await.unwrap();
    h.events.lock().unwrap().clear();
    h.now.fetch_add(9, Ordering::SeqCst);
    hub.maintain().await.unwrap();
    assert!(h.revisions.lock().unwrap().is_empty());
    h.now.fetch_add(1, Ordering::SeqCst);
    hub.maintain().await.unwrap();
    assert_eq!(h.revisions.lock().unwrap().len(), 1);
    assert_eq!(h.rows.lock().unwrap()["n"].body, "saved at deadline");
    h.now.fetch_add(29_989, Ordering::SeqCst);
    hub.maintain().await.unwrap();
    assert!(
        h.events
            .lock()
            .unwrap()
            .iter()
            .all(|(_, m)| m["type"] != "doc.awareness")
    );
    h.now.fetch_add(1, Ordering::SeqCst);
    hub.maintain().await.unwrap();
    let expired = last(&h, "cb", "doc.awareness");
    let entries = awareness::decode(
        &STANDARD
            .decode(expired["update"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].client_id, 42);
    assert!(entries[0].state.is_none());
    h.events.lock().unwrap().clear();
    hub.maintain().await.unwrap();
    assert!(
        h.events
            .lock()
            .unwrap()
            .iter()
            .all(|(_, m)| m["type"] != "doc.awareness")
    );
    assert_eq!(h.revisions.lock().unwrap().len(), 1);
    hub.connection_closed("ca").await.unwrap();
    hub.connection_closed("cb").await.unwrap();
}

#[tokio::test]
async fn disconnect_attempts_all_notes_after_save_failure_and_flush_retries_authors() {
    let (h, hub) = setup("");
    let mut second = h.rows.lock().unwrap()["n"].clone();
    second.id = "second".into();
    h.rows.lock().unwrap().insert("second".into(), second);
    for (note, text) in [("n", "first body"), ("second", "second body")] {
        hub.join("ca", "a", note, None, None).await.unwrap();
        let (mut peer, epoch) = client(&h, "ca");
        let update = peer.replace_text(text).unwrap();
        hub.update("ca", "a", note, &epoch, &update).await.unwrap();
    }
    h.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        hub.connection_closed("ca").await.unwrap_err().to_string(),
        "storage unavailable"
    );
    assert!(h.resources.lock().unwrap().is_empty());
    assert!(h.revisions.lock().unwrap().is_empty());
    assert_eq!(hub.read_live("n").await.unwrap().text, "first body");
    assert_eq!(hub.read_live("second").await.unwrap().text, "second body");
    assert!(
        h.events
            .lock()
            .unwrap()
            .iter()
            .all(|(_, m)| m["type"] != "doc.saved")
    );
    h.now.fetch_add(60_000, Ordering::SeqCst);
    assert_eq!(
        hub.maintain().await.unwrap_err().to_string(),
        "storage unavailable"
    );
    assert_eq!(hub.read_live("n").await.unwrap().text, "first body");
    assert_eq!(hub.read_live("second").await.unwrap().text, "second body");
    h.fail.store(false, Ordering::SeqCst);
    hub.flush_all().await.unwrap();
    hub.flush_all().await.unwrap();
    {
        let revisions = h.revisions.lock().unwrap();
        assert_eq!(revisions.len(), 2);
        for (note, text) in [("n", "first body"), ("second", "second body")] {
            let rev = revisions.iter().find(|r| r.note_id == note).unwrap();
            assert_eq!(rev.body, text);
            assert_eq!(rev.authors, ["a"]);
            assert_eq!(rev.sha256, sha256(text));
        }
    }
    h.now.fetch_add(60_001, Ordering::SeqCst);
    hub.maintain().await.unwrap();
    assert!(hub.read_live("n").await.is_none());
    assert!(hub.read_live("second").await.is_none());
}

#[tokio::test]
async fn concurrent_joins_share_history_last_leave_persists_both_authors_and_cleans_resources() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<DocumentHub<MemoryHost>>();
    let (h, hub) = setup("");
    let (a, b) = tokio::join!(
        hub.join("ca", "a", "n", None, None),
        hub.join("cb", "b", "n", None, None)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(h.loads.load(Ordering::SeqCst), 1);
    assert_eq!(
        last(&h, "ca", "doc.sync")["epoch"],
        last(&h, "cb", "doc.sync")["epoch"]
    );
    edit(&hub, &h, "ca", "a", "alpha").await;
    edit(&hub, &h, "cb", "b", "beta").await;
    let text = hub.read_live("n").await.unwrap().text;
    assert!(text == "alphabeta" || text == "betaalpha");
    hub.leave("ca", "n").await.unwrap();
    assert!(h.revisions.lock().unwrap().is_empty());
    hub.leave("cb", "n").await.unwrap();
    let rev = h.revisions.lock().unwrap();
    assert_eq!(rev.len(), 1);
    assert_eq!(rev[0].authors, ["a", "b"]);
    assert_eq!(rev[0].body, text);
    assert!(h.resources.lock().unwrap().is_empty());
    assert_eq!(h.indexes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn warm_reconnect_keeps_epoch_expiry_rebuilds_without_duplicating_text() {
    let (h, hub) = setup("seed");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    let (_, epoch) = client(&h, "ca");
    edit(&hub, &h, "ca", "a", "seed plus").await;
    hub.leave("ca", "n").await.unwrap();
    hub.join("ca", "a", "n", Some(&epoch), Some(&[255]))
        .await
        .unwrap();
    let (d, same) = client(&h, "ca");
    assert_eq!(same, epoch);
    assert_eq!(d.body(), "seed plus");
    hub.leave("ca", "n").await.unwrap();
    h.now.fetch_add(60_001, Ordering::SeqCst);
    hub.maintain().await.unwrap();
    assert!(hub.read_live("n").await.is_none());
    hub.join("ca", "a", "n", Some(&epoch), None).await.unwrap();
    let (d, new) = client(&h, "ca");
    assert_ne!(new, epoch);
    assert_eq!(d.body(), "seed plus");
    hub.connection_closed("ca").await.unwrap();
}

#[tokio::test]
async fn access_isolation_viewer_archive_and_stale_epoch_refuse_without_mutation() {
    let (h, hub) = setup("body");
    hub.join("cx", "stranger", "n", None, None).await.unwrap();
    assert_eq!(last(&h, "cx", "doc.error")["code"], "NOT_FOUND");
    hub.join("cx", "a", "missing", None, None).await.unwrap();
    assert_eq!(last(&h, "cx", "doc.error")["code"], "NOT_FOUND");
    hub.join("cv", "v", "n", None, None).await.unwrap();
    assert_eq!(last(&h, "cv", "doc.sync")["readOnly"], true);
    edit(&hub, &h, "cv", "v", "bad").await;
    assert_eq!(last(&h, "cv", "doc.error")["code"], "FORBIDDEN");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    hub.update("ca", "a", "n", "old", &[0, 0]).await.unwrap();
    assert_eq!(last(&h, "ca", "doc.error")["code"], "STALE_EPOCH");
    hub.update("ca", "stranger", "n", "old", &[0, 0])
        .await
        .unwrap();
    assert_eq!(last(&h, "ca", "doc.error")["code"], "NOT_JOINED");
    hub.set_space_archived("space", true).await.unwrap();
    edit(&hub, &h, "ca", "a", "bad").await;
    assert_eq!(last(&h, "ca", "doc.error")["code"], "ARCHIVED");
    assert_eq!(hub.read_live("n").await.unwrap().text, "body");
    hub.set_space_archived("space", false).await.unwrap();
    assert_eq!(last(&h, "ca", "doc.status")["readOnly"], false);
    assert_eq!(last(&h, "cv", "doc.status")["readOnly"], true);
    hub.close_note("n", true).await.unwrap();
    assert!(h.resources.lock().unwrap().is_empty());
}

#[tokio::test]
async fn revocation_on_next_frame_drops_peer_and_persists_pending_work() {
    let (h, hub) = setup("");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    edit(&hub, &h, "ca", "a", "kept").await;
    h.members.lock().unwrap().remove("a");
    h.version.fetch_add(1, Ordering::SeqCst);
    let (_, epoch) = client(&h, "ca");
    hub.update("ca", "a", "n", &epoch, &[0, 0]).await.unwrap();
    assert_eq!(last(&h, "ca", "doc.closed")["reason"], "access");
    assert!(h.resources.lock().unwrap().is_empty());
    assert_eq!(h.rows.lock().unwrap()["n"].body, "kept");
}

#[tokio::test]
async fn downgrade_and_upgrade_refresh_before_edit() {
    let (h, hub) = setup("");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    h.members.lock().unwrap().get_mut("a").unwrap().role = Role::Viewer;
    h.version.fetch_add(1, Ordering::SeqCst);
    hub.membership_changed("space", "a").await.unwrap();
    edit(&hub, &h, "ca", "a", "no").await;
    assert_eq!(last(&h, "ca", "doc.status")["readOnly"], true);
    assert_eq!(last(&h, "ca", "doc.error")["code"], "FORBIDDEN");
    h.members.lock().unwrap().get_mut("a").unwrap().role = Role::Editor;
    h.version.fetch_add(1, Ordering::SeqCst);
    hub.membership_changed("space", "a").await.unwrap();
    edit(&hub, &h, "ca", "a", "yes").await;
    assert_eq!(last(&h, "ca", "doc.status")["readOnly"], false);
    assert_eq!(hub.read_live("n").await.unwrap().text, "yes");
}

#[tokio::test]
async fn writer_merges_pinned_base_without_losing_live_change_and_conflicts_are_stale() {
    let (h, hub) = setup("one\ntwo\n");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    let base = hub.read_live("n").await.unwrap();
    edit(&hub, &h, "ca", "a", "ONE\ntwo\n").await;
    let result = hub
        .apply_external("n", &base.sha256, None, "one\r\nTWO\r\n", &origin("b"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.text, "ONE\nTWO\n");
    assert!(result.merged);
    assert_eq!(h.revisions.lock().unwrap().len(), 2);
    let failed = hub
        .apply_external("n", &base.sha256, None, "clash\ntwo\n", &origin("b"))
        .await;
    assert!(matches!(
        failed,
        Err(Error::Stale {
            reason: "conflict",
            ..
        })
    ));
    assert_eq!(hub.read_live("n").await.unwrap().text, "ONE\nTWO\n");
    let appended = hub
        .append("n", "tail\r\n", &origin("b"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(appended.text, "ONE\nTWO\ntail\n");
}

#[tokio::test]
async fn debounce_shutdown_and_retry_preserve_author_without_false_saved_event() {
    let (h, hub) = setup("");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    edit(&hub, &h, "ca", "a", "typed").await;
    h.fail.store(true, Ordering::SeqCst);
    assert!(matches!(hub.flush_all().await,Err(Error::Host(e))if e=="storage unavailable"));
    assert!(
        h.events
            .lock()
            .unwrap()
            .iter()
            .all(|(_, m)| m["type"] != "doc.saved")
    );
    h.fail.store(false, Ordering::SeqCst);
    h.now.fetch_add(10, Ordering::SeqCst);
    hub.maintain().await.unwrap();
    {
        let revisions = h.revisions.lock().unwrap();
        assert_eq!(revisions.len(), 1);
        assert_eq!(revisions[0].authors, ["a"]);
    }
    assert_eq!(last(&h, "ca", "doc.saved")["revisionId"], "revision-1");
    hub.flush_all().await.unwrap();
    assert_eq!(h.revisions.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cas_conflict_reloads_epoch_and_delete_closes_connections() {
    let (h, hub) = setup("");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    let (_, old_epoch) = client(&h, "ca");
    edit(&hub, &h, "ca", "a", "unsaved").await;
    {
        let mut rows = h.rows.lock().unwrap();
        let row = rows.get_mut("n").unwrap();
        row.body = "outside".into();
        row.sha256 = sha256("outside");
    }
    hub.flush_all().await.unwrap();
    let (d, epoch) = client(&h, "ca");
    assert_ne!(epoch, old_epoch);
    assert_eq!(d.body(), "outside");
    assert!(h.revisions.lock().unwrap().is_empty());
    edit(&hub, &h, "ca", "a", "next").await;
    h.rows.lock().unwrap().remove("n");
    hub.flush_all().await.unwrap();
    assert_eq!(last(&h, "ca", "doc.closed")["reason"], "deleted");
    assert!(h.resources.lock().unwrap().is_empty());
    assert!(hub.read_live("n").await.is_none());
}

#[tokio::test]
async fn cursor_identity_ownership_cap_visibility_and_leave_removals() {
    let (h, hub) = setup("");
    h.members.lock().unwrap().get_mut("g").unwrap().audience = Some(HashSet::from(["b".into()]));
    for (conn, user) in [("ca", "a"), ("cb", "b"), ("cg", "g")] {
        hub.join(conn, user, "n", None, None).await.unwrap();
    }
    let update = |id, state| {
        awareness::encode(&[awareness::Entry {
            client_id: id,
            clock: 1,
            state: Some(state),
        }])
        .unwrap()
    };
    let cursor = json!({"cursor":{"anchor":2},"user":{"id":"spoof","name":"wrong","color":"red"}})
        .as_object()
        .unwrap()
        .clone();
    hub.awareness("ca", "a", "n", &update(42, cursor.clone()))
        .await
        .unwrap();
    let event = last(&h, "cb", "doc.awareness");
    let entries =
        awareness::decode(&STANDARD.decode(event["update"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(
        entries[0].state.as_ref().unwrap()["user"],
        json!({"id":"a","name":"name-a","color":"red"})
    );
    assert!(
        h.events
            .lock()
            .unwrap()
            .iter()
            .all(|(c, m)| c != "cg" || m["type"] != "doc.awareness")
    );
    let count = h.events.lock().unwrap().len();
    hub.awareness("cb", "b", "n", &update(42, cursor.clone()))
        .await
        .unwrap();
    assert_eq!(h.events.lock().unwrap().len(), count);
    hub.awareness("ca", "a", "n", &update(43, cursor.clone()))
        .await
        .unwrap();
    hub.awareness("ca", "a", "n", &update(44, cursor.clone()))
        .await
        .unwrap();
    hub.awareness("cb", "b", "n", &update(45, cursor))
        .await
        .unwrap();
    assert_eq!(last(&h, "cg", "doc.awareness")["type"], "doc.awareness");
    hub.leave("ca", "n").await.unwrap();
    let entries = awareness::decode(
        &STANDARD
            .decode(last(&h, "cb", "doc.awareness")["update"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| e.state.is_none() && e.clock == 1));
    assert_eq!(
        entries.iter().map(|e| e.client_id).collect::<Vec<_>>(),
        [43, 44]
    );
}

#[tokio::test]
async fn expired_bases_rate_limits_and_size_refusals_do_not_change_live_text() {
    let (h, _) = setup("old");
    let mut config = limits();
    config.updates_per_second = 2;
    config.note_max_bytes = 100;
    let hub = DocumentHub::new(h.clone(), config, 1000).unwrap();
    hub.join("ca", "a", "n", None, None).await.unwrap();
    let base = hub.read_live("n").await.unwrap();
    edit(&hub, &h, "ca", "a", "x".repeat(101).as_str()).await;
    assert_eq!(last(&h, "ca", "doc.error")["code"], "TOO_LARGE");
    assert_eq!(hub.read_live("n").await.unwrap().text, "old");
    edit(&hub, &h, "ca", "a", "new").await;
    let (_, epoch) = client(&h, "ca");
    hub.update("ca", "a", "n", &epoch, &[0, 0]).await.unwrap();
    assert_eq!(last(&h, "ca", "doc.error")["code"], "RATE_LIMITED");
    h.now.fetch_add(5001, Ordering::SeqCst);
    let result = hub
        .apply_external("n", &base.sha256, None, "writer", &origin("b"))
        .await;
    assert!(matches!(
        result,
        Err(Error::Stale {
            reason: "unknown_base",
            ..
        })
    ));
    assert_eq!(hub.read_live("n").await.unwrap().text, "new");
}

#[tokio::test]
async fn failed_reindex_does_not_cancel_expiry_after_last_leave() {
    let (host, hub) = setup("");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    edit(&hub, &host, "ca", "a", "saved").await;
    host.fail_index.store(true, Ordering::SeqCst);
    assert!(matches!(hub.leave("ca", "n").await, Err(Error::Host(e)) if e=="index unavailable"));
    assert_eq!(host.rows.lock().unwrap()["n"].body, "saved");
    assert!(host.resources.lock().unwrap().is_empty());
    host.fail_index.store(false, Ordering::SeqCst);
    host.now.fetch_add(60_001, Ordering::SeqCst);
    hub.maintain().await.unwrap();
    assert!(hub.read_live("n").await.is_none());
}

#[tokio::test]
async fn capture_callback_and_tick_observer_use_current_live_text() {
    let (host, hub) = setup("- [ ] task ^todo-123\n");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    edit(&hub, &host, "ca", "a", "- [x] task ^todo-123\n").await;
    assert_eq!(*host.ticks.lock().unwrap(), ["a"]);
    let result = hub
        .append_with(
            "n",
            |body| {
                assert!(body.starts_with("- [x]"));
                format!("captured after {} bytes\n", body.len())
            },
            &origin("b"),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(result.text.starts_with("- [x] task ^todo-123\n"));
    assert!(result.text.contains("captured after 21 bytes\n"));
    assert_eq!(host.revisions.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn closed_writer_and_first_join_share_one_lock() {
    let (host, hub) = setup("before");
    let hub = Arc::new(hub);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let writer_hub = hub.clone();
    let writer_host = host.clone();
    let writer = tokio::spawn(async move {
        writer_hub
            .write_closed("n", || async move {
                entered_tx.send(()).unwrap();
                release_rx.await.unwrap();
                let mut rows = writer_host.rows.lock().unwrap();
                let row = rows.get_mut("n").unwrap();
                row.body = "after".into();
                row.sha256 = sha256("after");
                Ok(())
            })
            .await
    });
    entered_rx.await.unwrap();
    let join_hub = hub.clone();
    let join = tokio::spawn(async move { join_hub.join("ca", "a", "n", None, None).await });
    tokio::task::yield_now().await;
    assert_eq!(host.loads.load(Ordering::SeqCst), 0);
    release_tx.send(()).unwrap();
    assert_eq!(writer.await.unwrap().unwrap(), Some(()));
    join.await.unwrap().unwrap();
    assert_eq!(hub.read_live("n").await.unwrap().text, "after");
    assert_eq!(
        hub.write_closed("n", || async {
            panic!("open note must not run a closed writer")
        })
        .await
        .unwrap(),
        None::<()>
    );
    hub.connection_closed("ca").await.unwrap();
}

#[tokio::test]
async fn lazy_membership_refresh_is_silent_and_name_stays_pinned_until_rejoin() {
    let (host, hub) = setup("");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    hub.join("cb", "b", "n", None, None).await.unwrap();
    {
        let mut members = host.members.lock().unwrap();
        let member = members.get_mut("a").unwrap();
        member.role = Role::Viewer;
        member.name = "renamed".into();
    }
    host.version.fetch_add(1, Ordering::SeqCst);
    edit(&hub, &host, "ca", "a", "refused").await;
    assert_eq!(last(&host, "ca", "doc.error")["code"], "FORBIDDEN");
    assert!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .all(|(_, m)| m["type"] != "doc.status")
    );
    let frame = |clock| {
        awareness::encode(&[awareness::Entry {
            client_id: 42,
            clock,
            state: Some(json!({"cursor":1}).as_object().unwrap().clone()),
        }])
        .unwrap()
    };
    hub.awareness("ca", "a", "n", &frame(1)).await.unwrap();
    let decode_name = || {
        let update = last(&host, "cb", "doc.awareness");
        let entries =
            awareness::decode(&STANDARD.decode(update["update"].as_str().unwrap()).unwrap())
                .unwrap();
        entries[0].state.as_ref().unwrap()["user"]["name"].clone()
    };
    assert_eq!(decode_name(), "name-a");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    hub.awareness("ca", "a", "n", &frame(2)).await.unwrap();
    assert_eq!(decode_name(), "renamed");
}

#[tokio::test]
async fn awareness_zero_clock_is_silent_and_retirement_precedes_new_state() {
    let (host, hub) = setup("");
    hub.join("ca", "a", "n", None, None).await.unwrap();
    hub.join("cb", "b", "n", None, None).await.unwrap();
    let frame = |client_id, clock| {
        awareness::encode(&[awareness::Entry {
            client_id,
            clock,
            state: Some(json!({"cursor":1}).as_object().unwrap().clone()),
        }])
        .unwrap()
    };
    hub.awareness("ca", "a", "n", &frame(42, 0)).await.unwrap();
    assert!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .all(|(_, m)| m["type"] != "doc.awareness")
    );
    hub.awareness("ca", "a", "n", &frame(42, 1)).await.unwrap();
    hub.awareness("ca", "a", "n", &frame(43, 1)).await.unwrap();
    let before = host.events.lock().unwrap().len();
    hub.awareness("ca", "a", "n", &frame(44, 1)).await.unwrap();
    let events = host.events.lock().unwrap();
    let updates: Vec<_> = events[before..]
        .iter()
        .filter(|(c, m)| c == "cb" && m["type"] == "doc.awareness")
        .map(|(_, m)| {
            awareness::decode(&STANDARD.decode(m["update"].as_str().unwrap()).unwrap()).unwrap()
        })
        .collect();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0][0].client_id, 42);
    assert!(updates[0][0].state.is_none());
    assert_eq!(updates[1][0].client_id, 44);
    assert!(updates[1][0].state.is_some());
}

#[tokio::test]
async fn startup_limits_and_newline_normalization_are_enforced() {
    let (h, _) = setup("a\r\nb\rc");
    assert!(DocumentHub::new(h.clone(), limits(), 1).is_err());
    let hub = DocumentHub::new(h.clone(), limits(), 20_000).unwrap();
    hub.join("ca", "a", "n", None, None).await.unwrap();
    assert_eq!(hub.read_live("n").await.unwrap().text, "a\nb\nc");
    assert_eq!(h.rows.lock().unwrap()["n"].body, "a\nb\nc");
    assert_eq!(h.revisions.lock().unwrap().len(), 1);
}
