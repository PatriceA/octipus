//! The account side of `OAuthManager` (src/security/oauth.ts): `exchangeCode`
//! with `storeTokens`, `listAccounts`, `accountRole`, `setDefaultAccount`,
//! `revokeToken`, and what an account change moves or drops
//! (src/core/accounts/default-change.ts `moveDefaultAccountData`,
//! src/core/email/mail-index.ts `forgetMailIndex`, the calendar list cache).
//!
//! Token reads and refreshes stay in [`crate::oauth::OAuthManager`]; this
//! module reads and writes the same vault rows.

use std::sync::Arc;
use std::time::Duration;

use octipus_models::js;
use octipus_security::vault::{VaultKeyRow, VaultKeys};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::oauth::OAuthManager;
use crate::pipeline::{Failure, Native};
use crate::routes::vault::{NOW_MS, audit, get_by_id, get_by_name, infer_scope, sealed};

/// `MAX_ACCOUNTS_PER_PROVIDER`.
pub(crate) const MAX_ACCOUNTS: usize = 5;
const TIMEOUT: Duration = Duration::from_secs(10);
/// `UNKNOWN_PREVIOUS_DEFAULT`.
const UNKNOWN_PREVIOUS_DEFAULT: &str = "(previous default)";

// ponytail: the scope lists repeat oauth.rs's private ones; make those
// `pub(crate)` there and drop these when that file is next touched.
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

/// The provider endpoints (a test points them at its stub).
#[derive(Clone)]
pub(crate) struct Endpoints {
    pub(crate) google_token: String,
    pub(crate) microsoft_login: String,
    pub(crate) google_userinfo: String,
    pub(crate) microsoft_me: String,
    pub(crate) google_revoke: String,
}

impl Endpoints {
    pub(crate) fn live() -> Self {
        #[cfg(test)]
        if let Some(e) = TEST_ENDPOINTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return e;
        }
        Self {
            google_token: crate::oauth::GOOGLE_TOKEN_URL.into(),
            microsoft_login: crate::oauth::MICROSOFT_LOGIN_ROOT.into(),
            google_userinfo: "https://openidconnect.googleapis.com/v1/userinfo".into(),
            microsoft_me: "https://graph.microsoft.com/v1.0/me?$select=mail,userPrincipalName"
                .into(),
            google_revoke: "https://oauth2.googleapis.com/revoke".into(),
        }
    }
}

#[cfg(test)]
pub(crate) static TEST_ENDPOINTS: std::sync::Mutex<Option<Endpoints>> = std::sync::Mutex::new(None);

/// `normalizeAccount`: trimmed, lowercased, `^[^\s@]+@[^\s@]+$`, ≤ 320.
pub(crate) fn normalize_account(v: Option<&Value>) -> Option<String> {
    let Some(Value::String(s)) = v else {
        return None;
    };
    let v = js::trim(s).to_lowercase();
    let part = |p: &str| !p.is_empty() && !p.contains(|c: char| c == '@' || c.is_whitespace());
    (js::utf16_len(&v) <= 320 && v.split_once('@').is_some_and(|(a, b)| part(a) && part(b)))
        .then_some(v)
}

/// One of the user's OAuth vault rows.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) id: String,
    created_ms: i64,
    metadata: Map<String, Value>,
}

impl Entry {
    fn config(&self) -> Option<&Map<String, Value>> {
        self.metadata.get("oauthConfig").and_then(Value::as_object)
    }
    /// `accountOf`.
    pub(crate) fn account(&self) -> Option<String> {
        normalize_account(self.config().and_then(|c| c.get("account")))
    }
}

/// `providerEntries`: active user-scope `oauth_token` rows of `provider`, the default first.
pub(crate) async fn entries(
    db: &PgPool,
    user: &str,
    provider: &str,
) -> Result<Vec<Entry>, Failure> {
    let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(
        "SELECT id::text, floor(extract(epoch FROM created_at) * 1000)::bigint, metadata::text
         FROM vault WHERE user_id = $1 AND scope = 'user'
           AND credential_type = 'oauth_token' AND is_active",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    let mut out: Vec<Entry> = rows
        .into_iter()
        .map(|(id, created_ms, meta)| Entry {
            id,
            created_ms,
            metadata: match meta.and_then(|t| serde_json::from_str(&t).ok()) {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            },
        })
        .filter(|e| {
            e.config()
                .and_then(|c| c.get("provider"))
                .and_then(Value::as_str)
                == Some(provider)
        })
        .collect();
    let rank = |e: &Entry| match e.config().and_then(|c| c.get("isDefault")) {
        Some(Value::Bool(true)) => 0,
        Some(Value::Bool(false)) => 2,
        _ => 1,
    };
    out.sort_by_key(|e| (rank(e), e.created_ms));
    Ok(out)
}

/// `pickAccount`: the named account, else (no name) the default.
pub(crate) fn pick<'a>(ordered: &'a [Entry], account: Option<&str>) -> Option<&'a Entry> {
    match account.filter(|a| !a.is_empty()) {
        None => ordered.first(),
        Some(a) => {
            let wanted = normalize_account(Some(&Value::from(a)))?;
            ordered
                .iter()
                .find(|e| e.account().as_deref() == Some(&wanted))
        }
    }
}

/// `accountRole`: `Some(true)` the default, `Some(false)` another connected account.
pub(crate) async fn account_role(
    db: &PgPool,
    user: &str,
    provider: &str,
    account: &str,
) -> Result<Option<bool>, Failure> {
    let all = entries(db, user, provider).await?;
    Ok(pick(&all, Some(account)).map(|e| e.id == all[0].id))
}

/// `otherAccounts`: the further (not default) accounts' stored addresses.
// ponytail: Node goes through `listAccounts`, which also asks the provider
// for an address it never stored; the accounts page does that on its next read.
pub(crate) async fn other_accounts(
    db: &PgPool,
    user: &str,
    provider: &str,
) -> Result<Vec<String>, Failure> {
    Ok(entries(db, user, provider)
        .await?
        .iter()
        .skip(1)
        .filter_map(Entry::account)
        .collect())
}

/// The manager's view of the vault and the network.
pub(crate) struct Accounts {
    db: PgPool,
    keys: Arc<VaultKeys>,
    http: reqwest::Client,
    ep: Endpoints,
}

impl Accounts {
    pub(crate) async fn of(native: &Native) -> Result<Self, Failure> {
        Ok(Self {
            db: native.db.clone(),
            keys: native.vault_keys().await?,
            http: reqwest::Client::new(),
            ep: Endpoints::live(),
        })
    }

    /// `tokenOf` for one entry. The default goes through the manager (which
    /// refreshes it); another entry without a stored address is read as stored.
    // ponytail: a non-default entry without an address predates several
    // accounts and is never expired-and-alone in practice; route it through
    // the manager's refresh once oauth.rs exposes `token_of`.
    async fn token(&self, user: &str, provider: &str, all: &[Entry], e: &Entry) -> Option<String> {
        let manager = OAuthManager::with_endpoints(
            self.db.clone(),
            Arc::clone(&self.keys),
            &self.ep.google_token,
            &self.ep.microsoft_login,
        );
        let r = if all.first().is_some_and(|d| d.id == e.id) {
            manager.valid_token_for(user, provider, None).await
        } else if let Some(a) = e.account() {
            manager.valid_token_for(user, provider, Some(&a)).await
        } else {
            get_by_id(&self.db, &self.keys, user, &e.id).await
        };
        r.ok().flatten()
    }

    /// `fetchAccountAddress`.
    async fn fetch_address(&self, provider: &str, token: &str) -> Option<String> {
        let url = match provider {
            "google" => &self.ep.google_userinfo,
            "microsoft" => &self.ep.microsoft_me,
            _ => return None,
        };
        let res = self
            .http
            .get(url)
            .bearer_auth(token)
            .timeout(TIMEOUT)
            .send()
            .await
            .ok()?;
        if !res.status().is_success() {
            return None;
        }
        let body: Value = res.json().await.ok()?;
        let first = ["email", "mail", "userPrincipalName"]
            .iter()
            .find_map(|k| body.get(*k).filter(|v| !v.is_null()));
        normalize_account(first)
    }

    /// `addressOf`: kept, else asked of the provider.
    async fn address_of(
        &self,
        user: &str,
        provider: &str,
        all: &[Entry],
        e: &Entry,
    ) -> Option<String> {
        if let Some(a) = e.account() {
            return Some(a);
        }
        let token = self.token(user, provider, all, e).await?;
        self.fetch_address(provider, &token).await
    }

    /// `getProviderConfig`: `(token url, client id, secret, scopes, redirect)`.
    async fn provider(
        &self,
        provider: &str,
        public_url: &str,
    ) -> Result<Option<(String, String, String, &'static [&'static str], String)>, Failure> {
        let scopes = match provider {
            "google" => GOOGLE_SCOPES,
            "microsoft" => MICROSOFT_SCOPES,
            _ => return Ok(None),
        };
        let read = |n: String| async move { get_by_name(&self.db, &self.keys, "system", &n).await };
        let id = read(format!("{provider}_oauth_client_id")).await?;
        let secret = read(format!("{provider}_oauth_client_secret")).await?;
        let (Some(id), Some(secret)) = (id, secret) else {
            return Ok(None);
        };
        let token_url = if provider == "google" {
            self.ep.google_token.clone()
        } else {
            let tenant = read("microsoft_oauth_tenant_id".into())
                .await?
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "common".into());
            format!(
                "{}/{tenant}/oauth2/v2.0/token",
                self.ep.microsoft_login.trim_end_matches('/')
            )
        };
        let redirect = format!("{public_url}/api/auth/oauth/{provider}/callback");
        Ok(Some((token_url, id, secret, scopes, redirect)))
    }

    #[allow(clippy::too_many_lines)] // state, binding, exchange, store, as Node
    /// `exchangeCode`: `Err(message)` is what Node throws (the callback page shows it).
    pub(crate) async fn exchange_code(
        &self,
        provider: &str,
        code: &str,
        state: &str,
        binding: Option<&str>,
        public_url: &str,
    ) -> Result<String, String> {
        let key = format!("oauth:state:{state}");
        let raw = octipus_db::kv::get(&self.db, &key)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Invalid or expired OAuth state")?;
        let data: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        if data.get("provider").and_then(Value::as_str) != Some(provider) {
            return Err("OAuth state provider mismatch".into());
        }
        octipus_db::kv::delete(&self.db, &key)
            .await
            .map_err(|e| e.to_string())?;
        let user = data
            .get("userId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let expected = data
            .get("browserBinding")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !same_browser(expected, binding) {
            tracing::warn!(
                provider,
                user,
                "OAuth callback from another browser than the one that started the flow"
            );
            return Err("This sign-in was finished in a different browser than the one that started it. Start the connection again from Octipus, in this browser.".into());
        }
        let (token_url, client_id, secret, scopes, redirect) = self
            .provider(provider, public_url)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("OAuth provider '{provider}' is not configured"))?;
        let verifier = data
            .get("codeVerifier")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let res = self
            .http
            .post(&token_url)
            .timeout(Duration::from_secs(30))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect.as_str()),
                ("client_id", client_id.as_str()),
                ("client_secret", secret.as_str()),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            let error = res.text().await.unwrap_or_default();
            tracing::error!(provider, error, "OAuth token exchange failed");
            return Err("OAuth token exchange failed".into());
        }
        let tokens: Value = res.json().await.map_err(|e| e.to_string())?;
        let access = tokens
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or("OAuth token exchange failed")?
            .to_owned();
        let expires_at = tokens
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|s| *s != 0.0)
            .map(|s| {
                #[allow(clippy::cast_possible_truncation)]
                let ms = (s * 1000.0) as i64;
                (chrono::Utc::now() + chrono::Duration::milliseconds(ms))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            });
        let granted: Vec<Value> = tokens
            .get("scope")
            .and_then(Value::as_str)
            .map(|s| s.split_whitespace().map(Value::from).collect())
            .unwrap_or_default();
        let scopes = if granted.is_empty() {
            scopes.iter().map(|s| Value::from(*s)).collect()
        } else {
            granted
        };
        let account = self.fetch_address(provider, &access).await;
        let add = data.get("addAccount") == Some(&Value::Bool(true));
        let mut config = Map::new();
        config.insert("scopes".into(), Value::Array(scopes));
        if let Some(r) = tokens.get("refresh_token").filter(|v| v.is_string()) {
            config.insert("refreshToken".into(), r.clone());
        }
        if let Some(at) = expires_at {
            config.insert("expiresAt".into(), at.into());
        }
        self.store_tokens(&user, provider, &access, config, account, add)
            .await
            .map_err(|e| match e {
                StoreError::Message(m) => m,
                StoreError::Failure(f) => f.to_string(),
            })?;
        tracing::info!(user, provider, "OAuth tokens stored");
        Ok(user)
    }

    /// `storeTokens`.
    #[allow(clippy::too_many_lines)] // one branch per target, as Node
    async fn store_tokens(
        &self,
        user: &str,
        provider: &str,
        access: &str,
        tokens: Map<String, Value>,
        account: Option<String>,
        add: bool,
    ) -> Result<(), StoreError> {
        let all = entries(&self.db, user, provider).await?;
        let same = account
            .as_ref()
            .and_then(|a| all.iter().find(|e| e.account().as_ref() == Some(a)));
        let target = if let Some(s) = same {
            Some(s)
        } else if add && !all.is_empty() {
            let Some(_) = &account else {
                return Err(StoreError::Message("The provider did not say which account was connected, so it was not added. Try again.".into()));
            };
            if all.len() >= MAX_ACCOUNTS {
                return Err(StoreError::Message(format!(
                    "At most {MAX_ACCOUNTS} accounts of one provider can be connected."
                )));
            }
            None
        } else {
            let t = all.first();
            if let (Some(t), Some(a)) = (t, &account) {
                let current = match t.account() {
                    Some(c) => Some(c),
                    None => self.address_of(user, provider, &all, t).await,
                };
                if let Some(c) = current.filter(|c| c != a) {
                    return Err(StoreError::Message(format!(
                        "You signed in as {a}, but this connection is {c}. To connect {a} as well, use \"Add another account\" in Settings → Integrations."
                    )));
                }
            }
            t
        };
        let keep_account = account.clone().or_else(|| target.and_then(Entry::account));
        let keep_default = target
            .and_then(|t| t.config())
            .and_then(|c| c.get("isDefault"))
            .filter(|v| v.is_boolean())
            .cloned();
        // Key order as Node's object literal.
        let mut config = Map::new();
        config.insert("provider".into(), provider.into());
        if let Some(a) = &keep_account {
            config.insert("account".into(), a.clone().into());
        }
        if let Some(d) = keep_default {
            config.insert("isDefault".into(), d);
        }
        for k in ["scopes", "refreshToken", "expiresAt"] {
            if let Some(v) = tokens.get(k) {
                config.insert(k.into(), v.clone());
            }
        }
        let metadata = json!({ "oauthConfig": config });
        let row = VaultKeyRow {
            scope: infer_scope(user),
            user_id: user,
            workspace_id: None,
        };
        let ct = sealed(&self.keys, row, access, true)?;
        if let Some(t) = target {
            sqlx::query(AssertSqlSafe(format!(
                "UPDATE vault SET encrypted_value = $3, encryption_iv = $4, encryption_auth_tag = $5,
                   key_version = $6, metadata = $7::jsonb, updated_at = {NOW_MS}
                 WHERE id = $1::uuid AND user_id = $2"
            )))
            .bind(&t.id)
            .bind(user)
            .bind(ct.encrypted_value)
            .bind(ct.encryption_iv)
            .bind(ct.encryption_auth_tag)
            .bind(ct.key_version)
            .bind(metadata.to_string())
            .execute(&self.db)
            .await
            .map_err(Failure::from)?;
            audit(&self.db, user, "credential_updated", &t.id, None).await?;
        } else {
            let first = all.is_empty();
            let name = if first {
                format!("oauth_{provider}")
            } else {
                let h = octipus_security::crypto::sha256_hex(
                    account.as_deref().unwrap_or("").as_bytes(),
                );
                format!("oauth_{provider}_{}", &h[..8])
            };
            let description = if first {
                format!("OAuth access token for {provider}")
            } else {
                format!(
                    "OAuth access token for {provider} ({})",
                    account.as_deref().unwrap_or("")
                )
            };
            let tool = if provider == "google" {
                "google-workspace"
            } else {
                "microsoft365"
            };
            let id: String = sqlx::query_scalar(
                "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv,
                   encryption_auth_tag, key_version, description, tags, allowed_skills, allowed_agents, metadata)
                 VALUES ($1, $2::vault_scope, $3, 'oauth_token', $4, $5, $6, $7, $8, $9, $10, '{}', $11::jsonb)
                 RETURNING id::text",
            )
            .bind(user)
            .bind(infer_scope(user))
            .bind(&name)
            .bind(ct.encrypted_value)
            .bind(ct.encryption_iv)
            .bind(ct.encryption_auth_tag)
            .bind(ct.key_version)
            .bind(description)
            .bind(vec!["oauth".to_owned(), provider.to_owned()])
            .bind(vec![tool.to_owned()])
            .bind(metadata.to_string())
            .fetch_one(&self.db)
            .await
            .map_err(Failure::from)?;
            audit(
                &self.db,
                user,
                "credential_created",
                &id,
                Some(json!({ "name": name, "credentialType": "oauth_token", "scope": infer_scope(user) })),
            )
            .await?;
        }
        accounts_changed(user, provider);
        Ok(())
    }

    /// `updateOAuthConfig` without a new token: merge `change` onto the stored config.
    async fn merge_config(
        &self,
        user: &str,
        id: &str,
        change: Map<String, Value>,
    ) -> Result<Option<Map<String, Value>>, Failure> {
        let current: Option<Option<String>> = sqlx::query_scalar(
            "SELECT metadata::text FROM vault WHERE id = $1::uuid AND user_id = $2 LIMIT 1",
        )
        .bind(id)
        .bind(user)
        .fetch_optional(&self.db)
        .await?;
        let mut metadata = match current
            .flatten()
            .and_then(|t| serde_json::from_str(&t).ok())
        {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let Some(Value::Object(mut config)) = metadata.remove("oauthConfig") else {
            return Ok(None);
        };
        config.extend(change);
        metadata.insert("oauthConfig".into(), Value::Object(config.clone()));
        let hit = sqlx::query(AssertSqlSafe(format!(
            "UPDATE vault SET metadata = $3::jsonb, updated_at = {NOW_MS}
             WHERE id = $1::uuid AND user_id = $2 AND scope = 'user'"
        )))
        .bind(id)
        .bind(user)
        .bind(Value::Object(metadata).to_string())
        .execute(&self.db)
        .await?
        .rows_affected();
        if hit > 0 {
            audit(&self.db, user, "credential_updated", id, None).await?;
        }
        Ok(Some(config))
    }

    /// `listAccounts`: `[{account?, isDefault}]` as the route answers (scopes and expiry left out).
    pub(crate) async fn list(&self, user: &str, provider: &str) -> Result<Vec<Value>, Failure> {
        let all = entries(&self.db, user, provider).await?;
        let mut known: Vec<String> = all.iter().filter_map(Entry::account).collect();
        let mut out = Vec::new();
        for (i, e) in all.iter().enumerate() {
            let mut account = e.account();
            if account.is_none()
                && let Some(token) = self.token(user, provider, &all, e).await
                && let Some(found) = self.fetch_address(provider, &token).await
                && !known.contains(&found)
            {
                known.push(found.clone());
                let mut change = Map::new();
                change.insert("account".into(), found.clone().into());
                if let Err(err) = self.merge_config(user, &e.id, change).await {
                    tracing::warn!(user, provider, %err, "OAuth: account address not stored; it is asked again next time");
                }
                account = Some(found);
            }
            let mut row = Map::new();
            if let Some(a) = account {
                row.insert("account".into(), a.into());
            }
            row.insert("isDefault".into(), Value::Bool(i == 0));
            out.push(Value::Object(row));
        }
        Ok(out)
    }

    /// `setDefaultAccount`: `Err(message)` is Node's 404.
    pub(crate) async fn set_default(
        &self,
        user: &str,
        provider: &str,
        account: &str,
    ) -> Result<Result<(), String>, Failure> {
        let all = entries(&self.db, user, provider).await?;
        let Some(target) = pick(&all, Some(account)).cloned() else {
            return Ok(Err("That account is not connected.".into()));
        };
        if all[0].id == target.id {
            return Ok(Ok(()));
        }
        let old = self.address_of(user, provider, &all, &all[0]).await;
        let new = self.address_of(user, provider, &all, &target).await;
        move_default_data(&self.db, user, provider, old.as_deref(), new.as_deref()).await?;
        let marked = self.mark_default(user, &all, &target.id).await;
        accounts_changed(user, provider);
        marked?;
        tracing::info!(user, provider, "OAuth default account changed");
        forget_mail_index(&self.db, user, provider).await;
        Ok(Ok(()))
    }

    async fn mark_default(&self, user: &str, among: &[Entry], id: &str) -> Result<(), Failure> {
        for e in among.iter().filter(|e| e.config().is_some()) {
            let mut change = Map::new();
            change.insert("isDefault".into(), Value::Bool(e.id == id));
            self.merge_config(user, &e.id, change).await?;
        }
        Ok(())
    }

    /// `revokeToken`: `Err(message)` is Node's 404.
    pub(crate) async fn revoke(
        &self,
        user: &str,
        provider: &str,
        account: Option<&str>,
    ) -> Result<Result<(), String>, Failure> {
        let all = entries(&self.db, user, provider).await?;
        let picked = account.and_then(|a| pick(&all, Some(a)));
        if account.is_some() && picked.is_none() {
            return Ok(Err("That account is not connected.".into()));
        }
        let doomed: Vec<&Entry> = picked.map_or_else(|| all.iter().collect(), |p| vec![p]);
        let gone = |e: &Entry| doomed.iter().any(|d| d.id == e.id);
        let default_goes = all.first().is_some_and(gone);
        if default_goes && let Some(next) = all.iter().find(|e| !gone(e)) {
            let old = self.address_of(user, provider, &all, &all[0]).await;
            let new = self.address_of(user, provider, &all, next).await;
            move_default_data(&self.db, user, provider, old.as_deref(), new.as_deref()).await?;
        }
        let result = async {
            for e in &doomed {
                if provider == "google"
                    && let Ok(Some(token)) = get_by_id(&self.db, &self.keys, user, &e.id).await
                {
                    let url = format!("{}?token={token}", self.ep.google_revoke);
                    if let Err(err) = self.http.post(url).timeout(TIMEOUT).send().await {
                        tracing::warn!(user, provider, err = %err, "OAuth: could not revoke the token with the provider; deleting it locally");
                    }
                }
                deactivate(&self.db, user, &e.id).await?;
            }
            let rest: Vec<Entry> = all.iter().filter(|e| !gone(e)).cloned().collect();
            if default_goes && let Some(next) = rest.first() {
                self.mark_default(user, &rest, &next.id).await?;
            }
            Ok::<(), Failure>(())
        }
        .await;
        if !doomed.is_empty() {
            accounts_changed(user, provider);
        }
        result?;
        if !doomed.is_empty() {
            tracing::info!(
                user,
                provider,
                accounts = doomed.len(),
                "OAuth token revoked"
            );
        }
        if default_goes {
            forget_mail_index(&self.db, user, provider).await;
        }
        Ok(Ok(()))
    }
}

enum StoreError {
    Message(String),
    Failure(Failure),
}

impl From<Failure> for StoreError {
    fn from(f: Failure) -> Self {
        Self::Failure(f)
    }
}

/// `sameBrowser`: equal non-empty hex, compared in constant time.
fn same_browser(expected: &str, actual: Option<&str>) -> bool {
    let hex = |s: &str| -> Vec<u8> {
        // Buffer.from(s, 'hex') stops at the first bad pair.
        s.as_bytes()
            .chunks_exact(2)
            .map_while(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok())
            .collect()
    };
    let Some(actual) = actual else { return false };
    let (a, b) = (hex(expected), hex(actual));
    !a.is_empty() && a.len() == b.len() && subtle::ConstantTimeEq::ct_eq(&a[..], &b[..]).into()
}

/// `vault.delete`: deactivate and audit.
async fn deactivate(db: &PgPool, user: &str, id: &str) -> Result<(), Failure> {
    let hit = sqlx::query(AssertSqlSafe(format!(
        "UPDATE vault SET is_active = false, updated_at = {NOW_MS}
         WHERE id = $1::uuid AND user_id = $2 AND scope = $3::vault_scope"
    )))
    .bind(id)
    .bind(user)
    .bind(infer_scope(user))
    .execute(db)
    .await?
    .rows_affected();
    if hit > 0 {
        audit(db, user, "credential_deleted", id, None).await?;
    }
    Ok(())
}

/// `accountsChanged`: what keeps a copy of the accounts' data drops it.
pub(crate) fn accounts_changed(user: &str, provider: &str) {
    crate::routes::calendar::forget(user, provider);
}

/// `forgetMailIndex(user, provider)`: best effort, the index sweep retries.
pub(crate) async fn forget_mail_index(db: &PgPool, user: &str, provider: &str) {
    for table in ["email_index", "email_index_state"] {
        if let Err(err) = sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE user_id::text = $1 AND provider = $2"
        )))
        .bind(user)
        .bind(provider)
        .execute(db)
        .await
        {
            tracing::warn!(user, provider, %err, "Mail index not deleted; the next index sweep deletes it");
            return;
        }
    }
}

/// `moveDefaultData` + `moveDefaultAccountData`, in one transaction.
async fn move_default_data(
    db: &PgPool,
    user: &str,
    provider: &str,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<(), Failure> {
    let Some(new) = new else {
        tracing::warn!(
            user,
            provider,
            "New default account has no known address; its triage, snoozes and calendar choices were not moved"
        );
        return Ok(());
    };
    let fresh = new.to_lowercase();
    let stale = old.map(str::to_lowercase);
    if stale.as_deref() == Some(fresh.as_str()) {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    let parked = format!("{provider}:#moving");
    for (to, from) in [
        (parked.clone(), provider.to_owned()),
        (provider.to_owned(), format!("{provider}:{fresh}")),
        (
            format!(
                "{provider}:{}",
                stale.as_deref().unwrap_or(UNKNOWN_PREVIOUS_DEFAULT)
            ),
            parked.clone(),
        ),
    ] {
        sqlx::query(
            "UPDATE email_triage_labels SET provider = $3 WHERE user_id::text = $1 AND provider = $2",
        )
        .bind(user)
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(stale) = &stale {
        sqlx::query("UPDATE email_snoozes SET account = $3 WHERE user_id::text = $1 AND provider = $2 AND account IS NULL")
            .bind(user)
            .bind(provider)
            .bind(stale)
            .execute(&mut *tx)
            .await?;
    }
    let prefs: Option<Option<String>> =
        sqlx::query_scalar("SELECT preferences::text FROM users WHERE id = $1::uuid FOR UPDATE")
            .bind(user)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(Some(text)) = prefs
        && let Ok(Value::Object(mut p)) = serde_json::from_str::<Value>(&text)
        && let Some(Value::Object(cal)) = p.get_mut("calendar")
        && let Some(Value::Array(visible)) = cal.get("visible")
    {
        let keys: Vec<String> = visible
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        let next = rekey_visibility(&keys, provider, stale.as_deref(), &fresh);
        cal.insert("visible".into(), next.into());
        sqlx::query("UPDATE users SET preferences = $2::jsonb WHERE id = $1::uuid")
            .bind(user)
            .bind(Value::Object(p).to_string())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    tracing::info!(
        user,
        provider,
        previous_known = stale.is_some(),
        "accounts: data keyed to the default account moved to the new default"
    );
    Ok(())
}

/// `parseCalendarKey`: `(provider, account, id)`.
pub(crate) fn parse_calendar_key(key: &str) -> Option<(&str, Option<&str>, &str)> {
    let (provider, rest) = key.split_once(':')?;
    if provider != "google" && provider != "microsoft" {
        return None;
    }
    if let Some(next) = rest.find(':')
        && next > 0
        && rest[..next].contains('@')
        && rest.len() > next + 1
    {
        return Some((provider, Some(&rest[..next]), &rest[next + 1..]));
    }
    (!rest.is_empty()).then_some((provider, None, rest))
}

/// `rekeyCalendarVisibility`.
pub(crate) fn rekey_visibility(
    visible: &[String],
    provider: &str,
    old: Option<&str>,
    new: &str,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in visible {
        let next = match parse_calendar_key(key) {
            Some((p, account, id)) if p == provider => match account {
                None => old.map(|o| format!("{provider}:{o}:{id}")),
                Some(a) if a.to_lowercase() == new.to_lowercase() => {
                    Some(format!("{provider}:{id}"))
                }
                Some(_) => Some(key.clone()),
            },
            _ => Some(key.clone()),
        };
        if let Some(n) = next
            && !out.contains(&n)
        {
            out.push(n);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_normalize_and_calendar_keys_move() {
        assert_eq!(
            normalize_account(Some(&json!(" A@B.org "))).as_deref(),
            Some("a@b.org")
        );
        assert_eq!(normalize_account(Some(&json!("a b@c"))), None);
        assert_eq!(normalize_account(Some(&json!("a@b@c"))), None);
        assert_eq!(
            parse_calendar_key("google:x@y.z:cal:1"),
            Some(("google", Some("x@y.z"), "cal:1"))
        );
        assert_eq!(
            parse_calendar_key("google:cal:1"),
            Some(("google", None, "cal:1"))
        );
        assert_eq!(parse_calendar_key("apple:1"), None);
        let v: Vec<String> = [
            "google:primary",
            "google:new@x.org:c1",
            "google:other@x.org:c2",
            "microsoft:m",
        ]
        .map(String::from)
        .into();
        assert_eq!(
            rekey_visibility(&v, "google", Some("old@x.org"), "NEW@x.org"),
            [
                "google:old@x.org:primary",
                "google:c1",
                "google:other@x.org:c2",
                "microsoft:m"
            ]
        );
        assert_eq!(
            rekey_visibility(&v[..1], "google", None, "n@x.org"),
            Vec::<String>::new()
        );
        assert!(same_browser("ab01", Some("ab01")));
        assert!(!same_browser("ab01", Some("ab02")));
        assert!(!same_browser("", Some("")));
        assert!(!same_browser("ab", None));
    }
}
