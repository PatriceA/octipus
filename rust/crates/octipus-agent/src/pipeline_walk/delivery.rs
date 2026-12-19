//! Known issue #1: a pipeline posts its results to the owning session
//! itself, so a result never depends on the chat turn that started or
//! resumed it still waiting (`pipeline_event` session messages, #57).

use serde_json::{Value, json};

use super::{Notice, PipelineEffects, PipelineManager, Result, Run, get_pipeline, get_plan_items};

impl<E: PipelineEffects> PipelineManager<E> {
    /// A `role = 'system'` message in the run's session with
    /// `metadata.pipelineEvent = event`.
    pub(super) async fn post_event(
        &self,
        run: &Run<'_>,
        event: &str,
        content: &str,
        extra: Value,
    ) -> Result<()> {
        let mut meta = json!({ "pipelineId": run.id, "pipelineEvent": event });
        if let (Some(m), Value::Object(x)) = (meta.as_object_mut(), extra) {
            m.extend(x);
        }
        sqlx::query(
            "INSERT INTO messages (session_id, role, content, metadata) VALUES ($1::uuid, 'system', $2, $3::jsonb)",
        )
        .bind(&run.cfg.session_id)
        .bind(content)
        .bind(meta.to_string())
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// The walk ended (completed, failed, paused or stopped): its summary
    /// goes to the session and the owner is notified.
    pub(super) async fn deliver_result(&self, run: &Run<'_>) -> Result<()> {
        let Some(p) = get_pipeline(&self.db, &run.id).await? else {
            return Ok(());
        };
        let items = get_plan_items(&self.db, &run.id).await?;
        let done = items.iter().filter(|i| i.status == "done").count();
        let summary = p.summary.clone().unwrap_or_default();
        let content = format!(
            "Pipeline \"{}\" {}: {summary} ({done}/{} items done)",
            run.cfg.title,
            p.status,
            items.len()
        );
        self.post_event(
            run,
            "pipeline_result",
            &content,
            json!({ "status": p.status, "itemsDone": done, "itemTotal": items.len() }),
        )
        .await?;
        let kind = match p.status.as_str() {
            "completed" => "pipeline_completed",
            "failed" => "pipeline_failed",
            _ => "pipeline_paused",
        };
        self.effects
            .notify(Notice {
                user_id: run.cfg.user_id.clone(),
                kind,
                title: format!("Pipeline \"{}\" {}", run.cfg.title, p.status),
                body: content,
                pipeline_id: run.id.clone(),
            })
            .await;
        Ok(())
    }
}
