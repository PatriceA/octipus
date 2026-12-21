//! The OAuth manager's token lookup (src/security/oauth.ts `getValidToken`,
//! `tokenOf`, `refreshToken`, `orderAccounts`, `pickAccount`) over the vault
//! rows Node writes, as the [`OAuthTokens`] the `microsoft365` and
//! `google-workspace` tool groups take.
//!
//! One deviation, by design (consistency audit §2.2): Node deletes an account
//! whose refresh the provider refuses and publishes `accountsChanged`, which
//! drops Node's calendar list cache. A Rust delete would leave that cache
//! serving a removed account, so until the calendar group (4f-2) is native a
//! refused refresh here keeps the row and answers `None`. The user sees the
//! same "not connected" answer; the row stays until Node next refreshes it
//! (and deletes it) or the user reconnects.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use octipus_models::js;
use octipus_security::vault::{VaultCiphertext, VaultKeyRow, VaultKeys};
use octipus_tools::microsoft365::OAuthTokens;
use octipus_tools::truthy;
use serde_json::{Map, Value};
use sqlx::{AssertSqlSafe, PgPool};

use crate::pipeline::Failure;
use crate::routes::vault::{NOW_MS, audit, get_by_id, get_by_name, infer_scope, sealed};

/// Google's token endpoint.
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Microsoft's login root; the token URL is `<root>/<tenant>/oauth2/v2.0/token`.
pub const MICROSOFT_LOGIN_ROOT: &str = "https://login.microsoftonline.com";
/// `tokenOf`'s refresh window: a token this close to expiry is refreshed.
const BUFFER_MS: f64 = 5.0 * 60.0 * 1000.0;
/// Node's refresh fetch has no deadline; a hung provider would hold the turn forever.
const TIMEOUT: Duration = Duration::from_secs(30);

const GOOGLE_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/gmail.modify",
    "https://www.googleapis.com/auth/calendar",
    "https://www.googleapis.com/auth/spreadsheets",
    "https://www.googleapis.com/auth/documents",
    "https://www.googleapis.com/auth/drive",
    "https://www.googleapis.com/auth/contacts",
    "https://www.googleapis.com/auth/tasks",
    "openid",
    "email",
    "profile",
];
const MICROSOFT_SCOPES: &[&str] = &[
    "Mail.ReadWrite",
    "Mail.Send",
    "Calendars.ReadWrite",
    "Calendars.ReadWrite.Shared",
    "Files.ReadWrite.All",
    "Tasks.ReadWrite",
    "Contacts.ReadWrite",
    "User.Read",
    "offline_access",
];

/// What `getProviderConfig` gives a refresh.
struct Provider {
    token_url: String,
    client_id: String,
    client_secret: String,
    scopes: &'static [&'static str],
}

/// One of the user's OAuth entries, as `providerEntries` reads it.
struct Entry {
    id: String,
    created_ms: i64,
    config: Option<Map<String, Value>>,
}

/// `getOAuthManager()` for token lookups.
pub struct OAuthManager {
    db: PgPool,
    keys: Arc<VaultKeys>,
    http: reqwest::Client,
    google_token_url: String,
    microsoft_login_root: String,
}

impl OAuthManager {
    /// The manager against the providers' real endpoints.
    #[must_use]
    pub fn new(db: PgPool, keys: Arc<VaultKeys>) -> Self {
        Self::with_endpoints(db, keys, GOOGLE_TOKEN_URL, MICROSOFT_LOGIN_ROOT)
    }

    /// The manager against other token endpoints (a test's fake).
    #[must_use]
    pub fn with_endpoints(
        db: PgPool,
        keys: Arc<VaultKeys>,
        google_token_url: &str,
        microsoft_login_root: &str,
    ) -> Self {
        Self {
            db,
            keys,
            http: reqwest::Client::new(),
            google_token_url: google_token_url.to_owned(),
            microsoft_login_root: microsoft_login_root.trim_end_matches('/').to_owned(),
        }
    }

    /// `getValidToken(userId, provider, account)`: the named account's token
    /// (the default's without one), refreshed when about to expire. `None`
    /// when that account is not connected, has expired without a refresh
    /// token, or its refresh failed.
    ///
    /// # Errors
    /// The database or vault failures Node's `getValidToken` throws.
    pub async fn valid_token_for(
        &self,
        user_id: &str,
        provider: &str,
        account: Option<&str>,
    ) -> Result<Option<String>, Failure> {
        let entries = self.provider_entries(user_id, provider).await?;
        let Some(entry) = pick_account(&entries, account) else {
            return Ok(None);
        };
        self.token_of(user_id, provider, entry).await
    }

    /// `providerEntries`: the user's own active OAuth tokens of `provider`, the default first.
    async fn provider_entries(&self, user_id: &str, provider: &str) -> Result<Vec<Entry>, Failure> {
        // No ORDER BY, as Drizzle's select: the stable sort keeps heap order for ties.
        let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(
            "SELECT id::text, floor(extract(epoch FROM created_at) * 1000)::bigint,
                    (metadata -> 'oauthConfig')::text
             FROM vault WHERE user_id = $1 AND scope = 'user'
               AND credential_type = 'oauth_token' AND is_active",
        )
        .bind(user_id)
        .fetch_all(&self.db)
        .await?;
        let entries = rows
            .into_iter()
            .map(|(id, created_ms, config)| Entry {
                id,
                created_ms,
                config: match config.and_then(|t| serde_json::from_str(&t).ok()) {
                    Some(Value::Object(m)) => Some(m),
                    _ => None,
                },
            })
            .collect();
        Ok(order_accounts(entries, provider))
    }

    /// `tokenOf`: the entry's access token, refreshed when it is about to expire.
    async fn token_of(
        &self,
        user_id: &str,
        provider: &str,
        entry: &Entry,
    ) -> Result<Option<String>, Failure> {
        let Some(config) = &entry.config else {
            return Ok(None);
        };
        if truthy(config.get("expiresAt"))
            && expiry_ms(config.get("expiresAt")) - now_ms() < BUFFER_MS
        {
            if !truthy(config.get("refreshToken")) {
                return Ok(None);
            }
            // Node catches everything a refresh throws: logged, then null.
            return Ok(self
                .refresh(user_id, provider, entry, config)
                .await
                .inspect_err(|error| {
                    tracing::error!(user_id, provider, error, "Token refresh failed");
                })
                .ok()
                .flatten());
        }
        get_by_id(&self.db, &self.keys, user_id, &entry.id).await
    }

    /// `getProviderConfig`: the client credentials from the system vault,
    /// read in Node's order (each read is counted and audited).
    async fn provider(&self, provider: &str) -> Result<Option<Provider>, Failure> {
        let (prefix, scopes) = match provider {
            "google" => ("google", GOOGLE_SCOPES),
            "microsoft" => ("microsoft", MICROSOFT_SCOPES),
            _ => return Ok(None),
        };
        let read =
            |name: String| async move { get_by_name(&self.db, &self.keys, "system", &name).await };
        let client_id = read(format!("{prefix}_oauth_client_id")).await?;
        let client_secret = read(format!("{prefix}_oauth_client_secret")).await?;
        let (Some(client_id), Some(client_secret)) = (client_id, client_secret) else {
            return Ok(None);
        };
        let token_url = if provider == "google" {
            self.google_token_url.clone()
        } else {
            let tenant = read("microsoft_oauth_tenant_id".into())
                .await?
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "common".into());
            format!("{}/{tenant}/oauth2/v2.0/token", self.microsoft_login_root)
        };
        Ok(Some(Provider {
            token_url,
            client_id,
            client_secret,
            scopes,
        }))
    }

    /// `getConnectionStatus`: the default account's grant and how many
    /// accounts of `provider` are connected.
    ///
    /// # Errors
    /// The query failed.
    pub(crate) async fn connection_status(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<Value, Failure> {
        let entries = self.provider_entries(user_id, provider).await?;
        let Some(entry) = entries.first() else {
            return Ok(serde_json::json!({ "connected": false, "provider": provider }));
        };
        let config = entry.config.as_ref();
        let mut out = Map::new();
        out.insert("connected".into(), Value::Bool(true));
        out.insert("provider".into(), provider.into());
        // `undefined` members are dropped by `JSON.stringify`.
        for key in ["scopes", "expiresAt"] {
            if let Some(v) = config.and_then(|c| c.get(key)) {
                out.insert(key.into(), v.clone());
            }
        }
        if let Some(email) = normalize_account(config.and_then(|c| c.get("account"))) {
            out.insert("email".into(), email.into());
        }
        out.insert("accounts".into(), entries.len().into());
        Ok(Value::Object(out))
    }

    /// `generateAuthorizationUrl`: a PKCE flow bound to the browser, its
    /// state in `oauth:state:<hex>` for 10 minutes. `Err(message)` is
    /// Node's thrown error (the route answers it 400).
    ///
    /// # Errors
    /// The vault or store failed.
    pub(crate) async fn authorization_url(
        &self,
        user_id: &str,
        provider: &str,
        binding: &str,
        add_account: bool,
        public_url: &str,
    ) -> Result<Result<String, String>, Failure> {
        if binding.len() != 64
            || !binding
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Ok(Err(
                "OAuth: the flow must be bound to the browser that starts it".into(),
            ));
        }
        let Some(p) = self.provider(provider).await? else {
            return Ok(Err(format!(
                "OAuth credentials not configured for {provider}. Add your Client ID and Client Secret under Settings > General."
            )));
        };
        let fail = |e: octipus_security::SecurityError| Failure::internal(e.to_string());
        let verifier = octipus_security::crypto::base64url(
            &octipus_security::crypto::random_bytes::<32>().map_err(fail)?,
        );
        let challenge = octipus_security::crypto::base64url(
            &<sha2::Sha256 as sha2::Digest>::digest(verifier.as_bytes()),
        );
        let state = octipus_security::crypto::random_bytes::<16>()
            .map_err(fail)?
            .iter()
            .fold(String::new(), |mut s, b| {
                use std::fmt::Write as _;
                let _ = write!(s, "{b:02x}");
                s
            });
        let mut data = serde_json::json!({
            "userId": user_id, "provider": provider, "codeVerifier": verifier,
            "createdAt": chrono::Utc::now().timestamp_millis(), "browserBinding": binding,
        });
        if add_account {
            data["addAccount"] = Value::Bool(true);
        }
        octipus_db::kv::set(
            &self.db,
            &format!("oauth:state:{state}"),
            &data.to_string(),
            600,
        )
        .await?;
        let (auth_url, extra): (String, &[(&str, &str)]) = if provider == "google" {
            (
                "https://accounts.google.com/o/oauth2/v2/auth".into(),
                &[("access_type", "offline"), ("prompt", "consent")],
            )
        } else {
            (
                p.token_url.trim_end_matches("/token").to_owned() + "/authorize",
                &[],
            )
        };
        let redirect = format!("{public_url}/api/auth/oauth/{provider}/callback");
        let scope = p.scopes.join(" ");
        let mut params: Vec<(&str, &str)> = vec![
            ("client_id", &p.client_id),
            ("redirect_uri", &redirect),
            ("response_type", "code"),
            ("scope", &scope),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ];
        // `{ ...params, ...additionalParams, prompt? }`: a later key replaces
        // an earlier one in place.
        let prompt = if provider == "google" {
            "select_account consent"
        } else {
            "select_account"
        };
        let mut set =
            |k: &'static str, v: &'static str| match params.iter_mut().find(|(key, _)| *key == k) {
                Some(slot) => slot.1 = v,
                None => params.push((k, v)),
            };
        for (k, v) in extra {
            set(k, v);
        }
        if add_account {
            set("prompt", prompt);
        }
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params)
            .finish();
        tracing::info!(
            user_id,
            provider,
            add_account,
            "OAuth authorization URL generated"
        );
        Ok(Ok(format!("{auth_url}?{query}")))
    }

    /// `refreshToken`: a new access token from the provider, stored with the
    /// grant it came with. `Ok(None)` for a token the response does not carry.
    ///
    /// # Errors
    /// Every way Node's refresh throws, as a log message.
    async fn refresh(
        &self,
        user_id: &str,
        provider: &str,
        entry: &Entry,
        previous: &Map<String, Value>,
    ) -> Result<Option<String>, String> {
        let p = self
            .provider(provider)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("OAuth provider '{provider}' is not configured"))?;
        let refresh_token = previous
            .get("refreshToken")
            .map_or_else(String::new, js_string);
        let res = self
            .http
            .post(&p.token_url)
            .timeout(TIMEOUT)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
                ("client_id", p.client_id.as_str()),
                ("client_secret", p.client_secret.as_str()),
            ])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            // Deviation (module docs): Node deletes the row and publishes
            // accountsChanged here. The row stays until 4f-2 is native.
            let error = res.text().await.unwrap_or_default();
            tracing::error!(
                provider,
                error,
                "OAuth token refresh failed; the entry is kept"
            );
            return Err(format!(
                "Token refresh failed for {provider}. Please reconnect."
            ));
        }
        let body = res.text().await.map_err(|e| e.to_string())?;
        let tokens: Value =
            serde_json::from_str(body.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
        if tokens.is_null() {
            return Err("Cannot read properties of null".into());
        }
        let field = |k: &str| tokens.get(k).filter(|v| !v.is_null());

        let expires_at = if truthy(field("expires_in")) {
            Some(iso_after(field("expires_in"))?)
        } else {
            None
        };
        let asked = match previous.get("scopes") {
            Some(v @ Value::Array(a)) if !a.is_empty() => v.clone(),
            Some(v @ Value::String(s)) if !s.is_empty() => v.clone(),
            _ => p.scopes.iter().map(|s| Value::from(*s)).collect(),
        };
        let scopes = granted_scopes(field("scope"), asked);
        let next_refresh = field("refresh_token")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| previous.get("refreshToken").cloned().unwrap_or_default());
        let access = field("access_token");
        let sealed_value = match access {
            Some(Value::String(s)) if !s.is_empty() => {
                let row = VaultKeyRow {
                    scope: infer_scope(user_id),
                    user_id,
                    workspace_id: None,
                };
                Some(sealed(&self.keys, row, s, true).map_err(|e| e.to_string())?)
            }
            // `trimSecret` of a number or object throws before any write.
            Some(v) if truthy(Some(v)) => return Err("value.trim is not a function".into()),
            _ => None,
        };

        let mut change = Map::new();
        change.insert("provider".into(), provider.into());
        change.insert("scopes".into(), scopes);
        change.insert("refreshToken".into(), next_refresh);
        // `expiresAt: undefined` drops the key when Drizzle serialises it.
        let drop_expiry = expires_at.is_none();
        if let Some(at) = expires_at {
            change.insert("expiresAt".into(), at.into());
        }
        self.store_refresh(
            user_id,
            &entry.id,
            change,
            drop_expiry,
            sealed_value.as_ref(),
        )
        .await?;
        tracing::info!(user_id, provider, "OAuth token refreshed");
        Ok(match access {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        })
    }

    /// `updateOAuthConfig` + `vault.update(userId, id, { value?, metadata })`:
    /// `change` merged onto the entry's config as stored now, never the
    /// snapshot read before the provider answered.
    async fn store_refresh(
        &self,
        user_id: &str,
        entry_id: &str,
        change: Map<String, Value>,
        drop_expiry: bool,
        ct: Option<&VaultCiphertext>,
    ) -> Result<(), String> {
        let db = &self.db;
        let current: Option<Option<String>> = sqlx::query_scalar(
            "SELECT metadata::text FROM vault WHERE id = $1::uuid AND user_id = $2 LIMIT 1",
        )
        .bind(entry_id)
        .bind(user_id)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
        let mut metadata = match current
            .flatten()
            .and_then(|t| serde_json::from_str(&t).ok())
        {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let mut config = match metadata.remove("oauthConfig") {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        config.extend(change);
        if drop_expiry {
            config.remove("expiresAt");
        }
        metadata.insert("oauthConfig".into(), Value::Object(config));

        // `vault.update(userId, id, { value?, metadata })`.
        let hit = sqlx::query(AssertSqlSafe(format!(
            "UPDATE vault SET
               encrypted_value = coalesce($4, encrypted_value),
               encryption_iv = coalesce($5, encryption_iv),
               encryption_auth_tag = coalesce($6, encryption_auth_tag),
               key_version = coalesce($7, key_version),
               metadata = $8::jsonb, updated_at = {NOW_MS}
             WHERE id = $1::uuid AND user_id = $2 AND scope = $3::vault_scope"
        )))
        .bind(entry_id)
        .bind(user_id)
        .bind(infer_scope(user_id))
        .bind(ct.map(|c| c.encrypted_value.clone()))
        .bind(ct.map(|c| c.encryption_iv.clone()))
        .bind(ct.map(|c| c.encryption_auth_tag.clone()))
        .bind(ct.map(|c| c.key_version))
        .bind(Value::Object(metadata).to_string())
        .execute(db)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected();
        if hit > 0 {
            audit(db, user_id, "credential_updated", entry_id, None)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

impl OAuthTokens for OAuthManager {
    async fn valid_token(&self, user_id: &str, provider: &str) -> Result<Option<String>, String> {
        self.valid_token_for(user_id, provider, None)
            .await
            .map_err(|e| e.to_string())
    }
}

fn now_ms() -> f64 {
    #[allow(clippy::cast_precision_loss)] // ms since 1970 stay below 2^53
    let ms = Utc::now().timestamp_millis() as f64;
    ms
}

/// `new Date(v).getTime()`; NaN for what is not a date.
fn expiry_ms(v: Option<&Value>) -> f64 {
    match v {
        // ponytail: RFC 3339 only; Node's Date.parse also takes looser forms. Node writes toISOString().
        Some(Value::String(s)) => DateTime::parse_from_rfc3339(s).map_or(f64::NAN, |d| {
            #[allow(clippy::cast_precision_loss)]
            let ms = d.timestamp_millis() as f64;
            ms
        }),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => f64::NAN,
    }
}

/// `new Date(Date.now() + expires_in * 1000).toISOString()`.
fn iso_after(expires_in: Option<&Value>) -> Result<String, String> {
    let secs = match expires_in {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js::string_to_number(s).unwrap_or(f64::NAN),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => f64::NAN,
    };
    let ms = (now_ms() + secs * 1000.0).trunc();
    // ponytail: years past 9999 (Node's +YYYYYY form) are refused like an invalid date.
    #[allow(clippy::cast_possible_truncation)]
    let at = (ms.is_finite() && ms.abs() <= 8.64e15)
        .then(|| DateTime::<Utc>::from_timestamp_millis(ms as i64))
        .flatten()
        .filter(|d| d.format("%Y").to_string().len() == 4)
        .ok_or("Invalid time value")?;
    Ok(at.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// `grantedScopes`: what the provider says it granted, else what was asked.
fn granted_scopes(scope: Option<&Value>, asked: Value) -> Value {
    let granted: Vec<Value> = match scope {
        // ponytail: char::is_whitespace for JS \s (differs on U+FEFF only).
        Some(Value::String(s)) => s
            .split(char::is_whitespace)
            .filter(|p| !p.is_empty())
            .map(Value::from)
            .collect(),
        _ => Vec::new(),
    };
    if granted.is_empty() {
        asked
    } else {
        Value::Array(granted)
    }
}

/// `String(v)` for a stored refresh token (always a string when Node wrote it).
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => js::number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        // ponytail: objects and arrays as JSON, not "[object Object]"; Node never stores one.
        other => other.to_string(),
    }
}

/// `normalizeAccount`: trimmed, lowercased, and an address; else `None`.
fn normalize_account(v: Option<&Value>) -> Option<String> {
    let Some(Value::String(s)) = v else {
        return None;
    };
    let v = js::trim(s).to_lowercase();
    let address = |p: &str| !p.is_empty() && !p.contains(|c: char| c == '@' || c.is_whitespace());
    let ok = js::utf16_len(&v) <= 320
        && v.split_once('@')
            .is_some_and(|(a, b)| address(a) && address(b));
    ok.then_some(v)
}

/// `orderAccounts`: `provider`'s entries, the marked default first, else
/// the one connected first; unmarked (pre-multi-account) between.
fn order_accounts(entries: Vec<Entry>, provider: &str) -> Vec<Entry> {
    let rank = |e: &Entry| match e.config.as_ref().and_then(|c| c.get("isDefault")) {
        Some(Value::Bool(true)) => 0,
        Some(Value::Bool(false)) => 2,
        _ => 1,
    };
    let mut out: Vec<Entry> = entries
        .into_iter()
        .filter(|e| {
            e.config
                .as_ref()
                .and_then(|c| c.get("provider"))
                .and_then(Value::as_str)
                == Some(provider)
        })
        .collect();
    out.sort_by_key(|e| (rank(e), e.created_ms));
    out
}

/// `pickAccount`: the named account, else (no name) the default. Never another.
fn pick_account<'a>(ordered: &'a [Entry], account: Option<&str>) -> Option<&'a Entry> {
    let account = account.filter(|a| !a.is_empty());
    let Some(account) = account else {
        return ordered.first();
    };
    let wanted = normalize_account(Some(&Value::from(account)))?;
    ordered.iter().find(|e| {
        normalize_account(e.config.as_ref().and_then(|c| c.get("account"))).as_deref()
            == Some(&wanted)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(id: &str, created_ms: i64, config: &Value) -> Entry {
        Entry {
            id: id.into(),
            created_ms,
            config: config.as_object().cloned(),
        }
    }

    /// The vectors of src/security/oauth-accounts.isolation.test.ts ("account selection (pure)").
    #[test]
    fn selection_matches_node_vectors() {
        let first = entry("1", 1, &json!({ "provider": "google" }));
        let later = entry(
            "2",
            2,
            &json!({ "provider": "google", "account": "b@x.org" }),
        );
        let outlook = entry("3", 0, &json!({ "provider": "microsoft" }));
        let ids = |v: Vec<Entry>| v.into_iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(
            ids(order_accounts(vec![later, outlook, first], "google")),
            ["1", "2"]
        );
        let chosen = entry(
            "2",
            2,
            &json!({ "provider": "google", "account": "b@x.org", "isDefault": true }),
        );
        let unchosen = entry("1", 1, &json!({ "provider": "google", "isDefault": false }));
        assert_eq!(
            ids(order_accounts(vec![unchosen, chosen], "google")),
            ["2", "1"]
        );

        let ordered = [
            entry(
                "1",
                1,
                &json!({ "provider": "google", "account": "a@x.org" }),
            ),
            entry(
                "2",
                2,
                &json!({ "provider": "google", "account": "b@x.org" }),
            ),
        ];
        assert_eq!(
            pick_account(&ordered, None).map(|e| e.id.as_str()),
            Some("1")
        );
        assert_eq!(
            pick_account(&ordered, Some(" B@X.org ")).map(|e| e.id.as_str()),
            Some("2")
        );
        assert!(pick_account(&ordered, Some("c@x.org")).is_none());
        assert!(pick_account(&ordered, Some("not an address")).is_none());
        assert!(pick_account(&[], None).is_none());
        assert_eq!(
            normalize_account(Some(&json!("Me@Example.COM"))).as_deref(),
            Some("me@example.com")
        );
        assert!(normalize_account(Some(&json!("two words@x.org"))).is_none());
        assert!(normalize_account(Some(&json!("a@b@c"))).is_none());
    }

    #[test]
    fn grant_and_expiry_coercions() {
        assert_eq!(
            granted_scopes(Some(&json!(" a  b ")), json!(["x"])),
            json!(["a", "b"])
        );
        assert_eq!(
            granted_scopes(Some(&json!("  ")), json!(["x"])),
            json!(["x"])
        );
        assert_eq!(granted_scopes(Some(&json!(5)), json!("x")), json!("x"));
        assert!(expiry_ms(Some(&json!("soon"))).is_nan());
        assert!(
            (expiry_ms(Some(&json!("2000-01-01T00:00:00.000Z"))) - 946_684_800_000.0).abs() < 1.0
        );
        assert!(iso_after(Some(&json!(1e300))).is_err());
        assert!(iso_after(Some(&json!("3600"))).is_ok_and(|s| s.ends_with('Z') && s.len() == 24));
    }

    #[test]
    fn account_length_uses_utf16_and_rejects_invalid_names() {
        for (local, accepted) in [
            ("a".repeat(318), true),
            ("a".repeat(319), false),
            ("😀".repeat(159), true),
            (format!("{}a", "😀".repeat(159)), false),
        ] {
            assert_eq!(
                normalize_account(Some(&json!(format!("{local}@b")))).is_some(),
                accepted
            );
        }
        for invalid in [
            json!(null),
            json!(42),
            json!([]),
            json!("@b"),
            json!("a@"),
            json!("a@b@c"),
            json!("a\nb@c"),
            json!("a@b c"),
        ] {
            assert!(normalize_account(Some(&invalid)).is_none(), "{invalid}");
        }
        assert!(pick_account(&[], Some("")).is_none());
        assert!(pick_account(&[], Some(" ")).is_none());
    }

    #[test]
    fn account_order_is_stable_and_benchmarked_without_time_thresholds() {
        let entries = vec![
            entry(
                "first",
                10,
                &json!({"provider": "google", "isDefault": true}),
            ),
            entry(
                "second",
                10,
                &json!({"provider": "google", "isDefault": true}),
            ),
            entry("legacy", 0, &json!({"provider": "google"})),
            entry("other", 0, &json!({"provider": "microsoft"})),
            entry("invalid", 0, &json!(null)),
        ];
        let ordered = order_accounts(entries, "google");
        assert_eq!(
            ordered.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["first", "second", "legacy"]
        );
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            assert_eq!(
                pick_account(std::hint::black_box(&ordered), None).map(|e| e.id.as_str()),
                Some("first")
            );
        }
        eprintln!(
            "1000 default-account selections: {:?} (observational)",
            start.elapsed()
        );
    }
}
