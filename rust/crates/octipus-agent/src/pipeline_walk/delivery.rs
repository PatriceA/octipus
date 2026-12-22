//! Known issue #1: a pipeline posts its results to the owning session
//! itself, so a result never depends on the chat turn that started or
//! resumed it still waiting (`pipeline_event` session messages, #57).

use serde_json::{Value, json};

use super::{
    NodeRow, Notice, PipelineEffects, PipelineManager, Result, Run, get_pipeline, get_plan_items,
};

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

    /// The first review stage of a run on a model that wrote the work posts
    /// one `qa_same_model` message. The claim is in the pipeline row, so
    /// parallel lanes and a restart do not repeat it. Advisory: a failure
    /// here is logged and the stage runs.
    pub(super) async fn warn_same_model(&self, run: &Run<'_>, node: &NodeRow) {
        let builders: Vec<&str> = run
            .graph
            .nodes
            .iter()
            .filter(|n| run.spec(n).is_some_and(|s| s.produces_artifacts))
            .map(|n| n.key.as_str())
            .collect();
        let posted = sqlx::query(
            "WITH claimed AS (
               UPDATE pipelines SET metadata = metadata || jsonb_build_object('sameModelWarned', true)
                WHERE id = $1::uuid AND NOT metadata ? 'sameModelWarned'
                  AND EXISTS (SELECT 1 FROM jsonb_each(metadata->'stageProviders') b
                               WHERE b.key = ANY($3::text[]) AND b.value->>'model' = metadata->'stageProviders'->$2::text->>'model')
               RETURNING session_id, COALESCE(metadata->'stageProviders'->$2::text->>'modelName',
                                              metadata->'stageProviders'->$2::text->>'model') AS model)
             INSERT INTO messages (session_id, role, content, metadata)
             SELECT session_id, 'system',
                    format('**%s** is reviewing with the same model that wrote the work (%s), so it can miss the same mistakes. For an independent review, choose a different model for the **Verify** lane on the Topics page.', $4::text, model),
                    $5::jsonb FROM claimed",
        )
        .bind(&run.id)
        .bind(&node.node_key)
        .bind(&builders)
        .bind(&node.name)
        .bind(
            json!({ "pipelineId": run.id, "stageId": node.id, "pipelineEvent": "qa_same_model" })
                .to_string(),
        )
        .execute(&self.db)
        .await;
        if let Err(err) = posted {
            tracing::warn!(%err, pipeline_id = run.id, "Could not post the same-model notice");
        }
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
