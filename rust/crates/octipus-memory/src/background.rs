//! The model call the extractor and the judge make: the model bound to the
//! `background` topic, asked through `getLiteLLMClient().complete` with
//! `requestType: 'memory_extraction'`, temperature 0 and JSON mode.
//!
//! Sending the call (provider, breaker, the `cost_log` row Node stamps
//! `install`) is the caller's: Rust has no one-shot client over the registry
//! yet, so the caller passes a closure or a [`crate::judge::JudgeModels`].

use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::{Message, Request};
use serde_json::json;
use sqlx::PgPool;

/// `requestType` of every memory model call (an install-topic call, D13).
pub const REQUEST_TYPE: &str = "memory_extraction";

/// One background completion as Node's `complete({...})` options carry it.
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundCall {
    /// `modelConfigName`: the exact registry row.
    pub model_config_name: String,
    /// `requestType` ([`REQUEST_TYPE`]).
    pub request_type: &'static str,
    /// `model`, system + user messages, `temperature: 0`, `maxTokens`,
    /// `responseFormat: { type: 'json_object' }`, `userId`.
    pub request: Request,
}

impl BackgroundCall {
    /// The call for `model` with a system prompt and one user message.
    #[must_use]
    pub fn new(
        model: &ModelConfigRow,
        system: String,
        user: String,
        max_tokens: u32,
        user_id: &str,
    ) -> Self {
        Self {
            model_config_name: model.name.clone(),
            request_type: REQUEST_TYPE,
            request: Request {
                model: model.model_id.clone(),
                messages: vec![Message::system(system), Message::user(user)],
                max_tokens: Some(max_tokens),
                temperature: Some(0.0),
                response_format: Some(json!({ "type": "json_object" })),
                user_id: Some(user_id.to_owned()),
                ..Request::default()
            },
        }
    }
}

/// `getModelRegistry().getModelForTopic(topic)` for `background` or `embedding`.
///
/// # Errors
/// A failed registry read.
pub async fn model_for(db: &PgPool, topic: &str) -> Result<Option<ModelConfigRow>, sqlx::Error> {
    ModelRegistry::new(db.clone())
        .get_model_for_topic(topic)
        .await
}
