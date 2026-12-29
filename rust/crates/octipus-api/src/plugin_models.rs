//! A completion by a plugin's model
//! (`docs/PLUGIN-PACKAGES.md#model-providers`). The caller has applied the
//! protection rules; this end checks that the row is still bound and runs the
//! provider's tool.

use std::sync::Arc;

use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::{ClassifiedError, Completion, FailoverReason, RecoveryAction, Request};
use serde_json::Value;
use tracing::Instrument as _;

use crate::AppState;

fn refused(why: String) -> ClassifiedError {
    ClassifiedError::new(FailoverReason::AbortFatal, RecoveryAction::Abort, why)
}

/// One completion by the plugin model `row`.
///
/// # Errors
/// A row that is bound nowhere (any more), a package that does not run, or
/// the provider's own error.
pub(crate) async fn complete(
    state: &Arc<AppState>,
    row: &ModelConfigRow,
    req: &Request,
) -> Result<Completion, ClassifiedError> {
    let named = |key: &str| {
        row.metadata
            .pointer(&format!("/plugin/{key}"))
            .and_then(Value::as_str)
            .ok_or_else(|| refused(format!("Model {} names no plugin {key}", row.name)))
    };
    let (package, provider, model) = (named("package")?, named("provider")?, named("model")?);
    let db = state.db().map_err(|e| refused(format!("{e:?}")))?;
    // Unbinding or disabling takes effect on the next request, mid-run too.
    let bound = ModelRegistry::new(db.clone())
        .get_bound_plugin_model(&row.name)
        .await
        .map_err(|e| refused(e.to_string()))?;
    if bound.is_none() {
        return Err(refused(format!(
            "Model {} is not bound to any lane any more, or is disabled",
            row.name
        )));
    }
    let runtime = state
        .plugins()
        .await
        .map_err(|e| refused(format!("{e:?}")))?;
    let limited;
    let req = if req.max_tokens.is_none() {
        limited = Request {
            max_tokens: row.default_max_tokens.and_then(|n| u32::try_from(n).ok()),
            ..req.clone()
        };
        &limited
    } else {
        req
    };
    let span = octipus_core::telemetry::chat("plugin", &row.model_id, false, None);
    let done = runtime
        .servers
        .complete(&runtime.svc, package, provider, model, req)
        .instrument(span.clone())
        .await;
    if done.is_err() {
        octipus_core::telemetry::fail(&span, "ClassifiedError");
    }
    done
}
