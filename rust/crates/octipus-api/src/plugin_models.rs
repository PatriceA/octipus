//! A completion by a plugin's model
//! (`docs/PLUGIN-PACKAGES.md#model-providers`). The caller has read the row as
//! it is now (still bound) and applied the protection rules; this end runs the
//! provider's tool.

use std::sync::Arc;

use octipus_models::registry::ModelConfigRow;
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
/// A package that does not run, or the provider's own error.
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
