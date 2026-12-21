//! The `browser-ext` group's services (src/tools/browser-ext/index.ts): the
//! Login vault, the credential masking of its diagnostics and the monitors
//! that keep a tab open.

use std::sync::Weak;

use octipus_tools::ToolContext;
use octipus_tools::browser::SavedLogin;
use octipus_tools::browser_ext::BrowserExtHost;
use octipus_tools::credential_redaction::redact_credential_data;
use serde_json::Value;
use sqlx::PgPool;

use crate::AppState;
use crate::install_host::InstallHost;

pub(crate) struct ApiBrowserExt {
    pub(crate) host: InstallHost,
    pub(crate) state: Weak<AppState>,
    pub(crate) db: PgPool,
}

impl BrowserExtHost for ApiBrowserExt {
    async fn login(
        &self,
        ctx: &ToolContext,
        name: &str,
        origin: &str,
    ) -> Result<Option<SavedLogin>, String> {
        self.host.login_for("browser-ext", ctx, name, origin).await
    }

    async fn redact_login_diagnostics(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
        data: Value,
    ) -> Result<Value, String> {
        let state = self.state.upgrade().ok_or("server is shutting down")?;
        // ponytail: also masks the user's other vault values (a superset of the Logins Node masks).
        let secrets = crate::routes::agents_views::vault_values(&state, user_id, workspace_id)
            .await
            .map_err(|e| format!("{e:?}"))?;
        Ok(redact_credential_data(&data, &secrets))
    }

    async fn retained_tab(&self, tab_id: i64) -> Result<bool, String> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM monitors
               WHERE status IN ('armed','paused','ready','delivering','blocked')
                 AND source->>'kind' = 'browser' AND source->'tabId' = to_jsonb($1::int8))",
        )
        .bind(tab_id)
        .fetch_one(&self.db)
        .await
        .map_err(|e| e.to_string())
    }
}
