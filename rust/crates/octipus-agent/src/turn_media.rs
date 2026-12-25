//! Media a turn produced for the person (src/core/media/turn-media.ts): an
//! image `generate_image` drew. Tools add it while the turn runs; the turn
//! takes it once at the end and stores it on the answer.

use std::sync::Mutex;

use serde_json::{Value, json};

/// `TurnMediaItem`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnMediaItem {
    /// `image` | `audio`.
    pub kind: &'static str,
    /// Absolute path in the agent's workspace.
    pub path: String,
    pub mime_type: String,
    /// `attach` | `voice`.
    pub deliver: &'static str,
    pub filename: Option<String>,
}

impl TurnMediaItem {
    /// As the reply carries it (`TurnResult.media`).
    #[must_use]
    pub fn live_json(&self) -> Value {
        self.json("kind")
    }

    /// As the answer row keeps it (`metadata.attachments`).
    #[must_use]
    pub fn stored_json(&self) -> Value {
        let mut v = self.json("type");
        // `assistant` entries are shown to the person, never sent to a model.
        v["source"] = json!("assistant");
        v
    }

    fn json(&self, kind_key: &str) -> Value {
        let mut v = json!({
            kind_key: self.kind,
            "path": self.path,
            "mimeType": self.mime_type,
            "deliver": self.deliver,
        });
        if let Some(name) = &self.filename {
            v["filename"] = json!(name);
        }
        v
    }
}

const MAX_PER_TURN: usize = 12;
const MAX_RUNS: usize = 500;

/// Runs in insertion (least recently added) order.
// ponytail: linear scan over at most 500 runs; a map + order index if that ever shows up.
static BY_RUN: Mutex<Vec<(String, Vec<TurnMediaItem>)>> = Mutex::new(Vec::new());

/// `addTurnMedia`: add media for the person to the running turn; outside a
/// turn (`run_id` `None`) a no-op.
pub fn add_turn_media(run_id: Option<&str>, item: TurnMediaItem) {
    let Some(run_id) = run_id.filter(|r| !r.is_empty()) else {
        return;
    };
    let mut runs = BY_RUN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut list = runs
        .iter()
        .position(|(r, _)| r == run_id)
        .map_or_else(Vec::new, |i| runs.remove(i).1);
    if list.len() < MAX_PER_TURN && !list.iter().any(|m| m.path == item.path) {
        list.push(item);
    }
    runs.push((run_id.to_owned(), list));
    if runs.len() > MAX_RUNS {
        runs.remove(0);
    }
}

/// `takeTurnMedia`: the turn's media, once (the list is cleared).
pub fn take_turn_media(run_id: Option<&str>) -> Vec<TurnMediaItem> {
    let Some(run_id) = run_id else {
        return Vec::new();
    };
    let mut runs = BY_RUN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    runs.iter()
        .position(|(r, _)| r == run_id)
        .map_or_else(Vec::new, |i| runs.remove(i).1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str) -> TurnMediaItem {
        TurnMediaItem {
            kind: "image",
            path: path.into(),
            mime_type: "image/png".into(),
            deliver: "attach",
            filename: None,
        }
    }

    #[test]
    fn caps_dedupes_and_takes_once() {
        add_turn_media(None, item("/x"));
        for i in 0..20 {
            add_turn_media(Some("run-tm"), item(&format!("/w/{}", i % 15)));
        }
        add_turn_media(Some("run-tm"), item("/w/0"));
        let taken = take_turn_media(Some("run-tm"));
        assert_eq!(taken.len(), MAX_PER_TURN);
        assert!(take_turn_media(Some("run-tm")).is_empty());
    }
}
