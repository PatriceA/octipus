//! Stateful live-note hub. A host supplies scoped membership, persistence and
//! gateway delivery. All note operations share one lock, including persist and
//! external writes. The gateway owner calls `maintain()` for deadlines and
//! `flush_all()` at shutdown; this hub starts no detached tasks.

use crate::{Document, awareness, text_merge};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Space roles, shared with Node's space-access grants.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Owner,
    Editor,
    Commenter,
    Viewer,
    Guest,
}
impl Role {
    fn writes(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }
    fn name(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Editor => "editor",
            Self::Commenter => "commenter",
            Self::Viewer => "viewer",
            Self::Guest => "guest",
        }
    }
}

/// The host must enforce note-specific guest scope before returning membership.
#[derive(Clone, Debug)]
pub struct Member {
    pub role: Role,
    pub name: String,
    /// None means every member; guests receive only these members' cursors.
    pub audience: Option<HashSet<String>>,
}

/// A space note loaded by the host. Personal notes must return None.
#[derive(Clone, Debug)]
pub struct StoredNote {
    pub id: String,
    pub workspace_id: String,
    pub body: String,
    pub sha256: String,
    pub space_archived: bool,
    pub note_archived: bool,
}

/// A writer outside the editor (REST, capture, meeting, restore or proposal).
#[derive(Clone, Debug)]
pub struct Origin {
    pub user_id: String,
    pub kind: RevisionKind,
    pub on_behalf_of_user_id: Option<String>,
    pub restored_from: Option<String>,
}

/// Persisted revision origin, identical to `note_revisions.origin`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RevisionKind {
    Live,
    External,
    Restore,
    Proposal,
}

/// The body write and corresponding revision must commit together.
#[derive(Clone, Debug)]
pub struct Revision {
    pub note_id: String,
    pub workspace_id: String,
    pub body: String,
    pub sha256: String,
    pub authors: Vec<String>,
    pub origin: RevisionKind,
    pub on_behalf_of_user_id: Option<String>,
    pub restored_from: Option<String>,
}

/// Runtime limits, in bytes and milliseconds. Membership of an already joined
/// peer is refreshed on every host membership-version change.
#[derive(Clone, Debug)]
pub struct Limits {
    pub note_max_bytes: usize,
    pub updates_per_second: usize,
    pub persist_debounce_ms: u64,
    pub reindex_ms: u64,
    pub base_ttl_ms: u64,
    pub keep_warm_ms: u64,
}

/// Database and gateway boundary. Errors must reach the gateway's logger; no
/// storage failure is converted to a successful save.
// Boxed futures by hand, not `async_trait`: its outlives bounds make rustc
// prove `AppState: Send + Sync` again for every method (over a second each).
pub trait Host: Send + Sync {
    fn now(&self) -> u64;
    fn membership_version(&self, workspace_id: &str, user_id: &str) -> u64;
    fn load<'a>(&'a self, note_id: &'a str) -> BoxFuture<'a, Result<Option<StoredNote>, String>>;
    fn membership<'a>(
        &'a self,
        user_id: &'a str,
        workspace_id: &'a str,
        note_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Member>, String>>;
    /// None is a conditional-write conflict. Some is the committed revision id.
    fn persist<'a>(
        &'a self,
        expected_sha: &'a str,
        revision: &'a Revision,
    ) -> BoxFuture<'a, Result<Option<String>, String>>;
    fn reindex<'a>(
        &'a self,
        note_id: &'a str,
        user_id: &'a str,
        previous_body: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>>;
    fn send(&self, connection_id: &str, message: Value);
    fn resource(&self, connection_id: &str, note_id: &str, active: bool);
    fn peers_changed(&self, workspace_id: &str);
    fn ticks(
        &self,
        _note_id: &str,
        _workspace_id: &str,
        _user_id: &str,
        _before: &str,
        _after: &str,
    ) {
    }
}

/// Storage failures are separate from protocol refusals, which are sent as
/// doc.error. Stale external writers receive the current body digest.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Host(String),
    #[error("{0}")]
    Config(String),
    #[error("{}", stale_message(.reason))]
    Stale {
        reason: &'static str,
        sha256: String,
    },
    #[error("The note would be {bytes} bytes; a space note holds at most {max_bytes}")]
    TooLarge { bytes: usize, max_bytes: usize },
    #[error(transparent)]
    Document(#[from] crate::Error),
}

fn stale_message(reason: &str) -> &'static str {
    match reason {
        "conflict" => {
            "The note changed in the same place since it was read; read it again and reapply the change"
        }
        "missing_base" => {
            "Editing an existing shared-space note needs the sha256 of the text the edit was made from: read the note first (read_note, or GET /notes/:id) and pass its sha256 as the base (base_sha256 / baseSha256)"
        }
        _ => "The note changed since it was read; read it again and reapply the change",
    }
}

/// Live text handed to a writer, pinned as a merge base.
#[derive(Clone, Debug, Serialize)]
pub struct LiveText {
    pub text: String,
    pub sha256: String,
}
/// Outcome of an external write, including the resulting live text.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteResult {
    pub text: String,
    pub sha256: String,
    pub changed: bool,
    pub merged: bool,
    pub revision_id: Option<String>,
}

#[derive(Clone)]
struct Peer {
    user_id: String,
    member: Member,
    version: u64,
    clients: VecDeque<u64>,
    joined_at: u64,
}
struct Cursor {
    entry: awareness::Entry,
    at: u64,
}
struct Base {
    text: String,
    sha: String,
    at: u64,
    read: bool,
}
struct LiveDoc {
    note: StoredNote,
    document: Document,
    epoch: String,
    peers: IndexMap<String, Peer>,
    cursors: IndexMap<u64, Cursor>,
    bases: VecDeque<Base>,
    authors: Vec<String>,
    dirty: bool,
    last_editor: Option<String>,
    indexed_body: String,
    needs_reindex: bool,
    persist_at: Option<u64>,
    reindex_at: u64,
    expire_at: Option<u64>,
}
type Slot = Arc<Mutex<Option<LiveDoc>>>;

/// One owner per backend. Do not run a second hub over the same note set while
/// Node still owns /gateway and shared-note writers.
pub struct DocumentHub<H: Host> {
    host: Arc<H>,
    limits: Limits,
    slots: Mutex<IndexMap<String, Slot>>,
    rates: Mutex<HashMap<String, [VecDeque<u64>; 2]>>,
}

/// Node-compatible SHA-256 digest of UTF-8 note text.
#[must_use]
pub fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}
fn not_empty_update(update: &[u8]) -> bool {
    update != [0, 0]
}

impl<H: Host> DocumentHub<H> {
    /// Validate that a base64 full-state sync fits its gateway frame.
    ///
    /// # Errors
    /// Refuses note limits beyond half the gateway frame or the Yjs offset range.
    pub fn new(host: Arc<H>, limits: Limits, max_frame_bytes: usize) -> Result<Self, Error> {
        if limits.note_max_bytes > max_frame_bytes / 2 {
            return Err(Error::Config(format!(
                "spaces.noteMaxBytes ({}) must be at most half of gateway.maxFrameBytes ({max_frame_bytes}): a full doc.sync carries the note base64-encoded with Yjs overhead in one frame",
                limits.note_max_bytes
            )));
        }
        if limits.note_max_bytes > u32::MAX as usize {
            return Err(Error::Config(
                "spaces.noteMaxBytes exceeds the Yjs offset range".into(),
            ));
        }
        Ok(Self {
            host,
            limits,
            slots: Mutex::new(IndexMap::new()),
            rates: Mutex::new(HashMap::new()),
        })
    }

    /// The host this hub runs over.
    #[must_use]
    pub fn host(&self) -> &Arc<H> {
        &self.host
    }

    async fn slot(&self, note: &str) -> Slot {
        self.slots
            .lock()
            .await
            .entry(note.into())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }
    async fn existing(&self, note: &str) -> Option<Slot> {
        self.slots.lock().await.get(note).cloned()
    }
    async fn all(&self) -> Vec<(String, Slot)> {
        self.slots
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
    async fn prune(&self, note: &str, slot: &Slot) {
        let mut slots = self.slots.lock().await;
        // A waiter owns another Arc. Removing its entry would create two hubs
        // for the same note, so the final waiter is responsible for pruning.
        if slots.get(note).is_some_and(|s| Arc::ptr_eq(s, slot)) && Arc::strong_count(slot) == 2 {
            slots.shift_remove(note);
        }
    }

    fn build(&self, note: StoredNote) -> LiveDoc {
        let document = Document::new(&note.body);
        let dirty = document.body() != note.body;
        let now = self.host.now();
        let mut doc = LiveDoc {
            epoch: URL_SAFE_NO_PAD.encode(&uuid::Uuid::new_v4().as_bytes()[..9]),
            document,
            indexed_body: note.body.clone(),
            note,
            peers: IndexMap::new(),
            cursors: IndexMap::new(),
            bases: VecDeque::new(),
            authors: Vec::new(),
            dirty,
            last_editor: None,
            needs_reindex: false,
            persist_at: None,
            reindex_at: now.saturating_add(self.limits.reindex_ms),
            expire_at: None,
        };
        let body = doc.note.body.clone();
        self.pin(&mut doc, &body, true);
        doc
    }

    fn pin(&self, doc: &mut LiveDoc, text: &str, read: bool) -> String {
        let sha = sha256(text);
        let old_read = doc
            .bases
            .iter()
            .find(|b| b.sha == sha)
            .is_some_and(|b| b.read);
        doc.bases.retain(|b| b.sha != sha);
        doc.bases.push_back(Base {
            text: text.into(),
            sha: sha.clone(),
            at: self.host.now(),
            read: read || old_read,
        });
        self.evict(doc);
        sha
    }
    fn evict(&self, doc: &mut LiveDoc) {
        let oldest = self.host.now().saturating_sub(self.limits.base_ttl_ms);
        doc.bases.retain(|b| b.at >= oldest);
        let mut bytes: usize = doc.bases.iter().map(|b| b.text.len()).sum();
        while doc.bases.len() > 32
            || (bytes > self.limits.note_max_bytes.saturating_mul(4) && doc.bases.len() > 1)
        {
            let at = doc
                .bases
                .iter()
                .take(doc.bases.len() - 1)
                .position(|b| !b.read)
                .unwrap_or(0);
            if let Some(base) = doc.bases.remove(at) {
                bytes -= base.text.len();
            }
        }
    }
    fn error(&self, conn: &str, note: &str, code: &str, message: &str) {
        self.host.send(
            conn,
            json!({"type":"doc.error","noteId":note,"code":code,"message":message}),
        );
    }
    fn read_only(doc: &LiveDoc, peer: &Peer) -> bool {
        doc.note.space_archived || doc.note.note_archived || !peer.member.role.writes()
    }
    fn sync(&self, doc: &LiveDoc, conn: &str, state: Vec<u8>) {
        self.host.send(conn,json!({"type":"doc.sync","noteId":doc.note.id,"epoch":doc.epoch,
            "state":STANDARD.encode(state),"stateVector":STANDARD.encode(doc.document.state_vector()),
            "readOnly":doc.peers.get(conn).is_none_or(|p|Self::read_only(doc,p)),
            "sha256":sha256(&doc.document.body()),"maxBytes":self.limits.note_max_bytes}));
    }
    fn broadcast_update(&self, doc: &LiveDoc, source: Option<&str>, update: &[u8]) {
        if !not_empty_update(update) {
            return;
        }
        let message = json!({"type":"doc.update","noteId":doc.note.id,"epoch":doc.epoch,"update":STANDARD.encode(update)});
        for conn in doc.peers.keys() {
            if Some(conn.as_str()) != source {
                self.host.send(conn, message.clone());
            }
        }
    }
    fn mark_changed(&self, doc: &mut LiveDoc, user: &str, live: bool) {
        doc.dirty = true;
        doc.last_editor = Some(user.into());
        if live {
            if !doc.authors.iter().any(|a| a == user) {
                doc.authors.push(user.into());
            }
            doc.persist_at = Some(
                self.host
                    .now()
                    .saturating_add(self.limits.persist_debounce_ms),
            );
        }
    }

    /// Join, or reconnect using a vector from the same epoch.
    ///
    /// # Errors
    /// Returns storage/membership failures; authorization refusals are doc.error.
    pub async fn join(
        &self,
        conn: &str,
        user: &str,
        note: &str,
        epoch: Option<&str>,
        vector: Option<&[u8]>,
    ) -> Result<(), Error> {
        let slot = self.slot(note).await;
        let mut guard = slot.lock().await;
        let row = if let Some(doc) = guard.as_ref() {
            Some(doc.note.clone())
        } else {
            self.host.load(note).await.map_err(Error::Host)?
        };
        let Some(row) = row else {
            self.error(conn, note, "NOT_FOUND", "Note not found");
            drop(guard);
            self.prune(note, &slot).await;
            return Ok(());
        };
        let version = self.host.membership_version(&row.workspace_id, user);
        let member = self
            .host
            .membership(user, &row.workspace_id, note)
            .await
            .map_err(Error::Host)?;
        let Some(member) = member else {
            self.error(conn, note, "NOT_FOUND", "Note not found");
            if guard.is_none() {
                drop(guard);
                self.prune(note, &slot).await;
            }
            return Ok(());
        };
        if guard.is_none() {
            *guard = Some(self.build(row));
            self.persist(&mut guard, None).await?;
        }
        let Some(doc) = guard.as_mut() else {
            self.error(conn, note, "NOT_FOUND", "Note not found");
            return Ok(());
        };
        let clients = doc
            .peers
            .get(conn)
            .map_or_else(VecDeque::new, |p| p.clients.clone());
        doc.peers.insert(
            conn.into(),
            Peer {
                user_id: user.into(),
                member,
                version,
                clients,
                joined_at: self.host.now(),
            },
        );
        doc.expire_at = None;
        self.host.resource(conn, note, true);
        let state = if let Some(vector) = vector.filter(|_| epoch == Some(doc.epoch.as_str())) {
            match doc.document.update_since(vector) {
                Ok(state) => state,
                Err(error) => {
                    tracing::warn!(%error, note_id = note, "doc.join carried an unreadable state vector; sending the whole document");
                    doc.document.state()
                }
            }
        } else {
            doc.document.state()
        };
        self.sync(doc, conn, state);
        let cursors: Vec<_> = doc
            .cursors
            .values()
            .filter(|c| c.entry.state.is_some())
            .map(|c| c.entry.clone())
            .collect();
        self.send_cursors(doc, Some(conn), None, &cursors)?;
        self.host.peers_changed(&doc.note.workspace_id);
        Ok(())
    }

    async fn allow(&self, conn: &str, kind: usize, limit: usize) -> bool {
        let now = self.host.now();
        let mut rates = self.rates.lock().await;
        let queue = &mut rates.entry(conn.into()).or_default()[kind];
        queue.retain(|at| now.saturating_sub(*at) < 1000);
        if queue.len() >= limit {
            return false;
        }
        queue.push_back(now);
        true
    }
    async fn refresh(
        &self,
        slot: &mut Option<LiveDoc>,
        conn: &str,
        user: &str,
        note: &str,
    ) -> Result<bool, Error> {
        let Some(doc) = slot.as_mut() else {
            self.error(conn, note, "NOT_JOINED", "Join the note first");
            return Ok(false);
        };
        let Some(peer) = doc.peers.get(conn).filter(|p| p.user_id == user) else {
            self.error(conn, note, "NOT_JOINED", "Join the note first");
            return Ok(false);
        };
        let version = self.host.membership_version(&doc.note.workspace_id, user);
        if version == peer.version {
            return Ok(true);
        }
        let member = self
            .host
            .membership(user, &doc.note.workspace_id, note)
            .await
            .map_err(Error::Host)?;
        let Some(member) = member else {
            self.remove_peer(doc, conn)?;
            self.host.send(
                conn,
                json!({"type":"doc.closed","noteId":note,"reason":"access"}),
            );
            self.host.peers_changed(&doc.note.workspace_id);
            self.last_leave(slot).await?;
            return Ok(false);
        };
        if let Some(peer) = doc.peers.get_mut(conn) {
            let name = peer.member.name.clone();
            peer.member = member;
            peer.member.name = name;
            peer.version = version;
        }
        Ok(true)
    }

    /// Admit a peer update only after identity, membership, epoch and limits.
    ///
    /// # Errors
    /// Returns storage failures. Protocol refusals are emitted as doc.error.
    pub async fn update(
        &self,
        conn: &str,
        user: &str,
        note: &str,
        epoch: &str,
        bytes: &[u8],
    ) -> Result<(), Error> {
        if !self.allow(conn, 0, self.limits.updates_per_second).await {
            self.error(
                conn,
                note,
                "RATE_LIMITED",
                &format!(
                    "At most {} document updates per second",
                    self.limits.updates_per_second
                ),
            );
            return Ok(());
        }
        let Some(slot) = self.existing(note).await else {
            self.error(conn, note, "NOT_JOINED", "Join the note first");
            return Ok(());
        };
        let mut guard = slot.lock().await;
        if !self.refresh(&mut guard, conn, user, note).await? {
            return Ok(());
        }
        let Some(doc) = guard.as_mut() else {
            return Ok(());
        };
        if doc.epoch != epoch {
            self.error(
                conn,
                note,
                "STALE_EPOCH",
                "The note was reloaded; your editor resyncs",
            );
            self.sync(doc, conn, doc.document.state());
            return Ok(());
        }
        if doc.note.space_archived {
            self.error(conn, note, "ARCHIVED", "This space is archived");
            return Ok(());
        }
        if doc.note.note_archived {
            self.error(conn, note, "ARCHIVED", "This note is archived");
            return Ok(());
        }
        if !doc.peers[conn].member.role.writes() {
            self.error(
                conn,
                note,
                "FORBIDDEN",
                &format!(
                    "Your role ({}) cannot edit notes in this space",
                    doc.peers[conn].member.role.name()
                ),
            );
            return Ok(());
        }
        let before = doc.document.body();
        match doc
            .document
            .checked_update(bytes, self.limits.note_max_bytes)
        {
            Ok(update) => {
                if not_empty_update(&update) {
                    self.mark_changed(doc, user, true);
                    self.broadcast_update(doc, Some(conn), &update);
                    let after = doc.document.body();
                    if before.contains("^todo-") && after != before {
                        self.host
                            .ticks(note, &doc.note.workspace_id, user, &before, &after);
                    }
                }
            }
            Err(crate::Error::TooLarge(message)) => self.error(conn, note, "TOO_LARGE", &message),
            Err(crate::Error::Invalid(message)) => {
                self.error(conn, note, "INVALID_UPDATE", &message);
            }
            Err(_) => self.error(conn, note, "INVALID_UPDATE", "The update could not be read"),
        }
        Ok(())
    }

    fn send_cursors(
        &self,
        doc: &LiveDoc,
        only: Option<&str>,
        exclude: Option<&str>,
        entries: &[awareness::Entry],
    ) -> Result<(), Error> {
        for (conn, peer) in &doc.peers {
            if only.is_some_and(|v| v != conn) || exclude == Some(conn.as_str()) {
                continue;
            }
            let visible: Vec<_> = entries
                .iter()
                .filter(|e| {
                    e.state.is_none()
                        || peer.member.audience.as_ref().is_none_or(|audience| {
                            doc.peers.values().any(|owner| {
                                owner.clients.contains(&e.client_id)
                                    && audience.contains(&owner.user_id)
                            })
                        })
                })
                .cloned()
                .collect();
            if !visible.is_empty() {
                let update = awareness::encode(&visible).map_err(Error::Host)?;
                self.host.send(conn,json!({"type":"doc.awareness","noteId":doc.note.id,"update":STANDARD.encode(update)}));
            }
        }
        Ok(())
    }
    fn remove_peer(&self, doc: &mut LiveDoc, conn: &str) -> Result<(), Error> {
        if let Some(peer) = doc.peers.shift_remove(conn) {
            self.host.resource(conn, &doc.note.id, false);
            let mut removed = Vec::new();
            for id in peer.clients {
                if let Some(cursor) = doc.cursors.get_mut(&id).filter(|c| c.entry.state.is_some()) {
                    cursor.entry.state = None;
                    removed.push(cursor.entry.clone());
                }
            }
            self.send_cursors(doc, None, None, &removed)?;
        }
        Ok(())
    }

    /// Apply a cursor frame, overriding identity and protecting other tabs' ids.
    ///
    /// # Errors
    /// Returns membership or delivery-codec errors. Invalid input is doc.error.
    pub async fn awareness(
        &self,
        conn: &str,
        user: &str,
        note: &str,
        bytes: &[u8],
    ) -> Result<(), Error> {
        if !self.allow(conn, 1, 10).await {
            self.error(
                conn,
                note,
                "RATE_LIMITED",
                "At most 10 cursor updates per second",
            );
            return Ok(());
        }
        let Some(slot) = self.existing(note).await else {
            self.error(conn, note, "NOT_JOINED", "Join the note first");
            return Ok(());
        };
        let mut guard = slot.lock().await;
        if !self.refresh(&mut guard, conn, user, note).await? {
            return Ok(());
        }
        let Ok(entries) = awareness::decode(bytes) else {
            self.error(
                conn,
                note,
                "INVALID_UPDATE",
                "The awareness update could not be read",
            );
            return Ok(());
        };
        let Some(doc) = guard.as_mut() else {
            return Ok(());
        };
        let accepted = self.admit_cursors(doc, conn, user, entries)?;
        let changed = self.apply_cursors(doc, &accepted);
        self.send_cursors(doc, None, Some(conn), &changed)?;
        for entry in accepted {
            if entry.state.is_none() {
                doc.peers[conn].clients.retain(|id| *id != entry.client_id);
            }
        }
        Ok(())
    }

    fn admit_cursors(
        &self,
        doc: &mut LiveDoc,
        conn: &str,
        user: &str,
        entries: Vec<awareness::Entry>,
    ) -> Result<Vec<awareness::Entry>, Error> {
        let mut accepted = Vec::new();
        for mut entry in entries {
            if entry.client_id == doc.document.client_id()
                || doc
                    .peers
                    .iter()
                    .any(|(id, peer)| id != conn && peer.clients.contains(&entry.client_id))
            {
                continue;
            }
            let peer = &mut doc.peers[conn];
            let Some(state) = entry.state.as_mut() else {
                if peer.clients.contains(&entry.client_id) {
                    accepted.push(entry);
                }
                continue;
            };
            let color = state
                .get("user")
                .and_then(|u| u.get("color"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 64)
                .map(str::to_owned);
            let mut identity = json!({"id":user, "name":peer.member.name});
            if let Some(color) = color {
                identity["color"] = json!(color);
            }
            state.insert("user".into(), identity);
            if Value::Object(state.clone()).to_string().len() > 2048 {
                continue;
            }
            let mut retired = Vec::new();
            if !peer.clients.contains(&entry.client_id) {
                while peer.clients.len() >= 2 {
                    if let Some(old) = peer.clients.pop_front()
                        && let Some(cursor) = doc
                            .cursors
                            .get_mut(&old)
                            .filter(|c| c.entry.state.is_some())
                    {
                        cursor.entry.state = None;
                        retired.push(cursor.entry.clone());
                    }
                }
                peer.clients.push_back(entry.client_id);
            }
            accepted.push(entry);
            // Node emits retirement before applying the accepted batch, not as
            // part of that batch's update event.
            self.send_cursors(doc, None, Some(conn), &retired)?;
        }
        Ok(accepted)
    }

    fn apply_cursors(
        &self,
        doc: &mut LiveDoc,
        entries: &[awareness::Entry],
    ) -> Vec<awareness::Entry> {
        let mut added = Vec::new();
        let mut updated = Vec::new();
        let mut removed = Vec::new();
        for entry in entries {
            let previous = doc.cursors.get(&entry.client_id);
            let clock = previous.map_or(0, |c| c.entry.clock);
            let had_meta = previous.is_some();
            let had_state = previous.is_some_and(|c| c.entry.state.is_some());
            if clock < entry.clock || (clock == entry.clock && entry.state.is_none() && had_state) {
                doc.cursors.insert(
                    entry.client_id,
                    Cursor {
                        entry: entry.clone(),
                        at: self.host.now(),
                    },
                );
                if !had_meta && entry.state.is_some() {
                    added.push(entry.client_id);
                } else if had_meta && entry.state.is_none() {
                    removed.push(entry.client_id);
                } else if entry.state.is_some() {
                    updated.push(entry.client_id);
                }
            }
        }
        // y-protocols reports categories in this order; repeated ids encode the
        // final state, even when several clocks were supplied in one frame.
        added
            .into_iter()
            .chain(updated)
            .chain(removed)
            .filter_map(|id| doc.cursors.get(&id).map(|c| c.entry.clone()))
            .collect()
    }

    async fn reindex(&self, doc: &mut LiveDoc) -> Result<(), Error> {
        if doc.needs_reindex {
            if let Some(user) = doc.last_editor.as_deref()
                && let Some(body) = self
                    .host
                    .reindex(&doc.note.id, user, &doc.indexed_body)
                    .await
                    .map_err(Error::Host)?
            {
                doc.indexed_body = body;
            }
            doc.needs_reindex = false;
        }
        Ok(())
    }

    async fn persist(
        &self,
        slot: &mut Option<LiveDoc>,
        origin: Option<&Origin>,
    ) -> Result<Option<String>, Error> {
        let Some(doc) = slot.as_mut() else {
            return Ok(None);
        };
        if !doc.dirty {
            return Ok(None);
        }
        let body = doc.document.body();
        let sha = sha256(&body);
        if sha == doc.note.sha256 {
            doc.dirty = false;
            doc.authors.clear();
            doc.persist_at = None;
            return Ok(None);
        }
        let mut authors = doc.authors.clone();
        if let Some(origin) = origin {
            authors.insert(0, origin.user_id.clone());
        }
        let revision = Revision {
            note_id: doc.note.id.clone(),
            workspace_id: doc.note.workspace_id.clone(),
            body: body.clone(),
            sha256: sha.clone(),
            authors,
            origin: origin.map_or(RevisionKind::Live, |o| o.kind),
            on_behalf_of_user_id: origin.and_then(|o| o.on_behalf_of_user_id.clone()),
            restored_from: origin.and_then(|o| o.restored_from.clone()),
        };
        let result = self
            .host
            .persist(&doc.note.sha256, &revision)
            .await
            .map_err(Error::Host)?;
        let Some(id) = result else {
            tracing::error!(
                note_id = doc.note.id,
                expected_sha = doc.note.sha256,
                "Live note changed in the database behind the hub; reloading it"
            );
            let row = self.host.load(&doc.note.id).await.map_err(Error::Host)?;
            let peers = std::mem::take(&mut doc.peers);
            if let Some(row) = row {
                let mut fresh = self.build(row);
                for (conn, mut peer) in peers {
                    peer.clients.clear();
                    fresh.peers.insert(conn, peer);
                }
                for conn in fresh.peers.keys() {
                    self.sync(&fresh, conn, fresh.document.state());
                }
                if fresh.peers.is_empty() {
                    fresh.expire_at =
                        Some(self.host.now().saturating_add(self.limits.keep_warm_ms));
                }
                *slot = Some(fresh);
            } else {
                for conn in peers.keys() {
                    self.host.resource(conn, &doc.note.id, false);
                    self.host.send(
                        conn,
                        json!({"type":"doc.closed","noteId":doc.note.id,"reason":"deleted"}),
                    );
                }
                self.host.peers_changed(&doc.note.workspace_id);
                *slot = None;
            }
            return Ok(None);
        };
        doc.note.body.clone_from(&body);
        doc.note.sha256.clone_from(&sha);
        doc.dirty = false;
        doc.persist_at = None;
        doc.needs_reindex = true;
        doc.authors.clear();
        self.pin(doc, &body, false);
        let at = i64::try_from(self.host.now()).map_err(|e| Error::Config(e.to_string()))?;
        let saved = chrono::DateTime::from_timestamp_millis(at)
            .ok_or_else(|| Error::Config("Document save time is outside the date range".into()))?
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        for conn in doc.peers.keys() {
            self.host.send(conn,json!({"type":"doc.saved","noteId":doc.note.id,"sha256":sha,"revisionId":id,"savedAt":saved}));
        }
        Ok(Some(id))
    }
    async fn last_leave(&self, slot: &mut Option<LiveDoc>) -> Result<(), Error> {
        if slot.as_ref().is_none_or(|d| !d.peers.is_empty()) {
            return Ok(());
        }
        // Retain a cleanup deadline even if persistence fails. Maintenance
        // retries the dirty save before expiry, so unsaved text stays intact.
        if let Some(doc) = slot.as_mut() {
            doc.expire_at = Some(self.host.now().saturating_add(self.limits.keep_warm_ms));
        }
        self.persist(slot, None).await?;
        if let Some(doc) = slot.as_mut() {
            doc.expire_at = Some(self.host.now().saturating_add(self.limits.keep_warm_ms));
            self.reindex(doc).await?;
            if self.limits.keep_warm_ms == 0 {
                *slot = None;
            }
        }
        Ok(())
    }

    /// Flush on last leave; keep the history warm for reconnecting editors.
    ///
    /// # Errors
    /// Returns persistence/indexing errors, retaining dirty state for a retry.
    pub async fn leave(&self, conn: &str, note: &str) -> Result<(), Error> {
        if let Some(slot) = self.existing(note).await {
            let mut guard = slot.lock().await;
            if guard
                .as_ref()
                .is_none_or(|doc| !doc.peers.contains_key(conn))
            {
                return Ok(());
            }
            if let Some(doc) = guard.as_mut() {
                self.remove_peer(doc, conn)?;
                self.host.peers_changed(&doc.note.workspace_id);
            }
            self.last_leave(&mut guard).await?;
            let empty = guard.is_none();
            drop(guard);
            if empty {
                self.prune(note, &slot).await;
            }
        }
        Ok(())
    }
    /// Release every document and rate bucket for a disconnected connection.
    ///
    /// # Errors
    /// Attempts every leave and returns the first persistence/indexing error.
    pub async fn connection_closed(&self, conn: &str) -> Result<(), Error> {
        self.rates.lock().await.remove(conn);
        let mut error = None;
        for (note, _) in self.all().await {
            if let Err(e) = self.leave(conn, &note).await {
                error.get_or_insert(e);
            }
        }
        error.map_or(Ok(()), Err)
    }

    /// Serialize a closed-note writer with document initialization and saves.
    /// Returns None when the note is open; retry through `apply_external`/`append`.
    /// The callback must re-read its database row inside this lock and must not
    /// re-enter this hub for the same note.
    ///
    /// # Errors
    /// Returns the callback's failure without leaving an unused note slot.
    pub async fn write_closed<F, Fut, T>(&self, note: &str, write: F) -> Result<Option<T>, Error>
    where
        F: FnOnce() -> Fut + Send,
        Fut: std::future::Future<Output = Result<T, Error>> + Send,
        T: Send,
    {
        let slot = self.slot(note).await;
        let guard = slot.lock().await;
        if guard.is_some() {
            return Ok(None);
        }
        let result = write().await;
        drop(guard);
        self.prune(note, &slot).await;
        result.map(Some)
    }

    /// Run `write` under the note's lock after saving its pending edits
    /// (Node's `exclusive` + `flushLocked`): an archive never drops what was
    /// typed. The callback must not re-enter this hub for the same note.
    ///
    /// # Errors
    /// Returns the flush failure (nothing runs) or the callback's failure.
    pub async fn flushed<F, Fut, T>(&self, note: &str, write: F) -> Result<T, Error>
    where
        F: FnOnce() -> Fut + Send,
        Fut: std::future::Future<Output = Result<T, Error>> + Send,
        T: Send,
    {
        let slot = self.slot(note).await;
        let mut guard = slot.lock().await;
        let result = match self.persist(&mut guard, None).await {
            Ok(_) => write().await,
            Err(e) => Err(e),
        };
        let empty = guard.is_none();
        drop(guard);
        if empty {
            self.prune(note, &slot).await;
        }
        result
    }

    /// Whether the note is open in an editor (`isOpen`).
    pub async fn is_open(&self, note: &str) -> bool {
        match self.existing(note).await {
            Some(slot) => slot.lock().await.is_some(),
            None => false,
        }
    }

    /// Read live text and pin the digest a later writer must name.
    pub async fn read_live(&self, note: &str) -> Option<LiveText> {
        let slot = self.existing(note).await?;
        let mut guard = slot.lock().await;
        let doc = guard.as_mut()?;
        let text = doc.document.body();
        let sha256 = self.pin(doc, &text, true);
        Some(LiveText { text, sha256 })
    }
    /// Look up a retained base; evict expired/over-budget bases first.
    pub async fn base_text(&self, note: &str, sha: &str) -> Option<String> {
        let slot = self.existing(note).await?;
        let mut guard = slot.lock().await;
        let doc = guard.as_mut()?;
        self.evict(doc);
        doc.bases
            .iter()
            .find(|b| b.sha == sha)
            .map(|b| b.text.clone())
    }

    /// Merge a scoped external writer's change into an open document.
    ///
    /// # Errors
    /// Refuses unknown/conflicting bases, size violations and storage failures.
    /// The caller must enforce writer authorization before invoking this method.
    pub async fn apply_external(
        &self,
        note: &str,
        base_sha: &str,
        base_text: Option<&str>,
        next: &str,
        origin: &Origin,
    ) -> Result<Option<WriteResult>, Error> {
        let next = normalize(next);
        self.check_size(&next)?;
        let Some(slot) = self.existing(note).await else {
            return Ok(None);
        };
        let mut guard = slot.lock().await;
        let Some(old) = guard.as_ref() else {
            return Ok(None);
        };
        let epoch = old.epoch.clone();
        self.persist(&mut guard, None).await?;
        let Some(doc) = guard.as_mut().filter(|d| d.epoch == epoch) else {
            return Err(Error::Stale {
                reason: "unknown_base",
                sha256: guard
                    .as_ref()
                    .map_or_else(String::new, |d| sha256(&d.document.body())),
            });
        };
        let current = doc.document.body();
        let current_sha = sha256(&current);
        self.evict(doc);
        let base = base_text
            .filter(|t| sha256(t) == base_sha)
            .map(str::to_owned)
            .or_else(|| {
                if base_sha == current_sha {
                    Some(current.clone())
                } else {
                    doc.bases
                        .iter()
                        .find(|b| b.sha == base_sha)
                        .map(|b| b.text.clone())
                }
            })
            .ok_or_else(|| Error::Stale {
                reason: "unknown_base",
                sha256: current_sha.clone(),
            })?;
        let merged =
            text_merge::merge3(&normalize(&base), &current, &next).ok_or_else(|| Error::Stale {
                reason: "conflict",
                sha256: current_sha.clone(),
            })?;
        self.check_size(&merged)?;
        if merged == current {
            return Ok(Some(WriteResult {
                text: current,
                sha256: current_sha,
                changed: false,
                merged: merged != next,
                revision_id: None,
            }));
        }
        let update = doc.document.replace_text(&merged)?;
        self.mark_changed(
            doc,
            origin
                .on_behalf_of_user_id
                .as_deref()
                .unwrap_or(&origin.user_id),
            false,
        );
        self.broadcast_update(doc, None, &update);
        let revision_id = self.persist(&mut guard, Some(origin)).await?;
        let sha256 = sha256(&merged);
        if let Some(doc) = guard.as_mut() {
            self.pin(doc, &merged, true);
        }
        Ok(Some(WriteResult {
            text: merged.clone(),
            sha256,
            changed: true,
            merged: merged != next,
            revision_id,
        }))
    }
    fn check_size(&self, text: &str) -> Result<(), Error> {
        if text.len() > self.limits.note_max_bytes {
            Err(Error::TooLarge {
                bytes: text.len(),
                max_bytes: self.limits.note_max_bytes,
            })
        } else {
            Ok(())
        }
    }

    /// Append without replacing edits anywhere in the current live text.
    ///
    /// # Errors
    /// Returns size, document-codec or persistence failures.
    pub async fn append(
        &self,
        note: &str,
        suffix: &str,
        origin: &Origin,
    ) -> Result<Option<WriteResult>, Error> {
        self.append_with(note, |_| suffix.to_owned(), origin).await
    }

    /// Compute capture formatting from the latest text while holding its lock.
    ///
    /// # Errors
    /// Returns size, document-codec or persistence failures.
    pub async fn append_with<F>(
        &self,
        note: &str,
        suffix: F,
        origin: &Origin,
    ) -> Result<Option<WriteResult>, Error>
    where
        F: FnOnce(&str) -> String + Send,
    {
        let Some(slot) = self.existing(note).await else {
            return Ok(None);
        };
        let mut guard = slot.lock().await;
        self.persist(&mut guard, None).await?;
        let Some(doc) = guard.as_mut() else {
            return Ok(None);
        };
        let current = doc.document.body();
        let text = current.clone() + &normalize(&suffix(&current));
        self.check_size(&text)?;
        let update = doc.document.replace_text(&text)?;
        if not_empty_update(&update) {
            self.mark_changed(
                doc,
                origin
                    .on_behalf_of_user_id
                    .as_deref()
                    .unwrap_or(&origin.user_id),
                false,
            );
            self.broadcast_update(doc, None, &update);
        }
        let revision_id = self.persist(&mut guard, Some(origin)).await?;
        if let Some(doc) = guard.as_mut() {
            self.pin(doc, &text, true);
        }
        Ok(Some(WriteResult {
            sha256: sha256(&text),
            text,
            changed: true,
            merged: false,
            revision_id,
        }))
    }

    /// Archive/delete closes a document; archive first flushes pending edits.
    ///
    /// # Errors
    /// Returns flush failures, leaving the document open for retry.
    pub async fn close_note(&self, note: &str, deleted: bool) -> Result<(), Error> {
        if let Some(slot) = self.existing(note).await {
            let mut guard = slot.lock().await;
            if !deleted {
                self.persist(&mut guard, None).await?;
            }
            if let Some(doc) = guard.as_mut() {
                let connections: Vec<_> = doc.peers.keys().cloned().collect();
                for conn in connections {
                    self.remove_peer(doc, &conn)?;
                    self.host.send(&conn,json!({"type":"doc.closed","noteId":note,"reason":if deleted{"deleted"}else{"archived"}}));
                }
                self.host.peers_changed(&doc.note.workspace_id);
            }
            *guard = None;
            drop(guard);
            self.prune(note, &slot).await;
        }
        Ok(())
    }

    /// Force a membership re-read (including guest scope/audience changes).
    ///
    /// # Errors
    /// Returns membership, persistence or indexing failures.
    pub async fn membership_changed(&self, workspace: &str, user: &str) -> Result<(), Error> {
        let version = self.host.membership_version(workspace, user);
        let mut changed = false;
        for (note, slot) in self.all().await {
            let mut guard = slot.lock().await;
            let peers = guard
                .as_ref()
                .filter(|d| d.note.workspace_id == workspace)
                .map(|d| {
                    d.peers
                        .iter()
                        .filter(|(_, p)| p.user_id == user)
                        .map(|(conn, _)| conn.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if peers.is_empty() {
                continue;
            }
            changed = true;
            let member = self
                .host
                .membership(user, workspace, &note)
                .await
                .map_err(Error::Host)?;
            if let Some(doc) = guard.as_mut() {
                let archived = doc.note.space_archived || doc.note.note_archived;
                for conn in peers {
                    if let Some(member) = member.as_ref() {
                        if let Some(peer) = doc.peers.get_mut(&conn) {
                            let was_writer = peer.member.role.writes();
                            peer.member.role = member.role;
                            peer.member.audience.clone_from(&member.audience);
                            peer.version = version;
                            if was_writer != member.role.writes() {
                                self.host.send(
                                    &conn,
                                    json!({"type":"doc.status","noteId":note,
                                    "readOnly":archived || !member.role.writes()}),
                                );
                            }
                        }
                    } else {
                        self.remove_peer(doc, &conn)?;
                        self.host.send(
                            &conn,
                            json!({"type":"doc.closed","noteId":note,"reason":"access"}),
                        );
                    }
                }
            }
            self.last_leave(&mut guard).await?;
        }
        if changed {
            self.host.peers_changed(workspace);
        }
        Ok(())
    }

    /// Persist before making a space read-only; announce every status change.
    ///
    /// # Errors
    /// Returns persistence failures before announcing archive status.
    pub async fn set_space_archived(&self, workspace: &str, archived: bool) -> Result<(), Error> {
        for (_, slot) in self.all().await {
            let mut guard = slot.lock().await;
            if guard
                .as_ref()
                .is_none_or(|d| d.note.workspace_id != workspace)
            {
                continue;
            }
            if archived {
                self.persist(&mut guard, None).await?;
            }
            if let Some(doc) = guard.as_mut() {
                doc.note.space_archived = archived;
                for (conn, peer) in &doc.peers {
                    self.host.send(conn,json!({"type":"doc.status","noteId":doc.note.id,"readOnly":Self::read_only(doc,peer)}));
                }
            }
        }
        Ok(())
    }

    /// Run persistence, indexing, cursor-expiry and warm-document deadlines.
    ///
    /// # Errors
    /// Attempts every document and reports the first host failure for logging.
    pub async fn maintain(&self) -> Result<(), Error> {
        let mut failure = None;
        for (note, slot) in self.all().await {
            let result = self.maintain_one(&slot).await;
            if let Err(e) = result {
                failure.get_or_insert(e);
            }
            let empty = slot.lock().await.is_none();
            if empty {
                self.prune(&note, &slot).await;
            }
        }
        failure.map_or(Ok(()), Err)
    }
    async fn maintain_one(&self, slot: &Slot) -> Result<(), Error> {
        let now = self.host.now();
        let mut guard = slot.lock().await;
        let persist = guard.as_ref().is_some_and(|d| {
            d.persist_at.is_some_and(|at| at <= now) || d.expire_at.is_some_and(|at| at <= now)
        });
        if persist {
            self.persist(&mut guard, None).await?;
        }
        if let Some(doc) = guard.as_mut() {
            let mut removed = Vec::new();
            for cursor in doc.cursors.values_mut() {
                if cursor.entry.state.is_some() && now.saturating_sub(cursor.at) >= 30_000 {
                    cursor.entry.state = None;
                    removed.push(cursor.entry.clone());
                }
            }
            self.send_cursors(doc, None, None, &removed)?;
            if doc.reindex_at <= now || doc.expire_at.is_some_and(|at| at <= now) {
                self.reindex(doc).await?;
                doc.reindex_at = now.saturating_add(self.limits.reindex_ms);
            }
            if doc.peers.is_empty() && doc.expire_at.is_some_and(|at| at <= now) {
                *guard = None;
            }
        }
        Ok(())
    }

    /// Flush every document at shutdown. The caller must handle returned errors.
    ///
    /// # Errors
    /// Attempts every document and returns the first failed save.
    pub async fn flush_all(&self) -> Result<(), Error> {
        let mut failure = None;
        for (_, slot) in self.all().await {
            if let Err(e) = self.persist(&mut *slot.lock().await, None).await {
                failure.get_or_insert(e);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Presence hints sorted by newest join first.
    pub async fn open_docs_for(&self, user: &str, workspace: Option<&str>) -> Vec<Value> {
        let mut peers = Vec::new();
        for (_, slot) in self.all().await {
            if let Some(doc) = slot.lock().await.as_ref() {
                if workspace.is_some_and(|w| w != doc.note.workspace_id) {
                    continue;
                }
                for (conn, peer) in &doc.peers {
                    if peer.user_id == user {
                        peers.push((peer.joined_at,json!({"noteId":doc.note.id,"workspaceId":doc.note.workspace_id,"connectionId":conn,"joinedAt":peer.joined_at})));
                    }
                }
            }
        }
        peers.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        peers.into_iter().map(|(_, v)| v).collect()
    }
}
