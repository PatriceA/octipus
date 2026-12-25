//! Stage failures that are not the item's fault: a provider's safety refusal
//! (known issue #12), an expired provider login (#26) and a resolver or
//! connection outage (#36). Shared by the serial walker and the lanes: both
//! visit a stage through `visit_step_inner`.

use std::time::Duration;

use octipus_core::classification::{FailoverReason, RawError, classify};
use serde_json::{Value, json};

use super::{
    After, FailureKind, NodeRow, NodeUpdate, Notice, PipelineEffects, PipelineManager,
    PipelineUpdate, Result, Run, STOPPED_SUMMARY, StageRun, StepVisit, get_pipeline, now_iso,
    save_lane, update_node, update_pipeline,
};

/// A provider's content refusal, as the vendors word it.
static REFUSAL: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)flagged for possible|content.{0,12}(policy|filter|management)|safety.{0,12}(block|filter|system|policy)|usage polic|cybersecurity risk|refus(ed|al) to (help|assist|comply)|i can(no|')t (help|assist) with",
    )
    .ok()
});

/// Classify a worker failure the pipeline treats apart from a broken stage.
/// `provider` names the model or CLI the stage ran on. Order: a refusal and
/// an auth failure are never retried on the same provider; a network outage
/// always is.
#[must_use]
pub fn classify_failure(message: &str, provider: &str) -> FailureKind {
    if REFUSAL.as_ref().is_some_and(|re| re.is_match(message)) {
        return FailureKind::Refusal {
            provider: provider.to_owned(),
        };
    }
    let lower = message.to_lowercase();
    let cli_login = lower.contains("auth login")
        || lower.contains("failed to authenticate")
        || lower.contains("login expired")
        || lower.contains("not logged in")
        || lower.contains("reached its time limit");
    let code = [
        "EAI_AGAIN",
        "ENOTFOUND",
        "ECONNRESET",
        "ECONNREFUSED",
        "ETIMEDOUT",
    ]
    .into_iter()
    .find(|c| message.contains(c))
    .unwrap_or_default();
    let classified = classify(
        &RawError {
            message: message.to_owned(),
            code: code.to_owned(),
            ..RawError::default()
        },
        Some(provider),
    );
    if cli_login || classified.reason == FailoverReason::AuthFailed {
        return FailureKind::Auth {
            provider: provider.to_owned(),
            remediation: auth_remediation(provider),
        };
    }
    let unreachable = !code.is_empty()
        || lower.contains("can't reach the api server")
        || lower.contains("name or service not known")
        || lower.contains("temporary failure in name resolution");
    if unreachable
        || matches!(
            classified.reason,
            FailoverReason::NetworkTimeout | FailoverReason::EndpointUnreachable
        )
    {
        return FailureKind::Network;
    }
    if classified.reason == FailoverReason::QuotaExhausted {
        return FailureKind::Quota;
    }
    FailureKind::Other
}

/// The command or step that restores a provider's login.
#[must_use]
pub fn auth_remediation(provider: &str) -> String {
    let p = provider.to_lowercase();
    let cli = p.strip_prefix("cli/").unwrap_or(&p);
    match cli {
        // First: a Copilot model id may name any vendor's model.
        c if c.starts_with("copilot") || c.starts_with("github-copilot") => {
            "copilot login".to_owned()
        }
        c if c.contains("claude") => "claude auth login".to_owned(),
        c if c.contains("codex") => "codex login".to_owned(),
        c if c.contains("gemini") || c.contains("antigravity") => "gemini auth login".to_owned(),
        _ if p.starts_with("cli/") => format!("{cli} login"),
        _ => format!("update the API key of model \"{provider}\" in Settings → Models"),
    }
}

/// Sets `metadata[key][entry]` in SQL: parallel lanes write their own entries,
/// so a map read before must never be written back whole.
pub(super) async fn merge_entry(
    db: &sqlx::PgPool,
    id: &str,
    key: &str,
    entry: &str,
    value: Value,
) -> Result<()> {
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), ARRAY[$2::text],
            COALESCE(metadata->$2, '{}'::jsonb) || jsonb_build_object($3::text, $4::jsonb)), updated_at = now()
          WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(key)
    .bind(entry)
    .bind(value.to_string())
    .execute(db)
    .await?;
    Ok(())
}

fn kind_name(kind: &FailureKind) -> &'static str {
    match kind {
        FailureKind::Refusal { .. } => "refusal",
        FailureKind::Auth { .. } => "auth_required",
        FailureKind::Network => "network",
        _ => "other",
    }
}

/// `metadata[key]` as milliseconds, else `default`.
fn ms(meta: &Value, key: &str, default: u64) -> Duration {
    Duration::from_millis(meta[key].as_u64().unwrap_or(default))
}

impl<E: PipelineEffects> PipelineManager<E> {
    /// Handles a refusal, an auth failure or a network outage; `None` for
    /// any other failure. `stage` is the attempt to rerun.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(super) async fn resilient(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        stage: &mut StageRun,
        kind: &FailureKind,
        message: &str,
        item_id: Option<&str>,
        lane: bool,
    ) -> Result<Option<After>> {
        let db = &self.db;
        let attempt_id = stage.attempt_id.clone();
        let p = get_pipeline(db, &run.id).await?;
        let meta = p.as_ref().map_or(Value::Null, |p| p.metadata.clone());
        // The status names the first error of the attempt, not only the last.
        let mut provider = meta["stageProviders"][&node.node_key]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let known = &meta["stageErrors"][&node.node_key];
        let primary = if known["attemptId"] == json!(attempt_id) {
            known["primaryError"].as_str().unwrap_or(message).to_owned()
        } else {
            message.to_owned()
        };
        merge_entry(db, &run.id, "stageErrors", &node.node_key, json!({ "attemptId": attempt_id,
            "primaryError": primary, "lastError": message, "kind": kind_name(kind), "at": now_iso() }))
        .await?;
        provider.insert("primaryError".into(), json!(primary));
        provider.insert("error".into(), json!(message));
        match kind {
            FailureKind::Refusal { provider: who } => {
                provider.insert("quota".into(), json!("refused"));
                merge_entry(
                    db,
                    &run.id,
                    "stageProviders",
                    &node.node_key,
                    Value::Object(provider),
                )
                .await?;
                if !stage.excluded_providers.contains(who) && stage.excluded_providers.is_empty() {
                    // One retry of the same attempt on the next provider.
                    stage.excluded_providers.push(who.clone());
                    return Ok(Some(After::Rerun(String::new(), false)));
                }
                // Every eligible provider refused: the item pauses, quoted.
                let summary = format!(
                    "Provider refusal at \"{}\": every eligible provider refused this item ({}). Quoted: \"{message}\". Other items continue; resume after rewording the item or binding another provider.",
                    node.name,
                    stage
                        .excluded_providers
                        .iter()
                        .chain(std::iter::once(who))
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                update_node(
                    db,
                    &node.id,
                    NodeUpdate {
                        status: Some("pending"),
                        error: Some(Some(message)),
                        ..NodeUpdate::default()
                    },
                )
                .await?;
                update_pipeline(db, &run.id, PipelineUpdate {
                    status: (!lane).then_some("paused"),
                    summary: (!lane).then_some(summary.as_str()),
                    merge: Some(json!({
                        "providerRefusal": { "nodeKey": node.node_key, "attemptId": attempt_id,
                            "itemId": item_id, "providers": stage.excluded_providers, "message": message } })),
                    ..PipelineUpdate::default()
                })
                .await?;
                Ok(Some(After::Visit(StepVisit::Blocked(summary))))
            }
            FailureKind::Auth {
                provider: who,
                remediation,
            } => {
                provider.insert("quota".into(), json!("auth_failed"));
                merge_entry(
                    db,
                    &run.id,
                    "stageProviders",
                    &node.node_key,
                    Value::Object(provider),
                )
                .await?;
                if lane && let Some(item) = item_id {
                    // The lane resumes this attempt, as the serial checkpoint does.
                    save_lane(db, item, json!({ "heldAttempt": { "nodeKey": node.node_key, "attemptId": attempt_id } })).await?;
                }
                let summary = format!(
                    "auth_required: the {who} login used by \"{}\" failed. Run `{remediation}`, then resume this saved attempt. No backup provider was tried. {message}",
                    node.name
                );
                update_node(
                    db,
                    &node.id,
                    NodeUpdate {
                        status: Some("pending"),
                        error: Some(Some(message)),
                        ..NodeUpdate::default()
                    },
                )
                .await?;
                // The whole run pauses: every stage on this login would fail.
                update_pipeline(db, &run.id, PipelineUpdate {
                    status: Some("paused"),
                    summary: Some(&summary),
                    merge: Some(json!({
                        "authRequired": { "reason": "auth_required", "provider": who, "nodeKey": node.node_key,
                            "attemptId": attempt_id, "itemId": item_id, "remediation": remediation,
                            "message": message, "at": now_iso() },
                        "pauseRequested": lane,
                    })),
                    ..PipelineUpdate::default()
                })
                .await?;
                // The owner hears of it through the notification service,
                // which does not depend on the expired login.
                self.effects
                    .notify(Notice {
                        user_id: run.cfg.user_id.clone(),
                        kind: "pipeline_auth_required",
                        title: format!("Pipeline \"{}\" needs a provider login", run.cfg.title),
                        body: summary.clone(),
                        pipeline_id: run.id.clone(),
                    })
                    .await;
                Ok(Some(After::Visit(StepVisit::Blocked(summary))))
            }
            FailureKind::Network => {
                let window = ms(&meta, "networkRetryWindowMs", 300_000);
                let now = chrono::Utc::now().timestamp_millis();
                let entry = &meta["networkRetries"][&attempt_id];
                let since = entry["since"].as_i64().unwrap_or(now);
                let tries = entry["tries"].as_u64().unwrap_or(0) + 1;
                let elapsed = Duration::from_millis(u64::try_from(now - since).unwrap_or(0));
                merge_entry(
                    db,
                    &run.id,
                    "stageProviders",
                    &node.node_key,
                    Value::Object(provider),
                )
                .await?;
                merge_entry(
                    db,
                    &run.id,
                    "networkRetries",
                    &attempt_id,
                    json!({ "since": since, "tries": tries }),
                )
                .await?;
                if elapsed < window {
                    // Same provider, bounded backoff; never a failover.
                    let base = ms(&meta, "networkBackoffMs", 1000);
                    let wait = base
                        .saturating_mul(1 << tries.min(5).saturating_sub(1))
                        .min(Duration::from_secs(30));
                    tokio::select! {
                        () = run.cancel.cancelled() => return Ok(Some(self.network_stopped(node).await?)),
                        () = tokio::time::sleep(wait) => {}
                    }
                    return Ok(Some(After::Rerun(String::new(), false)));
                }
                // Past the window: park until a probe passes. Not a failure.
                if lane && let Some(item) = item_id {
                    save_lane(db, item, json!({ "state": "waiting_for_network" })).await?;
                }
                let parked = json!({ "nodeKey": node.node_key, "attemptId": attempt_id,
                    "itemId": item_id, "since": now_iso(), "error": message });
                update_pipeline(
                    db,
                    &run.id,
                    PipelineUpdate {
                        merge: Some(json!({ "waitingForNetwork": parked })),
                        ..PipelineUpdate::default()
                    },
                )
                .await?;
                let probe = ms(&meta, "networkProbeMs", 15_000);
                loop {
                    tokio::select! {
                        () = run.cancel.cancelled() => return Ok(Some(self.network_stopped(node).await?)),
                        () = tokio::time::sleep(probe) => {}
                    }
                    if self.effects.network_probe().await {
                        break;
                    }
                }
                sqlx::query("UPDATE pipelines SET metadata = metadata #- ARRAY['networkRetries', $2::text] WHERE id = $1::uuid")
                    .bind(&run.id)
                    .bind(&attempt_id)
                    .execute(db)
                    .await?;
                update_pipeline(
                    db,
                    &run.id,
                    PipelineUpdate {
                        drop: &["waitingForNetwork"],
                        ..PipelineUpdate::default()
                    },
                )
                .await?;
                if lane && let Some(item) = item_id {
                    save_lane(db, item, json!({ "state": "running" })).await?;
                }
                Ok(Some(After::Rerun(String::new(), false)))
            }
            _ => Ok(None),
        }
    }

    /// A lane's attempt held across a pause at `node_key` (taken once).
    pub(super) async fn held_attempt(&self, item: &str, node_key: &str) -> Result<Option<String>> {
        let held = super::lane_of(&self.db, item).await?["heldAttempt"].clone();
        if held.is_null() {
            return Ok(None);
        }
        save_lane(&self.db, item, json!({ "heldAttempt": null })).await?;
        Ok((held["nodeKey"] == json!(node_key))
            .then(|| held["attemptId"].as_str().map(str::to_owned))
            .flatten())
    }

    async fn network_stopped(&self, node: &NodeRow) -> Result<After> {
        super::set_node_status(&self.db, &node.id, "pending").await?;
        Ok(After::Visit(StepVisit::Stopped(STOPPED_SUMMARY.to_owned())))
    }

    /// A resumed run after an auth pause: the owner restored the login, so
    /// the record is settled and the same attempt runs on the same provider.
    pub(super) async fn settle_auth(&self, run: &Run<'_>) -> Result<()> {
        let p = get_pipeline(&self.db, &run.id).await?;
        if p.as_ref()
            .is_some_and(|p| p.metadata.get("authRequired").is_some())
        {
            update_pipeline(
                &self.db,
                &run.id,
                PipelineUpdate {
                    drop: &["authRequired"],
                    ..PipelineUpdate::default()
                },
            )
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_refusal_auth_network_and_quota() {
        let refusal =
            "This content was flagged for possible cybersecurity risk. … apply for Daybreak access";
        assert_eq!(
            classify_failure(refusal, "cli/codex"),
            FailureKind::Refusal {
                provider: "cli/codex".into()
            }
        );
        let login = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run claude auth login";
        assert_eq!(
            classify_failure(login, "cli/claude"),
            FailureKind::Auth {
                provider: "cli/claude".into(),
                remediation: "claude auth login".into()
            }
        );
        for net in [
            "getaddrinfo EAI_AGAIN api.anthropic.com",
            "API Error: Can't reach the API server — check your internet or DNS (EAI_AGAIN)",
            "connect ECONNRESET 1.2.3.4:443",
            "getaddrinfo ENOTFOUND api.openai.com",
        ] {
            assert_eq!(classify_failure(net, "m"), FailureKind::Network, "{net}");
        }
        assert_eq!(
            classify_failure("Quota exhausted for Antigravity", "m"),
            FailureKind::Quota
        );
        assert_eq!(
            classify_failure("cargo test failed", "m"),
            FailureKind::Other
        );
        assert_eq!(
            auth_remediation("gpt-4o"),
            "update the API key of model \"gpt-4o\" in Settings → Models"
        );
    }
}
