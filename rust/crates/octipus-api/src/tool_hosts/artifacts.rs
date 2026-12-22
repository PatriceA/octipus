//! The `artifacts` group's services (src/tools/artifacts/index.ts) over the
//! artifact routes' own refresh, bundle and viewer plumbing.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use octipus_artifacts::repository::Artifact;
use octipus_tools::ToolContext;
use octipus_tools::artifacts::ArtifactsHost;
use serde_json::Value;
use sqlx::PgPool;

use crate::AppState;
use crate::install_host::InstallHost;
use crate::routes::artifacts as routes;

pub(crate) struct ApiArtifacts {
    pub(crate) state: Weak<AppState>,
    pub(crate) db: PgPool,
    pub(crate) host: InstallHost,
    pub(crate) bundles: PathBuf,
}

impl ApiArtifacts {
    fn state(&self) -> Result<Arc<AppState>, String> {
        self.state
            .upgrade()
            .ok_or_else(|| "server is shutting down".to_owned())
    }
}

impl ArtifactsHost for ApiArtifacts {
    fn space_write(&self, ctx: &ToolContext) -> Result<(), String> {
        // ponytail: `may_write` is `run_agent_write`; Node asks `can('write')`
        // and names the role. They agree for every role but a guest.
        match &ctx.space {
            Some(s) if !s.may_write => Err("Your role cannot write in this space".into()),
            _ => Ok(()),
        }
    }

    async fn toolbox_family(&self, tool_id: &str) -> Option<String> {
        octipus_artifacts::toolbox::family(tool_id).map(|f| f.as_str().to_owned())
    }

    async fn plugin_protection_refusal(&self, session_id: &str, server: &str) -> Option<String> {
        // An operator-configured server has no limit.
        let name = server.strip_prefix("plugin-")?;
        let state = self.state().ok()?;
        let rt = state.plugins().await.ok()?;
        let row = rt.svc.find_row(name).await.ok()??;
        let max = i64::from(rt.svc.server_spec(&row).await.ok()??.max_protection);
        let level = self
            .host
            .carried_level(Some(session_id).filter(|s| !s.is_empty()))
            .await?;
        (level > max).then(|| format!(
            "this conversation holds protection level {level} content, and this plugin is currently allowed up to level {max}. An admin can open Administration → Plugin packages → Data access (/admin/plugins?dataAccess={}) to approve a compatible level and trusted connections. Do not lower the conversation classification",
            octipus_models::js::encode_uri_component(name),
        ))
    }

    async fn refresh_source(&self, source_id: &str) -> Result<Value, String> {
        Box::pin(routes::tasks::refresh_source_now(&self.state()?, source_id)).await
    }

    fn schedule_refresh(&self, source_id: &str) {
        let (db, id) = (self.db.clone(), source_id.to_owned());
        tokio::spawn(async move {
            if let Err(err) = routes::tasks::schedule_source_refresh(&db, &id).await {
                tracing::warn!(%err, source_id = id, "artifact refresh not scheduled");
            }
        });
    }

    async fn build_bundle(
        &self,
        artifact_id: &str,
        version_id: &str,
        source: &str,
    ) -> Result<(), String> {
        octipus_artifacts::bundler::build_and_store(&self.bundles, artifact_id, version_id, source)
            .map(|_| ())
    }

    fn announce_version(&self, artifact_id: &str, version_id: &str) {
        if let Ok(state) = self.state() {
            routes::announce_version(&state, artifact_id, version_id);
        }
    }

    // ponytail: Node's lifecycle bus has no listener (see `artifact_pages`).
    fn artifact_created(&self, _: &Artifact, _: &str, _: &str) {}

    fn revoke_viewers(&self, artifact_id: &str, reason: &str) {
        if let Ok(state) = self.state() {
            routes::revoke_viewers(&state, artifact_id, reason);
        }
    }
}
