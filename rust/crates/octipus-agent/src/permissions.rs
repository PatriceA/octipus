//! The interactive approval half of Node's `PermissionManager`
//! (`src/security/permissions.ts`): `permission_requests` rows, the
//! in-process waits an agent blocks on, their release when the agent stops,
//! the owner-checked answers, the expiry sweeps, and the listeners the
//! gateway bridge publishes from (`src/core/gateway/event-bridge.ts`:
//! `permission.request`, `permission.resolved`). Also the bodies of the REST
//! routes `GET /permission-requests/pending` and
//! `POST /permission-requests/:id/respond`, for the native route group.
//!
//! Every tool that asks comes through here (`octipus_tools::approval`).
//!
//! Requests have no deadline: a wait ends when it is answered, when its
//! agent is stopped ([`PermissionManager::cancel_waits`]), or when the call
//! that waits is dropped. The row is the hand-off: an answer another process
//! wrote to it ends the wait too, and is told here like any other.
//!
//! Not here: the rule engine (`check`), the push notification and the
//! recovery acknowledgement on approval.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::hub::{Hub, NewEvent};
use crate::session_workspace::{SessionWorkspace, name_workspaces, request_workspaces};
use crate::swarm::CLI_QUESTION_TOOL;

/// Why an answer was not recorded.
#[derive(Debug, thiserror::Error)]
pub enum SettleError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// `ApprovalNeedsAnswersError`: a CLI question approved without its
    /// answers. The request stays pending; the message is for the user.
    #[error("{0}")]
    NeedsAnswers(String),
}

const ANSWER_ALL: &str = "Answer every question before submitting.";

/// `parseCliAnswers`: the answers keyed by question text, every question
/// answered with a non-blank string.
// ponytail: zod's and `JSON.parse`'s own messages (malformed questions or
// resolution) collapse to [`ANSWER_ALL`]; only well-formed requests reach a
// user, and both raise the same 400.
///
/// # Errors
/// The message `ApprovalNeedsAnswersError` carries.
pub fn parse_cli_answers(
    input: &Value,
    resolution: Option<&str>,
) -> Result<serde_json::Map<String, Value>, String> {
    let questions: Option<Vec<&str>> = input
        .get("questions")
        .and_then(Value::as_array)
        .filter(|q| !q.is_empty())
        .and_then(|qs| {
            qs.iter()
                .map(|q| q.get("question")?.as_str().filter(|t| !t.is_empty()))
                .collect()
        });
    let Some(questions) = questions else {
        return Err(ANSWER_ALL.to_owned());
    };
    let resolution = resolution
        .filter(|r| !r.is_empty())
        .ok_or_else(|| format!("{ANSWER_ALL} Allow alone does not answer a question."))?;
    let answers: serde_json::Map<String, Value> =
        serde_json::from_str(resolution).map_err(|_| ANSWER_ALL.to_owned())?;
    // `z.string().trim().min(1)` over every value, then every question present.
    let mut out = serde_json::Map::new();
    for (k, v) in &answers {
        let t = v
            .as_str()
            .map(crate::text::js_trim)
            .filter(|t| !t.is_empty());
        let Some(t) = t else {
            return Err(ANSWER_ALL.to_owned());
        };
        out.insert(k.clone(), Value::String(t.to_owned()));
    }
    questions
        .iter()
        .map(|q| out.get(*q).map(|a| ((*q).to_owned(), a.clone())))
        .collect::<Option<_>>()
        .ok_or_else(|| ANSWER_ALL.to_owned())
}

/// `PermissionRequestEvent`.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionRequestEvent {
    pub request_id: String,
    pub user_id: String,
    pub agent_id: String,
    pub tool_id: String,
    pub action: String,
    pub tool_name: String,
    pub args: Value,
    pub session_id: Option<String>,
    /// The session's workspace, when the user may open it.
    pub workspace: Option<SessionWorkspace>,
}

/// `PermissionResolvedEvent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionResolvedEvent {
    pub request_id: String,
    pub user_id: String,
    pub agent_id: String,
    pub session_id: Option<String>,
    /// `approved` / `denied` / `expired`.
    pub status: &'static str,
}

/// One approval to ask for (`requestApproval`'s arguments).
#[derive(Debug, Clone, Default)]
pub struct ApprovalRequest {
    pub user_id: String,
    pub agent_id: String,
    pub tool_id: String,
    pub action: String,
    /// The tool's arguments (`context.toolArguments`).
    pub args: Value,
    pub session_id: Option<String>,
    /// The calling tool's name; the action when absent.
    pub tool_name: Option<String>,
    /// The agent's `workspaceId`, stamped on the row.
    pub workspace_id: Option<String>,
    /// `getFlowLabel(sessionId)`: `{secret, private, suspicious}`.
    pub flow_consent: Value,
    /// The agent's stop signal.
    pub cancel: Option<CancellationToken>,
}

/// A pending row as the REST view and callers read it.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingRequest {
    pub id: String,
    pub agent_id: String,
    pub session_id: Option<String>,
    pub tool_id: String,
    pub action: String,
    pub context: Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// A stopped agent's request (`requestApproval` throws).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalError {
    #[error("Agent stopped before approval request")]
    StoppedBefore,
    #[error("Agent stopped while creating approval request")]
    StoppedWhileCreating,
    #[error("{0}")]
    Db(String),
}

/// Where a waiting agent's `(approved, resolution)` goes.
type Answer = oneshot::Sender<(bool, Option<String>)>;
type Listener<T> = Arc<dyn Fn(&T) + Send + Sync>;
type WaitListener = Arc<dyn Fn(&str, bool, &str) + Send + Sync>;

/// How often a waiter reads its row, for an answer from another process.
// ponytail: LISTEN/NOTIFY instead when many questions wait at once.
const POLL: Duration = Duration::from_millis(200);

/// Resolutions remembered so that none is told twice.
const TOLD_CAP: usize = 1000;

#[derive(Default)]
struct State {
    /// The waiting agent's `settle`, by request id.
    pending: HashMap<String, (Option<String>, Answer)>,
    /// Receivers installed before clients hear of the request.
    prepared: HashMap<String, oneshot::Receiver<(bool, Option<String>)>>,
    waits_by_agent: HashMap<String, HashSet<String>>,
    request_listeners: Vec<Listener<PermissionRequestEvent>>,
    resolved_listeners: Vec<Listener<PermissionResolvedEvent>>,
    wait_listeners: Vec<(u64, WaitListener)>,
    next_listener: u64,
    /// Requests whose resolution the listeners have heard: a waiter that
    /// reads the row can see an answer just before its writer tells of it.
    told: VecDeque<String>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Node's `PermissionManager` (approval half).
pub struct PermissionManager {
    pool: PgPool,
    state: Mutex<State>,
}

impl std::fmt::Debug for PermissionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PermissionManager").finish_non_exhaustive()
    }
}

/// Ends its listener of an agent's wait state on drop.
#[must_use = "dropping it ends the watch"]
#[derive(Debug)]
pub struct WaitWatch(Weak<PermissionManager>, u64);

impl Drop for WaitWatch {
    fn drop(&mut self) {
        if let Some(pm) = self.0.upgrade() {
            lock(&pm.state).wait_listeners.retain(|(n, _)| *n != self.1);
        }
    }
}

/// A question whose call may be dropped before it is answered (a cancelled
/// or timed out run): nobody waits for the answer then, so it expires.
struct Asking {
    pm: Arc<PermissionManager>,
    id: String,
    done: bool,
}

impl Drop for Asking {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        lock(&self.pm.state).prepared.remove(&self.id);
        self.pm.settle_wait(&self.id, false, None);
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                request_id = self.id,
                "no runtime: a dropped question is left to the boot sweep"
            );
            return;
        };
        let (pm, id) = (Arc::clone(&self.pm), std::mem::take(&mut self.id));
        rt.spawn(async move { pm.expire_request(&id).await });
    }
}

/// `(id, user_id, agent_id, session_id)` of a row an update returned.
type Settled = (String, String, String, Option<String>);

const RETURNING: &str = "RETURNING id::text, user_id::text, agent_id, session_id::text";

impl PermissionManager {
    #[must_use]
    pub fn new(pool: PgPool) -> Arc<Self> {
        Arc::new(Self {
            pool,
            state: Mutex::default(),
        })
    }

    /// Subscribe to new requests (`onRequest`).
    pub fn on_request(&self, f: Listener<PermissionRequestEvent>) {
        lock(&self.state).request_listeners.push(f);
    }

    /// Subscribe to every durable resolution, cancellation included.
    pub fn on_resolved(&self, f: Listener<PermissionResolvedEvent>) {
        lock(&self.state).resolved_listeners.push(f);
    }

    /// `onWaitStateChange`: `(agent_id, waiting, request_id)`.
    pub fn on_wait_state_change(&self, f: WaitListener) {
        let _ = self.add_wait_listener(f);
    }

    fn add_wait_listener(&self, f: WaitListener) -> u64 {
        let mut s = lock(&self.state);
        let n = s.next_listener;
        s.next_listener += 1;
        s.wait_listeners.push((n, f));
        n
    }

    /// `(waiting, request_id)` of one agent, until the watch is dropped.
    pub fn watch_waits(
        self: &Arc<Self>,
        agent_id: &str,
        f: impl Fn(bool, &str) + Send + Sync + 'static,
    ) -> WaitWatch {
        let agent_id = agent_id.to_owned();
        let n = self.add_wait_listener(Arc::new(move |agent, waiting, request| {
            if agent == agent_id {
                f(waiting, request);
            }
        }));
        WaitWatch(Arc::downgrade(self), n)
    }

    fn emit_resolved(&self, rows: &[Settled], status: &'static str) {
        for (id, user, agent, session) in rows {
            let listeners = {
                let mut s = lock(&self.state);
                if s.told.contains(id) {
                    continue;
                }
                s.told.push_back(id.clone());
                if s.told.len() > TOLD_CAP {
                    s.told.pop_front();
                }
                s.resolved_listeners.clone()
            };
            let event = PermissionResolvedEvent {
                request_id: id.clone(),
                user_id: user.clone(),
                agent_id: agent.clone(),
                session_id: session.clone(),
                status,
            };
            for l in &listeners {
                l(&event);
            }
        }
    }

    fn emit_wait_state(&self, agent_id: &str, waiting: bool, request_id: &str) {
        let listeners = lock(&self.state).wait_listeners.clone();
        for (_, l) in listeners {
            l(agent_id, waiting, request_id);
        }
    }

    /// Install the waiter (and track the agent's wait) for `request_id`.
    fn install(
        &self,
        request_id: &str,
        agent_id: Option<&str>,
    ) -> oneshot::Receiver<(bool, Option<String>)> {
        let (tx, rx) = oneshot::channel();
        let became_waiting = {
            let mut s = lock(&self.state);
            s.pending
                .insert(request_id.to_owned(), (agent_id.map(str::to_owned), tx));
            agent_id.is_some_and(|a| {
                let set = s.waits_by_agent.entry(a.to_owned()).or_default();
                set.insert(request_id.to_owned());
                set.len() == 1
            })
        };
        if let (true, Some(a)) = (became_waiting, agent_id) {
            self.emit_wait_state(a, true, request_id);
        }
        rx
    }

    /// The `settle` closure: answer the waiter and untrack its wait.
    fn settle_wait(&self, request_id: &str, approved: bool, resolution: Option<String>) {
        let (sender, drained) = {
            let mut s = lock(&self.state);
            let Some((agent, tx)) = s.pending.remove(request_id) else {
                return;
            };
            // A prepared receiver not taken yet keeps the answer for the
            // wait that takes it later.
            let drained = agent.filter(|a| {
                s.waits_by_agent.get_mut(a).is_some_and(|set| {
                    set.remove(request_id);
                    set.is_empty()
                })
            });
            if let Some(a) = &drained {
                s.waits_by_agent.remove(a);
            }
            (tx, drained)
        };
        let _ = sender.send((approved, resolution));
        if let Some(a) = drained {
            self.emit_wait_state(&a, false, request_id);
        }
    }

    async fn audit(
        &self,
        user_id: &str,
        action: &str,
        request_id: &str,
        session_id: Option<&str>,
        details: Value,
    ) {
        let r = sqlx::query(
            "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details)
             VALUES ($1, $2::audit_action, 'permission', $3, $4::uuid, $5::jsonb)",
        )
        .bind(user_id)
        .bind(action)
        .bind(request_id)
        .bind(session_id)
        .bind(details.to_string())
        .execute(&self.pool)
        .await;
        if let Err(err) = r {
            tracing::error!(%err, request_id, "Permission saved but audit logging failed");
        }
    }

    /// `requestApproval`: insert the row, install the waiter before anyone
    /// hears of it (a fast answer is not lost), audit, notify listeners.
    ///
    /// # Errors
    /// The agent was stopped (the row, if written, is expired), or the
    /// insert failed.
    pub async fn request_approval(
        self: &Arc<Self>,
        req: ApprovalRequest,
    ) -> Result<String, ApprovalError> {
        let stopped = || {
            req.cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        };
        if stopped() {
            return Err(ApprovalError::StoppedBefore);
        }
        // Read before anyone can answer: `permission.request` must not follow
        // its own `permission.resolved`.
        let workspace = match req.session_id.as_deref() {
            Some(session) => request_workspaces(&self.pool, &req.user_id, &[session])
                .await
                .remove(session),
            None => None,
        };
        let request_id = uuid::Uuid::new_v4().to_string();
        let tool_name = req.tool_name.clone().unwrap_or_else(|| req.action.clone());
        let context = json!({
            "toolName": tool_name,
            "toolArguments": req.args,
            "flowConsent": req.flow_consent,
        });
        let mut asking = Asking {
            pm: Arc::clone(self),
            id: request_id.clone(),
            done: false,
        };
        sqlx::query(
            "INSERT INTO permission_requests (id, user_id, agent_id, session_id, workspace_id, skill_id, action, context)
             VALUES ($1::uuid, $2::uuid, $3, $4::uuid, $5::uuid, $6, $7, $8::jsonb)",
        )
        .bind(&request_id)
        .bind(&req.user_id)
        .bind(&req.agent_id)
        .bind(&req.session_id)
        .bind(&req.workspace_id)
        .bind(&req.tool_id)
        .bind(&req.action)
        .bind(context.to_string())
        .execute(&self.pool)
        .await
        .map_err(|e| ApprovalError::Db(e.to_string()))?;
        if stopped() {
            self.expire_request(&request_id).await;
            asking.done = true;
            return Err(ApprovalError::StoppedWhileCreating);
        }
        let rx = self.install(&request_id, Some(&req.agent_id));
        lock(&self.state).prepared.insert(request_id.clone(), rx);
        self.audit(
            &req.user_id,
            "permission_requested",
            &request_id,
            req.session_id.as_deref(),
            json!({"toolId": req.tool_id, "action": req.action, "agentId": req.agent_id}),
        )
        .await;
        if stopped() {
            // Unlike Node's prepared Promise, the prepared Rust receiver
            // does not poll the stop token. Expire the durable request here
            // before discarding it, so it cannot remain in the approval queue.
            self.expire_request(&request_id).await;
            self.settle_wait(&request_id, false, None);
            lock(&self.state).prepared.remove(&request_id);
            asking.done = true;
            return Err(ApprovalError::StoppedWhileCreating);
        }
        tracing::info!(request_id, user_id = %req.user_id, tool_id = %req.tool_id, action = %req.action, "Permission requested");
        let event = PermissionRequestEvent {
            request_id: request_id.clone(),
            user_id: req.user_id.clone(),
            agent_id: req.agent_id.clone(),
            tool_id: req.tool_id.clone(),
            action: req.action.clone(),
            tool_name,
            args: req.args.clone(),
            session_id: req.session_id.clone(),
            workspace,
        };
        let listeners = lock(&self.state).request_listeners.clone();
        for l in listeners {
            l(&event);
        }
        // ponytail: Node also pushes to paired phones (FCM); that arrives
        // with the native push module.
        asking.done = true;
        Ok(request_id)
    }

    /// `waitForApproval`: `(approved, resolution)`. A stop of `cancel`, or
    /// `timeout` when given, expires the request and answers unapproved, and
    /// so does dropping the wait.
    pub async fn wait_for_approval(
        self: &Arc<Self>,
        request_id: &str,
        agent_id: Option<&str>,
        cancel: Option<&CancellationToken>,
        timeout: Option<Duration>,
    ) -> (bool, Option<String>) {
        let prepared = lock(&self.state).prepared.remove(request_id);
        let mut rx = match prepared {
            Some(rx) => rx,
            None => self.install(request_id, agent_id),
        };
        let mut asking = Asking {
            pm: Arc::clone(self),
            id: request_id.to_owned(),
            done: false,
        };
        let never = CancellationToken::new();
        let cancel = cancel.unwrap_or(&never);
        let sleep = async {
            match timeout {
                Some(t) if !t.is_zero() => tokio::time::sleep(t).await,
                _ => std::future::pending().await,
            }
        };
        tokio::pin!(sleep);
        let mut poll = tokio::time::interval(POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let answer = loop {
            tokio::select! {
                biased;
                r = &mut rx => break r.unwrap_or((false, None)),
                () = cancel.cancelled() => {
                    self.expire_request(request_id).await;
                    self.settle_wait(request_id, false, None);
                    break (false, None);
                }
                () = &mut sleep => {
                    self.expire_request(request_id).await;
                    self.settle_wait(request_id, false, None);
                    break (false, None);
                }
                _ = poll.tick() => {
                    if let Some(answer) = self.settled_row(request_id).await {
                        self.settle_wait(request_id, answer.0, answer.1.clone());
                        break answer;
                    }
                }
            }
        };
        asking.done = true;
        answer
    }

    /// The answer the row holds, told here unless it was; `None` while it is
    /// pending. A read failure is retried: the question still stands.
    async fn settled_row(&self, request_id: &str) -> Option<(bool, Option<String>)> {
        type Row = (
            String,
            String,
            String,
            Option<String>,
            String,
            Option<String>,
        );
        let row: Option<Row> = match sqlx::query_as(
            "SELECT id::text, user_id::text, agent_id, session_id::text, status, resolution
               FROM permission_requests WHERE id::text = $1",
        )
        .bind(request_id)
        .fetch_optional(&self.pool)
        .await
        {
            Ok(row) => row,
            Err(err) => {
                tracing::warn!(%err, request_id, "Could not read approval request; retrying");
                return None;
            }
        };
        let Some((id, user, agent, session, status, resolution)) = row else {
            return Some((false, None));
        };
        let status = match status.as_str() {
            "pending" => return None,
            "approved" => "approved",
            "denied" => "denied",
            _ => "expired",
        };
        self.emit_resolved(&[(id, user, agent, session)], status);
        Some((status == "approved", resolution))
    }

    /// `cancelWaits`: release every wait of `agent_id` as unapproved and
    /// expire its pending rows (also those this process is not waiting on —
    /// a cross-process zombie's). Returns how many waits were released.
    pub fn cancel_waits(self: &Arc<Self>, agent_id: &str) -> usize {
        let ids: Vec<String> = lock(&self.state)
            .waits_by_agent
            .get(agent_id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        for id in &ids {
            self.settle_wait(id, false, None);
        }
        let me = Arc::clone(self);
        let agent = agent_id.to_owned();
        let expire = async move {
            match me.update(
                "UPDATE permission_requests SET status = 'expired' WHERE agent_id = $1 AND status = 'pending'",
                &[&agent],
            )
            .await
            {
                Ok(rows) => me.emit_resolved(&rows, "expired"),
                Err(err) => tracing::error!(%err, "background task failed in permissions"),
            }
        };
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            drop(h.spawn(expire));
        } else {
            tracing::warn!(
                agent_id,
                "no runtime: pending rows of a stopped agent left to the boot sweep"
            );
        }
        if !ids.is_empty() {
            tracing::info!(
                agent_id,
                count = ids.len(),
                "Permission waits cancelled with the agent"
            );
        }
        ids.len()
    }

    async fn update(&self, sql: &str, binds: &[&str]) -> Result<Vec<Settled>, sqlx::Error> {
        let sql = format!("{sql} {RETURNING}");
        let mut q = sqlx::query_as::<_, Settled>(sqlx::AssertSqlSafe(sql));
        for b in binds {
            q = q.bind(*b);
        }
        q.fetch_all(&self.pool).await
    }

    async fn expire_request(&self, request_id: &str) {
        match self
            .update(
                "UPDATE permission_requests SET status = 'expired' WHERE id::text = $1 AND status = 'pending'",
                &[request_id],
            )
            .await
        {
            Ok(rows) => self.emit_resolved(&rows, "expired"),
            Err(err) => tracing::error!(%err, request_id, "Could not expire approval"),
        }
    }

    async fn expire_and_release(&self, sql: &str, binds: &[&str]) -> Result<usize, sqlx::Error> {
        let rows = self.update(sql, binds).await?;
        self.emit_resolved(&rows, "expired");
        for (id, ..) in &rows {
            self.settle_wait(id, false, None);
        }
        Ok(rows.len())
    }

    /// `expireForUser`: the account was deactivated.
    ///
    /// # Errors
    /// The update failed.
    pub async fn expire_for_user(&self, user_id: &str) -> Result<usize, sqlx::Error> {
        self.expire_and_release(
            "UPDATE permission_requests SET status = 'expired' WHERE user_id::text = $1 AND status = 'pending'",
            &[user_id],
        )
        .await
    }

    /// `expireForUserInWorkspace`: stamped with the workspace, or raised in
    /// one of its sessions.
    ///
    /// # Errors
    /// The update failed.
    pub async fn expire_for_user_in_workspace(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> Result<usize, sqlx::Error> {
        self.expire_and_release(
            "UPDATE permission_requests SET status = 'expired' WHERE user_id::text = $1 AND status = 'pending'
               AND (workspace_id::text = $2 OR session_id IN (SELECT id FROM sessions WHERE workspace_id::text = $2))",
            &[user_id, workspace_id],
        )
        .await
    }

    /// `expireForUserInSession`.
    ///
    /// # Errors
    /// The update failed.
    pub async fn expire_for_user_in_session(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<usize, sqlx::Error> {
        self.expire_and_release(
            "UPDATE permission_requests SET status = 'expired' WHERE user_id::text = $1 AND status = 'pending'
               AND session_id::text = $2",
            &[user_id, session_id],
        )
        .await
    }

    /// `releaseOrphanedRequests`: at boot, every `pending` row belongs to an
    /// agent of a previous process.
    ///
    /// # Errors
    /// The update failed.
    pub async fn release_orphaned_requests(&self) -> Result<usize, sqlx::Error> {
        let rows = self
            .update(
                "UPDATE permission_requests SET status = 'expired' WHERE status = 'pending'",
                &[],
            )
            .await?;
        self.emit_resolved(&rows, "expired");
        if !rows.is_empty() {
            tracing::info!(
                count = rows.len(),
                "Released permission requests orphaned by a restart"
            );
        }
        Ok(rows.len())
    }

    /// `approve`: only the requester answers; `false` for an unknown,
    /// foreign or already settled id alike.
    ///
    /// # Errors
    /// The update failed.
    pub async fn approve(
        &self,
        request_id: &str,
        resolved_by: &str,
        resolution: Option<&str>,
    ) -> Result<bool, SettleError> {
        Ok(self
            .settle(
                request_id,
                true,
                resolved_by,
                resolution,
                Some(resolved_by),
                false,
            )
            .await?
            .is_some())
    }

    /// `deny`: same owner rule as `approve`.
    ///
    /// # Errors
    /// The update failed.
    pub async fn deny(
        &self,
        request_id: &str,
        resolved_by: &str,
        resolution: Option<&str>,
    ) -> Result<bool, SettleError> {
        Ok(self
            .settle(
                request_id,
                false,
                resolved_by,
                resolution,
                Some(resolved_by),
                false,
            )
            .await?
            .is_some())
    }

    /// `resolveAsAdmin`: never a request of a space or a room (D9).
    ///
    /// # Errors
    /// The update failed.
    pub async fn resolve_as_admin(
        &self,
        request_id: &str,
        approved: bool,
        admin: &str,
        reason: &str,
    ) -> Result<bool, SettleError> {
        Ok(self
            .settle(request_id, approved, admin, Some(reason), None, true)
            .await?
            .is_some())
    }

    async fn settle(
        &self,
        request_id: &str,
        approved: bool,
        resolved_by: &str,
        resolution: Option<&str>,
        owner: Option<&str>,
        admin: bool,
    ) -> Result<Option<Settled>, SettleError> {
        type Row = (String, String, String, Option<String>, String, String);
        let status = if approved { "approved" } else { "denied" };
        // `$1` the id; `${owner_at}` the owner.
        let filters = |owner_at: u8| {
            let mut w = String::from("id::text = $1 AND status = 'pending'");
            if approved {
                w.push_str(" AND (expires_at IS NULL OR expires_at > NOW())");
            }
            if admin {
                w.push_str(
                    " AND NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.kind = 'shared'
                       AND w.id = COALESCE(permission_requests.workspace_id,
                         (SELECT s.workspace_id FROM sessions s WHERE s.id = permission_requests.session_id)))",
                );
            }
            if owner.is_some() {
                w.push_str(" AND user_id::text = $");
                w.push_str(&owner_at.to_string());
            }
            w
        };
        if approved {
            let mut q = sqlx::query_as::<_, (String, Option<String>)>(sqlx::AssertSqlSafe(format!(
                "SELECT skill_id, (context->'toolArguments')::text FROM permission_requests WHERE {} LIMIT 1",
                filters(2)
            )))
            .bind(request_id);
            if let Some(owner) = owner {
                q = q.bind(owner);
            }
            let Some((tool_id, args)) = q.fetch_optional(&self.pool).await? else {
                return Ok(None);
            };
            if tool_id == CLI_QUESTION_TOOL {
                let args = args.and_then(|a| serde_json::from_str(&a).ok());
                parse_cli_answers(&args.unwrap_or(Value::Null), resolution)
                    .map_err(SettleError::NeedsAnswers)?;
            }
        }
        let mut sql = format!(
            "UPDATE permission_requests SET status = $2, resolved_by = $3::uuid, resolved_at = now(), resolution = $4
             WHERE {}",
            filters(5)
        );
        // The audit details ride on the update: nothing fallible may follow
        // the commit, or the waiter would never hear the answer.
        sql.push(' ');
        sql.push_str(RETURNING);
        sql.push_str(", skill_id, action");
        let mut q = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(sql))
            .bind(request_id)
            .bind(status)
            .bind(resolved_by)
            .bind(resolution);
        if let Some(owner) = owner {
            q = q.bind(owner);
        }
        let Some((id, user, agent, session, tool_id, action)) =
            q.fetch_optional(&self.pool).await?
        else {
            return Ok(None);
        };
        let row: Settled = (id, user, agent, session);
        self.emit_resolved(std::slice::from_ref(&row), status);
        let details = if approved {
            json!({"toolId": tool_id, "action": action, "resolvedBy": resolved_by})
        } else {
            json!({"toolId": tool_id, "action": action, "resolvedBy": resolved_by, "reason": resolution})
        };
        self.audit(
            &row.1,
            if approved {
                "permission_granted"
            } else {
                "permission_denied"
            },
            request_id,
            row.3.as_deref(),
            details,
        )
        .await;
        self.settle_wait(request_id, approved, resolution.map(str::to_owned));
        Ok(Some(row))
    }

    /// `getPendingRequests` (`all_users: false`) or the admin queue's
    /// `getAllPendingRequests(forAdmin)`.
    ///
    /// # Errors
    /// The query failed.
    pub async fn pending_requests(
        &self,
        user_id: &str,
    ) -> Result<Vec<PendingRequest>, sqlx::Error> {
        type Row = (String, String, Option<String>, String, String, String, i64);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id::text, agent_id, session_id::text, skill_id, action, context::text,
                    (extract(epoch FROM created_at) * 1000)::bigint
             FROM permission_requests
             WHERE user_id::text = $1 AND status = 'pending' AND (expires_at IS NULL OR expires_at > NOW())",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| PendingRequest {
                id: r.0,
                agent_id: r.1,
                session_id: r.2,
                tool_id: r.3,
                action: r.4,
                context: serde_json::from_str(&r.5).unwrap_or(Value::Null),
                created_at: chrono::DateTime::from_timestamp_millis(r.6).unwrap_or_default(),
            })
            .collect())
    }

    /// `GET /permission-requests/pending`'s body.
    ///
    /// # Errors
    /// The query failed.
    pub async fn pending_view(&self, user_id: &str) -> Result<Value, sqlx::Error> {
        let mut requests: Vec<Value> = self
            .pending_requests(user_id)
            .await?
            .into_iter()
            .map(|r| {
                json!({
                    "requestId": r.id,
                    "agentId": r.agent_id,
                    "sessionId": r.session_id,
                    "toolId": r.tool_id,
                    "action": r.action,
                    "toolName": r.context.get("toolName").cloned().unwrap_or_else(|| json!(r.action)),
                    "args": r.context.get("toolArguments").cloned().unwrap_or_else(|| json!({})),
                    "createdAt": r.created_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                })
            })
            .collect();
        name_workspaces(&self.pool, user_id, &mut requests).await;
        Ok(json!({"requests": requests}))
    }

    /// `POST /permission-requests/:id/respond`'s body (status 200).
    ///
    /// # Errors
    /// The update failed.
    pub async fn respond_view(
        &self,
        request_id: &str,
        user_id: &str,
        approved: bool,
        resolution: Option<&str>,
    ) -> Result<Value, SettleError> {
        let recorded = if approved {
            self.approve(request_id, user_id, resolution).await?
        } else {
            self.deny(request_id, user_id, resolution).await?
        };
        Ok(if recorded {
            json!({"resolved": true})
        } else {
            // One shape for every miss, so ids cannot be probed.
            json!({"error": "Permission request not found or already resolved"})
        })
    }
}

/// `permission.request` as the gateway bridge publishes it.
#[must_use]
pub fn request_to_gateway(r: &PermissionRequestEvent) -> NewEvent {
    let mut payload = json!({
        "requestId": r.request_id,
        "toolId": r.tool_id,
        "action": r.action,
        "toolName": r.tool_name,
        "args": r.args,
    });
    if let Some(workspace) = &r.workspace {
        workspace.name_in(&mut payload);
    }
    NewEvent::new(
        "permission.request",
        format!("agent:{}", r.agent_id),
        Some(&r.user_id),
        r.session_id.as_deref(),
        payload,
    )
}

/// `permission.resolved` as the gateway bridge publishes it.
#[must_use]
pub fn resolved_to_gateway(r: &PermissionResolvedEvent) -> NewEvent {
    NewEvent::new(
        "permission.resolved",
        format!("agent:{}", r.agent_id),
        Some(&r.user_id),
        r.session_id.as_deref(),
        json!({"requestId": r.request_id, "status": r.status}),
    )
}

/// Bridge the manager's requests and resolutions onto `hub`, and release an
/// agent's waits whenever `agents` stops it (in memory or as a zombie row).
/// Each agent's blocked state follows its waits (the reaper's liveness).
pub fn bridge_permissions(
    pm: &Arc<PermissionManager>,
    hub: &Arc<Hub>,
    agents: Option<&crate::agent_manager::AgentManager>,
) {
    let h: Weak<Hub> = Arc::downgrade(hub);
    pm.on_request(Arc::new(move |r| {
        if let Some(hub) = h.upgrade() {
            hub.publish_event(request_to_gateway(r));
        }
    }));
    let h: Weak<Hub> = Arc::downgrade(hub);
    pm.on_resolved(Arc::new(move |r| {
        if let Some(hub) = h.upgrade() {
            hub.publish_event(resolved_to_gateway(r));
        }
    }));
    if let Some(agents) = agents {
        let weak = Arc::downgrade(pm);
        agents.set_stop_hook(Arc::new(move |id| {
            if let Some(pm) = weak.upgrade() {
                pm.cancel_waits(id);
            }
        }));
        let registry = agents.downgrade();
        pm.on_wait_state_change(Arc::new(move |agent_id, waiting, _| {
            if let Some(agent) = registry.upgrade().and_then(|m| m.get(agent_id)) {
                agent.set_blocked(waiting);
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_answers_follow_parse_cli_answers() {
        let q = json!({"questions": [{"question": "Which?", "options": []}, {"question": "Why?"}]});
        let alone = parse_cli_answers(&q, None).unwrap_err();
        assert_eq!(
            alone,
            "Answer every question before submitting. Allow alone does not answer a question."
        );
        assert_eq!(parse_cli_answers(&q, Some("")).unwrap_err(), alone);
        for bad in [
            "not json",
            r#"{"Which?":"a"}"#,
            r#"{"Which?":"a","Why?":"  "}"#,
            r#"{"Which?":1,"Why?":"b"}"#,
        ] {
            assert_eq!(
                parse_cli_answers(&q, Some(bad)).unwrap_err(),
                ANSWER_ALL,
                "{bad}"
            );
        }
        let ok = parse_cli_answers(&q, Some(r#"{"Why?":" b ","Which?":"a","extra":"x"}"#)).unwrap();
        assert_eq!(Value::Object(ok), json!({"Which?": "a", "Why?": "b"}));
        assert!(parse_cli_answers(&json!({"questions": []}), Some("{}")).is_err());
    }
}
