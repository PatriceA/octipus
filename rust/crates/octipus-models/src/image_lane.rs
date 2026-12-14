//! The Image generation lane (src/models/image-generation.ts): the lane's
//! primary, then its backup when the primary cannot run or fails; protection
//! levels apply (a prompt and its references are not pseudonymized, so at a
//! local-only level only a local model draws); every call is recorded
//! against the row that served it.
//!
//! What the lane asks of the rest of the install (the model registry's topic
//! rows, the session's protection level, spend budgets, the row's key, the
//! provider and the usage log) is the [`LaneHost`]; none of those services is
//! native yet, so their owner implements it.

use std::future::Future;

use serde_json::{Map, Value};

use crate::images::{ImageAspect, ImageBackend, ImageData, ImageRequest};

/// The fields of a `model_config` row the lane reads.
#[derive(Debug, Clone, Default)]
pub struct ModelRow {
    /// `model_config.name`.
    pub name: String,
    pub provider: String,
    pub model_id: String,
    /// A personal row's owner.
    pub owner_user_id: Option<String>,
    pub topics: Vec<String>,
    pub topic_roles: Option<Map<String, Value>>,
    pub metadata: Value,
    /// `model_config.id`.
    pub id: String,
    /// `supportsVision`: the model reads images.
    pub supports_vision: bool,
    /// The row's own endpoint, if any.
    pub endpoint: Option<String>,
    /// The vault entry of the row's key, if any.
    pub api_key_ref: Option<String>,
}

/// `boundTo`: a row serves a lane only when it carries it explicitly.
#[must_use]
pub fn bound_to(row: &ModelRow, lane: &str) -> bool {
    row.topics.iter().any(|t| t == lane)
        || row
            .topic_roles
            .as_ref()
            .is_some_and(|r| r.contains_key(lane))
}

/// `ImageGenerationContext`.
#[derive(Debug, Clone, Default)]
pub struct LaneContext {
    pub user_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub workspace_id: Option<String>,
    /// The agent's role (role spend budgets).
    pub role: Option<String>,
    /// The space the call runs in (a sponsored call is checked against its budgets).
    pub space_id: Option<String>,
    /// `AgentFunding`; spend budgets apply only with a user and a funding.
    pub funding: Option<String>,
    /// `Some(false)`: the account may not spend the install's hosted keys.
    pub allow_hosted: Option<bool>,
}

/// One `recordProviderUsage` call of the lane (`requestType: image_generation`).
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRecord {
    pub model: String,
    pub model_config_name: String,
    pub provider: String,
    /// `accountingMetadata.images`.
    pub images: usize,
    /// `accountingMetadata.imageCostSource`, set when the cost is known.
    pub cost_source: Option<&'static str>,
    /// `usage.reportedCost` (USD).
    pub reported_cost: Option<f64>,
    pub failed: bool,
    pub user_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub workspace_id: Option<String>,
    pub funding: Option<String>,
}

/// What `generateImageWithLane` throws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneError {
    /// `CapabilityNotConfiguredError('draw')`: nothing bound.
    NotConfigured(String),
    /// `SpendBudgetExceededError`: refused before anything was drawn.
    SpendExceeded(String),
    /// `InstallModelsDeniedError`: every row uses the install's keys.
    InstallDenied(String),
    /// Every other error.
    Failed(String),
}

impl LaneError {
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::NotConfigured(m)
            | Self::SpendExceeded(m)
            | Self::InstallDenied(m)
            | Self::Failed(m) => m,
        }
    }
}

/// `capabilityOffText('draw')`.
pub const DRAW_NOT_CONFIGURED: &str = "Image generation is not configured on this install: it needs an image generation model. An admin sets it up on the Topics page.";
const INSTALL_DENIED: &str = "This account may not use the install's models: add your own under Settings → My models, or ask an admin to allow it";

/// The services the lane reads (see the module docs).
pub trait LaneHost: Send + Sync {
    /// `getModelForTopic` and `getBackupModelForTopic('image_generation')`.
    fn topic_rows(&self) -> impl Future<Output = (Option<ModelRow>, Option<ModelRow>)> + Send;
    /// `localOnlyLevel(sessionId)`.
    fn local_only_level(&self, session_id: Option<&str>)
    -> impl Future<Output = Option<u8>> + Send;
    /// `runsLocally(row)`.
    fn runs_locally(&self, row: &ModelRow) -> impl Future<Output = bool> + Send;
    /// `checkSpend(...)`.
    ///
    /// # Errors
    /// [`LaneError::SpendExceeded`] when a budget refuses.
    fn check_spend(&self, ctx: &LaneContext) -> impl Future<Output = Result<(), LaneError>> + Send;
    /// `resolveModelKey(row, userId)`.
    ///
    /// # Errors
    /// The key could not be resolved (its message).
    fn resolve_key(
        &self,
        row: &ModelRow,
        user_id: Option<&str>,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;
    /// The provider's `generateImage`, if it has one.
    fn backend(&self, provider: &str) -> Option<ImageBackend>;
    /// `recordProviderUsage` (its failures are only logged in Node).
    fn record_usage(&self, record: UsageRecord) -> impl Future<Output = ()> + Send;
}

/// What the lane drew, and on which row.
#[derive(Debug, Clone)]
pub struct GeneratedImages {
    pub images: Vec<ImageData>,
    pub revised_prompt: Option<String>,
    pub cost: Option<f64>,
    /// `model_config.name` of the row that drew them.
    pub model: String,
}

/// The lane's rows this request may use, primary first.
pub async fn candidates<H: LaneHost>(host: &H) -> Vec<ModelRow> {
    let (primary, backup) = host.topic_rows().await;
    let mut rows: Vec<ModelRow> = Vec::new();
    for row in [primary, backup].into_iter().flatten() {
        if bound_to(&row, "image_generation") && !rows.iter().any(|r| r.name == row.name) {
            rows.push(row);
        }
    }
    rows
}

/// `imageGenerationTakesReferences`: does the bound primary take reference images?
pub async fn takes_references<H: LaneHost>(host: &H) -> bool {
    let Some(row) = candidates(host).await.into_iter().next() else {
        return false;
    };
    if let Some(v) = row.metadata.pointer("/imageGeneration/references") {
        return v == &Value::Bool(true);
    }
    let id = row.model_id.to_lowercase();
    id.contains("gpt-image")
        || id.contains("flash-image")
        || id.contains("nano-banana")
        || id.find("gemini").is_some_and(|i| id[i..].contains("image"))
}

/// List prices per image (USD, standard quality, 1024 px) where the row names none.
fn list_price(model_id: &str) -> Option<f64> {
    let id = model_id.to_lowercase();
    let gemini_image = id.find("gemini").is_some_and(|i| id[i..].contains("image"));
    let imagen_with = |w: &str| id.find("imagen-4").is_some_and(|i| id[i..].contains(w));
    [
        (id.contains("gpt-image-1-mini"), 0.011),
        (id.contains("gpt-image"), 0.042),
        (id.contains("dall-e-3"), 0.04),
        (id.contains("dall-e-2"), 0.02),
        (imagen_with("ultra"), 0.06),
        (imagen_with("fast"), 0.02),
        (id.contains("imagen"), 0.04),
        (
            gemini_image || id.contains("flash-image") || id.contains("nano-banana"),
            0.039,
        ),
    ]
    .into_iter()
    .find_map(|(hit, price)| hit.then_some(price))
}

/// `pricePerImage`: what one image on this row costs, or `None` when unknown.
pub async fn price_per_image<H: LaneHost>(host: &H, row: &ModelRow) -> Option<f64> {
    if let Some(set) = row
        .metadata
        .pointer("/pricing/perImage")
        .and_then(Value::as_f64)
    {
        return Some(set);
    }
    if host.runs_locally(row).await {
        return Some(0.0);
    }
    list_price(&row.model_id)
}

async fn record<H: LaneHost>(
    host: &H,
    row: &ModelRow,
    ctx: &LaneContext,
    images: usize,
    failed: bool,
    reported: Option<f64>,
) {
    let cost = match reported {
        Some(c) => Some(c),
        #[allow(clippy::cast_precision_loss)] // at most four images
        None => price_per_image(host, row).await.map(|p| p * images as f64),
    };
    let row_priced = row
        .metadata
        .get("pricing")
        .and_then(|p| p.get("perImage"))
        .is_some();
    let source = if reported.is_some() {
        "provider"
    } else if row_priced {
        "row pricing"
    } else {
        "list price"
    };
    host.record_usage(UsageRecord {
        model: row.model_id.clone(),
        model_config_name: row.name.clone(),
        provider: row.provider.clone(),
        images,
        cost_source: cost.map(|_| source),
        reported_cost: cost,
        failed,
        user_id: ctx.user_id.clone(),
        session_id: ctx.session_id.clone(),
        agent_id: ctx.agent_id.clone(),
        workspace_id: ctx.workspace_id.clone(),
        funding: ctx.funding.clone(),
    })
    .await;
}

/// `generateImageWithLane(prompt, { n, aspect, references }, ctx)`.
/// `egress` is the tool call's egress policy for image URLs a provider
/// answers with (see [`ImageRequest::egress`]).
///
/// # Errors
/// [`LaneError`] as Node throws it.
pub async fn generate_with_lane<H: LaneHost>(
    host: &H,
    prompt: &str,
    n: u32,
    aspect: ImageAspect,
    references: &[ImageData],
    ctx: &LaneContext,
    egress: Option<crate::images::EgressCheck<'_>>,
) -> Result<GeneratedImages, LaneError> {
    let rows = candidates(host).await;
    if rows.is_empty() {
        return Err(LaneError::NotConfigured(DRAW_NOT_CONFIGURED.into()));
    }
    let n = n.clamp(1, 4);
    // Spend budgets apply before anything is paid for.
    if ctx.user_id.is_some() && ctx.funding.is_some() {
        host.check_spend(ctx).await?;
    }
    let mut errors: Vec<String> = Vec::new();
    let mut denied = 0;
    for row in &rows {
        if ctx.allow_hosted == Some(false)
            && row.owner_user_id.is_none()
            && !host.runs_locally(row).await
        {
            denied += 1;
            errors.push(format!("{}: uses the install's keys", row.name));
            continue;
        }
        if let Some(level) = host.local_only_level(ctx.session_id.as_deref()).await
            && !host.runs_locally(row).await
        {
            errors.push(format!("{}: this conversation is at protection level {level}, which stays on local models, and {} is not local", row.name, row.name));
            continue;
        }
        let Some(backend) = host.backend(&row.provider) else {
            errors.push(format!(
                "{}: provider {} cannot generate images",
                row.name, row.provider
            ));
            continue;
        };
        let key = match host.resolve_key(row, ctx.user_id.as_deref()).await {
            Ok(k) => k,
            Err(e) => {
                errors.push(format!("{}: {e}", row.name));
                continue;
            }
        };
        let request = ImageRequest {
            model: &row.model_id,
            prompt,
            n,
            aspect,
            references,
            api_key: key.as_deref(),
            egress,
        };
        match backend.generate(&request).await {
            Ok(result) => {
                record(host, row, ctx, result.images.len(), false, result.cost).await;
                if !errors.is_empty() {
                    tracing::warn!(using = %row.name, skipped = ?errors, "Using the Image generation backup");
                }
                return Ok(GeneratedImages {
                    images: result.images,
                    revised_prompt: result.revised_prompt,
                    cost: result.cost,
                    model: row.name.clone(),
                });
            }
            Err(e) => {
                record(host, row, ctx, 0, true, None).await;
                errors.push(format!("{}: {e}", row.name));
            }
        }
    }
    if denied == rows.len() {
        return Err(LaneError::InstallDenied(INSTALL_DENIED.into()));
    }
    Err(LaneError::Failed(format!(
        "No image generation model could draw this: {}",
        errors.join("; ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_prices_follow_node_order() {
        assert_eq!(list_price("gpt-image-1-mini"), Some(0.011));
        assert_eq!(list_price("GPT-Image-1"), Some(0.042));
        assert_eq!(list_price("imagen-4.0-ultra-generate"), Some(0.06));
        assert_eq!(list_price("imagen-4.0-fast"), Some(0.02));
        assert_eq!(list_price("imagen-3.0"), Some(0.04));
        assert_eq!(list_price("gemini-2.5-flash-image"), Some(0.039));
        assert_eq!(list_price("flux-pro"), None);
    }
}
