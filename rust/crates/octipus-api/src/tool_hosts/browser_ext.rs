//! The `browser-ext` group's services (src/tools/browser-ext/index.ts): the
//! Login vault, the credential masking of its diagnostics and the monitors
//! that keep a tab open.

use std::sync::Weak;

use base64::Engine as _;
use octipus_security::vault::{VaultCiphertext, VaultKeyRow};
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
        let native = state
            .native
            .as_ref()
            .ok_or("native route without a database")?;
        let keys = native.vault_keys().await.map_err(|e| format!("{e:?}"))?;
        // `redactLoginDiagnostics`: the user's Logins only (personal, and the workspace's).
        let rows: Vec<(String, Option<String>, String, String, String, i32)> = sqlx::query_as(
            "SELECT scope::text, workspace_id::text, encrypted_value, encryption_iv,
                    encryption_auth_tag, key_version
             FROM vault WHERE user_id = $1 AND credential_type::text = 'login'
               AND (scope = $2::vault_scope
                    OR ($3::uuid IS NOT NULL AND scope = 'workspace' AND workspace_id = $3::uuid))",
        )
        .bind(user_id)
        .bind(crate::routes::vault::infer_scope(user_id))
        .bind(workspace_id)
        .fetch_all(&native.db)
        .await
        .map_err(|e| e.to_string())?;
        let mut secrets = Vec::new();
        for (scope, ws, value, iv, tag, version) in rows {
            let ct = VaultCiphertext {
                encrypted_value: value,
                encryption_iv: iv,
                encryption_auth_tag: tag,
                key_version: version,
            };
            let raw = keys
                .decrypt_row(
                    VaultKeyRow {
                        scope: &scope,
                        user_id,
                        workspace_id: ws.as_deref(),
                    },
                    &ct,
                )
                .map_err(|e| e.to_string())?
                .plaintext;
            if let Ok(login) = serde_json::from_str::<Value>(&raw) {
                let field = |k: &str| {
                    login
                        .get(k)
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty())
                };
                if let (Some(name), Some(pass)) = (field("username"), field("password")) {
                    let pair =
                        base64::engine::general_purpose::STANDARD.encode(format!("{name}:{pass}"));
                    secrets.extend([name.to_owned(), pass.to_owned(), pair]);
                }
            }
            secrets.push(raw);
        }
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
