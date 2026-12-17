//! Snooze (src/core/email/snooze.ts): a conversation leaves the inbox until
//! a chosen time, then comes back unread. The row names the account by its
//! address, the default account too.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};

use super::{MErr, Mail, Obj, Sel, cut, enc, iso, now_ms, parse_ms};
use crate::AppState;

const SNOOZE_MIN_MS: i64 = 60_000;
const SNOOZE_MAX_MS: i64 = 366 * 24 * 60 * 60_000;
const SNOOZE_MAX_MESSAGES: usize = 100;
#[allow(dead_code)] // the scheduler tick (wake_due_snoozes) is wired by the parent
const WAKE_BATCH: i64 = 100;
#[allow(dead_code)] // the scheduler tick (wake_due_snoozes) is wired by the parent
const MAX_WAKE_ATTEMPTS: i32 = 12;

/// `wakeBackoffMs`.
#[allow(dead_code)] // the scheduler tick (wake_due_snoozes) is wired by the parent
fn backoff_ms(attempts: i32) -> i64 {
    (60_000 * 2_i64.pow((attempts - 1).clamp(0, 20).cast_unsigned())).min(6 * 60 * 60_000)
}

fn safe_error(e: &MErr) -> String {
    cut(e.msg(), 200).to_owned()
}

fn gone(e: &MErr) -> bool {
    e.msg().contains("HTTP 404")
}

/// `(moved, left, first error)`.
type Moved = (Vec<String>, Vec<String>, Option<MErr>);

async fn one_by_one<F, Fut>(ids: &[String], gone_is_done: bool, mut mv: F) -> Moved
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<String, MErr>>,
{
    let (mut moved, mut left, mut error) = (vec![], vec![], None);
    for id in ids {
        match mv(id.clone()).await {
            Ok(now) => moved.push(now),
            Err(e) if gone_is_done && gone(&e) => {}
            Err(e) => {
                left.push(id.clone());
                error.get_or_insert(e);
            }
        }
    }
    (moved, left, error)
}

fn new_id(answer: &Value, id: &str) -> String {
    answer
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(id)
        .to_owned()
}

async fn take_out(m: &Mail, provider: &str, ids: &[String]) -> Moved {
    if provider == "google" {
        let all = json!({ "ids": ids, "removeLabelIds": ["INBOX"] });
        if m.gmail("POST", "/messages/batchModify", Some(&all))
            .await
            .is_ok()
        {
            return (ids.to_vec(), vec![], None);
        }
        return one_by_one(ids, false, |id| async move {
            m.gmail(
                "POST",
                &format!("/messages/{}/modify", enc(&id)),
                Some(&json!({ "removeLabelIds": ["INBOX"] })),
            )
            .await
            .map(|_| id)
        })
        .await;
    }
    one_by_one(ids, false, |id| async move {
        let a = m
            .graph(
                "POST",
                &format!("/me/messages/{}/move", enc(&id)),
                Some(&json!({ "destinationId": "archive" })),
            )
            .await?;
        Ok(new_id(&a, &id))
    })
    .await
}

async fn restore(m: &Mail, provider: &str, ids: &[String], unread: bool) -> Moved {
    let labels = if unread {
        json!(["INBOX", "UNREAD"])
    } else {
        json!(["INBOX"])
    };
    if provider == "google" {
        let all = json!({ "ids": ids, "addLabelIds": labels });
        if m.gmail("POST", "/messages/batchModify", Some(&all))
            .await
            .is_ok()
        {
            return (ids.to_vec(), vec![], None);
        }
        let labels = &labels;
        return one_by_one(ids, true, |id| async move {
            m.gmail(
                "POST",
                &format!("/messages/{}/modify", enc(&id)),
                Some(&json!({ "addLabelIds": labels })),
            )
            .await
            .map(|_| id)
        })
        .await;
    }
    one_by_one(ids, true, |id| async move {
        let a = m
            .graph(
                "POST",
                &format!("/me/messages/{}/move", enc(&id)),
                Some(&json!({ "destinationId": "inbox" })),
            )
            .await?;
        let now = new_id(&a, &id);
        if unread {
            let _ = m
                .graph(
                    "PATCH",
                    &format!("/me/messages/{}", enc(&now)),
                    Some(&json!({ "isRead": false })),
                )
                .await;
        }
        Ok(now)
    })
    .await
}

/// The address of the provider's default account.
async fn default_account(m: &Mail, provider: &str) -> Option<String> {
    super::mailbox::oauth_accounts(m, provider)
        .await
        .into_iter()
        .find(|(_, d)| *d)
        .and_then(|(a, _)| a)
}

const COLS: &str = "json_build_object('id', id, 'provider', provider, 'account', account, 'messageIds', message_ids,
    'threadId', thread_id, 'fromEmail', from_email, 'fromName', from_name, 'subject', subject, 'snippet', snippet,
    'wakeAt', (extract(epoch FROM wake_at) * 1000)::bigint, 'attempts', attempts,
    'nextAttemptAt', (extract(epoch FROM next_attempt_at) * 1000)::bigint, 'lastError', last_error,
    'givenUpAt', given_up_at, 'userId', user_id)::text";

fn rows(texts: &[String]) -> Vec<Value> {
    texts
        .iter()
        .filter_map(|t| serde_json::from_str(t).ok())
        .collect()
}

fn s<'a>(r: &'a Value, k: &str) -> Option<&'a str> {
    r.get(k).and_then(Value::as_str).filter(|v| !v.is_empty())
}

/// `snoozeView`, `account` only for a further account.
fn view(r: &Value, default: Option<&str>) -> Value {
    let mut o = Obj::new();
    o.insert("id".into(), r["id"].clone());
    o.insert("provider".into(), r["provider"].clone());
    if let Some(a) = s(r, "account").filter(|a| Some(*a) != default) {
        o.insert("account".into(), a.into());
    }
    o.insert("messageIds".into(), r["messageIds"].clone());
    if let Some(t) = s(r, "threadId") {
        o.insert("threadId".into(), t.into());
    }
    let mut from = Obj::new();
    from.insert("email".into(), r["fromEmail"].clone());
    if let Some(n) = s(r, "fromName") {
        from.insert("name".into(), n.into());
    }
    o.insert("from".into(), Value::Object(from));
    o.insert("subject".into(), r["subject"].clone());
    o.insert("snippet".into(), r["snippet"].clone());
    o.insert(
        "wakeAt".into(),
        iso(r["wakeAt"].as_i64().unwrap_or(0)).into(),
    );
    let gave_up = !r["givenUpAt"].is_null();
    if let Some(e) = s(r, "lastError") {
        o.insert("error".into(), e.into());
        if let (Some(n), false) = (r["nextAttemptAt"].as_i64(), gave_up) {
            o.insert("retryAt".into(), iso(n).into());
        }
    }
    if gave_up {
        o.insert("gaveUp".into(), true.into());
    }
    Value::Object(o)
}

pub(crate) struct Request<'a> {
    pub(crate) ids: Vec<String>,
    pub(crate) wake_at: &'a str,
    pub(crate) thread_id: Option<&'a str>,
    pub(crate) from_email: &'a str,
    pub(crate) from_name: Option<&'a str>,
    pub(crate) subject: &'a str,
    pub(crate) snippet: &'a str,
}

/// `snooze`: `(view, snoozed ids as asked, warning)`.
pub(crate) async fn snooze(
    m: &Mail,
    provider: &str,
    r: Request<'_>,
) -> Result<(Value, Vec<String>, Option<String>), MErr> {
    let mut ids: Vec<String> = vec![];
    for id in r.ids {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return Err(MErr::Input("Nothing to snooze.".into()));
    }
    if ids.len() > SNOOZE_MAX_MESSAGES {
        return Err(MErr::Input(format!(
            "At most {SNOOZE_MAX_MESSAGES} messages at once."
        )));
    }
    let now = now_ms();
    let Some(at) = parse_ms(r.wake_at) else {
        return Err(MErr::Input("Choose a valid time to snooze until.".into()));
    };
    if at - now < SNOOZE_MIN_MS {
        return Err(MErr::Input(
            "Choose a time at least a minute from now.".into(),
        ));
    }
    if at - now > SNOOZE_MAX_MS {
        return Err(MErr::Input("Choose a time within the next year.".into()));
    }
    let default = default_account(m, provider).await;
    let account = m
        .selected(provider)
        .map(str::to_owned)
        .or_else(|| default.clone());
    let (moved, left, error) = take_out(m, provider, &ids).await;
    super::mailbox::invalidate(m);
    if moved.is_empty() {
        return Err(error.unwrap_or_else(|| MErr::other("Nothing could be moved.")));
    }
    let inserted: Result<String, sqlx::Error> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO email_snoozes (user_id, provider, account, message_ids, thread_id, from_email, from_name, subject, snippet, wake_at)
         VALUES ($1::uuid, $2, $3, $4::jsonb, $5, $6, $7, $8, $9, to_timestamp($10::double precision / 1000))
         RETURNING {COLS}"
    )))
    .bind(&m.user)
    .bind(provider)
    .bind(&account)
    .bind(json!(moved).to_string())
    .bind(r.thread_id)
    .bind(cut(r.from_email, 320))
    .bind(r.from_name.map(|n| cut(n, 320)))
    .bind(cut(r.subject, 500))
    .bind(cut(r.snippet, 300))
    .bind(at)
    .fetch_one(&m.db)
    .await;
    let row = match inserted {
        Ok(t) => serde_json::from_str::<Value>(&t).unwrap_or_default(),
        Err(e) => {
            let _ = restore(m, provider, &moved, false).await;
            return Err(e.into());
        }
    };
    tracing::info!(
        user = m.user,
        provider,
        messages = moved.len(),
        not_moved = left.len(),
        "email: conversation snoozed"
    );
    let v = view(&row, default.as_deref());
    let warning = (!left.is_empty()).then(|| {
        format!(
            "{} of {} messages were snoozed; the other {} could not be moved and stay in the inbox.",
            moved.len(),
            ids.len(),
            left.len()
        )
    });
    let snoozed = ids.iter().filter(|i| !left.contains(i)).cloned().collect();
    Ok((v, snoozed, warning))
}

/// `listSnoozed`.
pub(crate) async fn list(m: &Mail, provider: Option<&str>) -> Result<Vec<Value>, MErr> {
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM email_snoozes WHERE user_id::text = $1 AND ($2::text IS NULL OR provider = $2) ORDER BY wake_at"
    )))
    .bind(&m.user)
    .bind(provider)
    .fetch_all(&m.db)
    .await?;
    let mut defaults: HashMap<String, Option<String>> = HashMap::new();
    let mut out = vec![];
    for r in rows(&texts) {
        let p = r["provider"].as_str().unwrap_or_default().to_owned();
        if !defaults.contains_key(&p) {
            let d = default_account(m, &p).await;
            defaults.insert(p.clone(), d);
        }
        out.push(view(&r, defaults.get(&p).and_then(Option::as_deref)));
    }
    let Some(p) = provider else { return Ok(out) };
    let selected = m.selected(p);
    Ok(out
        .into_iter()
        .filter(|v| v.get("account").and_then(Value::as_str) == selected)
        .collect())
}

async fn get(m: &Mail, id: &str) -> Result<Option<Value>, MErr> {
    let t: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM email_snoozes WHERE user_id::text = $1 AND id = $2::uuid"
    )))
    .bind(&m.user)
    .bind(id)
    .fetch_optional(&m.db)
    .await?;
    Ok(t.and_then(|t| serde_json::from_str(&t).ok()))
}

async fn remove(db: &sqlx::PgPool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM email_snoozes WHERE id::text = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

async fn progress(db: &sqlx::PgPool, id: &str, left: &[String]) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE email_snoozes SET message_ids = $2::jsonb WHERE id::text = $1")
        .bind(id)
        .bind(json!(left).to_string())
        .execute(db)
        .await?;
    Ok(())
}

/// The client in the account a snooze was made in.
fn in_account_of(m: &Mail, r: &Value) -> Mail {
    m.with_sel(s(r, "account").map(|a| Sel {
        provider: r["provider"].as_str().unwrap_or_default().to_owned(),
        account: a.to_owned(),
    }))
}

fn ids_of(r: &Value) -> Vec<String> {
    r["messageIds"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `unsnooze`: false when there is no such snooze.
pub(crate) async fn unsnooze(m: &Mail, id: &str) -> Result<bool, MErr> {
    let Some(r) = get(m, id).await? else {
        return Ok(false);
    };
    let ids = ids_of(&r);
    let rid = r["id"].as_str().unwrap_or_default();
    let (_, left, error) = restore(
        &in_account_of(m, &r),
        r["provider"].as_str().unwrap_or_default(),
        &ids,
        false,
    )
    .await;
    super::mailbox::invalidate(m);
    if !left.is_empty() {
        progress(&m.db, rid, &left).await?;
        return Err(MErr::other(format!(
            "{} of {} messages could not be brought back: {}",
            left.len(),
            ids.len(),
            error.as_ref().map(safe_error).unwrap_or_default()
        )));
    }
    remove(&m.db, rid).await?;
    Ok(true)
}

/// `dismissSnooze`.
pub(crate) async fn dismiss(m: &Mail, id: &str) -> Result<bool, MErr> {
    let Some(r) = get(m, id).await? else {
        return Ok(false);
    };
    remove(&m.db, r["id"].as_str().unwrap_or_default()).await?;
    Ok(true)
}

/// `wakeDueSnoozes`: the cron tick's share. Returns how many woke.
pub(crate) async fn wake_due_snoozes(
    state: &Arc<AppState>,
) -> Result<usize, crate::pipeline::Failure> {
    let native = super::native(state)?;
    if !crate::routes::tool_registry::enabled_modules(native)
        .await
        .contains("inbox")
    {
        return Ok(0);
    }
    let db = native.db.clone();
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM email_snoozes WHERE wake_at <= now() AND given_up_at IS NULL
           AND (next_attempt_at IS NULL OR next_attempt_at <= now()) ORDER BY wake_at LIMIT $1"
    )))
    .bind(WAKE_BATCH)
    .fetch_all(&db)
    .await?;
    let mut woke = 0;
    for r in rows(&texts) {
        let user = r["userId"].as_str().unwrap_or_default();
        let rid = r["id"].as_str().unwrap_or_default();
        let ids = ids_of(&r);
        let provider = r["provider"].as_str().unwrap_or_default();
        let outcome: Result<(), MErr> = async {
            let m = in_account_of(&Mail::of(state, user).await?, &r);
            let (_, left, error) = restore(&m, provider, &ids, true).await;
            super::mailbox::invalidate(&m);
            if left.is_empty() {
                remove(&db, rid).await?;
                return Ok(());
            }
            if left.len() < ids.len() {
                progress(&db, rid, &left).await?;
            }
            Err(error.unwrap_or_else(|| MErr::other("The wake failed.")))
        }
        .await;
        let Err(e) = outcome else {
            woke += 1;
            continue;
        };
        let attempts = i32::try_from(r["attempts"].as_i64().unwrap_or(0)).unwrap_or(0) + 1;
        if attempts >= MAX_WAKE_ATTEMPTS {
            sqlx::query("UPDATE email_snoozes SET attempts = $2, last_error = $3, given_up_at = now(), next_attempt_at = NULL WHERE id::text = $1")
                .bind(rid)
                .bind(attempts)
                .bind(safe_error(&e))
                .execute(&db)
                .await?;
            tracing::warn!(
                user,
                provider,
                attempts,
                "email: gave up waking a snoozed conversation"
            );
        } else {
            sqlx::query(
                "UPDATE email_snoozes SET attempts = $2, last_error = $3,
                   next_attempt_at = now() + make_interval(secs => $4::double precision / 1000) WHERE id::text = $1",
            )
            .bind(rid)
            .bind(attempts)
            .bind(safe_error(&e))
            .bind(backoff_ms(attempts))
            .execute(&db)
            .await?;
            tracing::warn!(
                user,
                provider,
                attempts,
                error = safe_error(&e),
                "email: a snoozed conversation could not be woken; trying again later"
            );
        }
    }
    Ok(woke)
}

#[cfg(test)]
mod tests {
    #[test]
    fn backoff_doubles_to_six_hours() {
        assert_eq!(super::backoff_ms(1), 60_000);
        assert_eq!(super::backoff_ms(3), 240_000);
        assert_eq!(super::backoff_ms(30), 6 * 60 * 60_000);
    }
}
