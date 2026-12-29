//! The install's services as the native tool groups ask for them
//! (a32da77c): the model registry, the system vault, the usage log and the
//! protection routing, behind one [`InstallHost`] that implements the
//! embedding client's [`EmbedHost`], the Image generation lane's
//! [`LaneHost`], the vision calls' [`VisionHost`]/[`VisionToolHost`] and the
//! browser's [`BrowserHost`].
//!
//! Built per turn ([`InstallHost::load`]): the lane's backends are
//! synchronous, so the install keys they carry are read up front.
//!
//! Not ported here (each fails closed, never open):
//! - sponsored image budgets: spaces with an applicable budget need native
//!   sponsor spend accounting;
//! - the document processor (`extractText`): text files are read as they
//!   are, any other format is refused.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use octipus_core::config::Env;
use octipus_models::content::Content;
use octipus_models::embed::{EmbedHost, EmbedUsage};
use octipus_models::image_lane::{LaneContext, LaneError, LaneHost, ModelRow, UsageRecord};
use octipus_models::images::ImageBackend;
use octipus_models::registry::{
    KeyVault, ModelConfigRow, ModelRegistry, UsageCall, resolve_model_key,
};
use octipus_models::ssrf::HopCheck;
use octipus_models::vision::{LiteLlmProxy, VisionHost, VisionUsage, default_base_url};
use octipus_models::{Funding, UsageOptions};
use octipus_security::vault::VaultKeys;
use octipus_tools::ToolContext;
use octipus_tools::browser::{BrowserHost, SavedLogin};
use octipus_tools::vision::{FetchedImage, VisionToolHost};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::protection_policy::{refusal, refusal_for};
use crate::routes::voice::speech::is_private_endpoint;

pub(crate) mod decision;

/// `SYSTEM_USAGE_USER`: the `cost_log.user_id` of an unattributed call.
const SYSTEM_USAGE_USER: &str = octipus_models::embed::SYSTEM_USAGE_USER;

/// The install's services for one turn.
#[derive(Clone)]
pub(crate) struct InstallHost {
    db: PgPool,
    registry: Arc<ModelRegistry>,
    keys: Option<Arc<VaultKeys>>,
    env: Env,
    service: HashMap<String, Value>,
    /// The install keys of the image backends (`getApiKey` per provider).
    image_keys: HashMap<&'static str, String>,
}

/// `model_config` as the lanes read it.
pub(crate) fn model_row(r: ModelConfigRow) -> ModelRow {
    ModelRow {
        topics: r.topics.unwrap_or_default(),
        topic_roles: r.topic_roles.as_object().cloned(),
        name: r.name,
        provider: r.provider,
        model_id: r.model_id,
        owner_user_id: r.owner_user_id,
        metadata: r.metadata,
        id: r.id,
        supports_vision: r.supports_vision,
        endpoint: r.endpoint,
        api_key_ref: r.api_key_ref,
    }
}

/// `AgentFunding` as a cost-log funding.
fn funding(f: Option<&str>) -> Option<Funding> {
    match f? {
        "own" => Some(Funding::Own),
        "sponsor" => Some(Funding::Sponsor),
        "install" => Some(Funding::Install),
        _ => None,
    }
}

impl InstallHost {
    /// The services over `state`'s database, settings and vault.
    ///
    /// # Errors
    /// No database, or no settings snapshot.
    pub(crate) async fn load(state: &AppState) -> Result<Self, String> {
        let native = state
            .native
            .as_ref()
            .ok_or("native route without a database")?;
        let settings = native
            .settings()
            .current()
            .await
            .ok_or("settings unavailable")?;
        // A vault that cannot be opened reads as no secret (Node logs it too).
        let keys = native.vault_keys().await.ok();
        let mut host = Self {
            db: native.db.clone(),
            registry: Arc::new(ModelRegistry::new(native.db.clone())),
            keys,
            env: native.settings().env().clone(),
            service: settings.service.clone(),
            image_keys: HashMap::new(),
        };
        for (provider, var, entry) in [
            ("openai", "OPENAI_API_KEY", "openai_api_key"),
            ("openrouter", "OPENROUTER_API_KEY", "openrouter_api_key"),
            ("gemini", "GEMINI_API_KEY", "gemini_api_key"),
        ] {
            let key = match host.env(var) {
                Some(k) => Some(k),
                None => host.system_secret(entry).await,
            };
            if let Some(k) = key {
                host.image_keys.insert(provider, k);
            }
        }
        Ok(host)
    }

    fn env(&self, name: &str) -> Option<String> {
        self.env.get(name).filter(|v| !v.is_empty()).cloned()
    }

    pub(crate) fn db(&self) -> &PgPool {
        &self.db
    }

    /// A text setting that is not empty.
    pub(crate) fn setting(&self, key: &str) -> Option<String> {
        self.service
            .get(key)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    /// A whole-number setting.
    pub(crate) fn number(&self, key: &str) -> Option<u64> {
        self.service.get(key)?.as_u64()
    }

    /// `vault.getByName('system', name)`; a failure reads as no secret.
    async fn system_secret(&self, name: &str) -> Option<String> {
        let keys = self.keys.as_ref()?;
        crate::routes::vault::get_by_name(&self.db, keys, "system", name)
            .await
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    /// `config.ollama.url`.
    fn ollama(&self) -> Option<String> {
        self.service
            .get("ollama.url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.env("OLLAMA_URL"))
            .filter(|u| !u.is_empty())
    }

    /// `config.litellm`: the Settings keys (`litellm.proxyUrl`, `.apiKey`,
    /// `.timeout`, `.maxRetries`), as the knowledge route reads them, else
    /// the legacy loader's `LITELLM_URL`/`LITELLM_API_KEY`.
    fn litellm_proxy(&self) -> Option<LiteLlmProxy> {
        let text = |key: &str| {
            self.service
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Some(LiteLlmProxy {
            url: text("litellm.proxyUrl").or_else(|| self.env("LITELLM_URL"))?,
            api_key: text("litellm.apiKey").or_else(|| self.env("LITELLM_API_KEY")),
            timeout: self
                .service
                .get("litellm.timeout")
                .and_then(Value::as_u64)
                .map_or(Duration::from_mins(2), Duration::from_millis),
            max_retries: self
                .service
                .get("litellm.maxRetries")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(3),
        })
    }

    async fn row_named(&self, name: &str) -> Option<ModelRow> {
        self.registry
            .get_model(name)
            .await
            .ok()
            .flatten()
            .map(model_row)
    }

    async fn topic(&self, topic: &str) -> Option<ModelRow> {
        self.registry
            .get_model_for_topic(topic)
            .await
            .ok()
            .flatten()
            .map(model_row)
    }

    /// The level of `content` while protection is on, `None` when it is off.
    pub(crate) async fn level_of(&self, content: &Content) -> Option<i64> {
        let on = self
            .service
            .get("modules.enabled")
            .and_then(Value::as_array)
            .is_some_and(|m| m.iter().any(|v| v.as_str() == Some("protection")));
        if !on {
            return None;
        }
        Some(crate::protection_policy::level_of(&self.db, content).await)
    }

    /// `carriedLevel(sessionId)`: [`Self::level_of`] for the session's content.
    pub(crate) async fn carried_level(&self, session_id: Option<&str>) -> Option<i64> {
        self.level_of(&Content::of_session(session_id.unwrap_or_default()))
            .await
    }

    /// `getLoginAuthorized({...context, toolId, agentId}, name, origin)`: the
    /// Login a tool (`browser`, `browser-ext`) may fill in at `origin`.
    pub(crate) async fn login_for(
        &self,
        tool_id: &str,
        ctx: &ToolContext,
        name: &str,
        origin: &str,
    ) -> Result<Option<SavedLogin>, String> {
        // `getLoginAuthorized({...context, toolId: 'browser', agentId}, name, origin)`:
        // never in a space, only a Login bound to exactly this origin.
        if ctx.in_space {
            return Ok(None);
        }
        let keys = self.keys.as_ref().ok_or("The vault is not available")?;
        let value = crate::routes::vault::get_login_authorized(
            &self.db,
            keys,
            &ctx.user_id,
            ctx.workspace_id.as_deref(),
            name,
            origin,
            tool_id,
            Some(&ctx.agent_id)
                .filter(|a| !a.is_empty())
                .map(String::as_str),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(value.and_then(|v| saved_login(&v, origin)))
    }

    /// `localOnlyLevel(content)`: the strict threshold (media and raw
    /// content are not pseudonymized).
    async fn local_only(&self, content: &Content) -> Option<i64> {
        self.level_of(content).await.filter(|l| *l >= 3)
    }

    /// `runsLocally(row, via)`: the row's data policy, an Ollama row on a
    /// private endpoint, a local engine; never a CLI agent or a `LiteLLM` detour.
    fn runs_on_premises(&self, row: &ModelRow, via: Option<&str>) -> bool {
        if matches!(row.provider.as_str(), "cli" | "plugin")
            || (via == Some("litellm") && row.provider != "litellm")
        {
            return false;
        }
        if let Some(p) = row.metadata.get("dataPolicy").filter(|p| p.is_object()) {
            return p.get("hosting").and_then(Value::as_str) == Some("local");
        }
        match row.provider.as_str() {
            "ollama" => row
                .endpoint
                .clone()
                .filter(|e| !e.is_empty())
                .or_else(|| self.ollama())
                .is_some_and(|e| is_private_endpoint(&e)),
            "local-audio" | "local-engine" => true,
            _ => false,
        }
    }

    /// `assertMayLeave(row, content, via)`.
    async fn may_leave(
        &self,
        row: &ModelRow,
        content: &Content,
        via: Option<&str>,
    ) -> Result<(), String> {
        let Some(level) = self.local_only(content).await else {
            return Ok(());
        };
        if self.runs_on_premises(row, via) {
            return Ok(());
        }
        Err(refusal_for(
            content,
            level,
            &format!("{} is not a local model", row.model_id),
        ))
    }

    /// [`Self::may_leave`] for an embedding by `row`.
    pub(crate) async fn may_embed(&self, row: &ModelRow, content: &Content) -> Result<(), String> {
        self.may_leave(row, content, Some(&row.provider)).await
    }

    /// [`Self::may_leave`] for a call the `LiteLLM` proxy makes: where the
    /// proxy sends it is not known, so only its own local rows stay in.
    pub(crate) async fn may_leave_via_proxy(
        &self,
        row: &ModelRow,
        content: &Content,
    ) -> Result<(), String> {
        self.may_leave(row, content, Some("litellm")).await
    }

    /// `logUsageWithCost`; a failure is logged, never raised.
    async fn log(&self, call: &UsageCall<'_>, options: UsageOptions) {
        if let Err(err) = self.registry.log_usage_with_cost(call, options).await {
            tracing::error!(%err, model = call.model_name, "Usage persistence failed");
        }
    }
}

impl KeyVault for InstallHost {
    async fn get_by_name(&self, owner: &str, name: &str) -> Result<Option<String>, String> {
        let keys = self.keys.as_ref().ok_or("vault unavailable")?;
        crate::routes::vault::get_by_name(&self.db, keys, owner, name)
            .await
            .map_err(|e| e.to_string())
    }
}

impl EmbedHost for InstallHost {
    fn local_engine(&self) -> Result<Arc<octipus_models::local_engine::LocalEngine>, String> {
        Ok(crate::routes::local_engine::supervisor())
    }

    async fn topic_row(&self, topic: &str) -> Option<ModelRow> {
        self.topic(topic).await
    }
    async fn row(&self, name: &str) -> Option<ModelRow> {
        self.row_named(name).await
    }
    async fn row_by_model_id(&self, model_id: &str) -> Option<ModelRow> {
        self.registry
            .get_model_by_model_id(model_id, None)
            .await
            .ok()
            .flatten()
            .map(model_row)
    }
    async fn assert_may_leave(
        &self,
        row: &ModelRow,
        content: &Content,
        via: &str,
    ) -> Result<(), String> {
        self.may_leave(row, content, Some(via)).await
    }
    async fn secret(&self, name: &str) -> Option<String> {
        self.system_secret(name).await
    }
    fn env(&self, name: &str) -> Option<String> {
        Self::env(self, name)
    }
    fn ollama_url(&self) -> Option<String> {
        self.ollama()
    }
    fn litellm(&self) -> Option<LiteLlmProxy> {
        self.litellm_proxy()
    }
    async fn record_usage(&self, u: EmbedUsage) {
        let call = UsageCall {
            user_id: &u.user_id,
            model_name: &u.model_name,
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            provider: Some(&u.provider),
            lookup_by_model_id: u.lookup_by_model_id,
        };
        self.log(&call, u.options).await;
    }
}

impl LaneHost for InstallHost {
    async fn topic_rows(&self) -> (Option<ModelRow>, Option<ModelRow>) {
        let backup = self
            .registry
            .get_backup_model_for_topic("image_generation")
            .await
            .ok()
            .flatten()
            .map(model_row);
        (self.topic("image_generation").await, backup)
    }
    async fn local_only_level(&self, session_id: Option<&str>) -> Option<u8> {
        self.local_only(&Content::of_session(session_id.unwrap_or_default()))
            .await
            .and_then(|l| u8::try_from(l).ok())
    }
    async fn runs_locally(&self, row: &ModelRow) -> bool {
        self.runs_on_premises(row, None)
    }
    async fn check_spend(&self, ctx: &LaneContext) -> Result<(), LaneError> {
        let (Some(user), Some(funding)) = (ctx.user_id.as_deref(), ctx.funding.as_deref()) else {
            return Ok(());
        };
        if !crate::pipeline::workspace::is_uuid(user) {
            return Ok(());
        }
        if funding == "sponsor" {
            let Some(space) = ctx
                .space_id
                .as_deref()
                .filter(|id| crate::pipeline::workspace::is_uuid(id))
            else {
                return Err(LaneError::SpendExceeded(
                    "A sponsored invocation needs its space".into(),
                ));
            };
            let budgeted = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM spend_budgets WHERE scope_ref = lower($1)
                   AND scope_kind IN ('space', 'space_member'))",
            )
            .bind(space)
            .fetch_one(&self.db)
            .await
            .unwrap_or(true);
            return if budgeted {
                Err(LaneError::SpendExceeded(
                    "Image generation under a sponsored spend budget is unavailable".into(),
                ))
            } else {
                Ok(())
            };
        }
        let refusal = crate::routes::plugin_host::check_spend_for_role(
            &self.db,
            user,
            ctx.workspace_id.as_deref(),
            ctx.session_id.as_deref(),
            ctx.role.as_deref(),
        )
        .await
        .map_err(|error| {
            tracing::warn!(?error, "Could not check the image spend budget");
            LaneError::SpendExceeded("Could not check the image spend budget".into())
        })?;
        refusal.map_or(Ok(()), |message| Err(LaneError::SpendExceeded(message)))
    }
    async fn resolve_key(
        &self,
        row: &ModelRow,
        user_id: Option<&str>,
    ) -> Result<Option<String>, String> {
        let config = self
            .registry
            .get_model_any_state(&row.name)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Model \"{}\" not found", row.name))?;
        resolve_model_key(self, &config, user_id, None)
            .await
            .map_err(|e| e.to_string())
    }
    fn backend(&self, provider: &str) -> Option<ImageBackend> {
        let key = |p: &str| self.image_keys.get(p).cloned();
        let base = |p: &str| default_base_url(p, |n| Self::env(self, n));
        match provider {
            "openai" => Some(ImageBackend::openai(&base("openai")?, key("openai"))),
            "openrouter" => Some(ImageBackend::openrouter(
                &base("openrouter")?,
                key("openrouter"),
            )),
            "gemini" => Some(ImageBackend::gemini(
                "https://generativelanguage.googleapis.com/v1beta/models",
                key("gemini"),
            )),
            "litellm" => self
                .litellm_proxy()
                .map(|p| ImageBackend::litellm(&p.url, p.api_key)),
            _ => None,
        }
    }
    async fn record_usage(&self, r: UsageRecord) {
        let mut meta = Map::new();
        meta.insert("images".into(), r.images.into());
        if let Some(s) = r.cost_source {
            meta.insert("imageCostSource".into(), s.into());
        }
        let user = r.user_id.as_deref().unwrap_or(SYSTEM_USAGE_USER);
        let call = UsageCall {
            user_id: user,
            model_name: &r.model_config_name,
            input_tokens: 0,
            output_tokens: 0,
            provider: Some(&r.provider),
            lookup_by_model_id: false,
        };
        let options = UsageOptions {
            session_id: r.session_id,
            agent_id: r.agent_id,
            request_type: Some("image_generation".into()),
            metadata: Some(meta),
            reported_cost: r.reported_cost.map(|c| json!(c)),
            workspace_id: r.workspace_id,
            funding: funding(r.funding.as_deref()),
            ..UsageOptions::default()
        };
        self.log(&call, options).await;
    }
}

impl VisionHost for InstallHost {
    async fn topic_row(&self, lane: &str) -> Option<ModelRow> {
        self.topic(lane).await
    }
    async fn default_row(&self) -> Option<ModelRow> {
        self.registry
            .get_default_model()
            .await
            .ok()
            .flatten()
            .map(model_row)
    }
    async fn local_row_instead(
        &self,
        row: &ModelRow,
        session_id: Option<&str>,
        user_id: Option<&str>,
    ) -> Result<Option<ModelRow>, String> {
        let content = Content::of_session(session_id.unwrap_or_default());
        let Some(level) = self.local_only(&content).await else {
            return Ok(None);
        };
        if self.runs_on_premises(row, None) {
            return Ok(None);
        }
        let mut rows = if self
            .registry
            .may_use_install_models(user_id)
            .await
            .map_err(|e| e.to_string())?
        {
            self.registry.get_all_models().await
        } else if let Some(user) = user_id {
            self.registry.get_personal_models(user).await
        } else {
            Ok(Vec::new())
        }
        .map_err(|e| e.to_string())?;
        crate::protection_policy::Policy::read(|key| self.service.get(key).cloned())
            .sort(&mut rows);
        rows.into_iter()
            .filter(|r| {
                r.is_enabled && r.supports_vision && !r.model_id.to_lowercase().contains("embed")
            })
            .map(model_row)
            .find(|r| self.runs_on_premises(r, None))
            .map(Some)
            .ok_or_else(|| refusal(level, "no local model that reads images is set up"))
    }
    async fn assert_may_leave(
        &self,
        row: &ModelRow,
        session_id: Option<&str>,
    ) -> Result<(), String> {
        self.may_leave(
            row,
            &Content::of_session(session_id.unwrap_or_default()),
            None,
        )
        .await
    }
    async fn secret(&self, name: &str) -> Option<String> {
        self.system_secret(name).await
    }
    fn env(&self, name: &str) -> Option<String> {
        Self::env(self, name)
    }
    fn ollama_url(&self) -> Option<String> {
        self.ollama()
    }
    fn litellm(&self) -> LiteLlmProxy {
        self.litellm_proxy().unwrap_or(LiteLlmProxy {
            url: String::new(),
            api_key: None,
            timeout: Duration::from_mins(2),
            max_retries: 3,
        })
    }
    async fn record_usage(&self, r: VisionUsage) {
        let user = r.user_id.as_deref().unwrap_or(SYSTEM_USAGE_USER);
        let call = UsageCall {
            user_id: user,
            model_name: &r.model_config_name,
            input_tokens: r.usage.input_tokens,
            output_tokens: r.usage.output_tokens,
            provider: Some(&r.provider),
            lookup_by_model_id: false,
        };
        let mut meta = Map::new();
        meta.insert("mimeType".into(), r.mime_type.into());
        meta.insert("actualModel".into(), r.response_model.into());
        if let Some(id) = r.request_id {
            meta.insert("requestId".into(), id.into());
        }
        let options = UsageOptions {
            session_id: r.session_id,
            agent_id: r.agent_id,
            request_type: Some("vision".into()),
            metadata: Some(meta),
            cached_input_tokens: r.usage.cache_read_tokens,
            cache_creation_tokens: Some(r.usage.cache_creation_tokens),
            reported_cost: r.usage.reported_cost.map(|c| json!(c)),
            usage_available: Some(r.usage.available),
            workspace_id: r.workspace_id,
            funding: funding(r.funding.as_deref()),
        };
        self.log(&call, options).await;
    }
}

impl VisionToolHost for InstallHost {
    async fn agent_row(&self, model_name: &str) -> Option<ModelRow> {
        self.row_named(model_name).await
    }
    fn image_input(&self) -> Option<String> {
        self.service
            .get("media.imageInput")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
    async fn fetch_image(
        &self,
        url: &str,
        max: u64,
        egress: &HopCheck<'_>,
    ) -> Result<FetchedImage, String> {
        let req = octipus_models::ssrf::Request {
            method: "GET".into(),
            headers: vec![("accept".into(), "image/*".into())],
            body: None,
        };
        let mut res = octipus_models::ssrf::fetch_guarded_response_with(
            url,
            &req,
            5,
            &octipus_models::ssrf::system_resolve,
            octipus_models::ssrf::is_private_ip,
            egress,
        )
        .await?;
        let status = res.status().as_u16();
        let declared_length = res
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .map_or(0.0, |v| v.trim().parse::<f64>().unwrap_or(f64::NAN));
        #[allow(clippy::cast_precision_loss)] // byte caps far below 2^53
        let too_big = |n: f64| n > max as f64;
        if !res.status().is_success() || too_big(declared_length) {
            return Ok(FetchedImage {
                status,
                declared_length,
                body: None,
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > max {
                break;
            }
        }
        Ok(FetchedImage {
            status,
            declared_length,
            body: Some(body),
        })
    }
    async fn extract_text(
        &self,
        path: &str,
        mime_type: &str,
        name: &str,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        let level = self.carried_level(Some(&ctx.session_id)).await;
        crate::routes::documents_worker::text_for_turn(
            self,
            std::path::Path::new(path),
            mime_type,
            name,
            &ctx.user_id,
            level,
        )
        .await
    }
}

impl BrowserHost for InstallHost {
    async fn resolve(&self, host: String) -> io::Result<Vec<IpAddr>> {
        octipus_models::ssrf::system_resolve(host).await
    }
    async fn login(
        &self,
        ctx: &ToolContext,
        name: &str,
        origin: &str,
    ) -> Result<Option<SavedLogin>, String> {
        self.login_for("browser", ctx, name, origin).await
    }
    async fn decision_model_bound(&self) -> bool {
        self.decision_bound().await
    }
    async fn decide_page_state(
        &self,
        ctx: &ToolContext,
        state: Value,
        questions: Value,
    ) -> Option<Value> {
        let questions = questions.as_object().cloned()?;
        let page = Content::of_session(&ctx.session_id);
        self.decide(decision::BROWSER, &page, state, questions)
            .await
            .map(Value::Object)
    }
}

/// `parseLoginRecord`, kept only when bound to `origin`.
fn saved_login(value: &str, origin: &str) -> Option<SavedLogin> {
    let v: Value = serde_json::from_str(value).ok()?;
    let field = |k: &str| v.get(k).and_then(Value::as_str);
    (field("origin") == Some(origin)).then_some(())?;
    Some(SavedLogin {
        username: field("username")?.to_owned(),
        password: field("password")?.to_owned(),
    })
}

#[cfg(test)]
#[path = "install_host_login_tests.rs"]
mod login_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_login_is_kept_only_for_its_own_origin() {
        let v = r#"{"version":1,"origin":"https://a.example","username":"u","password":"p"}"#;
        let l = saved_login(v, "https://a.example").unwrap();
        assert_eq!((l.username.as_str(), l.password.as_str()), ("u", "p"));
        assert!(saved_login(v, "https://b.example").is_none());
        assert!(saved_login("not json", "https://a.example").is_none());
    }

    #[test]
    fn refusal_names_the_level_like_node() {
        assert!(refusal(3, "m is not a local model").starts_with(
            "This conversation holds confidential content (protection level 3), which stays on local models, and m is not a local model. Set one up on the Models page"
        ));
        assert_eq!(funding(Some("install")), Some(Funding::Install));
        assert_eq!(funding(Some("x")), None);
    }
}
