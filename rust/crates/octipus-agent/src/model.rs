//! What the loop needs from a model: one completion per request.

use std::future::Future;

use octipus_models::{ClassifiedError, Completion, Provider, Request};

/// A chat model the agent loop and the summariser call. [`Provider`] is the
/// production implementation; tests may script one.
pub trait ChatModel: Send + Sync {
    /// One completion for `req`.
    fn complete(
        &self,
        req: &Request,
    ) -> impl Future<Output = Result<Completion, ClassifiedError>> + Send;
}

impl ChatModel for Provider {
    fn complete(
        &self,
        req: &Request,
    ) -> impl Future<Output = Result<Completion, ClassifiedError>> + Send {
        Provider::complete(self, req)
    }
}
