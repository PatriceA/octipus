//! src/core/mail/sync.ts and sources.ts: received mail into `mail_messages`.
//!
//! A sync claims the account (its `last_sync_at` as it was read), opens the
//! IMAP folder (read-only, `EXAMINE`) or the POP3 drop through the pinned
//! host, fetches what is new since `sync_state` a batch at a time and
//! stores it. Nothing on the server changes. The sweep (`sync_due`) is the
//! cron tick's `syncDueMailAccounts`.
//!
//! IMAP is spoken here directly (the commands `ImapFlow` sends for this
//! flow: `LOGIN`, `EXAMINE`, `UID SEARCH`, `UID FETCH`, `LOGOUT`); POP3 is
//! octipus-tools' [`Pop3Client`].

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use octipus_models::js;
use octipus_tools::mail::connect::{Io, MAX_RAW_BYTES, Pop3Client, pop3_connect};
use octipus_tools::mail::{MailServer, PinnedHost, pin_mail_host};
use regex::Regex;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::parse::{attachments_of, header_date, parse_raw_message, rx, storable};
use crate::AppState;
use crate::pipeline::{Credential, Principal, User, Workspace};
use crate::routes::documents::{IngestInput, ingest};
use crate::routes::spaces::Refusal;

const SYNC_INTERVAL_MS: i64 = 5 * 60_000;
const MAX_BACKOFF_MS: i64 = 60 * 60_000;
const FIRST_SYNC_WINDOW_MS: i64 = 30 * 24 * 60 * 60_000;
const FIRST_SYNC_MAX: usize = 200;
const BATCH: usize = 50;
const MAX_BATCHES: usize = 4;
const SWEEP_LIMIT: i64 = 20;
const CONCURRENCY: usize = 3;
const SYNC_DEADLINE: Duration = Duration::from_mins(10);
const STUCK_SEND_MS: i64 = 15 * 60_000;
const PRUNE_EVERY_MS: i64 = 60 * 60_000;
const TIMEOUT: Duration = Duration::from_secs(30);
const RUNNING_ERROR: &str = "A sync of this mailbox is already running";

/// Accounts synced in this process right now.
static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
static LAST_PRUNE: Mutex<i64> = Mutex::new(0);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The account row a sync reads. Times are Postgres text, compared exactly.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncAccount {
    pub id: String,
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub protocol: String,
    pub incoming: MailServer,
    pub folder: String,
    pub local_network: bool,
    pub file_attachments: bool,
    pub default_protection_level: Option<i64>,
    pub sync_state: Value,
    pub last_sync_at: Option<String>,
    pub updated_at: String,
}

/// The `mail_accounts` columns of [`SyncAccount`] (alias `a`).
pub(crate) const SYNC_ACCOUNT_JSON: &str = "json_build_object('id', a.id, 'userId', a.user_id,
    'workspaceId', a.workspace_id, 'protocol', a.protocol, 'incoming', a.incoming, 'folder', a.folder,
    'localNetwork', a.local_network, 'fileAttachments', a.file_attachments,
    'defaultProtectionLevel', a.default_protection_level, 'syncState', a.sync_state,
    'lastSyncAt', a.last_sync_at::text, 'updatedAt', a.updated_at::text)::text";

/// `FetchedMessage`.
pub(crate) struct Fetched {
    pub remote_id: String,
    pub source: Vec<u8>,
    pub truncated: bool,
    pub size: i64,
    pub unread: bool,
    /// IMAP INTERNALDATE, epoch ms.
    pub received_at: Option<i64>,
}

struct Batch {
    messages: Vec<Fetched>,
    state: Value,
    more: bool,
}

#[derive(Default)]
struct Progress {
    stored: i64,
    more: bool,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `describe(err)`: one line, at most 300 characters.
fn describe(err: &str) -> String {
    let flat = err.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut = &flat[..js::utf16_to_byte(&flat, 300)];
    if cut.is_empty() {
        "The mailbox could not be read".into()
    } else {
        cut.to_owned()
    }
}

/// `syncAccount`: never fails; a failure is recorded on the account.
pub(crate) async fn sync_account(state: &AppState, account: &SyncAccount, now: i64) -> Value {
    let busy = json!({ "stored": 0, "more": true, "error": RUNNING_ERROR });
    let Ok(db) = state.db() else { return busy };
    if lock(&RUNNING).contains(&account.id) {
        return busy;
    }
    match claim(db, account, now).await {
        Ok(true) => {}
        Ok(false) => return busy,
        Err(err) => {
            return json!({ "stored": 0, "more": false, "error": describe(&err.to_string()) });
        }
    }
    lock(&RUNNING).insert(account.id.clone());
    let mut progress = Progress::default();
    let work = run(state, db, account, now, &mut progress);
    let outcome = match tokio::time::timeout(SYNC_DEADLINE, work).await {
        Ok(r) => r,
        Err(_) => Err("The mail sync took too long and was stopped".into()),
    };
    lock(&RUNNING).remove(&account.id);
    let mut answer = json!({ "stored": progress.stored, "more": progress.more });
    match outcome {
        Ok(()) => {
            let done = sqlx::query(
                "UPDATE mail_accounts SET failures = 0, last_error = (SELECT m.filing_error FROM mail_messages m
                   WHERE m.account_id = $1::uuid AND m.filing_error IS NOT NULL ORDER BY m.date DESC LIMIT 1)
                 WHERE id = $1::uuid",
            )
            .bind(&account.id)
            .execute(db)
            .await;
            if let Err(err) = done {
                tracing::warn!(%err, account_id = %account.id, "mail: sync state not saved");
            }
        }
        Err(err) => {
            let error = describe(&err);
            tracing::warn!(account_id = %account.id, error, "mail: sync failed");
            let failed = sqlx::query(
                "UPDATE mail_accounts SET last_error = $2, failures = failures + 1 WHERE id = $1::uuid",
            )
            .bind(&account.id)
            .bind(&error)
            .execute(db)
            .await;
            if let Err(err) = failed {
                tracing::warn!(%err, account_id = %account.id, "mail: sync failure not saved");
            }
            answer["error"] = Value::String(error);
        }
    }
    answer
}

/// `claim`: only if `last_sync_at` is still the one read.
async fn claim(db: &PgPool, account: &SyncAccount, now: i64) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query_scalar::<_, String>(
        "UPDATE mail_accounts SET last_sync_at = 'epoch'::timestamptz + $2 * interval '1 millisecond'
         WHERE id = $1::uuid AND last_sync_at IS NOT DISTINCT FROM $3::timestamptz RETURNING id::text",
    )
    .bind(&account.id)
    .bind(now)
    .bind(account.last_sync_at.as_deref())
    .fetch_optional(db)
    .await?
    .is_some())
}

/// The vault's `mail:<id>:incoming`.
pub(crate) async fn password(
    state: &AppState,
    account_id: &str,
    side: &str,
) -> Result<Option<String>, String> {
    let native = state
        .native
        .as_ref()
        .ok_or("native route without a database")?;
    let keys = native.vault_keys().await.map_err(|e| e.to_string())?;
    crate::routes::vault::get_by_name(
        &native.db,
        &keys,
        "system",
        &format!("mail:{account_id}:{side}"),
    )
    .await
    .map_err(|e| e.to_string())
}

async fn run(
    state: &AppState,
    db: &PgPool,
    account: &SyncAccount,
    now: i64,
    progress: &mut Progress,
) -> Result<(), String> {
    let password = password(state, &account.id, "incoming")
        .await?
        .filter(|p| !p.is_empty())
        .ok_or("No password is stored for this mailbox")?;
    let server = &account.incoming;
    let pinned = pin_mail_host(&server.host, &server.security, account.local_network).await?;
    let mut source = if account.protocol == "pop3" {
        Source::Pop3(pop3_connect(&pinned, server, &password).await?)
    } else {
        Source::Imap(Imap::open(&pinned, server, &password).await?)
    };
    let fetched = fetch_batches(state, db, account, &mut source, now, progress).await;
    source.close().await;
    fetched?;
    retry_unfiled(state, db, account).await;
    Ok(())
}

async fn fetch_batches(
    state: &AppState,
    db: &PgPool,
    account: &SyncAccount,
    source: &mut Source,
    now: i64,
    progress: &mut Progress,
) -> Result<(), String> {
    let since = now - FIRST_SYNC_WINDOW_MS;
    let mut sync_state = account.sync_state.clone();
    for _ in 0..MAX_BATCHES {
        let batch = source
            .fetch_new(db, &account.id, &account.folder, &sync_state, since)
            .await?;
        let mut duplicates = vec![];
        for message in &batch.messages {
            if store_received(state, db, account, message).await {
                progress.stored += 1;
            } else {
                duplicates.push(message.remote_id.clone());
            }
        }
        sync_state = batch.state;
        if account.protocol == "pop3" && !duplicates.is_empty() {
            let mut skipped: Vec<String> = sync_state["skipped"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            for d in duplicates {
                if !skipped.contains(&d) {
                    skipped.push(d);
                }
            }
            sync_state["skipped"] = json!(skipped);
        }
        let saved = sqlx::query_scalar::<_, String>(
            "UPDATE mail_accounts SET sync_state = $2::jsonb
             WHERE id = $1::uuid AND updated_at = $3::timestamptz RETURNING id::text",
        )
        .bind(&account.id)
        .bind(sync_state.to_string())
        .bind(&account.updated_at)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
        progress.more = batch.more;
        if saved.is_none() || !batch.more {
            break;
        }
    }
    Ok(())
}

// ── Storing ─────────────────────────────────────────────────────────────

/// `storeReceived`: `true` stored, `false` a duplicate. A message the
/// database refuses is kept as a placeholder.
async fn store_received(state: &AppState, db: &PgPool, account: &SyncAccount, f: &Fetched) -> bool {
    match insert_received(state, db, account, f).await {
        Ok(stored) => stored,
        Err(err) => {
            tracing::warn!(account_id = %account.id, %err, "mail: a message could not be stored; keeping a placeholder");
            sqlx::query_scalar::<_, String>(
                "INSERT INTO mail_messages (account_id, user_id, workspace_id, status, protection_level,
                   remote_id, subject, unread, date, size)
                 VALUES ($1::uuid, $2::uuid, $3::uuid, 'received', $4::int2, $5,
                   '(this message could not be stored; open it in the mail client)', $6,
                   coalesce('epoch'::timestamptz + $7 * interval '1 millisecond', date_trunc('milliseconds', now())), $8)
                 ON CONFLICT DO NOTHING RETURNING id::text",
            )
            .bind(&account.id)
            .bind(&account.user_id)
            .bind(account.workspace_id.as_deref())
            .bind(account.default_protection_level)
            .bind(storable(&f.remote_id))
            .bind(f.unread)
            .bind(f.received_at)
            .bind(i32::try_from(f.size).unwrap_or(i32::MAX))
            .fetch_optional(db)
            .await
            .inspect_err(|err| tracing::warn!(%err, "mail: placeholder not stored"))
            .ok()
            .flatten()
            .is_some()
        }
    }
}

async fn insert_received(
    state: &AppState,
    db: &PgPool,
    account: &SyncAccount,
    f: &Fetched,
) -> Result<bool, String> {
    let source = f.source.clone();
    let p = tokio::task::spawn_blocking(move || parse_raw_message(&source))
        .await
        .map_err(|e| e.to_string())?;
    #[allow(clippy::cast_precision_loss)]
    let note = if f.truncated {
        format!(
            "[This message is {} MB, too large to keep here. Open it in the mail client.]",
            (f.size as f64 / 1024.0 / 1024.0).round()
        )
    } else {
        String::new()
    };
    let text = if note.is_empty() {
        p.text.clone()
    } else {
        js::trim(&format!("{note}\n\n{}", p.text)).to_owned()
    };
    let attachments = if f.truncated {
        vec![]
    } else {
        p.attachments.clone()
    };
    let mut tx = db.begin().await.map_err(|e| e.to_string())?;
    let id: Option<String> = sqlx::query_scalar(
        "INSERT INTO mail_messages (account_id, user_id, workspace_id, status, protection_level, remote_id,
           message_id_header, in_reply_to, \"references\", from_address, reply_to, to_addresses, cc_addresses,
           subject, snippet, body_text, body_html, attachments, unread, date, size)
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'received', $4::int2, $5, $6, $7, $8, $9::jsonb, $10::jsonb,
           $11::jsonb, $12::jsonb, $13, $14, $15, $16, $17::jsonb, $18,
           coalesce('epoch'::timestamptz + $19 * interval '1 millisecond', date_trunc('milliseconds', now())), $20)
         ON CONFLICT DO NOTHING RETURNING id::text",
    )
    .bind(&account.id)
    .bind(&account.user_id)
    .bind(account.workspace_id.as_deref())
    .bind(account.default_protection_level)
    .bind(storable(&f.remote_id))
    .bind(&p.message_id_header)
    .bind(&p.in_reply_to)
    .bind(&p.references)
    .bind(p.from.as_ref().map(Value::to_string))
    .bind(json!(p.reply_to).to_string())
    .bind(json!(p.to).to_string())
    .bind(json!(p.cc).to_string())
    .bind(&p.subject)
    .bind(if note.is_empty() { &p.snippet } else { &note })
    .bind(&text)
    .bind(if f.truncated { None } else { p.html.as_deref() })
    .bind(json!(attachments).to_string())
    .bind(f.unread)
    .bind(f.received_at.or(p.date))
    .bind(i32::try_from(f.size).unwrap_or(i32::MAX))
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some(id) = id else {
        return Ok(false);
    };
    if !f.truncated {
        sqlx::query("INSERT INTO mail_raw (message_id, raw) VALUES ($1::uuid, $2)")
            .bind(&id)
            .bind(&f.source)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    if account.file_attachments && !f.truncated && !attachments.is_empty() {
        file_attachments(
            state,
            db,
            account,
            &id,
            &p.subject,
            f.source.clone(),
            &[],
            account.default_protection_level,
        )
        .await;
    }
    Ok(true)
}

/// `writerPrincipal(userId, workspaceId)`.
async fn writer(db: &PgPool, user: &str, ws: Option<&str>) -> Result<Option<Principal>, String> {
    let row: Option<(String, bool)> =
        sqlx::query_as("SELECT username, is_active FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(user)
            .fetch_optional(db)
            .await
            .map_err(|e| e.to_string())?;
    let Some((username, true)) = row else {
        return Ok(None);
    };
    let resolved = crate::pipeline::workspace::workspace_named(db, user, ws)
        .await
        .map_err(|e| e.to_string())?;
    let workspace = match resolved {
        None => return Ok(None),
        Some(Workspace::Shared { id, role, archived }) => {
            if Some(id.as_str()) != ws || archived || !matches!(role.as_str(), "owner" | "editor") {
                return Ok(None);
            }
            Workspace::Shared { id, role, archived }
        }
        Some(Workspace::Personal { id }) => {
            if ws.is_some_and(|w| w != id) {
                tracing::warn!(
                    user_id = user,
                    "A writer is no longer in the workspace their content points at"
                );
                return Ok(None);
            }
            Workspace::Personal { id }
        }
    };
    Ok(Some(Principal {
        user: Some(User {
            id: user.to_owned(),
            username,
            is_admin: false,
            scopes: vec![],
            credential: Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: Some(workspace),
    }))
}

/// `fileMailAttachments`: each attachment into the documents of the
/// account's scope; the filed indexes and the first reason on the message.
#[allow(clippy::too_many_arguments)] // Node's signature
async fn file_attachments(
    state: &AppState,
    db: &PgPool,
    account: &SyncAccount,
    message_id: &str,
    subject: &str,
    raw: Vec<u8>,
    already: &[i64],
    level: Option<i64>,
) -> bool {
    let mut filed: Vec<i64> = already.to_vec();
    let mut error: Option<String> = None;
    match writer(db, &account.user_id, account.workspace_id.as_deref()).await {
        Err(e) => error = Some(e),
        Ok(None) => error = Some("The account's author can no longer add documents here".into()),
        Ok(Some(principal)) => {
            let attachments = tokio::task::spawn_blocking(move || attachments_of(&raw))
                .await
                .unwrap_or_default();
            let subject = &subject[..js::utf16_to_byte(subject, 200)];
            for (index, a) in attachments.iter().enumerate() {
                let index = i64::try_from(index).unwrap_or(i64::MAX);
                if filed.contains(&index) {
                    continue;
                }
                let input = IngestInput {
                    bytes: &a.content,
                    original_name: &a.filename,
                    mime_type: &a.content_type,
                    protection_level: level,
                    metadata: Some(json!({
                        "source": "mail", "mailAccountId": account.id,
                        "mailMessageId": message_id, "mailSubject": subject,
                    })),
                };
                match ingest(state, &principal, input).await {
                    Ok(Ok(doc)) => {
                        filed.push(index);
                        if let Some(e) = doc.get("error").and_then(Value::as_str) {
                            error.get_or_insert_with(|| e.to_owned());
                        }
                    }
                    Ok(Err(e)) => {
                        error.get_or_insert(e);
                    }
                    Err(r) => {
                        error.get_or_insert(match r {
                            Refusal::Space(_, m) => m,
                            Refusal::Fail(f) => f.to_string(),
                            Refusal::Reply(_) => "Authentication required".into(),
                        });
                    }
                }
            }
            if filed.len() < attachments.len() {
                error.get_or_insert_with(|| "Not every attachment could be filed".into());
            } else {
                error = None;
            }
        }
    }
    if let Some(e) = &error {
        tracing::warn!(account_id = %account.id, message_id, error = e, "mail: attachment filing incomplete");
    }
    filed.sort_unstable();
    let reason = error.as_deref().map(|e| {
        let full = format!("An attachment could not be filed: {e}");
        full[..js::utf16_to_byte(&full, 300)].to_owned()
    });
    if let Err(err) = sqlx::query(
        "UPDATE mail_messages SET filed_attachments = $2::jsonb, filing_error = $3 WHERE id = $1::uuid",
    )
    .bind(message_id)
    .bind(json!(filed).to_string())
    .bind(reason)
    .execute(db)
    .await
    {
        tracing::warn!(%err, "mail: filing state not saved");
    }
    error.is_none()
}

/// `(id, subject, filed_attachments, protection_level, raw)` of a message to file again.
type Unfiled = (String, String, String, Option<i16>, Vec<u8>);

/// `retryUnfiledAttachments`: a few messages per sync.
async fn retry_unfiled(state: &AppState, db: &PgPool, account: &SyncAccount) {
    if !account.file_attachments {
        return;
    }
    let pending: Vec<Unfiled> = match sqlx::query_as(
        "SELECT m.id::text, m.subject, m.filed_attachments::text, m.protection_level, r.raw
         FROM mail_messages m JOIN mail_raw r ON r.message_id = m.id
         WHERE m.account_id = $1::uuid AND m.filing_error IS NOT NULL LIMIT 10",
    )
    .bind(&account.id)
    .fetch_all(db)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(%err, "mail: unfiled attachments not read");
            return;
        }
    };
    for (id, subject, filed, level, raw) in pending {
        let filed: Vec<i64> = serde_json::from_str(&filed).unwrap_or_default();
        file_attachments(
            state,
            db,
            account,
            &id,
            &subject,
            raw,
            &filed,
            level.map(i64::from),
        )
        .await;
    }
}

// ── The sweep ───────────────────────────────────────────────────────────

/// `syncDueMailAccounts`: the cron tick. Returns how many messages were stored.
///
/// # Errors
/// The queries for stuck sends or due accounts fail.
// ponytail: no caller until the cron tick runs it (cron-runner.ts `startModuleSweeps`, job `mail-sync`).
pub(crate) async fn sync_due(state: &AppState) -> Result<i64, String> {
    let Some(native) = &state.native else {
        return Ok(0);
    };
    if !crate::routes::tool_registry::enabled_modules(native)
        .await
        .contains("mail")
    {
        return Ok(0);
    }
    let db = &native.db;
    let now = now_ms();
    // `reapStuckSends`.
    sqlx::query(
        "UPDATE mail_messages SET status = 'failed', updated_at = 'epoch'::timestamptz + $1 * interval '1 millisecond',
           error = 'The send was interrupted and may have gone out. Check the Sent folder before sending it again.'
         WHERE status = 'sending' AND updated_at < 'epoch'::timestamptz + $2 * interval '1 millisecond'",
    )
    .bind(now)
    .bind(now - STUCK_SEND_MS)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    let prune = {
        let mut last = lock(&LAST_PRUNE);
        let due = now - *last >= PRUNE_EVERY_MS;
        if due {
            *last = now;
        }
        due
    };
    if prune && let Err(err) = super::prune_orphan_passwords(db).await {
        tracing::warn!(%err, "mail: password cleanup failed");
    }
    let due: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {SYNC_ACCOUNT_JSON} FROM mail_accounts a
         WHERE a.enabled
           AND NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.id = a.workspace_id AND w.archived_at IS NOT NULL)
           AND (a.last_sync_at IS NULL OR a.last_sync_at < 'epoch'::timestamptz + $1 * interval '1 millisecond'
                - least({SYNC_INTERVAL_MS} * power(2, least(a.failures, 6)), {MAX_BACKOFF_MS}) * interval '1 millisecond')
         ORDER BY a.last_sync_at ASC NULLS FIRST LIMIT {SWEEP_LIMIT}"
    )))
    .bind(now)
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    let accounts: Vec<SyncAccount> = due
        .iter()
        .filter_map(|t| serde_json::from_str(t).ok())
        .collect();
    let mut stored = 0;
    for chunk in accounts.chunks(CONCURRENCY) {
        // ponytail: chunks of 3 where `mapLimit` refills a slot as soon as one frees.
        let results =
            futures_util::future::join_all(chunk.iter().map(|a| sync_account(state, a, now))).await;
        stored += results
            .iter()
            .filter_map(|r| r["stored"].as_i64())
            .sum::<i64>();
    }
    Ok(stored)
}

// ── Sources ─────────────────────────────────────────────────────────────

enum Source {
    Imap(Imap),
    Pop3(Pop3Client),
}

impl Source {
    async fn fetch_new(
        &mut self,
        db: &PgPool,
        account_id: &str,
        folder: &str,
        state: &Value,
        since: i64,
    ) -> Result<Batch, String> {
        match self {
            Self::Imap(c) => c.fetch_new(folder, state, since).await,
            Self::Pop3(c) => pop3_fetch(c, db, account_id, state, since).await,
        }
    }

    async fn close(self) {
        match self {
            Self::Imap(c) => c.logout().await,
            Self::Pop3(c) => c.quit().await,
        }
    }
}

/// Which of `ids` the account already stores.
async fn known(db: &PgPool, account_id: &str, ids: &[String]) -> Result<HashSet<String>, String> {
    let mut out = HashSet::new();
    for chunk in ids.chunks(1000) {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT remote_id FROM mail_messages WHERE account_id = $1::uuid AND remote_id = ANY($2)",
        )
        .bind(account_id)
        .bind(chunk)
        .fetch_all(db)
        .await
        .map_err(|e| e.to_string())?;
        out.extend(rows);
    }
    Ok(out)
}

/// `headersOf`: TOP, else the whole message's head when it is small enough.
async fn pop3_headers(c: &mut Pop3Client, num: u32, size: u64) -> Result<Option<Vec<u8>>, String> {
    match c.top(num, 0).await {
        Ok(h) => Ok(Some(h)),
        Err(_) if size > MAX_RAW_BYTES as u64 => Ok(None),
        Err(_) => {
            let whole = c.retr(num).await?;
            Ok(Some(
                match whole.windows(4).position(|w| w == b"\r\n\r\n") {
                    Some(end) => whole[..end + 2].to_vec(),
                    None => whole,
                },
            ))
        }
    }
}

async fn pop3_fetch(
    c: &mut Pop3Client,
    db: &PgPool,
    account_id: &str,
    state: &Value,
    since: i64,
) -> Result<Batch, String> {
    let mut listed = c.uidl().await?;
    listed.sort_by_key(|m| m.0);
    let sizes: std::collections::HashMap<u32, u64> = c.list().await?.into_iter().collect();
    let on_server: HashSet<&str> = listed.iter().map(|m| m.1.as_str()).collect();
    let mut skipped: Vec<String> = state["skipped"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|u| on_server.contains(u))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if state.get("skipped").is_none() {
        let first = listed.len().saturating_sub(FIRST_SYNC_MAX);
        skipped.extend(listed[..first].iter().map(|m| m.1.clone()));
        for (num, uid) in &listed[first..] {
            let headers = pop3_headers(c, *num, sizes.get(num).copied().unwrap_or(0)).await?;
            if headers
                .and_then(|h| header_date(&h))
                .is_some_and(|d| d < since)
            {
                skipped.push(uid.clone());
            }
        }
    }
    let mut seen = HashSet::new();
    skipped.retain(|u| seen.insert(u.clone()));
    let candidates: Vec<String> = listed
        .iter()
        .map(|m| m.1.clone())
        .filter(|u| !seen.contains(u))
        .collect();
    let have = known(db, account_id, &candidates).await?;
    let pending: Vec<&(u32, String)> = listed
        .iter()
        .filter(|m| !seen.contains(&m.1) && !have.contains(&m.1))
        .collect();
    let mut messages = vec![];
    for (num, uid) in pending.iter().take(BATCH) {
        let size = sizes.get(num).copied().unwrap_or(0);
        let truncated = size > MAX_RAW_BYTES as u64;
        let source = if truncated {
            pop3_headers(c, *num, size)
                .await?
                .unwrap_or_else(|| b"Subject: (a message too large to fetch)\r\n\r\n".to_vec())
        } else {
            c.retr(*num).await?
        };
        let size = if size > 0 { size } else { source.len() as u64 };
        messages.push(Fetched {
            remote_id: uid.clone(),
            source,
            truncated,
            size: i64::try_from(size).unwrap_or(i64::MAX),
            unread: true,
            received_at: None,
        });
    }
    Ok(Batch {
        messages,
        state: json!({ "skipped": skipped }),
        more: pending.len() > BATCH,
    })
}

/// One IMAP connection, logged in.
struct Imap {
    s: BufReader<Box<dyn Io>>,
    tag: u32,
}

/// One untagged or tagged response: its text (literals left out) and its literals.
struct Unit {
    text: String,
    literals: Vec<Vec<u8>>,
}

static LITERAL: LazyLock<Regex> = LazyLock::new(|| rx(r"\{(\d+)\+?\}$"));

/// An IMAP quoted string.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// RFC 3501 modified UTF-7 for a folder name (`ImapFlow` encodes it).
fn utf7(name: &str) -> String {
    use base64::Engine as _;
    let mut out = String::new();
    let mut run: Vec<u16> = vec![];
    let flush = |run: &mut Vec<u16>, out: &mut String| {
        if run.is_empty() {
            return;
        }
        let bytes: Vec<u8> = run.iter().flat_map(|u| u.to_be_bytes()).collect();
        let b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes);
        out.push('&');
        out.push_str(&b64.replace('/', ","));
        out.push('-');
        run.clear();
    };
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut run, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            let mut buf = [0u16; 2];
            run.extend_from_slice(c.encode_utf16(&mut buf));
        }
    }
    flush(&mut run, &mut out);
    out
}

async fn tls_stream(tcp: TcpStream, name: &str) -> Result<Box<dyn Io>, String> {
    let roots = tokio_rustls::rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let server = tokio_rustls::rustls::pki_types::ServerName::try_from(name.to_owned())
        .map_err(|e| e.to_string())?;
    let tls = tokio::time::timeout(
        TIMEOUT,
        tokio_rustls::TlsConnector::from(Arc::new(config)).connect(server, tcp),
    )
    .await
    .map_err(|_| "The TLS handshake timed out".to_owned())?
    .map_err(|e| e.to_string())?;
    Ok(Box::new(tls))
}

/// IMAP's `dd-Mon-yyyy` (UTC) of epoch ms.
fn imap_date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%d-%b-%Y")
        .to_string()
}

fn parse_uids(units: &[Unit]) -> Vec<u32> {
    let mut out: Vec<u32> = units
        .iter()
        .filter_map(|u| u.text.strip_prefix("* SEARCH"))
        .flat_map(|rest| {
            rest.split_whitespace()
                .filter_map(|n| n.parse().ok())
                .collect::<Vec<_>>()
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn field<'a>(text: &'a str, re: &Regex) -> Option<&'a str> {
    re.captures(text).and_then(|c| c.get(1)).map(|m| m.as_str())
}

impl Imap {
    async fn open(
        pinned: &PinnedHost,
        server: &MailServer,
        password: &str,
    ) -> Result<Self, String> {
        let tcp = match tokio::time::timeout(
            TIMEOUT,
            TcpStream::connect((pinned.address.as_str(), server.port)),
        )
        .await
        {
            Err(_) => return Err("Connection timed out".into()),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                return Err(format!(
                    "connect ECONNREFUSED {}:{}",
                    pinned.address, server.port
                ));
            }
            Ok(Err(e)) => return Err(e.to_string()),
            Ok(Ok(s)) => s,
        };
        let name = pinned
            .servername
            .clone()
            .unwrap_or_else(|| pinned.address.clone());
        let mut c = match server.security.as_str() {
            "tls" => Self {
                s: BufReader::new(tls_stream(tcp, &name).await?),
                tag: 0,
            },
            "starttls" => {
                let tcp = starttls(tcp).await?;
                Self {
                    s: BufReader::new(tls_stream(tcp, &name).await?),
                    tag: 0,
                }
            }
            _ => Self {
                s: BufReader::new(Box::new(tcp) as Box<dyn Io>),
                tag: 0,
            },
        };
        if server.security != "starttls" {
            c.greeting().await?;
        }
        c.command(&format!(
            "LOGIN {} {}",
            quote(&server.username),
            quote(password)
        ))
        .await
        .map_err(|_| "The server refused the login".to_owned())?;
        Ok(c)
    }

    async fn greeting(&mut self) -> Result<(), String> {
        let hello = self.unit().await?;
        if hello.text.starts_with("* BYE") || hello.text.starts_with("* NO") {
            return Err(js::trim(&hello.text).to_owned());
        }
        Ok(())
    }

    /// One response unit, literals read through.
    async fn unit(&mut self) -> Result<Unit, String> {
        let mut text = String::new();
        let mut literals = vec![];
        loop {
            let mut line = Vec::new();
            let n = tokio::time::timeout(
                TIMEOUT * 4,
                (&mut self.s).take(64 * 1024).read_until(b'\n', &mut line),
            )
            .await
            .map_err(|_| "Socket timeout".to_owned())?
            .map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("Connection closed".into());
            }
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            text.push_str(line);
            let Some(size) = field(line, &LITERAL).and_then(|n| n.parse::<usize>().ok()) else {
                return Ok(Unit { text, literals });
            };
            if size > MAX_RAW_BYTES + 1024 * 1024 {
                return Err("The server sent a response that is too large".into());
            }
            let mut buf = vec![0; size];
            tokio::time::timeout(TIMEOUT * 4, self.s.read_exact(&mut buf))
                .await
                .map_err(|_| "Socket timeout".to_owned())?
                .map_err(|e| e.to_string())?;
            literals.push(buf);
        }
    }

    /// Send a command; its untagged responses, or the server's refusal.
    async fn command(&mut self, cmd: &str) -> Result<Vec<Unit>, String> {
        self.tag += 1;
        let tag = format!("A{}", self.tag);
        self.s
            .get_mut()
            .write_all(format!("{tag} {cmd}\r\n").as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut units = vec![];
        loop {
            let u = self.unit().await?;
            if let Some(rest) = u.text.strip_prefix(&format!("{tag} ")) {
                return if rest.len() >= 2 && rest[..2].eq_ignore_ascii_case("OK") {
                    Ok(units)
                } else {
                    Err(js::trim(rest.get(3..).unwrap_or(rest)).to_owned())
                };
            }
            units.push(u);
        }
    }

    #[allow(clippy::too_many_lines)] // `fetchNew` of sources.ts step by step
    async fn fetch_new(
        &mut self,
        folder: &str,
        state: &Value,
        since: i64,
    ) -> Result<Batch, String> {
        static VALIDITY: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\[UIDVALIDITY (\d+)\]"));
        static NEXT: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\[UIDNEXT (\d+)\]"));
        let opened = self
            .command(&format!("EXAMINE {}", quote(&utf7(folder))))
            .await
            .map_err(|_| format!("The folder {folder} could not be opened"))?;
        let validity = opened
            .iter()
            .find_map(|u| field(&u.text, &VALIDITY))
            .unwrap_or("0")
            .to_owned();
        let uid_next: Option<u32> = opened
            .iter()
            .find_map(|u| field(&u.text, &NEXT))
            .and_then(|n| n.parse().ok());
        let last = (state["uidValidity"].as_str() == Some(validity.as_str()))
            .then(|| state["lastUid"].as_u64())
            .flatten()
            .and_then(|n| u32::try_from(n).ok());
        let from = if let Some(n) = last {
            n
        } else {
            // A first sync (or the folder was rebuilt): the newest of the window.
            let found = parse_uids(
                &self
                    .command(&format!("UID SEARCH SINCE {}", imap_date(since)))
                    .await?,
            );
            let candidates = &found[found.len().saturating_sub(FIRST_SYNC_MAX)..];
            match (candidates.first(), uid_next) {
                (Some(first), _) => first - 1,
                (None, Some(n)) if n > 0 => n - 1,
                _ => 0,
            }
        };
        let uids: Vec<u32> = parse_uids(
            &self
                .command(&format!("UID SEARCH UID {}:*", from + 1))
                .await?,
        )
        .into_iter()
        .filter(|u| *u > from)
        .collect();
        let batch = &uids[..uids.len().min(BATCH)];
        let mut meta: Vec<(u32, i64, bool, Option<i64>)> = vec![];
        if !batch.is_empty() {
            static UID: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\bUID (\d+)"));
            static SIZE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\bRFC822\.SIZE (\d+)"));
            static FLAGS: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\bFLAGS \(([^)]*)\)"));
            static DATE: LazyLock<Regex> = LazyLock::new(|| rx(r#"(?i)\bINTERNALDATE "([^"]*)""#));
            let set = batch
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            for u in self
                .command(&format!(
                    "UID FETCH {set} (UID FLAGS RFC822.SIZE INTERNALDATE)"
                ))
                .await?
            {
                let Some(uid) = field(&u.text, &UID).and_then(|n| n.parse::<u32>().ok()) else {
                    continue;
                };
                if !batch.contains(&uid) || meta.iter().any(|(m, ..)| *m == uid) {
                    continue;
                }
                let size: i64 = field(&u.text, &SIZE)
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                let seen = field(&u.text, &FLAGS).is_some_and(|f| {
                    f.split_whitespace()
                        .any(|x| x.eq_ignore_ascii_case("\\Seen"))
                });
                let received = field(&u.text, &DATE).and_then(|d| {
                    chrono::DateTime::parse_from_str(js::trim(d), "%d-%b-%Y %H:%M:%S %z")
                        .ok()
                        .map(|t| t.timestamp_millis())
                });
                meta.push((uid, size, !seen, received));
            }
        }
        meta.sort_by_key(|m| m.0);
        let mut messages = vec![];
        for (uid, size, unread, received_at) in meta {
            let truncated = usize::try_from(size).unwrap_or(usize::MAX) > MAX_RAW_BYTES;
            let item = if truncated {
                "BODY.PEEK[HEADER]"
            } else {
                "BODY.PEEK[]"
            };
            let units = self
                .command(&format!("UID FETCH {uid} (UID {item})"))
                .await?;
            let Some(source) = units
                .into_iter()
                .find_map(|u| u.literals.into_iter().next())
            else {
                continue;
            };
            messages.push(Fetched {
                remote_id: format!("{validity}:{uid}"),
                source,
                truncated,
                size,
                unread,
                received_at,
            });
        }
        let next = batch.last().copied().unwrap_or(from);
        Ok(Batch {
            messages,
            state: json!({ "uidValidity": validity, "lastUid": next }),
            more: uids.len() > batch.len(),
        })
    }

    async fn logout(mut self) {
        let _ = tokio::time::timeout(TIMEOUT, self.command("LOGOUT")).await;
        let _ = self.s.get_mut().shutdown().await;
    }
}

/// The greeting and `STARTTLS` in plain text; the plain bytes after it are dropped.
async fn starttls(tcp: TcpStream) -> Result<TcpStream, String> {
    let mut s = BufReader::new(tcp);
    let read = async |s: &mut BufReader<TcpStream>| {
        let mut line = String::new();
        let n = tokio::time::timeout(TIMEOUT, (&mut *s).take(64 * 1024).read_line(&mut line))
            .await
            .map_err(|_| "Socket timeout".to_owned())?
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("Connection closed".to_owned());
        }
        Ok(line)
    };
    let hello = read(&mut s).await?;
    if hello.starts_with("* BYE") || hello.starts_with("* NO") {
        return Err(js::trim(&hello).to_owned());
    }
    s.get_mut()
        .write_all(b"A0 STARTTLS\r\n")
        .await
        .map_err(|e| e.to_string())?;
    loop {
        let line = read(&mut s).await?;
        if let Some(rest) = line.strip_prefix("A0 ") {
            if rest.len() >= 2 && rest[..2].eq_ignore_ascii_case("OK") {
                return Ok(s.into_inner());
            }
            return Err(js::trim(rest).to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imap_helpers() {
        assert_eq!(utf7("Gesendete Objekte"), "Gesendete Objekte");
        assert_eq!(utf7("Entwürfe & Co"), "Entw&APw-rfe &- Co");
        assert_eq!(imap_date(1_797_328_800_000), "15-Dec-2026");
        assert_eq!(quote(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(describe("  a \n b "), "a b");
        assert_eq!(describe(""), "The mailbox could not be read");
    }
}
