//! Opt-in addressed turns for a visitor's private room agent.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use super::link::LinkEvent;
use super::{Visitor, lock};
use crate::AppState;
use crate::pipeline::{Failure, workspace::is_uuid};

pub(super) const TICK: Duration = Duration::from_mins(1);
const REFRESH: Duration = Duration::from_mins(4);
const WINDOW: i64 = 10 * 60 * 1000;
const DAY: i64 = 24 * 60 * 60 * 1000;
const HOUR: i64 = DAY / 24;
const PORTABLE_MESSAGE: &str = "Someone in the room mentioned me just now. Tell me here what they want and what I could answer.";

tokio::task_local! { static ADDRESS: (); }

pub(super) fn unattended() -> bool {
    ADDRESS.try_with(|()| ()).is_ok()
}

#[derive(sqlx::FromRow, Clone, PartialEq, Eq)]
struct Target {
    session_id: String,
    user_id: String,
    room_id: String,
    host: String,
    url: String,
    handle: String,
}

struct Subscription {
    target: Target,
    release: Option<Box<dyn FnOnce() + Send>>,
    refreshed: Option<Instant>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

#[derive(Default)]
pub(super) struct Listeners {
    active: Mutex<HashMap<String, Subscription>>,
    refresh: tokio::sync::Mutex<()>,
    gates: Mutex<Limits>,
}

#[derive(Default)]
struct Limits {
    running: HashSet<String>,
    replay: HashMap<String, VecDeque<String>>,
    counts: HashMap<String, Vec<i64>>,
}

impl Limits {
    fn take(&mut self, target: &Target, key: String, now: i64) -> bool {
        if self.running.contains(&target.session_id) {
            return false;
        }
        let session = format!("s:{}", target.session_id);
        let user = format!("u:{}", target.user_id);
        self.counts
            .retain(|_, times| times.last().is_some_and(|t| now - t < DAY));
        if self.counts.len() >= 10_000
            && (!self.counts.contains_key(&session) || !self.counts.contains_key(&user))
        {
            return false;
        }
        let seen = self.replay.entry(target.session_id.clone()).or_default();
        if seen.contains(&key) {
            return false;
        }
        for bucket in [&session, &user] {
            let recent = self.counts.entry(bucket.clone()).or_default();
            recent.retain(|t| now - *t < DAY);
            if recent.len() >= 30 || recent.iter().filter(|t| now - **t < HOUR).count() >= 6 {
                return false;
            }
        }
        if seen.len() >= 500 {
            seen.pop_front();
        }
        seen.push_back(key);
        for bucket in [session, user] {
            self.counts.entry(bucket).or_default().push(now);
        }
        self.running.insert(target.session_id.clone());
        true
    }
}

const TARGETS: &str = "
    SELECT s.id::text AS session_id, s.user_id::text AS user_id,
           s.context #>> '{remoteRoom,roomId}' AS room_id, r.host_instance_id AS host,
           r.host_url AS url, r.member_handle AS handle
    FROM sessions s JOIN remote_spaces r ON r.user_id = s.user_id AND r.id::text = s.context #>> '{remoteRoom,remoteSpaceId}'
    JOIN users u ON u.id = s.user_id
    WHERE s.status = 'active' AND r.left_at IS NULL AND r.agent_answers_when_addressed AND u.is_active";

async fn rows(state: &AppState, session: Option<&str>) -> Result<Vec<Target>, Failure> {
    let list = sqlx::query_as::<_, Target>(sqlx::AssertSqlSafe(format!(
        "{TARGETS} AND ($1 IS NULL OR s.id::text = $1) ORDER BY s.created_at DESC LIMIT 1000"
    )))
    .bind(session)
    .fetch_all(state.db()?)
    .await?;
    Ok(list
        .into_iter()
        .filter(|target| is_uuid(&target.room_id))
        .collect())
}

pub(crate) async fn refresh(state: &Arc<AppState>) -> Result<(), Failure> {
    let visitor = state.federation_visitor();
    visitor.sync_listeners(state, None).await
}

impl Visitor {
    pub(super) async fn sync_listeners(
        &self,
        state: &AppState,
        host: Option<&str>,
    ) -> Result<(), Failure> {
        let _sync = self.listeners.refresh.lock().await;
        let targets = if super::remote_spaces::visiting(state).await? {
            rows(state, None).await?
        } else {
            Vec::new()
        };
        let wanted: HashMap<&str, &Target> =
            targets.iter().map(|t| (t.session_id.as_str(), t)).collect();
        let removed_subscriptions = {
            let mut active = lock(&self.listeners.active);
            let obsolete_ids: Vec<_> = active
                .iter()
                .filter(|(id, sub)| wanted.get(id.as_str()) != Some(&&sub.target))
                .map(|(id, _)| id.clone())
                .collect();
            obsolete_ids
                .into_iter()
                .filter_map(|id| active.remove(&id))
                .collect::<Vec<_>>()
        };
        let active_ids: HashSet<_> = wanted.keys().copied().collect();
        lock(&self.listeners.gates)
            .replay
            .retain(|id, _| active_ids.contains(id.as_str()));
        for subscription in removed_subscriptions {
            let t = &subscription.target;
            if self.pool.is_up(&t.host) {
                let _ = self
                    .pool
                    .request(
                        &t.host,
                        &t.url,
                        "conn.close",
                        json!({}),
                        &t.handle,
                        &format!("agent:{}", t.session_id),
                    )
                    .await;
            }
        }
        for target in targets
            .into_iter()
            .filter(|t| host.is_none_or(|h| h == t.host))
        {
            let id = target.session_id.clone();
            {
                let mut active = lock(&self.listeners.active);
                let sub = active.entry(id.clone()).or_insert_with(|| Subscription {
                    release: Some(Box::new(self.pool.retain(&target.host, &target.url))),
                    target: target.clone(),
                    refreshed: None,
                });
                if host.is_none() && sub.refreshed.is_some_and(|at| at.elapsed() < REFRESH) {
                    continue;
                }
                sub.refreshed = Some(Instant::now());
            }
            let request = self
                .pool
                .request(
                    &target.host,
                    &target.url,
                    "gateway.frame",
                    json!({"frame":{"type":"room.subscribe","roomId":target.room_id}}),
                    &target.handle,
                    &format!("agent:{id}"),
                )
                .await;
            if let Err(err) = request {
                tracing::debug!(code = err.code, "Could not subscribe remote room agent");
            }
        }
        Ok(())
    }

    pub(super) fn addressed_event(&self, host: &str, e: &LinkEvent) -> bool {
        let Some(id) = e.conn.strip_prefix("agent:").filter(|s| is_uuid(s)) else {
            return false;
        };
        let event = &e.body["event"];
        let payload = &event["payload"];
        let Some(target) = lock(&self.listeners.active)
            .get(id)
            .map(|sub| sub.target.clone())
            .filter(|t| t.host == host && t.handle == e.as_)
        else {
            return true;
        };
        if e.body["type"] != "event"
            || event["type"] != "room.mention"
            || payload["roomId"] != target.room_id
        {
            return true;
        }
        let Some(key) = payload["messageId"]
            .as_str()
            .or_else(|| event["id"].as_str())
            .filter(|key| (1..=200).contains(&key.len()))
        else {
            return true;
        };
        let created = payload["createdAt"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis());
        let Some(at) = [created, event["timestamp"].as_i64()]
            .into_iter()
            .flatten()
            .min()
        else {
            return true;
        };
        let now = chrono::Utc::now().timestamp_millis();
        if at < now - WINDOW
            || at > now + 60_000
            || !lock(&self.listeners.gates).take(&target, key.into(), now)
        {
            return true;
        }
        if let Some(state) = self.state.upgrade() {
            tokio::spawn(async move {
                answer(&state, &target, at).await;
                lock(&state.federation_visitor().listeners.gates)
                    .running
                    .remove(&target.session_id);
            });
        }
        true
    }
}

async fn answer(state: &Arc<AppState>, target: &Target, at: i64) {
    if at < chrono::Utc::now().timestamp_millis() - WINDOW
        || !super::remote_spaces::visiting(state).await.unwrap_or(false)
    {
        return;
    }
    let current = rows(state, Some(&target.session_id)).await;
    if !current.is_ok_and(|rows| rows.contains(target)) {
        return;
    }
    let Some(host) = state.agents.get() else {
        return;
    };
    let options = octipus_agent::service::MessageOptions {
        channel: Some("remote-room".into()),
        ..Default::default()
    };
    let result = ADDRESS
        .scope(
            (),
            host.service.handle_message(
                &target.session_id,
                &target.user_id,
                PORTABLE_MESSAGE,
                options,
            ),
        )
        .await;
    if let Err(err) = result {
        tracing::debug!(?err, "Addressed remote turn was cancelled");
    }
}
