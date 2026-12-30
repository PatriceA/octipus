//! Live root-agent approval waits and their persisted decisions.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use octipus_agent::hub::NewEvent;
use octipus_agent::session_workspace::name_workspaces;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::AppState;
use crate::pipeline::Failure;
use crate::pipeline::workspace::is_uuid;

const ORPHANED: &str = "This approval request has expired: the server restarted while it was waiting, so the agent that asked is no longer running. Ask again to rerun the step.";
const TIMED_OUT: &str = "This approval request has expired: nobody answered in time, so the agent carried on without it.";
const INTERRUPTED: &str = "Pipeline interrupted; resume to issue a fresh approval.";

const ENTER_SECRET: &str =
    "This request needs a secret. Enter it in the Octipus web app, not here. You can also decline.";

pub(crate) const NOT_FOUND: &str = "Approval request not found or already resolved";

pub(crate) struct Ask<'a> {
    pub(crate) user: &'a str,
    pub(crate) session: &'a str,
    pub(crate) agent: &'a str,
    pub(crate) summary: &'a str,
    pub(crate) question: &'a str,
    pub(crate) options: Option<Vec<String>>,
    pub(crate) kind: &'static str,
}

#[derive(Clone)]
pub(crate) struct Prompt {
    pub(crate) id: String,
    pub(crate) user: String,
    pub(crate) session: String,
    summary: String,
    question: String,
    options: Option<Vec<String>>,
    kind: &'static str,
    /// What a `secret` prompt asks for (`secret_requests`), for its card.
    secret: Option<Box<Value>>,
    created: DateTime<Utc>,
}

impl Prompt {
    pub(crate) fn public(&self, audience: Audience) -> Value {
        let mut v = json!({"requestId":self.id});
        if audience == Audience::Admin {
            v["userId"] = json!(self.user);
        }
        if audience != Audience::Rest {
            v["sessionId"] = json!(self.session);
        }
        if audience == Audience::Rest
            || audience == Audience::Event
            || (audience == Audience::Snapshot && self.kind != "gate")
        {
            v["kind"] = json!(self.kind);
        }
        v["summary"] = json!(self.summary);
        v["question"] = json!(self.question);
        if let Some(options) = &self.options {
            v["options"] = json!(options);
        }
        if let Some(secret) = &self.secret {
            v["secret"] = (**secret).clone();
        }
        // Known issue #11 (accepted deviation, Node has no such field): a
        // question always takes a typed answer as well as its options, and
        // one without options takes only that, never just approve/decline.
        if self.kind == "question" {
            v["freeText"] = json!(true);
        }
        if matches!(audience, Audience::Rest | Audience::Admin) {
            v["createdAt"] = json!(
                self.created
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            );
        }
        v
    }

    /// The option a bare numbered reply (`"1"`) picks on an open prompt with
    /// options in `session`, for channels that cannot render buttons (#52).
    /// Any kind: the agent's own `request_user_approval` asks as a `gate`.
    pub(crate) fn numbered_answer(&self, session: &str, text: &str) -> Option<String> {
        if self.session != session {
            return None;
        }
        let n: usize = text.trim().trim_end_matches('.').parse().ok()?;
        self.options.as_ref()?.get(n.checked_sub(1)?).cloned()
    }

    /// The options as plain numbered lines, the text fallback of a client
    /// that renders no buttons (#52); a bare number reply answers it.
    pub(crate) fn numbered_text(&self) -> Option<String> {
        let options = self.options.as_ref().filter(|o| !o.is_empty())?;
        let lines: Vec<String> = options
            .iter()
            .enumerate()
            .map(|(n, o)| format!("{}. {o}", n + 1))
            .collect();
        Some(format!("{}\nReply with the number.", lines.join("\n")))
    }

    fn emit(&self, state: &AppState, kind: &str, body: Value) {
        if let Some(gw) = state.gateway() {
            gw.hub().publish_event(NewEvent::new(
                kind,
                "agent",
                Some(&self.user),
                Some(&self.session),
                body,
            ));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Audience {
    Rest,
    Snapshot,
    Admin,
    Event,
}

pub(crate) enum Decision {
    Resolved(Prompt),
    Missing,
    Settled,
    /// Not settled by this answer, and why: the request has expired, or it
    /// asks for a secret.
    Refused(String),
}

struct Wait {
    prompt: Prompt,
    result: oneshot::Sender<Value>,
}

pub(crate) struct Manager {
    pub(crate) boot: String,
    active: Mutex<BTreeMap<String, Wait>>,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            boot: format!("rust:{}", uuid::Uuid::new_v4()),
            active: Mutex::default(),
        }
    }
}

impl Manager {
    fn active(&self) -> MutexGuard<'_, BTreeMap<String, Wait>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn pending(&self, user: Option<&str>) -> Vec<Prompt> {
        let mut prompts: Vec<_> = self
            .active()
            .values()
            .filter(|w| user.is_none_or(|u| u == w.prompt.user))
            .map(|w| w.prompt.clone())
            .collect();
        prompts.sort_by_key(|p| p.created);
        prompts
    }

    pub(crate) async fn expire_previous(&self, db: &PgPool) -> Result<(), Failure> {
        sqlx::query(
            "UPDATE agent_approvals SET status = 'expired', response = $2, resolved_at = now()
                     WHERE status = 'pending' AND boot_id LIKE 'rust:%' AND boot_id <> $1",
        )
        .bind(&self.boot)
        .bind(ORPHANED)
        .execute(db)
        .await?;
        Ok(())
    }

    pub(crate) async fn ask(
        &self,
        state: &Arc<AppState>,
        input: Ask<'_>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Value, Failure> {
        self.ask_with_id(state, input, timeout, cancel, None).await
    }

    /// [`Self::ask`], telling `asked` the request id once the row exists
    /// (`requestApproval`'s `onRequest`).
    pub(crate) async fn ask_with_id(
        &self,
        state: &Arc<AppState>,
        input: Ask<'_>,
        timeout: Duration,
        cancel: CancellationToken,
        asked: Option<oneshot::Sender<String>>,
    ) -> Result<Value, Failure> {
        self.wait(state, input, None, timeout, cancel, asked).await
    }

    /// [`Self::ask`] for the secret that `secret` describes. Only
    /// [`Self::provided`] approves it.
    pub(crate) async fn ask_secret(
        &self,
        state: &Arc<AppState>,
        input: Ask<'_>,
        secret: Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Value, Failure> {
        self.wait(state, input, Some(secret), timeout, cancel, None)
            .await
    }

    /// What the open secret request `id` of `user` asks for.
    pub(crate) fn secret(&self, id: &str, user: &str) -> Option<Value> {
        let active = self.active();
        let prompt = &active.get(id)?.prompt;
        prompt
            .secret
            .as_deref()
            .filter(|_| prompt.user == user)
            .cloned()
    }

    async fn wait(
        &self,
        state: &Arc<AppState>,
        input: Ask<'_>,
        secret: Option<Value>,
        timeout: Duration,
        cancel: CancellationToken,
        asked: Option<oneshot::Sender<String>>,
    ) -> Result<Value, Failure> {
        let prompt = Prompt {
            id: uuid::Uuid::new_v4().to_string(),
            user: input.user.to_owned(),
            session: input.session.to_owned(),
            summary: input.summary.to_owned(),
            question: input.question.to_owned(),
            options: input.options,
            kind: input.kind,
            secret: secret.map(Box::new),
            created: Utc::now(),
        };
        let db = state.db()?;
        // Named before anyone can answer: the event must not follow its own
        // `approval.resolved`.
        let mut event = [prompt.public(Audience::Event)];
        name_workspaces(db, &prompt.user, &mut event).await;
        let [event] = event;
        sqlx::query(
            "INSERT INTO agent_approvals (id, user_id, session_id, agent_id, boot_id, summary, question, options, created_at)
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8::jsonb, $9::timestamptz)",
        )
        .bind(&prompt.id)
        .bind(input.user)
        .bind(input.session)
        .bind(input.agent)
        .bind(&self.boot)
        .bind(input.summary)
        .bind(input.question)
        .bind(prompt.options.as_ref().map(|options| json!(options).to_string()))
        .bind(prompt.created.to_rfc3339())
        .execute(db)
        .await?;
        if let Some(asked) = asked {
            let _ = asked.send(prompt.id.clone());
        }
        let (result, mut answer) = oneshot::channel();
        self.active().insert(
            prompt.id.clone(),
            Wait {
                prompt: prompt.clone(),
                result,
            },
        );
        let mut guard = Waiting {
            state: Arc::downgrade(state),
            id: prompt.id.clone(),
            armed: true,
        };
        if !cancel.is_cancelled() {
            prompt.emit(state, "agent.approval_required", event.clone());
            // `startApprovalPrompts`: posted in the session's chat too.
            crate::routes::channels::approvals::announce(
                Arc::clone(state),
                prompt.user.clone(),
                event.clone(),
            );
            let notify: Result<String, sqlx::Error> = sqlx::query_scalar(
                "INSERT INTO notifications (user_id, type, title, body, metadata)
                 VALUES ($1::uuid, 'approval_required', 'Approval Required',
                   CASE WHEN EXISTS (
                     SELECT 1 FROM sessions WHERE id = $4::uuid AND user_id = $1::uuid
                       AND NOT coalesce(context ? 'remoteRoom', false)
                       AND context->'contentStorageOff' IS DISTINCT FROM 'true'::jsonb
                   ) THEN $2 || chr(10) || chr(10) || $5 ELSE $2 END, $3::jsonb)
                 RETURNING body",
            )
            .bind(input.user)
            .bind(input.summary)
            .bind(json!({"requestId":prompt.id,"sessionId":input.session}).to_string())
            .bind(input.session)
            .bind(input.question)
            .fetch_one(db)
            .await;
            match notify {
                Ok(body) => push(state, &prompt, body, &event),
                Err(err) => tracing::warn!(%err, "Could not save an approval notification"),
            }
        }
        let (detail, recorded) = tokio::select! {
            result = &mut answer => {
                guard.armed = false;
                return result.map_err(|_| Failure::internal("Approval waiter closed"));
            }
            () = cancel.cancelled() => ("Approval cancelled by pipeline interruption", INTERRUPTED),
            () = tokio::time::sleep(timeout) => ("Approval timed out", TIMED_OUT),
        };
        if !self.expire(state, &prompt.id, recorded).await? {
            guard.armed = false;
            return tokio::time::timeout(Duration::from_secs(1), answer)
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| Failure::internal("Approval was settled elsewhere"));
        }
        guard.armed = false;
        Ok(json!({"approved":false,"requestId":prompt.id,"reason":detail}))
    }

    async fn expire(&self, state: &AppState, id: &str, note: &str) -> Result<bool, Failure> {
        let updated = sqlx::query(
            "UPDATE agent_approvals SET status = 'expired', response = $2, resolved_at = now()
             WHERE id = $1::uuid AND status = 'pending' AND boot_id = $3",
        )
        .bind(id)
        .bind(note)
        .bind(&self.boot)
        .execute(state.db()?)
        .await?
        .rows_affected()
            != 0;
        if updated && let Some(wait) = self.active().remove(id) {
            announce(state, &wait.prompt, "expired");
        }
        Ok(updated)
    }

    /// Settle live waits when a user or a space loses access.
    pub(crate) async fn expire_scope(
        &self,
        state: &AppState,
        user: Option<&str>,
        workspace: Option<&str>,
        reason: &str,
    ) -> Result<(), Failure> {
        self.expire_matching(state, user, workspace, None, reason)
            .await
    }

    pub(crate) async fn expire_session(
        &self,
        state: &AppState,
        user: &str,
        session: &str,
        reason: &str,
    ) -> Result<(), Failure> {
        self.expire_matching(state, Some(user), None, Some(session), reason)
            .await
    }

    async fn expire_matching(
        &self,
        state: &AppState,
        user: Option<&str>,
        workspace: Option<&str>,
        session: Option<&str>,
        reason: &str,
    ) -> Result<(), Failure> {
        let ids: Vec<String> = sqlx::query_scalar(
            "UPDATE agent_approvals a SET status = 'expired', response = $1, resolved_at = now()
             WHERE a.status = 'pending' AND a.boot_id = $2 AND ($3 IS NULL OR a.user_id::text = $3)
               AND ($4 IS NULL OR EXISTS (SELECT 1 FROM sessions s
                     WHERE s.id = a.session_id AND s.workspace_id::text = $4))
               AND ($5 IS NULL OR a.session_id::text = $5)
             RETURNING a.id::text",
        )
        .bind(reason)
        .bind(&self.boot)
        .bind(user)
        .bind(workspace)
        .bind(session)
        .fetch_all(state.db()?)
        .await?;
        for id in ids {
            let wait = self.active().remove(&id);
            if let Some(wait) = wait {
                let _ = wait
                    .result
                    .send(json!({"approved":false,"requestId":id,"reason":reason}));
                announce(state, &wait.prompt, "expired");
            }
        }
        Ok(())
    }

    pub(crate) async fn decide(
        &self,
        state: &AppState,
        id: &str,
        responder: Responder<'_>,
        approved: bool,
        response: Option<&str>,
    ) -> Result<Decision, Failure> {
        let secret = |w: &Wait| {
            w.prompt.secret.is_some()
                && !matches!(responder, Responder::Owner(user) if user != w.prompt.user)
        };
        if approved && self.active().get(id).is_some_and(secret) {
            return Ok(Decision::Refused(ENTER_SECRET.into()));
        }
        self.settle(state, id, responder, approved, response, None)
            .await
    }

    /// The secret that request `id` of `user` asks for is in the vault.
    pub(crate) async fn provided(
        &self,
        state: &AppState,
        id: &str,
        user: &str,
        how: &str,
        tx: sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<Decision, Failure> {
        self.settle(state, id, Responder::Owner(user), true, Some(how), Some(tx))
            .await
    }

    async fn settle(
        &self,
        state: &AppState,
        id: &str,
        responder: Responder<'_>,
        approved: bool,
        response: Option<&str>,
        draft: Option<sqlx::Transaction<'_, sqlx::Postgres>>,
    ) -> Result<Decision, Failure> {
        if !is_uuid(id) {
            return Ok(Decision::Missing);
        }
        let db = state.db()?;
        let active = self.active().get(id).map(|w| w.prompt.clone());
        let Some(prompt) = active else {
            drop(draft);
            return lookup(db, id, responder.owner()).await;
        };
        if let Some(owner) = responder.owner() {
            if prompt.user != owner {
                return Ok(Decision::Missing);
            }
        } else if !admin_visible(db, &prompt.session).await? {
            return Ok(Decision::Missing);
        }
        let actor = responder.actor();
        let fallback = if approved { "approved" } else { "denied" };
        let text = response.filter(|s| !s.is_empty()).unwrap_or(fallback);
        // Commit credentials only if this exact pending approval is still ours.
        let mut tx = match draft {
            Some(tx) => tx,
            None => db.begin().await?,
        };
        let updated: Option<String> = sqlx::query_scalar(
            "UPDATE agent_approvals SET status = $2, response = $3, resolved_by = $4::uuid,
               resolved_at = now() WHERE id = $1::uuid AND status = 'pending' AND boot_id = $5
             RETURNING to_char(resolved_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')",
        )
        .bind(id)
        .bind(fallback)
        .bind(text)
        .bind(actor)
        .bind(&self.boot)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(at) = updated else {
            tx.rollback().await?;
            return lookup(db, id, responder.owner()).await;
        };
        if let Responder::Admin { reason, ip, .. } = responder {
            let mut details = json!({"adminResolution":true,"requesterUserId":prompt.user,
                "requesterSessionId":prompt.session,"reason":reason});
            if let Some(response) = response {
                details["response"] = json!(response);
            }
            sqlx::query(
                "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details, ip_address)
                 VALUES ($1, $2, 'agent_approval', $3, $4::jsonb, $5)",
            ).bind(actor).bind(if approved { "permission_granted" } else { "permission_denied" })
                .bind(id).bind(details.to_string()).bind(ip).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        if let Some(wait) = self.active().remove(id) {
            let mut result = json!({"approved":approved,"response":text,"requestId":id,"decidedBy":actor,
                "decidedAt":at});
            if !approved {
                result["reason"] = json!(text);
            }
            let _ = wait.result.send(result);
            announce(state, &prompt, fallback);
        }
        Ok(Decision::Resolved(prompt))
    }
}

struct Waiting {
    state: std::sync::Weak<AppState>,
    id: String,
    armed: bool,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if self.armed
            && let Some(state) = self.state.upgrade()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let id = self.id.clone();
            rt.spawn(async move {
                if let Err(err) = state.approvals.expire(&state, &id, INTERRUPTED).await {
                    tracing::warn!(%err, "Could not expire an interrupted approval");
                }
            });
        }
    }
}

pub(crate) enum Responder<'a> {
    Owner(&'a str),
    Admin {
        actor: &'a str,
        reason: &'a str,
        ip: Option<&'a str>,
    },
}

impl<'a> Responder<'a> {
    fn owner(&self) -> Option<&'a str> {
        match self {
            Self::Owner(id) => Some(id),
            Self::Admin { .. } => None,
        }
    }

    fn actor(&self) -> &'a str {
        match self {
            Self::Owner(id) | Self::Admin { actor: id, .. } => id,
        }
    }
}

async fn lookup(db: &PgPool, id: &str, owner: Option<&str>) -> Result<Decision, Failure> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, response FROM agent_approvals WHERE id = $1::uuid AND ($2 IS NULL OR user_id::text = $2)",
    ).bind(id).bind(owner).fetch_optional(db).await?;
    Ok(match row {
        None => Decision::Missing,
        Some((status, Some(reason)))
            if status == "expired" && [ORPHANED, TIMED_OUT].contains(&reason.as_str()) =>
        {
            Decision::Refused(reason)
        }
        Some(_) => Decision::Settled,
    })
}

pub(crate) async fn admin_visible(db: &PgPool, session: &str) -> Result<bool, Failure> {
    let hidden: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sessions s LEFT JOIN workspaces w ON w.id = s.workspace_id
          WHERE s.id = $1::uuid AND (s.context ? 'remoteRoom' OR
                 (s.workspace_id IS NOT NULL AND (s.kind = 'room' OR w.kind = 'shared'))))",
    )
    .bind(session)
    .fetch_one(db)
    .await?;
    Ok(!hidden)
}

/// Paired phones get the approval as a push (#51), best effort and off the
/// waiting path, as Node's `notify` does for `approval_*` notifications.
/// `event` names the workspace, when the user may open it.
fn push(state: &Arc<AppState>, prompt: &Prompt, body: String, event: &Value) {
    let state = Arc::clone(state);
    let (user, request, session) = (
        prompt.user.clone(),
        prompt.id.clone(),
        prompt.session.clone(),
    );
    let workspace: Vec<_> = ["workspaceId", "workspaceName"]
        .into_iter()
        .filter_map(|k| Some((k.to_owned(), event.get(k)?.clone())))
        .collect();
    let body = match prompt.numbered_text() {
        Some(list) => format!("{body}\n\n{list}"),
        None => body,
    };
    tokio::spawn(async move {
        let Some(native) = state.native.as_ref() else {
            return;
        };
        let mut data = serde_json::Map::from_iter([
            ("requestId".into(), Value::from(request)),
            ("sessionId".into(), Value::from(session)),
            ("kind".into(), Value::from("approval")),
            ("type".into(), Value::from("approval_required")),
        ]);
        data.extend(workspace);
        // Through the relay only the chat title (as reply pushes): no tool
        // call details pass the relay operator or Google.
        let chat: Option<(Option<String>, Option<i16>)> =
            sqlx::query_as("SELECT title, protection_level FROM sessions WHERE id = $1::uuid")
                .bind(data["sessionId"].as_str().unwrap_or_default())
                .fetch_optional(&native.db)
                .await
                .ok()
                .flatten();
        let (title, level) = chat.unwrap_or_default();
        let generic = crate::reply_push::body(title.as_deref(), level);
        crate::routes::devices::send_to_user(
            native,
            &user,
            "Approval Required",
            &body,
            Some(&generic),
            &data,
        )
        .await;
    });
}

fn announce(state: &AppState, prompt: &Prompt, status: &str) {
    prompt.emit(
        state,
        "approval.resolved",
        json!({
            "requestId":prompt.id,"userId":prompt.user,"sessionId":prompt.session,"status":status
        }),
    );
}

#[cfg(test)]
#[path = "approvals_pg_tests.rs"]
mod pg_tests;

#[cfg(test)]
mod numbered_tests {
    use super::*;

    fn prompt(kind: &'static str) -> Prompt {
        Prompt {
            id: "a".into(),
            user: "u".into(),
            session: "s".into(),
            summary: String::new(),
            question: "Pick".into(),
            options: Some(vec!["Left".into(), "Right".into()]),
            kind,
            secret: None,
            created: Utc::now(),
        }
    }

    #[test]
    fn a_numbered_reply_picks_the_option_issue52() {
        let q = prompt("question");
        assert_eq!(q.numbered_answer("s", " 1 ").as_deref(), Some("Left"));
        assert_eq!(q.numbered_answer("s", "2.").as_deref(), Some("Right"));
        assert_eq!(q.numbered_answer("s", "0"), None);
        assert_eq!(q.numbered_answer("s", "3"), None);
        assert_eq!(q.numbered_answer("s", "one"), None);
        assert_eq!(q.numbered_answer("other", "1"), None);
        assert_eq!(
            prompt("gate").numbered_answer("s", "1").as_deref(),
            Some("Left")
        );
        let mut bare = prompt("gate");
        bare.options = None;
        assert_eq!(bare.numbered_answer("s", "1"), None);
    }

    #[test]
    fn questions_carry_a_free_text_field_issue11() {
        let mut q = prompt("question");
        for audience in [
            Audience::Rest,
            Audience::Snapshot,
            Audience::Admin,
            Audience::Event,
        ] {
            assert_eq!(q.public(audience)["freeText"], true);
        }
        q.options = None;
        let v = q.public(Audience::Rest);
        assert_eq!(
            (v["freeText"].clone(), v.get("options")),
            (json!(true), None)
        );
        assert!(
            prompt("gate")
                .public(Audience::Rest)
                .get("freeText")
                .is_none()
        );
    }
}
