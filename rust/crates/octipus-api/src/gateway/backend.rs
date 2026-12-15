//! What the socket layer asks outside itself: credentials, the connection's
//! workspace, artifact access and live limits. [`PgBackend`] answers from the
//! database and settings snapshot the native routes use.

use std::net::IpAddr;
use std::sync::{Arc, Weak};

use axum::http::HeaderMap;
use serde_json::Value;

use super::BoxFut;
use crate::AppState;
use crate::pipeline::auth::{SessionConfig, validate_api_token, validate_session};
use crate::pipeline::client_ip::{client_ip, parse_trusted};

/// A user a credential stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthUser {
    pub id: String,
    pub is_admin: bool,
    /// The API token's scopes (empty for a session).
    pub scopes: Vec<String>,
}

/// `Err` is a failure (Node: an exception), answered `Internal auth error`
/// or `INTERNAL_ERROR`; `Ok(None)`/`Ok(false)` is a refusal.
pub trait GatewayBackend: Send + Sync {
    /// `SessionManager.validate`.
    fn validate_session<'a>(
        &'a self,
        token: &'a str,
    ) -> BoxFut<'a, Result<Option<AuthUser>, String>>;
    /// `ApiTokenManager.validate` plus the user's admin flag.
    fn validate_api_token<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFut<'a, Result<Option<AuthUser>, String>>;
    /// `isModuleOn('artifacts')`.
    fn artifacts_module_on(&self) -> BoxFut<'_, Result<bool, String>>;
    /// `authorizeArtifactViewerToken`: the token's `exp` (Unix seconds).
    fn authorize_artifact_viewer<'a>(
        &'a self,
        token: &'a str,
        artifact_id: &'a str,
    ) -> BoxFut<'a, Result<Option<i64>, String>>;
    /// `resolveConnectionWorkspace`: the `?workspace=` hint (id or slug of a
    /// workspace the user owns) or the user's default; `None`: unknown.
    fn resolve_workspace<'a>(
        &'a self,
        user_id: &'a str,
        hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, String>>;
    /// `userMayReadArtifact` for a uuid `artifact_id`.
    fn may_read_artifact<'a>(
        &'a self,
        user_id: &'a str,
        artifact_id: &'a str,
    ) -> BoxFut<'a, Result<bool, String>>;
    /// `gateway.maxConnectionsPerUser`, read per sign-in.
    fn max_connections_per_user(&self) -> BoxFut<'_, usize>;
    /// The client address of an upgrade request (`clientIp`).
    fn client_ip<'a>(&'a self, headers: &'a HeaderMap, peer: Option<IpAddr>) -> BoxFut<'a, String>;
    /// Whether this upgrade stays with Node: no settings snapshot yet, or an
    /// artifact host is configured (whose routing is Node's, as in the
    /// pipeline).
    fn hand_to_node(&self) -> BoxFut<'_, bool>;
    /// `MASTER_KEY` (the browser bridge's legacy credential).
    fn master_key(&self) -> Option<String>;
}

/// The default of `gateway.maxConnectionsPerUser`.
const DEFAULT_MAX_CONNECTIONS_PER_USER: usize = 20;

/// [`GatewayBackend`] over the front's database and settings.
pub struct PgBackend {
    state: Weak<AppState>,
}

impl PgBackend {
    #[must_use]
    pub fn new(state: &Arc<AppState>) -> Self {
        Self {
            state: Arc::downgrade(state),
        }
    }

    fn native(&self) -> Result<(Arc<AppState>, sqlx::PgPool), String> {
        let state = self.state.upgrade().ok_or("front shut down")?;
        let db = state.db().map_err(|e| e.to_string())?.clone();
        Ok((state, db))
    }

    async fn settings(&self) -> Result<Arc<crate::pipeline::settings::Settings>, String> {
        let (state, _) = self.native()?;
        let native = state.native.as_ref().ok_or("no database")?;
        native
            .settings()
            .current()
            .await
            .ok_or_else(|| "no settings snapshot".to_owned())
    }
}

fn uuid_like(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

impl GatewayBackend for PgBackend {
    fn validate_session<'a>(
        &'a self,
        token: &'a str,
    ) -> BoxFut<'a, Result<Option<AuthUser>, String>> {
        Box::pin(async move {
            let (_, db) = self.native()?;
            let s = self.settings().await?;
            #[allow(clippy::cast_possible_truncation)] // milliseconds of a configured age
            let cfg = SessionConfig {
                index_ttl_secs: (s.session_max_age_ms.max(s.mobile_session_max_age_ms) / 1000.0)
                    as i64,
            };
            let user = validate_session(&db, token, &cfg)
                .await
                .map_err(|e| e.to_string())?;
            Ok(user.map(|u| AuthUser {
                id: u.id,
                is_admin: u.is_admin,
                scopes: vec![],
            }))
        })
    }

    fn validate_api_token<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFut<'a, Result<Option<AuthUser>, String>> {
        Box::pin(async move {
            let (_, db) = self.native()?;
            let user = validate_api_token(&db, key)
                .await
                .map_err(|e| e.to_string())?;
            Ok(user.map(|u| AuthUser {
                id: u.id,
                is_admin: u.is_admin,
                scopes: u.scopes,
            }))
        })
    }

    fn artifacts_module_on(&self) -> BoxFut<'_, Result<bool, String>> {
        Box::pin(async move {
            Ok(self
                .settings()
                .await?
                .modules_enabled
                .iter()
                .any(|m| m == "artifacts"))
        })
    }

    fn authorize_artifact_viewer<'a>(
        &'a self,
        token: &'a str,
        artifact_id: &'a str,
    ) -> BoxFut<'a, Result<Option<i64>, String>> {
        Box::pin(async move {
            let (_, db) = self.native()?;
            let settings = self.settings().await?;
            let key = octipus_security::artifact_token::ArtifactTokenKey::resolve(
                settings
                    .service
                    .get("artifacts.tokenSecret")
                    .and_then(Value::as_str),
                std::env::var("JWT_SECRET").ok().as_deref(),
            )
            .map_err(|e| e.to_string())?;
            // The same revocation cutoffs the dark artifacts routes move.
            let authorized = octipus_artifacts::viewer_access::authorize_artifact_viewer_token(
                &db,
                &crate::routes::artifacts::VIEWER_REVOCATIONS,
                &key,
                token,
                artifact_id,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|e| e.to_string())?;
            Ok(authorized.and_then(|(payload, _)| payload.get("exp").and_then(Value::as_i64)))
        })
    }

    fn resolve_workspace<'a>(
        &'a self,
        user_id: &'a str,
        hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let (_, db) = self.native()?;
            let hint = hint.map(js_trim).filter(|h| !h.is_empty());
            let (sql, arg) = match hint {
                None => (
                    "SELECT id::text FROM workspaces WHERE user_id = $1::uuid AND is_default = true LIMIT 1",
                    None,
                ),
                Some(h) if uuid_like(h) => (
                    "SELECT id::text FROM workspaces WHERE id = $2::uuid AND user_id = $1::uuid LIMIT 1",
                    Some(h),
                ),
                Some(h) => (
                    "SELECT id::text FROM workspaces WHERE user_id = $1::uuid AND slug = $2 LIMIT 1",
                    Some(h),
                ),
            };
            let mut q = sqlx::query_scalar::<_, String>(sql).bind(user_id);
            if let Some(a) = arg {
                q = q.bind(a);
            }
            let found = q.fetch_optional(&db).await.map_err(|e| e.to_string())?;
            match (found, arg) {
                // `ensureDefaultWorkspace` creates a missing default; every
                // user gets one at registration, so this is a failure here.
                (None, None) => Err(format!("user {user_id} has no default workspace")),
                (found, _) => Ok(found),
            }
        })
    }

    fn may_read_artifact<'a>(
        &'a self,
        user_id: &'a str,
        artifact_id: &'a str,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async move {
            let (_, db) = self.native()?;
            // A personal workspace: its owner. A space: its active local
            // members except guests; `private` stays the creator's.
            let ok: Option<bool> = sqlx::query_scalar(
                "SELECT CASE WHEN w.kind = 'personal' THEN w.user_id = $1::uuid
                        ELSE EXISTS (
                          SELECT 1 FROM workspace_members m JOIN users u ON u.id = m.user_id
                          WHERE m.workspace_id = w.id AND m.user_id = $1::uuid AND w.kind = 'shared'
                            AND u.is_active AND u.kind = 'local' AND m.role <> 'guest')
                          AND (a.visibility <> 'private' OR a.created_by_user_id = $1::uuid)
                        END
                 FROM artifacts a JOIN workspaces w ON w.id = a.workspace_id
                 WHERE a.id = $2::uuid LIMIT 1",
            )
            .bind(user_id)
            .bind(artifact_id)
            .fetch_optional(&db)
            .await
            .map_err(|e| e.to_string())?;
            Ok(ok == Some(true))
        })
    }

    fn max_connections_per_user(&self) -> BoxFut<'_, usize> {
        Box::pin(async move {
            let from_settings = self.settings().await.ok().and_then(|s| {
                s.service
                    .get("gateway.maxConnectionsPerUser")
                    .and_then(Value::as_f64)
            });
            let from_env = || {
                std::env::var("GATEWAY_MAX_CONNECTIONS_PER_USER")
                    .ok()
                    .and_then(|v| v.trim().parse::<f64>().ok())
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // a validated positive int
            from_settings
                .or_else(from_env)
                .filter(|n| *n >= 1.0)
                .map_or(DEFAULT_MAX_CONNECTIONS_PER_USER, |n| n as usize)
        })
    }

    fn client_ip<'a>(&'a self, headers: &'a HeaderMap, peer: Option<IpAddr>) -> BoxFut<'a, String> {
        Box::pin(async move {
            let trusted = self
                .settings()
                .await
                .map(|s| s.trusted_proxies.clone())
                .unwrap_or_default();
            parse_trusted(&trusted)
                .ok()
                .and_then(|list| client_ip(headers, peer, &list))
                .unwrap_or_else(|| "unknown".to_owned())
        })
    }

    fn hand_to_node(&self) -> BoxFut<'_, bool> {
        Box::pin(async move {
            self.settings()
                .await
                .map_or(true, |s| !s.artifacts_host.is_empty())
        })
    }

    fn master_key(&self) -> Option<String> {
        let state = self.state.upgrade()?;
        state
            .native
            .as_ref()?
            .settings()
            .env()
            .get("MASTER_KEY")
            .filter(|k| !k.is_empty())
            .cloned()
    }
}

/// `String.prototype.trim` (Unicode white space and line terminators).
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}
