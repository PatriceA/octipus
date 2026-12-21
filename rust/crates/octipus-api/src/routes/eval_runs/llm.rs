//! The model calls of unit mode (src/eval/runner.ts): `getDefaultModel`, the
//! reply `runTestUnit` asks for, and `createGraderFn`'s grader call, through
//! the install's model registry with install keys only (`funding: 'install'`).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use octipus_models::registry::{
    KeyVault, ModelConfigRow, ModelRegistry, provider_api_key, resolve_model_key,
};
use octipus_models::{CustomEndpoint, Dialect, Message, Provider, Request};
use octipus_security::vault::VaultKeys;
use serde_json::json;
use sqlx::PgPool;

pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a completion gave the runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    pub content: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// One completion: `(model, system, user, temperature, maxTokens, json)`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Ask<'a> {
    pub model: &'a str,
    pub system: &'a str,
    pub user: &'a str,
    pub temperature: f64,
    pub max_tokens: u32,
    /// `responseFormat: { type: 'json_object' }` (the grader).
    pub json: bool,
}

/// The install's models as unit mode uses them.
pub(crate) trait Llm: Send + Sync {
    /// `getDefaultModel`: the default model's id, else the first enabled one.
    fn default_model(&self) -> BoxFut<'_, Result<String, String>>;
    /// `client.complete(...)`; `Err` is the thrown message.
    fn complete<'a>(&'a self, ask: Ask<'a>) -> BoxFut<'a, Result<Reply, String>>;
}

/// `getDefaultModel`'s error.
pub(crate) const NO_MODELS: &str = "No enabled models configured in the database. Register a model (and set one as default) before running evals.";

/// The registry and the system vault of one database.
pub(crate) struct Install {
    db: PgPool,
    keys: Option<Arc<VaultKeys>>,
}

impl Install {
    /// The install at `url`, its vault keyed by `MASTER_KEY` when set.
    ///
    /// # Errors
    /// The connection error.
    pub(crate) async fn connect(url: &str) -> Result<Self, String> {
        let db = PgPool::connect(url).await.map_err(|e| e.to_string())?;
        // ponytail: no MASTER_KEY means env-only keys (Node's initializeVault
        // exits 2 instead); install rows with a vault key then fail per call.
        let master = std::env::var("MASTER_KEY").unwrap_or_default();
        let keys = tokio::task::spawn_blocking(move || VaultKeys::new(&master))
            .await
            .ok()
            .and_then(Result::ok)
            .map(Arc::new);
        Ok(Self { db, keys })
    }

    async fn row(&self, model: &str) -> Result<ModelConfigRow, String> {
        let registry = ModelRegistry::new(self.db.clone());
        if let Some(row) = registry
            .get_model_by_model_id(model, None)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(row);
        }
        registry
            .get_model(model)
            .await
            .map_err(|e| e.to_string())?
            .filter(|r| r.owner_user_id.is_none())
            .ok_or_else(|| format!("Model \"{model}\" is not registered"))
    }

    /// The row's provider with its install key (`resolveModelKey`, then the
    /// provider's env or vault key).
    async fn provider(&self, row: &ModelConfigRow) -> Result<Provider, String> {
        let endpoint = row.endpoint.as_deref().filter(|e| !e.is_empty());
        let custom = match row.provider.as_str() {
            "custom-openai" => Some(Dialect::OpenAi),
            "custom-anthropic" => Some(Dialect::Anthropic),
            _ => None,
        };
        let (dialect, base) = if let Some(d) = custom {
            let url =
                endpoint.ok_or_else(|| format!("Model \"{}\" has no endpoint URL.", row.name))?;
            (d, url.to_owned())
        } else {
            let (d, default) = Provider::preset(&row.provider).ok_or_else(|| {
                format!(
                    "The {} provider cannot run an eval completion in this process yet.",
                    row.provider
                )
            })?;
            (d, endpoint.unwrap_or(default).to_owned())
        };
        let key = resolve_model_key(self, row, None, None)
            .await
            .map_err(|e| e.to_string())?;
        let key = if custom.is_some() {
            key
        } else {
            provider_api_key(self, &row.provider, key, |v| std::env::var(v).ok()).await
        };
        let p =
            Provider::new(row.provider.clone(), dialect, base, key).map_err(|e| e.to_string())?;
        Ok(match (custom, row.metadata.get("customProvider")) {
            (Some(_), Some(c)) => p.with_custom(CustomEndpoint::from_metadata(c)),
            _ => p,
        })
    }
}

impl KeyVault for Install {
    async fn get_by_name(&self, owner: &str, name: &str) -> Result<Option<String>, String> {
        let keys = self.keys.as_ref().ok_or("Vault not initialized")?;
        crate::routes::vault::get_by_name(&self.db, keys, owner, name)
            .await
            .map_err(|e| format!("{e:?}"))
    }
}

impl Llm for Install {
    fn default_model(&self) -> BoxFut<'_, Result<String, String>> {
        Box::pin(async move {
            let registry = ModelRegistry::new(self.db.clone());
            // A database failure falls through to the explicit error, as in Node.
            if let Ok(Some(row)) = registry.get_default_model().await
                && !row.model_id.is_empty()
            {
                return Ok(row.model_id);
            }
            match registry.get_all_models().await {
                Ok(rows) if !rows.is_empty() => Ok(rows[0].model_id.clone()),
                _ => Err(NO_MODELS.into()),
            }
        })
    }

    fn complete<'a>(&'a self, ask: Ask<'a>) -> BoxFut<'a, Result<Reply, String>> {
        Box::pin(async move {
            let row = self.row(ask.model).await?;
            let provider = self.provider(&row).await?;
            let req = Request {
                model: row.model_id.clone(),
                messages: vec![Message::system(ask.system), Message::user(ask.user)],
                temperature: Some(ask.temperature),
                max_tokens: Some(ask.max_tokens),
                response_format: ask.json.then(|| json!({ "type": "json_object" })),
                ..Request::default()
            };
            let done = provider.complete(&req).await.map_err(|e| e.to_string())?;
            Ok(Reply {
                content: done.content,
                input_tokens: done.usage.input_tokens,
                output_tokens: done.usage.output_tokens,
            })
        })
    }
}
