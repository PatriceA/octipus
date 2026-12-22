//! [`PgMail`]: the [`MailHost`] over Postgres.
//!
//! Native here: the mail repository the tool uses
//! (src/db/repositories/mail.ts `accounts`, `account`, `list`, `message`,
//! `createDraft`, `claimForSend`, `finishSend`) through the scope of
//! `reposFor(context)`: personally the owner's mailboxes under the personal
//! workspace rule, in a space the space's mailboxes (none for a guest), with
//! the space role's `can('write')` before a draft or a send. The session
//! protection level (`readLevel`) is the shared [`SessionLevels`].
//!
//! Injected by the caller: the vault's system secret read (octipus-api's
//! `vault.getByName('system', …)`, with its access count and audit) and
//! `emailChannel.accountId` from the live config.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use octipus_models::js;
use sqlx::PgPool;

use super::{MailAccount, MailDraftWrite, MailHost, MailListFilter, MailMessage, SendOutcome};
use crate::ToolContext;
use crate::session_level::{SessionLevels, is_uuid};

/// What a repository failure answers. Node's answer carries Drizzle's
/// `Failed query: <sql>` (known issue #10); Rust gives no SQL.
const QUERY_FAILED: &str = "Mail query failed.";
/// Drafts and failed sends may be changed or sent (`EDITABLE`).
const EDITABLE: &str = "('draft', 'failed')";
/// `new Date()` as Drizzle stores it.
const NOW_MS: &str = "date_trunc('milliseconds', now())";

/// `vault.getSystemSecret(name)`: the value, `None` when absent or unreadable.
pub type SystemSecret = Box<dyn Fn(String) -> BoxFuture<'static, Option<String>> + Send + Sync>;
/// `getConfig().emailChannel.accountId`, read at each call (hot reload).
pub type ChannelAccount = Box<dyn Fn() -> Option<String> + Send + Sync>;

/// ISO time of a column, as `Date.toJSON()` gives it.
fn iso(col: &str) -> String {
    format!(r#"to_char({col} AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')"#)
}

/// A `mail_accounts` row (alias `a`) as [`MailAccount`] JSON.
fn account_json() -> String {
    format!(
        "json_build_object('id', a.id, 'label', a.label, 'address', a.address,
           'displayName', a.display_name, 'protocol', a.protocol, 'incoming', a.incoming,
           'outgoing', a.outgoing, 'enabled', a.enabled,
           'defaultProtectionLevel', a.default_protection_level, 'localNetwork', a.local_network,
           'lastSyncAt', {}, 'lastError', a.last_error)::text",
        iso("a.last_sync_at")
    )
}

/// A `mail_messages` row (alias `m`) as [`MailMessage`] JSON; a summary
/// (`MailSummaryRow`) leaves the bodies out.
fn message_json(bodies: bool) -> String {
    let bodies = if bodies {
        "'bodyText', m.body_text, 'bodyHtml', m.body_html,"
    } else {
        ""
    };
    format!(
        "json_build_object('id', m.id, 'accountId', m.account_id, 'status', m.status,
           'fromAddress', m.from_address, 'toAddresses', m.to_addresses,
           'ccAddresses', m.cc_addresses, 'replyTo', m.reply_to, 'subject', m.subject,
           'snippet', m.snippet, {bodies} 'date', {}, 'unread', m.unread,
           'attachments', m.attachments, 'protectionLevel', m.protection_level,
           'messageIdHeader', m.message_id_header, 'inReplyTo', m.in_reply_to,
           'references', m.\"references\", 'error', m.error)::text",
        iso("m.date")
    )
}

/// Where a call reads and writes (`RepoScope`): `$1` the user, `$2` the
/// workspace (personal: the agent's, may be null; space: the space).
enum Scope {
    Personal,
    Space { role: String },
}

impl Scope {
    /// `scope.shared(t)` on alias `t`.
    fn rows(&self, t: &str) -> String {
        match self {
            Self::Personal => format!(
                "{t}.user_id = $1::uuid
                 AND ($2::uuid IS NULL OR {t}.workspace_id = $2::uuid OR {t}.workspace_id IS NULL)
                 AND ({t}.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = {t}.workspace_id AND pw.kind = 'personal'))"
            ),
            // A guest reaches no shared row (S6); `$1` is typed but unused.
            Self::Space { role } => format!(
                "{t}.workspace_id = $2::uuid AND $1::uuid IS NOT NULL{}",
                if role == "guest" { " AND FALSE" } else { "" }
            ),
        }
    }

    /// `scope.can('write')`: always personally; in a space owners and editors
    /// (an agent's space is never archived: `agentPrincipal`).
    fn can_write(&self) -> Result<(), String> {
        match self {
            Self::Space { role } if role != "owner" && role != "editor" => {
                Err(format!("Your role ({role}) cannot write in this space"))
            }
            _ => Ok(()),
        }
    }
}

pub struct PgMail {
    db: PgPool,
    levels: Arc<SessionLevels>,
    secret: SystemSecret,
    channel: ChannelAccount,
}

impl PgMail {
    #[must_use]
    pub fn new(
        db: PgPool,
        levels: Arc<SessionLevels>,
        secret: SystemSecret,
        channel: ChannelAccount,
    ) -> Self {
        Self {
            db,
            levels,
            secret,
            channel,
        }
    }

    /// `agentPrincipal(context)` → `contentRepos`: the scope and its `$2`.
    /// In a space the role is the member's stored one (Node: `context.space.role`).
    async fn scope(&self, ctx: &ToolContext) -> Result<(Scope, Option<String>), String> {
        if ctx.user_id.is_empty() {
            return Err(
                "Agent context has no userId: a tool reading user data needs the user it works for"
                    .into(),
            );
        }
        if !ctx.in_space {
            return Ok((Scope::Personal, ctx.workspace_id.clone()));
        }
        let Some(space) = ctx.space.as_ref() else {
            return Err("Space not found".into());
        };
        let role: Option<String> = if is_uuid(&space.workspace_id) && is_uuid(&ctx.user_id) {
            sqlx::query_scalar(
                "SELECT role FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid",
            )
            .bind(&space.workspace_id)
            .bind(&ctx.user_id)
            .fetch_optional(&self.db)
            .await
            .map_err(failed)?
        } else {
            None
        };
        let role = role.ok_or("Space not found")?;
        Ok((Scope::Space { role }, Some(space.workspace_id.clone())))
    }

    /// One JSON row per result of `sql` (`$1` user, `$2` workspace, then `binds` from `$3`).
    async fn rows<T: serde::de::DeserializeOwned>(
        &self,
        ctx: &ToolContext,
        ws: Option<&str>,
        sql: String,
        binds: Vec<Bind>,
    ) -> Result<Vec<T>, String> {
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
            .bind(&ctx.user_id)
            .bind(ws);
        for b in binds {
            query = match b {
                Bind::Text(v) => query.bind(v),
                Bind::Int(v) => query.bind(v),
                Bind::Bool(v) => query.bind(v),
            };
        }
        let texts = query.fetch_all(&self.db).await.map_err(failed)?;
        texts
            .iter()
            .map(|t| serde_json::from_str(t).map_err(|e| e.to_string()))
            .collect()
    }
}

enum Bind {
    Text(Option<String>),
    Int(Option<i64>),
    Bool(bool),
}

#[allow(clippy::needless_pass_by_value)] // used as `map_err(failed)`
fn failed(err: sqlx::Error) -> String {
    tracing::warn!(%err, "mail: query failed");
    QUERY_FAILED.to_owned()
}

/// `text.replace(/\s+/g, ' ').trim().slice(0, n)` (UTF-16 units).
fn squeeze(text: &str, n: usize) -> String {
    let joined = text
        .split(js::js_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    joined[..js::utf16_to_byte(&joined, n)].to_owned()
}

impl PgMail {
    /// `MailRepo.createDraft(account, data, protectionLevel, pluginSource)`.
    ///
    /// # Errors
    /// The scope refuses, the account is not reached, or the query fails.
    pub async fn insert_draft(
        &self,
        ctx: &ToolContext,
        account: &MailAccount,
        data: MailDraftWrite,
        protection_level: Option<Option<i64>>,
        plugin_source: Option<serde_json::Value>,
    ) -> Result<MailMessage, String> {
        let (scope, ws) = self.scope(ctx).await?;
        scope.can_write()?;
        if !is_uuid(&account.id) {
            return Err("Mail account not found".into());
        }
        // The account is read again in the scope; its owner, workspace,
        // address and default level are the row's.
        let sql = format!(
            "INSERT INTO mail_messages AS m (account_id, user_id, workspace_id, status, protection_level,
                from_address, snippet, author_id, date, to_addresses, cc_addresses, subject, body_text,
                in_reply_to, \"references\", plugin_source)
             SELECT a.id, a.user_id, a.workspace_id, 'draft',
                CASE WHEN $4 THEN $5::int2 ELSE a.default_protection_level END,
                jsonb_strip_nulls(jsonb_build_object('address', a.address, 'name', nullif(a.display_name, ''))),
                $6, $1::uuid, {NOW_MS}, $7::jsonb, $8::jsonb, $9, $10, $11, $12, $13::jsonb
             FROM mail_accounts a WHERE a.id = $3::uuid AND {}
             RETURNING {}",
            scope.rows("a"),
            message_json(true)
        );
        let json = |v: &[super::MailAddress]| serde_json::to_string(v).map_err(|e| e.to_string());
        let binds = vec![
            Bind::Text(Some(account.id.clone())),
            Bind::Bool(protection_level.is_some()),
            Bind::Int(protection_level.flatten()),
            Bind::Text(Some(squeeze(&data.body_text, 200))),
            Bind::Text(Some(json(&data.to_addresses)?)),
            Bind::Text(Some(json(&data.cc_addresses)?)),
            Bind::Text(Some(data.subject)),
            Bind::Text(Some(data.body_text)),
            Bind::Text(data.in_reply_to),
            Bind::Text(data.references),
            Bind::Text(plugin_source.map(|v| v.to_string())),
        ];
        self.rows(ctx, ws.as_deref(), sql, binds)
            .await?
            .pop()
            .ok_or_else(|| "Mail account not found".into())
    }

    /// `MailRepo.updateDraft(id, patch)`: `None` fields stay; the draft is
    /// a draft again. `None` when it is not one any more.
    ///
    /// # Errors
    /// The scope refuses, or the query fails.
    pub async fn update_draft(
        &self,
        ctx: &ToolContext,
        id: &str,
        patch: DraftPatch,
    ) -> Result<Option<MailMessage>, String> {
        let (scope, ws) = self.scope(ctx).await?;
        scope.can_write()?;
        if !is_uuid(id) {
            return Ok(None);
        }
        let json = |v: Option<Vec<super::MailAddress>>| {
            v.map(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
                .transpose()
        };
        let snippet = patch.body_text.as_deref().map(|b| squeeze(b, 200));
        let sql = format!(
            "UPDATE mail_messages AS m SET
                to_addresses = coalesce($4::jsonb, m.to_addresses),
                cc_addresses = coalesce($5::jsonb, m.cc_addresses),
                subject = coalesce($6, m.subject),
                body_text = coalesce($7, m.body_text),
                snippet = coalesce($8, m.snippet),
                status = 'draft', error = NULL, date = {NOW_MS}, updated_at = {NOW_MS}
             WHERE m.id = $3::uuid AND m.status IN {EDITABLE} AND {}
             RETURNING {}",
            scope.rows("m"),
            message_json(true)
        );
        let binds = vec![
            Bind::Text(Some(id.into())),
            Bind::Text(json(patch.to_addresses)?),
            Bind::Text(json(patch.cc_addresses)?),
            Bind::Text(patch.subject),
            Bind::Text(patch.body_text),
            Bind::Text(snippet),
        ];
        Ok(self.rows(ctx, ws.as_deref(), sql, binds).await?.pop())
    }

    /// `MailRepo.setProtectionLevel(id, level, true)`: raised only.
    ///
    /// # Errors
    /// The scope refuses, or the query fails.
    pub async fn raise_protection_level(
        &self,
        ctx: &ToolContext,
        id: &str,
        level: i64,
    ) -> Result<(), String> {
        let (scope, ws) = self.scope(ctx).await?;
        scope.can_write()?;
        if !is_uuid(id) {
            return Ok(());
        }
        let sql = format!(
            "UPDATE mail_messages AS m SET protection_level = $4::int2, updated_at = {NOW_MS}
             WHERE m.id = $3::uuid AND {} AND coalesce(m.protection_level, 4) <= $4::int
             RETURNING m.id::text",
            scope.rows("m")
        );
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
            .bind(&ctx.user_id)
            .bind(ws.as_deref())
            .bind(id)
            .bind(level)
            .fetch_optional(&self.db)
            .await
            .map(|_| ())
            .map_err(failed)
    }

    /// `message.pluginSource.replyTo` of a message the scope reaches.
    ///
    /// # Errors
    /// The query fails.
    pub async fn plugin_reply_to(
        &self,
        ctx: &ToolContext,
        id: &str,
    ) -> Result<Option<String>, String> {
        let (scope, ws) = self.scope(ctx).await?;
        if !is_uuid(id) {
            return Ok(None);
        }
        let sql = format!(
            "SELECT (m.plugin_source->>'replyTo') FROM mail_messages m
             WHERE m.id = $3::uuid AND {} AND m.plugin_source->>'replyTo' <> ''",
            scope.rows("m")
        );
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
            .bind(&ctx.user_id)
            .bind(ws.as_deref())
            .bind(id)
            .fetch_optional(&self.db)
            .await
            .map_err(failed)
    }
}

/// `Partial<MailDraftWrite>` of `MailRepo.updateDraft`.
#[derive(Clone, Debug, Default)]
pub struct DraftPatch {
    pub to_addresses: Option<Vec<super::MailAddress>>,
    pub cc_addresses: Option<Vec<super::MailAddress>>,
    pub subject: Option<String>,
    pub body_text: Option<String>,
}

impl MailHost for PgMail {
    async fn accounts(&self, ctx: &ToolContext) -> Result<Vec<MailAccount>, String> {
        let (scope, ws) = self.scope(ctx).await?;
        let sql = format!(
            "SELECT {} FROM mail_accounts a WHERE {} ORDER BY a.label",
            account_json(),
            scope.rows("a")
        );
        self.rows(ctx, ws.as_deref(), sql, Vec::new()).await
    }

    async fn account(&self, ctx: &ToolContext, id: &str) -> Result<Option<MailAccount>, String> {
        let (scope, ws) = self.scope(ctx).await?;
        if !is_uuid(id) {
            return Ok(None);
        }
        let sql = format!(
            "SELECT {} FROM mail_accounts a WHERE a.id = $3::uuid AND {} LIMIT 1",
            account_json(),
            scope.rows("a")
        );
        let mut found = self
            .rows(ctx, ws.as_deref(), sql, vec![Bind::Text(Some(id.into()))])
            .await?;
        Ok(found.pop())
    }

    async fn list(&self, ctx: &ToolContext, f: MailListFilter) -> Result<Vec<MailMessage>, String> {
        let (scope, ws) = self.scope(ctx).await?;
        let account = f.account_id.filter(|id| !id.is_empty());
        if account.as_deref().is_some_and(|id| !is_uuid(id)) {
            return Ok(Vec::new());
        }
        // `likePattern`: `\`, `%` and `_` match themselves.
        let pattern =
            f.q.as_deref()
                .map(js::trim)
                .filter(|q| !q.is_empty())
                .map(|q| {
                    let mut p = String::from("%");
                    for c in q.chars() {
                        if matches!(c, '\\' | '%' | '_') {
                            p.push('\\');
                        }
                        p.push(c);
                    }
                    p.push('%');
                    p
                });
        let sql = format!(
            "SELECT {} FROM mail_messages m WHERE {}
               AND ($3::uuid IS NULL OR m.account_id = $3::uuid)
               AND ($4::text IS NULL OR m.status = $4)
               AND (NOT $5 OR m.unread)
               AND ($6::text IS NULL OR m.subject ILIKE $6 OR m.snippet ILIKE $6
                    OR m.from_address->>'address' ILIKE $6 OR m.from_address->>'name' ILIKE $6)
               AND ($8::int IS NULL OR coalesce(m.protection_level, 4) <= $8)
               AND ($9::timestamptz IS NULL OR m.date < $9::timestamptz
                    OR (m.date = $9::timestamptz AND m.id < $10::uuid))
             ORDER BY m.date DESC, m.id DESC LIMIT $7",
            message_json(false),
            scope.rows("m")
        );
        // `before` counts only with a UUID id (`isUuid(filter.before.id)`).
        let before = f.before.filter(|(_, id)| is_uuid(id));
        let binds = vec![
            Bind::Text(account),
            Bind::Text(f.status.filter(|s| !s.is_empty())),
            Bind::Bool(f.unread),
            Bind::Text(pattern),
            Bind::Int(Some(f.limit.clamp(1, 200))),
            Bind::Int(f.max_level),
            Bind::Text(before.as_ref().map(|b| b.0.clone())),
            Bind::Text(before.map(|b| b.1)),
        ];
        self.rows(ctx, ws.as_deref(), sql, binds).await
    }

    async fn message(&self, ctx: &ToolContext, id: &str) -> Result<Option<MailMessage>, String> {
        let (scope, ws) = self.scope(ctx).await?;
        if !is_uuid(id) {
            return Ok(None);
        }
        let sql = format!(
            "SELECT {} FROM mail_messages m WHERE m.id = $3::uuid AND {} LIMIT 1",
            message_json(true),
            scope.rows("m")
        );
        let mut found = self
            .rows(ctx, ws.as_deref(), sql, vec![Bind::Text(Some(id.into()))])
            .await?;
        Ok(found.pop())
    }

    async fn create_draft(
        &self,
        ctx: &ToolContext,
        account: &MailAccount,
        data: MailDraftWrite,
        protection_level: Option<Option<i64>>,
    ) -> Result<MailMessage, String> {
        self.insert_draft(ctx, account, data, protection_level, None)
            .await
    }

    async fn claim_for_send(
        &self,
        ctx: &ToolContext,
        id: &str,
        e: &MailMessage,
    ) -> Result<Option<MailMessage>, String> {
        let (scope, ws) = self.scope(ctx).await?;
        scope.can_write()?;
        if !is_uuid(id) {
            return Ok(None);
        }
        let sql = format!(
            "UPDATE mail_messages AS m SET status = 'sending', error = NULL, author_id = $1::uuid,
                updated_at = {NOW_MS}
             WHERE m.id = $3::uuid AND m.status IN {EDITABLE} AND {}
               AND m.to_addresses = $4::jsonb AND m.cc_addresses = $5::jsonb
               AND m.subject = $6 AND m.body_text = $7
               AND m.body_html IS NOT DISTINCT FROM $8
               AND m.in_reply_to IS NOT DISTINCT FROM $9
               AND m.\"references\" IS NOT DISTINCT FROM $10
             RETURNING {}",
            scope.rows("m"),
            message_json(true)
        );
        let json = |v: &[super::MailAddress]| serde_json::to_string(v).map_err(|e| e.to_string());
        let binds = vec![
            Bind::Text(Some(id.into())),
            Bind::Text(Some(json(&e.to_addresses)?)),
            Bind::Text(Some(json(&e.cc_addresses)?)),
            Bind::Text(Some(e.subject.clone())),
            Bind::Text(Some(e.body_text.clone())),
            Bind::Text(e.body_html.clone()),
            Bind::Text(e.in_reply_to.clone()),
            Bind::Text(e.references.clone()),
        ];
        Ok(self.rows(ctx, ws.as_deref(), sql, binds).await?.pop())
    }

    async fn finish_send(&self, id: &str, outcome: SendOutcome) -> Result<(), String> {
        if !is_uuid(id) {
            return Ok(());
        }
        let query = match outcome {
            SendOutcome::Sent { message_id_header } => sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE mail_messages SET status = 'sent', message_id_header = $2, date = {NOW_MS},
                    error = NULL, updated_at = {NOW_MS}
                 WHERE id = $1::uuid AND status = 'sending'"
            )))
            .bind(id.to_owned())
            .bind(message_id_header),
            SendOutcome::Failed { error } => sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE mail_messages SET status = 'failed', error = $2, updated_at = {NOW_MS}
                 WHERE id = $1::uuid AND status = 'sending'"
            )))
            .bind(id.to_owned())
            .bind(error[..js::utf16_to_byte(&error, 500)].to_owned()),
        };
        query.execute(&self.db).await.map(|_| ()).map_err(failed)
    }

    async fn password(&self, account_id: &str, side: &str) -> Result<Option<String>, String> {
        Ok((self.secret)(format!("mail:{account_id}:{side}")).await)
    }

    fn read_level(&self, session_id: &str, level: Option<i64>) -> Option<i64> {
        self.levels.read_level(session_id, level)
    }

    fn channel_account_id(&self) -> Option<String> {
        (self.channel)()
            .map(|id| js::trim(&id).to_owned())
            .filter(|id| !id.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squeeze_matches_node() {
        assert_eq!(squeeze("  a \n\t b  ", 200), "a b");
        assert_eq!(squeeze("", 200), "");
        assert_eq!(squeeze(&"é".repeat(300), 200), "é".repeat(200));
    }

    #[test]
    fn space_roles_write() {
        let role = |r: &str| Scope::Space { role: r.into() };
        assert!(role("owner").can_write().is_ok());
        assert!(role("editor").can_write().is_ok());
        assert_eq!(
            role("viewer").can_write().unwrap_err(),
            "Your role (viewer) cannot write in this space"
        );
        assert!(Scope::Personal.can_write().is_ok());
        assert!(role("guest").rows("m").ends_with("AND FALSE"));
    }
}
