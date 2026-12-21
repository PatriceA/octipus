//! The mailbox side of the `email-processor` group: `saveReplyDraft`
//! through `routes::email`, `markEmailHandled` on `email_handled`.

use std::sync::{Arc, Weak};

use octipus_tools::email_processor::EmailProcessorHost;
use serde_json::Value;
use sqlx::PgPool;

use crate::AppState;

pub(crate) struct ApiEmail {
    pub(crate) state: Weak<AppState>,
    pub(crate) db: PgPool,
}

impl EmailProcessorHost for ApiEmail {
    async fn save_reply_draft(
        &self,
        user: &str,
        provider: &str,
        id: &str,
        body: &str,
    ) -> Result<Value, String> {
        let state: Arc<AppState> = self.state.upgrade().ok_or("server is shutting down")?;
        crate::routes::email::tool_reply_draft(&state, user, provider, id, body).await
    }

    async fn mark_handled(
        &self,
        user: &str,
        provider: &str,
        id: &str,
        outcome: &str,
        note: Option<&str>,
        task: Option<&str>,
    ) -> Result<(), String> {
        sqlx::query(
            "INSERT INTO email_handled (user_id, provider, message_id, status, outcome, note, task_id, handled_at)
             VALUES ($1::uuid, $2, $3, 'handled', $4, $5, $6::uuid, now())
             ON CONFLICT (user_id, provider, message_id) DO UPDATE SET status = 'handled',
               outcome = excluded.outcome, note = excluded.note, task_id = excluded.task_id,
               handled_at = excluded.handled_at",
        )
        .bind(user)
        .bind(provider)
        .bind(id)
        .bind(outcome)
        .bind(note)
        .bind(task)
        .execute(&self.db)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}
