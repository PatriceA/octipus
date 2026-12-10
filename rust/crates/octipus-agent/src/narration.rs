//! The persona narration bridge (`src/core/personas/narration-bridge.ts`):
//! `swarm.node_spawned`, `swarm.node_completed` and `swarm.budget_warning`
//! on the hub become `swarm.narration` one-liners in the session owner's
//! persona ("Octipus dispatches a research arm. to look into this."), to the
//! owner only. A persona with `narration: off` says nothing.
//!
//! The persona comes through [`NarrationSource`]; [`PgNarrationSource`]
//! reads the session owner and their assistant profile (`preset_id`,
//! `narration`) and takes the preset templates it is given (the persona
//! registry loads them from `personas/*.yaml`).

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::hub::{GatewayEvent, Handler, Hub, NewEvent};

/// The narration side of a `ResolvedPersona`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrationPersona {
    pub name: String,
    /// `off`, `minimal`, …
    pub narration: String,
    /// `narration_templates` of the preset.
    pub templates: HashMap<String, String>,
}

/// The session owner and their persona, or `None` (no session, no owner).
pub trait NarrationSource: Send + Sync {
    fn persona_for_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Option<(String, NarrationPersona)>>;
}

/// `renderNarration`: `{{key}}` from `vars` (`{{name}}` is the persona's),
/// unknown keys empty, trimmed. `None` when narration is off or the
/// template is missing or empty.
#[must_use]
pub fn render_narration(
    persona: &NarrationPersona,
    template: &str,
    vars: &[(&str, String)],
) -> Option<String> {
    if persona.narration == "off" {
        return None;
    }
    let raw = persona.templates.get(template).filter(|t| !t.is_empty())?;
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw.as_str();
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end)
                if !after[..end].is_empty()
                    && after[..end]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_') =>
            {
                let key = &after[..end];
                if key == "name" {
                    out.push_str(&persona.name);
                } else if let Some((_, v)) = vars.iter().find(|(k, _)| *k == key) {
                    out.push_str(v);
                }
                rest = &after[end + 2..];
            }
            _ => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Some(out.trim().to_owned())
}

/// `inferVerb`.
#[must_use]
pub fn infer_verb(role: &str) -> &'static str {
    match role {
        "research" => "to look into this",
        "coding" => "to write the change",
        "review" => "to review",
        "qa" => "to run the tests",
        "security" => "to check for issues",
        "devops" => "to handle the infra",
        "design" => "to design this",
        "architecture" => "to plan the architecture",
        "writing" => "to write the docs",
        "communication" => "to send the message",
        "data" => "to crunch the data",
        "pm" => "to map this out",
        "finance" => "to do the math",
        "automation" => "to schedule this",
        _ => "to handle this",
    }
}

/// `oneLineSummary`: the first line, at most 120 UTF-16 units (117 + `...`).
#[must_use]
pub fn one_line_summary(text: Option<&str>) -> String {
    let Some(text) = text else {
        return String::new();
    };
    let line = text.trim().lines().next().unwrap_or("").trim();
    if line.encode_utf16().count() <= 120 {
        return line.to_owned();
    }
    let units: Vec<u16> = line.encode_utf16().take(117).collect();
    format!("{}...", String::from_utf16_lossy(&units))
}

fn str_of<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// The line for one swarm event, or `None`.
#[must_use]
pub fn narrate(event: &GatewayEvent, persona: &NarrationPersona) -> Option<String> {
    let p = &event.event.payload;
    let role = str_of(p, "role");
    match event.kind() {
        "swarm.node_spawned" => render_narration(
            persona,
            "spawn_single",
            &[
                ("role", role.unwrap_or("specialist").to_owned()),
                ("verb", infer_verb(role.unwrap_or("general")).to_owned()),
                ("count", "1".to_owned()),
            ],
        ),
        "swarm.node_completed" => {
            let status = p.get("status").and_then(Value::as_str);
            let ok = status
                .is_none_or(|s| s.is_empty() || matches!(s, "ok" | "completed" | "cache_hit"));
            let error_line = Some(one_line_summary(p.get("error").and_then(Value::as_str)))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| status.unwrap_or("failed").to_owned());
            render_narration(
                persona,
                if ok {
                    "completion_ok"
                } else {
                    "completion_error"
                },
                &[
                    ("role", role.unwrap_or("specialist").to_owned()),
                    (
                        "summary_one_liner",
                        one_line_summary(p.get("output").and_then(Value::as_str)),
                    ),
                    ("error_line", error_line),
                ],
            )
        }
        "swarm.budget_warning" => render_narration(persona, "budget_warning", &[]),
        _ => None,
    }
}

/// `installNarrationBridge`: subscribe to the three swarm events on `hub`.
/// Events are narrated one after another, in bus order, by one worker task
/// started on the first event's runtime: per-event tasks raced on the async
/// persona lookup and could publish "arm returned" before "dispatches an
/// arm". A failed lookup drops the line. Returns the subscription tokens.
// ponytail: one queue per bridge, so a slow lookup delays every session;
// per-session queues if that ever matters.
pub fn install_narration_bridge(hub: &Arc<Hub>, source: &Arc<dyn NarrationSource>) -> Vec<u64> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
    let pending = std::sync::Mutex::new(Some((rx, Arc::downgrade(hub), Arc::clone(source))));
    let handler: Handler = Arc::new(move |event: &GatewayEvent| {
        if event.event.session_id.is_none() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::debug!("narration-bridge: no runtime");
            return;
        };
        if let Some((rx, weak, source)) = pending.lock().ok().and_then(|mut p| p.take()) {
            drop(rt.spawn(narrate_in_order(rx, weak, source)));
        }
        if tx.send(event.clone()).is_err() {
            tracing::debug!("narration-bridge: worker gone");
        }
    });
    [
        "swarm.node_spawned",
        "swarm.node_completed",
        "swarm.budget_warning",
    ]
    .into_iter()
    .map(|pattern| hub.bus().subscribe(pattern, Arc::clone(&handler)))
    .collect()
}

/// The bridge worker; ends when the hub (and with it the sender) is gone.
async fn narrate_in_order(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<GatewayEvent>,
    weak: Weak<Hub>,
    source: Arc<dyn NarrationSource>,
) {
    while let Some(event) = rx.recv().await {
        let Some(session) = event.event.session_id.clone() else {
            continue;
        };
        let Some((user_id, persona)) = source.persona_for_session(&session).await else {
            continue;
        };
        let (Some(text), Some(hub)) = (narrate(&event, &persona), weak.upgrade()) else {
            continue;
        };
        hub.publish_event(NewEvent::new(
            "swarm.narration",
            event.event.source.clone(),
            Some(&user_id),
            Some(&session),
            json!({"text": text, "sourceEventId": event.id, "sourceEventType": event.kind()}),
        ));
    }
}

/// The narration persona of a session's owner from Postgres: the session's
/// `user_id`, the owner's assistant profile facts (`preset_id`, default
/// `octipus`; `narration`, default the preset's), and the preset's
/// templates from `presets` (a missing preset falls back to `octipus`).
#[derive(Debug, Clone)]
pub struct PgNarrationSource {
    pub pool: PgPool,
    /// Preset id → (persona name, default narration, templates).
    pub presets: HashMap<String, (String, String, HashMap<String, String>)>,
}

impl NarrationSource for PgNarrationSource {
    fn persona_for_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Option<(String, NarrationPersona)>> {
        Box::pin(async move {
            let user: Option<(String,)> =
                sqlx::query_as("SELECT user_id::text FROM sessions WHERE id::text = $1")
                    .bind(session_id)
                    .fetch_optional(&self.pool)
                    .await
                    .ok()
                    .flatten();
            let (user_id,) = user?;
            let profile: Option<(String, Value)> = sqlx::query_as::<_, (String, String)>(
                "SELECT name, coalesce(facts, '[]'::jsonb)::text FROM profiles WHERE user_id::text = $1 AND category = 'assistant' LIMIT 1",
            )
            .bind(&user_id)
            .fetch_optional(&self.pool)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "persona resolve: profile lookup failed — using base");
                None
            })
            .map(|(name, facts)| (name, serde_json::from_str::<Value>(&facts).unwrap_or(Value::Null)));
            let fact = |key: &str| -> Option<String> {
                profile.as_ref()?.1.as_array()?.iter().find_map(|f| {
                    (f.get("key").and_then(Value::as_str) == Some(key))
                        .then(|| f.get("value").and_then(Value::as_str).map(str::to_owned))
                        .flatten()
                })
            };
            let base = self.presets.get("octipus")?;
            let (preset_name, default_narration, templates) = match &profile {
                Some(_) => self
                    .presets
                    .get(&fact("preset_id").unwrap_or_else(|| "octipus".into()))
                    .unwrap_or(base),
                None => base,
            };
            let narration = match &profile {
                Some(_) => fact("narration").unwrap_or_else(|| "minimal".into()),
                None => default_narration.clone(),
            };
            let name = profile
                .as_ref()
                .map_or_else(|| preset_name.clone(), |p| p.0.clone());
            Some((
                user_id,
                NarrationPersona {
                    name,
                    narration,
                    templates: templates.clone(),
                },
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn octipus() -> NarrationPersona {
        NarrationPersona {
            name: "Octipus".into(),
            narration: "minimal".into(),
            templates: HashMap::from([
                (
                    "spawn_single".into(),
                    "Octipus dispatches a {{role}} arm. {{verb}}.".into(),
                ),
                (
                    "completion_ok".into(),
                    "{{role}} arm returned. {{summary_one_liner}}".into(),
                ),
                (
                    "completion_error".into(),
                    "{{role}} arm failed. {{error_line}}. Predictable.".into(),
                ),
            ]),
        }
    }

    #[test]
    fn renders_like_node() {
        let p = octipus();
        assert_eq!(
            render_narration(
                &p,
                "spawn_single",
                &[
                    ("role", "general".into()),
                    ("verb", infer_verb("general").into())
                ]
            )
            .as_deref(),
            Some("Octipus dispatches a general arm. to handle this.")
        );
        assert_eq!(
            render_narration(&p, "completion_ok", &[("role", "general".into())]).as_deref(),
            Some("general arm returned.")
        );
        assert_eq!(render_narration(&p, "budget_warning", &[]), None);
        let off = NarrationPersona {
            narration: "off".into(),
            ..p
        };
        assert_eq!(render_narration(&off, "spawn_single", &[]), None);
    }

    /// A source whose first lookup is the slowest: narrations must still
    /// come out in event order.
    struct SlowFirst(std::sync::atomic::AtomicU64);

    impl NarrationSource for SlowFirst {
        fn persona_for_session<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> BoxFuture<'a, Option<(String, NarrationPersona)>> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(
                    40u64.saturating_sub(n * 20),
                ))
                .await;
                Some(("u1".to_owned(), octipus()))
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn narrates_in_event_order() {
        let hub = Hub::new(100);
        let source: Arc<dyn NarrationSource> = Arc::new(SlowFirst(0.into()));
        install_narration_bridge(&hub, &source);
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&seen);
        hub.bus().subscribe(
            "swarm.narration",
            Arc::new(move |e: &GatewayEvent| {
                if let Ok(mut s) = sink.lock() {
                    s.push(
                        e.event.payload["text"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    );
                }
            }),
        );
        for (kind, payload) in [
            ("swarm.node_spawned", json!({"role": "general"})),
            (
                "swarm.node_completed",
                json!({"role": "general", "status": "completed"}),
            ),
            ("swarm.node_spawned", json!({"role": "research"})),
        ] {
            hub.publish_event(NewEvent::new(
                kind,
                "swarm:abc",
                Some("u1"),
                Some("s1"),
                payload,
            ));
        }
        for _ in 0..100 {
            if seen.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "Octipus dispatches a general arm. to handle this.",
                "general arm returned.",
                "Octipus dispatches a research arm. to look into this.",
            ]
        );
    }

    #[test]
    fn summary_cuts_at_120_units() {
        assert_eq!(one_line_summary(Some("  a\nb")), "a");
        let long = "x".repeat(130);
        assert_eq!(
            one_line_summary(Some(&long)),
            format!("{}...", "x".repeat(117))
        );
        assert_eq!(one_line_summary(None), "");
    }

    fn narration_receiver(hub: &Arc<Hub>) -> tokio::sync::mpsc::UnboundedReceiver<GatewayEvent> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        hub.bus().subscribe(
            "swarm.narration",
            Arc::new(move |event| {
                tx.send(event.clone()).unwrap();
            }),
        );
        rx
    }

    #[tokio::test(start_paused = true)]
    async fn tied_events_keep_arrival_order_identity_and_duplicates() {
        let hub = Hub::new(100);
        let source: Arc<dyn NarrationSource> = Arc::new(SlowFirst(0.into()));
        install_narration_bridge(&hub, &source);
        let mut rx = narration_receiver(&hub);
        // IDs deliberately oppose lexical order. Equal text must not be deduplicated.
        for (index, id) in ["z", "a", "m", "b"].into_iter().enumerate() {
            hub.bus().publish(&GatewayEvent {
                event: NewEvent::new(
                    "swarm.node_spawned",
                    "swarm:abc",
                    Some("untrusted-event-owner"),
                    Some("s1"),
                    json!({"role": "general"}),
                ),
                id: id.into(),
                timestamp: 42,
            });
            if index == 0 {
                // Queue the remaining events while the first lookup is pending.
                tokio::task::yield_now().await;
            }
        }
        for id in ["z", "a", "m", "b"] {
            let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(event.event.user_id.as_deref(), Some("u1"));
            assert_eq!(event.event.session_id.as_deref(), Some("s1"));
            assert_eq!(event.event.source, "swarm:abc");
            assert_eq!(
                event.event.payload,
                json!({
                    "text": "Octipus dispatches a general arm. to handle this.",
                    "sourceEventId": id,
                    "sourceEventType": "swarm.node_spawned",
                })
            );
        }
        assert!(rx.try_recv().is_err());
    }

    struct SessionSource(std::sync::atomic::AtomicUsize);

    impl NarrationSource for SessionSource {
        fn persona_for_session<'a>(
            &'a self,
            session: &'a str,
        ) -> BoxFuture<'a, Option<(String, NarrationPersona)>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                match session {
                    "missing" => None,
                    "off" => Some((
                        "u1".into(),
                        NarrationPersona {
                            narration: "off".into(),
                            ..octipus()
                        },
                    )),
                    _ => Some(("u1".into(), octipus())),
                }
            })
        }
    }

    #[tokio::test]
    async fn skipped_lookups_and_templates_do_not_stall_a_burst() {
        let hub = Hub::new(100);
        let source = Arc::new(SessionSource(0.into()));
        let lookup: Arc<dyn NarrationSource> = source.clone();
        install_narration_bridge(&hub, &lookup);
        let mut rx = narration_receiver(&hub);
        for session in [None, Some("missing"), Some("off")] {
            hub.publish_event(NewEvent::new(
                "swarm.node_spawned",
                "swarm:abc",
                Some("u1"),
                session,
                json!({"role": "general"}),
            ));
        }
        // No budget template: this too must leave the worker able to continue.
        hub.publish_event(NewEvent::new(
            "swarm.budget_warning",
            "swarm:abc",
            Some("u1"),
            Some("s1"),
            json!({}),
        ));
        let started = std::time::Instant::now();
        for index in 0..1000 {
            hub.bus().publish(&GatewayEvent {
                event: NewEvent::new(
                    "swarm.node_completed",
                    "swarm:abc",
                    Some("u1"),
                    Some("s1"),
                    json!({"role": "general", "status": "failed", "error": "bad input\nprivate detail"}),
                ),
                id: index.to_string(),
                timestamp: 42,
            });
        }
        for index in 0..1000 {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(event.event.payload["sourceEventId"], index.to_string());
            assert_eq!(
                event.event.payload["text"],
                "general arm failed. bad input. Predictable."
            );
        }
        // Diagnostic benchmark only: no load-sensitive wall-clock threshold.
        eprintln!("1000 isolated narration events: {:?}", started.elapsed());
        assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 1003);
        assert!(rx.try_recv().is_err());
    }
}
