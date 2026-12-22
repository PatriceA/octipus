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
    // ponytail: litellm reads its URL from the `litellm.proxyUrl` setting, else
    // `LITELLM_URL`; its key (a vault secret) is `LITELLM_API_KEY` only, and a
    // bare ollama row reads `OLLAMA_URL` from the environment, and
    // vertex (a service account in the server's vault) is refused; run those
    // through `/api/evaluations/eval/run`.
    async fn provider(&self, row: &ModelConfigRow) -> Result<Provider, String> {
        let env = |v: &str| std::env::var(v).ok().filter(|s| !s.is_empty());
        let endpoint = row.endpoint.as_deref().filter(|e| !e.is_empty());
        let custom = match row.provider.as_str() {
            "custom-openai" => Some(Dialect::OpenAi),
            "custom-anthropic" => Some(Dialect::Anthropic),
            "custom-gemini" => Some(Dialect::Gemini),
            _ => None,
        };
        if row.provider == "litellm" {
            let stored: Option<String> = sqlx::query_scalar(
                "SELECT value FROM settings WHERE key = 'litellm.proxyUrl' AND value <> ''",
            )
            .fetch_optional(&self.db)
            .await
            .map_err(|e| e.to_string())?;
            let base = stored
                .or_else(|| env("LITELLM_URL"))
                .ok_or("litellm.proxyUrl is not set (setting or LITELLM_URL)")?;
            let base = base.trim_end_matches('/');
            let base = if base.ends_with("/v1") {
                base.into()
            } else {
                format!("{base}/v1")
            };
            return Provider::new("litellm", Dialect::OpenAi, base, env("LITELLM_API_KEY"))
                .map_err(|e| e.to_string());
        }
        if row.provider == "vertex" {
            return Err("The vertex provider needs the server's vault; run this eval through /api/evaluations/eval/run.".into());
        }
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
            let base = match (row.provider.as_str(), endpoint) {
                (_, Some(url)) => url.to_owned(),
                ("ollama", None) => env("OLLAMA_URL").ok_or("Ollama URL not configured")?,
                _ => default.to_owned(),
            };
            (d, base)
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

    /// A vendor CLI row: one tool-less completion (`cli_agent::complete`) on
    /// the binary found on `PATH`.
    async fn cli_complete(&self, row: &ModelConfigRow, ask: &Ask<'_>) -> Result<Reply, String> {
        use octipus_tools::cli_agent::complete as one_shot;
        let tool = octipus_tools::cli_agent::worker::cli_tool_for(&row.model_id)
            .ok_or_else(|| format!("No CLI tool found for model \"{}\"", row.model_id))?;
        let binary = crate::routes::onboarding::summary::cli_binary_in(tool.name, None, None)
            .ok_or_else(|| format!("CLI tool \"{}\" is not installed on this system", tool.name))?;
        let process: Vec<(String, String)> = std::env::vars().collect();
        let tmp = std::env::temp_dir();
        let a = one_shot::complete(one_shot::OneShot {
            tool,
            binary: &binary,
            prompt: one_shot::build_prompt(Some(ask.system), ask.user),
            allow_cli_tools: false,
            inherit_api_keys: row.metadata.pointer("/cliAgent/inheritApiKeys")
                == Some(&serde_json::Value::Bool(true)),
            owner: None,
            // ponytail: no vault here, so z.ai GLM / Kimi rows run without
            // their account env; run those through /api/evaluations instead.
            provider_env: Vec::new(),
            process_env: &process,
            tmp_dir: &tmp,
            workspace_root: &tmp,
            timeout: one_shot::COMPLETION_TIMEOUT,
        })
        .await?;
        Ok(Reply {
            content: a.content,
            input_tokens: a.input_tokens,
            output_tokens: a.output_tokens,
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
            if row.provider == "cli" {
                return self.cli_complete(&row, &ask).await;
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn non_preset_rows_are_built_or_refused_plainly() {
        let install = Install {
            db: PgPool::connect_lazy("postgres://x@127.0.0.1/x").unwrap(),
            keys: None,
        };
        let mut gemini = crate::agent_host::raw_row("custom-gemini", "m");
        gemini.endpoint = Some("https://example.com".into());
        assert_eq!(
            install.provider(&gemini).await.unwrap().name(),
            "custom-gemini"
        );
        let vertex = crate::agent_host::raw_row("vertex", "m");
        assert!(
            install
                .provider(&vertex)
                .await
                .err()
                .unwrap()
                .contains("vault")
        );
    }
}
