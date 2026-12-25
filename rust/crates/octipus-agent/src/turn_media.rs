//! What a turn produced for the person: media (src/core/media/turn-media.ts,
//! an image `generate_image` drew) and MCP Apps. Tools add them while the
//! turn runs; the turn takes them once at the end and stores them on the
//! answer.

use std::sync::{Mutex, PoisonError};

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
const MAX_APPS_PER_TURN: usize = 8;
const MAX_RUNS: usize = 500;

/// What running turns have collected, in insertion (least recently added)
/// order.
// ponytail: linear scan over at most 500 runs; a map + order index if that ever shows up.
struct ByRun<T>(Mutex<Vec<(String, Vec<T>)>>);

impl<T> ByRun<T> {
    /// Add to the running turn's list unless `full` says it has no room;
    /// outside a turn (`run_id` `None`) a no-op.
    fn add(&self, run_id: Option<&str>, item: T, full: impl FnOnce(&[T], &T) -> bool) {
        let Some(run_id) = run_id.filter(|r| !r.is_empty()) else {
            return;
        };
        let mut runs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut list = runs
            .iter()
            .position(|(r, _)| r == run_id)
            .map_or_else(Vec::new, |i| runs.remove(i).1);
        if !full(&list, &item) {
            list.push(item);
        }
        runs.push((run_id.to_owned(), list));
        if runs.len() > MAX_RUNS {
            runs.remove(0);
        }
    }

    /// The turn's list, once (it is cleared).
    fn take(&self, run_id: Option<&str>) -> Vec<T> {
        let Some(run_id) = run_id else {
            return Vec::new();
        };
        let mut runs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        runs.iter()
            .position(|(r, _)| r == run_id)
            .map_or_else(Vec::new, |i| runs.remove(i).1)
    }
}

static MEDIA: ByRun<TurnMediaItem> = ByRun(Mutex::new(Vec::new()));
static APPS: ByRun<Value> = ByRun(Mutex::new(Vec::new()));

/// `addTurnMedia`: add media for the person to the running turn.
pub fn add_turn_media(run_id: Option<&str>, item: TurnMediaItem) {
    MEDIA.add(run_id, item, |list, item| {
        list.len() >= MAX_PER_TURN || list.iter().any(|m| m.path == item.path)
    });
}

/// `takeTurnMedia`: the turn's media, once.
pub fn take_turn_media(run_id: Option<&str>) -> Vec<TurnMediaItem> {
    MEDIA.take(run_id)
}

/// Add an MCP App a tool call of the running turn came with.
pub fn add_turn_app(run_id: Option<&str>, app: Value) {
    APPS.add(run_id, app, |list, _| list.len() >= MAX_APPS_PER_TURN);
}

/// The turn's MCP Apps, once.
pub fn take_turn_apps(run_id: Option<&str>) -> Vec<Value> {
    APPS.take(run_id)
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
