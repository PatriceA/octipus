//! IMAP / POP3 mail in the Email page's shapes (src/core/email/imap-mailbox.ts),
//! read through the caller's content scope, and the protection gate that
//! keeps level 3-4 mail on local models.

use std::sync::{Arc, LazyLock};

use octipus_models::registry::PLUGIN_PROVIDER;
use regex::Regex;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{MErr, Obj};
use crate::AppState;
use crate::pipeline::{Principal, Workspace};
use crate::protection_policy::{CONFIDENTIAL, Policy};

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .unwrap_or_else(|_| unreachable!())
});

pub(crate) fn is_uuid(s: &str) -> bool {
    UUID.is_match(s)
}

/// `isImapMailbox`.
pub(crate) fn is_imap_key(key: &str) -> bool {
    key.strip_prefix("imap:").is_some_and(is_uuid)
}

/// `contentRepos(principal)`'s mail scope: `$1` the user, `$2` the workspace.
#[derive(Clone)]
pub(crate) struct Scope {
    user: String,
    ws: Option<String>,
    /// In a space: the caller is a guest.
    space_guest: Option<bool>,
}

impl Scope {
    pub(super) fn personal(user: &str) -> Self {
        Self {
            user: user.to_owned(),
            ws: None,
            space_guest: None,
        }
    }

    pub(crate) fn of(p: &Principal) -> Option<Self> {
        let user = p.user.as_ref()?.id.clone();
        let (ws, space_guest) = match &p.workspace {
            Some(Workspace::Personal { id }) => (Some(id.clone()), None),
            Some(Workspace::Shared { id, role, .. }) => (Some(id.clone()), Some(role == "guest")),
            None => (None, None),
        };
        Some(Self {
            user,
            ws,
            space_guest,
        })
    }

    /// `scope.shared(t)` (octipus-tools mail/pg.rs `Scope::rows`).
    fn rows(&self, t: &str) -> String {
        match self.space_guest {
            None => format!(
                "{t}.user_id = $1::uuid
                 AND ($2::uuid IS NULL OR {t}.workspace_id = $2::uuid OR {t}.workspace_id IS NULL)
                 AND ({t}.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = {t}.workspace_id AND pw.kind = 'personal'))"
            ),
            Some(guest) => format!(
                "{t}.workspace_id = $2::uuid AND $1::uuid IS NOT NULL{}",
                if guest { " AND FALSE" } else { "" }
            ),
        }
    }
}

const ROW: &str = r#"json_build_object('id', m.id, 'accountId', m.account_id, 'status', m.status,
    'from', m.from_address, 'to', m.to_addresses, 'cc', m.cc_addresses, 'subject', m.subject, 'snippet', m.snippet,
    'date', to_char(m.date AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), 'unread', m.unread,
    'attachments', m.attachments, 'text', m.body_text, 'html', m.body_html, 'error', m.error,
    'level', m.protection_level,
    'rawKept', EXISTS (SELECT 1 FROM mail_raw r WHERE r.message_id = m.id))::text"#;

async fn query(
    db: &PgPool,
    s: &Scope,
    filter: &str,
    bind: &[&str],
    tail: &str,
) -> Result<Vec<Value>, sqlx::Error> {
    let sql = format!(
        "SELECT {ROW} FROM mail_messages m WHERE {} AND {filter} {tail}",
        s.rows("m")
    );
    let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
        .bind(&s.user)
        .bind(s.ws.as_deref());
    for b in bind {
        q = q.bind(*b);
    }
    Ok(q.fetch_all(db)
        .await?
        .iter()
        .filter_map(|t| serde_json::from_str(t).ok())
        .collect())
}

fn address(a: &Value) -> Value {
    let mut o = Obj::new();
    if let Some(n) = a
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
    {
        o.insert("name".into(), n.into());
    }
    o.insert(
        "email".into(),
        a.get("address")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
    );
    Value::Object(o)
}

fn addresses(v: &Value) -> Value {
    Value::Array(
        v.as_array()
            .map(|a| a.iter().map(address).collect())
            .unwrap_or_default(),
    )
}

/// `imapItem`.
pub(crate) fn item(r: &Value) -> Value {
    json!({
        "id": r["id"], "provider": "imap", "mailbox": format!("imap:{}", r["accountId"].as_str().unwrap_or_default()),
        "status": r["status"], "from": address(&r["from"]), "to": addresses(&r["to"]),
        "subject": r["subject"], "snippet": r["snippet"], "receivedAt": r["date"], "unread": r["unread"],
        "hasAttachments": r["attachments"].as_array().is_some_and(|a| !a.is_empty()),
    })
}

/// `imapMessage`.
fn message(r: &Value) -> Value {
    let mut v = item(r);
    let o = v.as_object_mut().map(std::mem::take).unwrap_or_default();
    let mut o: Obj = o;
    o.insert("cc".into(), addresses(&r["cc"]));
    o.insert("body".into(), r["text"].clone());
    if r["html"].as_str().is_some_and(|h| !h.is_empty()) {
        o.insert("html".into(), r["html"].clone());
    }
    let attachments: Vec<Value> = if r["rawKept"] == Value::Bool(true) {
        r["attachments"]
            .as_array()
            .map(|a| {
                a.iter()
                    .enumerate()
                    .map(|(i, x)| json!({ "id": i.to_string(), "name": x["filename"], "size": x["size"], "contentType": x["contentType"] }))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        vec![]
    };
    o.insert("attachments".into(), attachments.into());
    o.insert("sendError".into(), r["error"].clone());
    Value::Object(o)
}

fn level(r: &Value) -> Option<i64> {
    r["level"].as_i64()
}

/// `readImap`: the message and its protection level, when the scope reaches it.
pub(crate) async fn read(
    db: &PgPool,
    s: &Scope,
    id: &str,
) -> Result<Option<(Value, Option<i64>)>, sqlx::Error> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let rows = query(db, s, "m.id = $3::uuid", &[id], "LIMIT 1").await?;
    Ok(rows.first().map(|r| (message(r), level(r))))
}

/// `imapAccount`: does the scope reach this account?
pub(crate) async fn account_reached(db: &PgPool, s: &Scope, id: &str) -> Result<bool, sqlx::Error> {
    if !is_uuid(id) {
        return Ok(false);
    }
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM mail_accounts a WHERE a.id = $3::uuid AND {})",
        s.rows("a")
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(&s.user)
        .bind(s.ws.as_deref())
        .bind(id)
        .fetch_one(db)
        .await
}

/// `imapItemsByIds`: received mail of the account among `ids`.
pub(crate) async fn items_by_ids(
    db: &PgPool,
    s: &Scope,
    account: &str,
    ids: &[String],
) -> Result<Vec<(Value, Option<i64>)>, MErr> {
    if !account_reached(db, s, account).await? {
        return Err(MErr::other("Mail account not found"));
    }
    let ids: Vec<&String> = ids.iter().filter(|i| is_uuid(i)).collect();
    let list = Value::from(
        ids.iter()
            .map(|s| Value::from(s.as_str()))
            .collect::<Vec<_>>(),
    )
    .to_string();
    let rows = query(
        db,
        s,
        "m.account_id = $3::uuid AND m.status = 'received' AND m.id::text IN (SELECT jsonb_array_elements_text($4::jsonb))",
        &[account, &list],
        "",
    )
    .await?;
    Ok(rows.iter().map(|r| (item(r), level(r))).collect())
}

/// `newestImap`.
pub(crate) async fn newest(
    db: &PgPool,
    s: &Scope,
    account: &str,
    limit: usize,
) -> Result<Vec<(Value, Option<i64>)>, MErr> {
    if !account_reached(db, s, account).await? {
        return Err(MErr::other("Mail account not found"));
    }
    let rows = query(
        db,
        s,
        "m.account_id = $3::uuid AND m.status = 'received'",
        &[account],
        &format!(
            "ORDER BY m.date DESC, m.id DESC LIMIT {}",
            limit.clamp(1, 200)
        ),
    )
    .await?;
    Ok(rows.iter().map(|r| (item(r), level(r))).collect())
}

/// `effectiveLevel`: unclear counts as 4.
pub(crate) fn effective(level: Option<i64>) -> i64 {
    level.unwrap_or(4)
}

/// `imapAiRefusal`: why mail at `level` may not go to the models `uses`
/// (`everyday` | `triage`) calls, or `None` when it may.
pub(crate) async fn ai_refusal(
    state: &Arc<AppState>,
    user: &str,
    level: Option<i64>,
    purpose: &str,
) -> Result<Option<String>, MErr> {
    let native = super::native(state)?;
    if !crate::routes::tool_registry::enabled_modules(native)
        .await
        .contains("protection")
    {
        return Ok(None);
    }
    let everyday = super::triage::everyday_row(&native.db, user).await;
    // From this level on the mail stays: Confidential, or lower for a plugin
    // model, which receives no more than its package may.
    let n = effective(level);
    let mut stays = CONFIDENTIAL;
    if let Ok(row) = &everyday {
        let policy = Policy::load(state).await.map_err(MErr::other)?;
        stays = stays.min(policy.local_from(row));
    }
    if n < stays {
        return Ok(None);
    }
    let local = async {
        let Ok(row) = &everyday else {
            return false;
        };
        if !crate::routes::voice::speech::runs_locally(row) {
            return false;
        }
        if purpose == "everyday" {
            return true;
        }
        let registry = octipus_models::registry::ModelRegistry::new(native.db.clone());
        match registry.get_model_for_topic("decision").await {
            Ok(Some(d)) => crate::routes::voice::speech::runs_locally(&d),
            _ => true,
        }
    }
    .await;
    if local {
        return Ok(None);
    }
    if let Ok(row) = &everyday
        && row.provider == PLUGIN_PROVIDER
    {
        return Ok(Some(format!(
            "This mail is at protection level {n}, and {} is a plugin model, which receives at most level {}. Bind another model to the everyday lane (Topics page), or lower the mail's level if it is not confidential.",
            row.name,
            stays - 1
        )));
    }
    Ok(Some(format!(
        "This mail is at protection level {n}{}, which stays on local models, and {} not local. Bind a local model to that lane (Topics page), or lower the mail's level if it is not confidential.",
        if level.is_none() {
            " (not classified)"
        } else {
            ""
        },
        if purpose == "triage" {
            "the triage models are"
        } else {
            "the everyday model is"
        }
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_item_shape() {
        assert!(is_imap_key("imap:0b6a0f4e-3c1d-4f3a-9d0e-111111111111"));
        assert!(!is_imap_key("imap:x"));
        let r = json!({ "id": "i", "accountId": "a", "status": "received", "from": { "name": "N", "address": "n@x.io" },
            "to": [], "cc": [], "subject": "s", "snippet": "p", "date": "d", "unread": true, "attachments": [{ "filename": "f" }],
            "text": "b", "html": null, "error": null, "rawKept": false });
        let m = message(&r);
        assert_eq!(m["from"], json!({ "name": "N", "email": "n@x.io" }));
        assert_eq!(m["attachments"], json!([]));
        assert_eq!(m["hasAttachments"], json!(true));
        assert_eq!(m["mailbox"], json!("imap:a"));
    }
}
