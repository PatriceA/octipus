//! The `browser-ext` group's services (src/tools/browser-ext/index.ts): the
//! Login vault, the credential masking of its diagnostics and the monitors
//! that keep a tab open.

use std::sync::Weak;

use base64::Engine as _;
use octipus_core::config::{Config, Env};
use octipus_security::vault::{VaultCiphertext, VaultKeyRow};
use octipus_tools::ToolContext;
use octipus_tools::browser::SavedLogin;
use octipus_tools::browser_ext::BrowserExtHost;
use octipus_tools::credential_redaction::redact_credential_data;
use octipus_tools::own_address::OwnAddresses;
use serde_json::Value;
use sqlx::PgPool;

use crate::AppState;
use crate::install_host::InstallHost;
use crate::pipeline::settings::Settings;

pub(crate) struct ApiBrowserExt {
    pub(crate) host: InstallHost,
    pub(crate) state: Weak<AppState>,
    pub(crate) db: PgPool,
}

/// Where this install is used: the port it listens on and every address and
/// origin it is configured with.
fn addresses(settings: &Settings, env: &Env) -> OwnAddresses {
    let set = &settings.service;
    let published = |key: &str| env.get(key).and_then(|port| port.parse().ok());
    let ports = [
        set.get("api.port")
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .and_then(|port| u16::try_from(port).ok()),
        // What it listens on, with the defaults of the server.
        Config::from_env_requiring(env, &[])
            .ok()
            .map(|config| config.api.port),
        // Where docker-compose.yml publishes that port.
        published("OCTIPUS_API_PORT"),
        published("OCTIPUS_WEB_PORT"),
        // The development server of the web app.
        published("WEB_PORT"),
    ];
    let text = |key: &str| set.get(key).and_then(Value::as_str);
    OwnAddresses::new(
        ports.into_iter().flatten().collect(),
        [
            text("oauth.publicUrl"),
            text("voice.publicUrl"),
            env.get("PUBLIC_URL").map(String::as_str),
        ]
        .into_iter()
        .flatten()
        // The origins the web app may be served from.
        .chain(settings.cors_origins.iter().map(String::as_str)),
    )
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

    async fn own_addresses(&self) -> Result<OwnAddresses, String> {
        let state = self.state.upgrade().ok_or("server is shutting down")?;
        let native = state
            .native
            .as_ref()
            .ok_or("native route without a database")?;
        let settings = native
            .settings()
            .current()
            .await
            .ok_or("Settings unavailable")?;
        Ok(addresses(&settings, native.settings().env()))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_configured_address_is_an_own_one() {
        let rows = [
            ("api.port", "4005", "number"),
            ("oauth.publicUrl", "https://octi.example.com", "string"),
            (
                "voice.publicUrl",
                "https://calls.example.com:8443",
                "string",
            ),
            ("api.corsOrigins", r#"["https://web.example.com"]"#, "json"),
        ]
        .map(|(k, v, t)| (k.to_owned(), v.to_owned(), t.to_owned()));
        let env = Env::from([
            ("API_PORT".to_owned(), "4006".to_owned()),
            ("OCTIPUS_API_PORT".to_owned(), "4015".to_owned()),
            ("OCTIPUS_WEB_PORT".to_owned(), "4017".to_owned()),
            (
                "PUBLIC_URL".to_owned(),
                "https://old.example.com".to_owned(),
            ),
        ]);
        let own = addresses(&Settings::resolve(&rows, &env), &env);
        for url in [
            "http://localhost:4005/",
            "http://127.0.0.1:4006/",
            "http://localhost:4015/",
            "http://localhost:4017/",
            "https://octi.example.com/chat",
            "https://calls.example.com:8443/",
            "https://web.example.com/",
            "https://old.example.com/",
        ] {
            assert!(own.holds(url), "{url}");
        }
        assert!(!own.holds("https://example.com/"));

        // Nothing configured: still the port it listens on by default.
        let env = Env::default();
        let own = addresses(&Settings::resolve(&[], &env), &env);
        assert!(own.holds("http://localhost:3000/"));
    }
}
