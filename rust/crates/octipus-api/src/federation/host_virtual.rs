//! Gateway sockets owned by one authenticated federation link.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::link::LinkError;
use crate::AppState;
use crate::gateway::{Gateway, Outbound};

const MAX_PER_MEMBER: usize = 5;
const MAX_PER_LINK: usize = 128;
const IDLE: Duration = Duration::from_mins(10);

fn allow_frame(kind: &str) -> bool {
    matches!(
        kind,
        "room.subscribe"
            | "room.unsubscribe"
            | "room.post"
            | "room.typing"
            | "room.read"
            | "space.subscribe"
            | "doc.join"
            | "doc.update"
            | "doc.awareness"
            | "doc.leave"
            | "ping"
    )
}

fn allow_message(message: &Value) -> bool {
    match message["type"].as_str() {
        Some("event") => matches!(
            message["event"]["type"].as_str(),
            Some(
                "room.message"
                    | "room.turn"
                    | "room.presence"
                    | "room.typing"
                    | "room.read"
                    | "room.removed"
                    | "space.presence"
                    | "task.changed"
                    | "room.mention"
                    | "chat.error"
            )
        ),
        Some(
            "error" | "pong" | "subscribed" | "room.catchup" | "room.posted" | "doc.sync"
            | "doc.update" | "doc.awareness" | "doc.saved" | "doc.status" | "doc.closed"
            | "doc.error" | "doc.proposals" | "file.leases",
        ) => true,
        _ => false,
    }
}

fn bad_request(msg: &str) -> LinkError {
    LinkError::new("bad_request", msg)
}

struct Entry {
    id: String,
    gateway: Arc<Gateway>,
    forward: JoinHandle<()>,
    active: Instant,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.gateway
            .handle_close(&self.id, Some(4000), Some("Federation connection closed"));
        self.forward.abort();
    }
}

pub(super) struct Virtuals {
    by_member: HashMap<(String, String), Entry>,
    link_id: String,
    sender: mpsc::Sender<Value>,
    rate_keys: HashSet<String>,
    gateway: Option<Arc<Gateway>>,
}

impl Virtuals {
    pub(super) fn new(state: &AppState, sender: mpsc::Sender<Value>) -> Self {
        Self {
            by_member: HashMap::new(),
            link_id: uuid::Uuid::new_v4().to_string(),
            sender,
            rate_keys: HashSet::new(),
            gateway: state.gateway().cloned(),
        }
    }

    pub(super) fn sweep(&mut self) {
        self.by_member
            .retain(|_, entry| entry.active.elapsed() < IDLE && !entry.forward.is_finished());
    }

    pub(super) fn disconnect(&mut self, user: &str) {
        self.by_member.retain(|(member, _), _| member != user);
    }

    pub(super) async fn dispatch(
        &mut self,
        state: &AppState,
        instance: &str,
        user: &str,
        handle: &str,
        request: &Value,
    ) -> Result<Value, LinkError> {
        let conn = request["conn"]
            .as_str()
            .filter(|s| (1..=64).contains(&s.encode_utf16().count()))
            .ok_or_else(|| bad_request("The request names its client connection (conn)"))?;
        let key = (user.to_owned(), conn.to_owned());
        let body = &request["body"];
        if request["type"] == "conn.close" {
            if !body.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err(bad_request("Invalid request body"));
            }
            return Ok(json!({"closed":self.by_member.remove(&key).is_some()}));
        }
        let frame = &body["frame"];
        let kind = frame["type"]
            .as_str()
            .filter(|kind| allow_frame(kind))
            .ok_or_else(|| bad_request("Invalid gateway frame"))?;
        if body.as_object().is_none_or(|obj| obj.len() != 1) {
            return Err(bad_request("Invalid request body"));
        }
        if kind == "room.post"
            && frame["content"]
                .as_str()
                .is_some_and(|s| crate::pipeline::js_trim(s).starts_with('/'))
        {
            return Err(LinkError::new(
                "forbidden",
                "Room commands are for members of this install",
            ));
        }
        let db = state
            .db()
            .map_err(|_| LinkError::new("internal", "Internal error"))?;
        let has_membership = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM workspace_members WHERE user_id = $1::uuid)",
        )
        .bind(user)
        .fetch_one(db)
        .await
        .map_err(|err| {
            tracing::warn!(%err, "Check virtual member workspace");
            LinkError::new("internal", "Internal error")
        })?;
        if !has_membership {
            self.disconnect(user);
            return Err(LinkError::new("not_found", "Not found"));
        }
        self.sweep();
        if !self.by_member.contains_key(&key) {
            self.open(&key, instance, handle)?;
        }
        let entry = self
            .by_member
            .get_mut(&key)
            .ok_or_else(|| LinkError::new("internal", "Virtual connection unavailable"))?;
        entry.active = Instant::now();
        entry
            .gateway
            .handle_message(&entry.id, &frame.to_string())
            .await;
        Ok(json!({}))
    }

    fn open(
        &mut self,
        key: &(String, String),
        instance: &str,
        handle: &str,
    ) -> Result<(), LinkError> {
        if self.by_member.keys().filter(|(u, _)| *u == key.0).count() >= MAX_PER_MEMBER {
            return Err(LinkError::new(
                "limit",
                format!("At most {MAX_PER_MEMBER} open connections per member"),
            ));
        }
        if self.by_member.len() >= MAX_PER_LINK
            || self.rate_keys.len() >= MAX_PER_LINK && !self.rate_keys.contains(&key.0)
        {
            return Err(LinkError::new(
                "limit",
                "Too many virtual connections on this link",
            ));
        }
        let gateway = self
            .gateway
            .clone()
            .ok_or_else(|| LinkError::new("internal", "Gateway unavailable"))?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rate = format!("peer:{}:{}", self.link_id, key.0);
        let id = gateway
            .open_federated(tx, &key.0, instance, &rate)
            .ok_or_else(|| LinkError::new("internal", "Cannot open virtual connection"))?;
        let sender = self.sender.clone();
        let member = handle.to_owned();
        let conn = key.1.clone();
        let forward = tokio::spawn(async move {
            while let Some(Outbound::Text(text)) = rx.recv().await {
                let Ok(body) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if allow_message(&body)
                    && sender
                        .try_send(json!({"type":"event","as":member,"conn":conn,"body":body}))
                        .is_err()
                {
                    break;
                }
            }
        });
        self.rate_keys.insert(key.0.clone());
        self.by_member.insert(
            key.clone(),
            Entry {
                id,
                gateway,
                forward,
                active: Instant::now(),
            },
        );
        Ok(())
    }
}

impl Drop for Virtuals {
    fn drop(&mut self) {
        self.by_member.clear();
        if let Some(gateway) = &self.gateway {
            for user in &self.rate_keys {
                gateway.clear_federated_rate_key(&format!("peer:{}:{user}", self.link_id));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricts_the_peer_to_collaboration_frames() {
        assert!(allow_frame("space.subscribe"));
        assert!(!allow_frame("chat.send"));
        assert!(!allow_frame("auth"));
        assert!(allow_message(
            &json!({"type":"event","event":{"type":"room.message"}})
        ));
        assert!(!allow_message(
            &json!({"type":"event","event":{"type":"agent.progress"}})
        ));
        assert!(!allow_message(&json!({"type":"permission.pending"})));
    }
}
