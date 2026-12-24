//! The report gate and its delivery (`reports.ts`). Package C.
//!
//! Background check-ins keep their own text private; to tell the owner
//! something they file a report and code decides whether it interrupts:
//! strong evidence, real impact, and a new matter or a material change since
//! the owner was last told. Quiet hours hold a report, never drop it.
//!
//! ponytail: no live push of a delivered report to open web clients (Node's
//! `publishResponse`); the Companion page and chat list show it on their next
//! read. Chat notices go out through the channel delivery queue as a spawned
//! task, like Node's `void deliverDurably`.

use std::sync::{Arc, LazyLock};

use chrono::{DateTime, Utc};
use octipus_models::js;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use unicode_normalization::UnicodeNormalization;

use super::{Error, Scope};
use crate::AppState;
use crate::cron::heartbeat::within_quiet_hours;
use crate::pipeline::workspace::is_uuid;
use crate::routes::channels::delivery::{self, EXTERNAL};
use crate::routes::channels::registry::Outbound;

/// Delivered reports per owner per UTC day, across workspaces; beyond it only high-impact ones go out.
pub(crate) const DAILY_CAP: i64 = 12;
/// A report being posted counts as told, so a concurrent filing cannot slip past the gate.
const SENDING_GRACE_MS: i64 = 10 * 60_000;
const NOT_SUPERVISOR: &str = "Reports go to the owner's Companion conversation only";

/// The gate's refusals that are the tool's answer, not a failed query.
#[derive(Debug)]
enum Fail {
    Refused(String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for Fail {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// `companionReportSchema` (strict), validated.
#[derive(Debug, Clone)]
pub(crate) struct Input {
    pub goal_id: Option<String>,
    pub matter: String,
    pub impact: String,
    pub evidence: String,
    pub material_change: String,
    pub deadline: Option<DateTime<Utc>>,
    pub message: String,
}

/// The `report` tool's schema properties.
pub(crate) fn schema_properties() -> Value {
    json!({
        "goalId": { "type": ["string", "null"], "format": "uuid" },
        "matter": { "type": "string", "minLength": 1, "maxLength": 120, "description": "Stable short key for the thing being reported, e.g. \"deploy-blocked\" or \"review-ready\". Reuse it for later news about the same thing." },
        "impact": { "type": "string", "enum": ["low", "normal", "high"] },
        "evidence": { "type": "string", "enum": ["strong", "uncertain"], "description": "strong: you read fresh records (receipts, session state, verification) that show it. uncertain: anything else." },
        "materialChange": { "type": "string", "enum": ["none", "condition_changed", "new_option", "deadline_advanced", "resolved"], "default": "none", "description": "For a matter already reported: what changed since then. none means nothing the owner needs." },
        "deadline": { "type": "string", "format": "date-time", "description": "When the owner must act by, if there is a real deadline." },
        "message": { "type": "string", "minLength": 1, "maxLength": 1200, "description": "What the owner needs to know, in plain everyday language, with the one decision needed if any." },
    })
}

/// Parse and validate `raw` as `companionReportSchema` does.
// ponytail: messages are one line each, not zod's issue list; the deadline
// must be RFC 3339 with an offset.
pub(crate) fn parse_input(raw: &Value) -> Result<Input, String> {
    const KEYS: [&str; 7] = [
        "goalId",
        "matter",
        "impact",
        "evidence",
        "materialChange",
        "deadline",
        "message",
    ];
    let Some(o) = raw.as_object() else {
        return Err("Invalid input: expected object".into());
    };
    if let Some(k) = o.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(format!("Unrecognized key: \"{k}\""));
    }
    let text = |k: &str, max: usize| -> Result<String, String> {
        let s = o
            .get(k)
            .and_then(Value::as_str)
            .map(|s| js::trim(s).to_owned())
            .ok_or_else(|| format!("{k}: Invalid input: expected string"))?;
        let n = js::utf16_len(&s);
        if n == 0 || n > max {
            return Err(format!("{k}: must be 1-{max} characters"));
        }
        Ok(s)
    };
    let choice = |k: &str, options: &[&str], default: Option<&str>| -> Result<String, String> {
        match o.get(k) {
            None | Some(Value::Null) if default.is_some() => Ok(default.unwrap_or_default().into()),
            Some(Value::String(s)) if options.contains(&s.as_str()) => Ok(s.clone()),
            _ => Err(format!("{k}: Invalid option: expected one of {options:?}")),
        }
    };
    let goal_id = match o.get("goalId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if is_uuid(s) => Some(s.to_ascii_lowercase()),
        _ => return Err("goalId: Invalid UUID".into()),
    };
    let deadline = match o.get("deadline") {
        None => None,
        Some(Value::String(s)) if s.contains('T') => Some(
            DateTime::parse_from_rfc3339(s)
                .map_err(|_| "deadline: Invalid ISO datetime".to_owned())?
                .with_timezone(&Utc),
        ),
        _ => return Err("deadline: Invalid ISO datetime".into()),
    };
    Ok(Input {
        goal_id,
        matter: text("matter", 120)?,
        impact: choice("impact", &["low", "normal", "high"], None)?,
        evidence: choice("evidence", &["strong", "uncertain"], None)?,
        material_change: choice(
            "materialChange",
            &[
                "none",
                "condition_changed",
                "new_option",
                "deadline_advanced",
                "resolved",
            ],
            Some("none"),
        )?,
        deadline,
        message: text("message", 1200)?,
    })
}

/// What the gate compares against: the owner's last report on the matter.
#[derive(Debug, Clone)]
pub(crate) struct Previous {
    pub deadline: Option<DateTime<Utc>>,
    pub text_hash: String,
}

/// The fields of a report the gate decides on.
pub(crate) struct Candidate<'a> {
    pub impact: &'a str,
    pub evidence: &'a str,
    pub material_change: &'a str,
    pub deadline: Option<DateTime<Utc>>,
    pub text_hash: &'a str,
}

/// `decideCompanionReport`: pure, so the rules test without a database.
pub(crate) fn decide_report(
    c: &Candidate<'_>,
    previous: Option<&Previous>,
    delivered_today: i64,
) -> (bool, &'static str) {
    if c.evidence != "strong" {
        return (
            false,
            "Evidence is uncertain; recorded for the Companion page only.",
        );
    }
    if c.impact == "low" {
        return (false, "Low impact; recorded for the Companion page only.");
    }
    if let Some(prev) = previous {
        if prev.text_hash == c.text_hash {
            return (false, "The owner already has this exact report.");
        }
        let earlier = c
            .deadline
            .is_some_and(|d| prev.deadline.is_none_or(|p| d < p));
        let material = matches!(
            c.material_change,
            "condition_changed" | "new_option" | "resolved"
        ) || (c.material_change == "deadline_advanced" && earlier);
        if !material {
            return (false, "Already reported and nothing material changed.");
        }
    }
    if delivered_today >= DAILY_CAP && c.impact != "high" {
        return (
            false,
            "Daily report limit reached; recorded for the Companion page only.",
        );
    }
    (
        true,
        if previous.is_some() {
            "Material change to a reported matter."
        } else {
            "New matter with strong evidence."
        },
    )
}

/// `normalized`: NFKC, lower case, single spaces.
fn normalized(text: &str) -> String {
    let folded: String = text.nfkc().collect::<String>().to_lowercase();
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn matter_key(goal: Option<&str>, matter: &str) -> String {
    static UNSAFE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}:_-]+").unwrap_or_else(|_| unreachable!()));
    format!(
        "{}:{}",
        goal.unwrap_or("workspace"),
        UNSAFE.replace_all(&normalized(matter), "-")
    )
}

fn text_hash(message: &str) -> String {
    Sha256::digest(normalized(message).as_bytes())
        .iter()
        .fold(String::new(), |mut s, b| {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// `externalChatsAllowed`: below protection level 3 and not secret-labelled.
#[must_use]
pub(crate) fn external_chats_allowed(protection_level: Option<i64>, flow_label: &Value) -> bool {
    protection_level.unwrap_or(1) < 3 && !flow_label.get("secret").is_some_and(js::truthy)
}

/// The settings options the gate reads (`companionSettingsSchema` defaults).
struct Options {
    quiet_start: i64,
    quiet_end: i64,
    timezone: String,
    notify_chats: bool,
}

impl Options {
    fn parse(raw: Option<&str>) -> Self {
        let v: Value = raw
            .and_then(|r| serde_json::from_str(r).ok())
            .unwrap_or_else(|| Value::Object(Map::new()));
        let hour = |k: &str, d| v.get(k).and_then(Value::as_i64).unwrap_or(d);
        Self {
            quiet_start: hour("quietHoursStart", 22),
            quiet_end: hour("quietHoursEnd", 7),
            timezone: v
                .get("timezone")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .unwrap_or("UTC")
                .to_owned(),
            notify_chats: v.get("notifyChats") == Some(&Value::Bool(true)),
        }
    }
}

fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

/// `quietHoursEnd`: when the owner's quiet hours end, to five minutes; `None` outside them.
async fn quiet_hours_end(
    conn: &mut PgConnection,
    o: &Options,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    if o.quiet_start == o.quiet_end {
        return Ok(None);
    }
    // Step 0 is now, step n is n × 5 minutes later, up to 24 hours.
    let hours: Vec<i32> = sqlx::query_scalar(
        "SELECT extract(hour FROM g AT TIME ZONE $2)::int4
           FROM generate_series(to_timestamp($1::float8 / 1000), to_timestamp($1::float8 / 1000) + interval '24 hours', interval '5 minutes') g
          ORDER BY g",
    )
    .bind(ms(now))
    .bind(&o.timezone)
    .fetch_all(conn)
    .await?;
    let quiet = |h: &i32| within_quiet_hours(o.quiet_start, o.quiet_end, i64::from(*h));
    if !hours.first().is_some_and(quiet) {
        return Ok(None);
    }
    Ok(hours
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, h)| !quiet(h))
        .and_then(|(i, _)| {
            DateTime::from_timestamp_millis(ms(now) + i64::try_from(i).ok()? * 5 * 60_000)
        }))
}

/// `gate`: the previous told report on the matter and today's count, then the decision.
async fn gate(
    conn: &mut PgConnection,
    scope: &Scope,
    matter_key: &str,
    c: &Candidate<'_>,
    now: DateTime<Utc>,
) -> Result<(bool, &'static str), sqlx::Error> {
    let grace = ms(now) - SENDING_GRACE_MS;
    let prev: Option<(Option<i64>, String)> = sqlx::query_as(
        "SELECT (extract(epoch FROM deadline) * 1000)::int8, text_hash FROM companion_reports
          WHERE user_id = $1::uuid AND workspace_id = $2::uuid AND matter_key = $3
            AND (decision = 'delivered' OR (decision = 'sending' AND created_at >= to_timestamp($4::float8 / 1000)))
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&scope.user_id)
    .bind(&scope.workspace_id)
    .bind(matter_key)
    .bind(grace)
    .fetch_optional(&mut *conn)
    .await?;
    let day_start = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .map_or(0, |d| d.and_utc().timestamp_millis());
    let today: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM companion_reports WHERE user_id = $1::uuid
           AND ((decision = 'delivered' AND delivered_at >= to_timestamp($2::float8 / 1000))
             OR (decision = 'sending' AND created_at >= to_timestamp($3::float8 / 1000)))",
    )
    .bind(&scope.user_id)
    .bind(day_start)
    .bind(grace)
    .fetch_one(&mut *conn)
    .await?;
    let previous = prev.map(|(deadline, text_hash)| Previous {
        // ponytail: ms-precision epoch round trip, same as a JS Date.
        deadline: deadline.and_then(DateTime::from_timestamp_millis),
        text_hash,
    });
    Ok(decide_report(c, previous.as_ref(), today))
}

/// `supervisor`: lock the session row; it must be a Companion supervisor.
/// Returns its conversation generation and the owner's settings options.
async fn supervisor(
    conn: &mut PgConnection,
    scope: &Scope,
    session: &str,
) -> Result<(String, Options), Fail> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT coalesce(context->>'conversationGeneration', context->>'clearedAt', ''), (context->'companionSupervisor')::text
           FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid FOR UPDATE",
    )
    .bind(session)
    .bind(&scope.user_id)
    .bind(&scope.workspace_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((generation, flag)) = row else {
        return Err(Fail::Refused(NOT_SUPERVISOR.into()));
    };
    let flagged = flag
        .and_then(|f| serde_json::from_str::<Value>(&f).ok())
        .is_some_and(|f| js::truthy(&f));
    if !flagged {
        return Err(Fail::Refused(NOT_SUPERVISOR.into()));
    }
    let options: Option<String> = sqlx::query_scalar(
        "SELECT options::text FROM companion_settings WHERE user_id = $1::uuid AND workspace_id = $2::uuid",
    )
    .bind(&scope.user_id)
    .bind(&scope.workspace_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok((generation, Options::parse(options.as_deref())))
}

/// A report the gate let through, as the post needs it.
struct Posting {
    id: String,
    goal_id: Option<String>,
    message: String,
}

async fn goal_allows_chats(
    conn: &mut PgConnection,
    scope: &Scope,
    goal: &str,
) -> Result<Option<bool>, sqlx::Error> {
    let row: Option<(i32, String)> = sqlx::query_as(
        "SELECT protection_level, flow_label::text FROM companion_goals
          WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid",
    )
    .bind(goal)
    .bind(&scope.user_id)
    .bind(&scope.workspace_id)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(level, label)| {
        let label: Value = serde_json::from_str(&label).unwrap_or(Value::Null);
        external_chats_allowed(Some(i64::from(level)), &label)
    }))
}

/// `fileCompanionReport` as the `report` tool and the failure check-in call
/// it: `external_chats` is what the check-in read allows to leave the machine.
///
/// # Errors
/// A failed query. A refusal (not the supervisor, unknown goal, invalid
/// input) is the answer `{ "error": … }`, as Node's thrown message is the
/// tool's error.
pub(crate) async fn file_report_with(
    db: &PgPool,
    scope: &Scope,
    supervisor_session_id: &str,
    raw: &Value,
    now: DateTime<Utc>,
    external_chats: bool,
) -> Result<Value, Error> {
    match file(db, scope, supervisor_session_id, raw, now, external_chats).await {
        Ok(v) => Ok(v),
        Err(Fail::Refused(m)) => Ok(json!({ "error": m })),
        Err(Fail::Db(e)) => Err(Error::Db(e)),
    }
}

/// `fileCompanionReport` with chat notices allowed (settings and goal permitting).
///
/// # Errors
/// A failed query.
pub(crate) async fn file_report(
    state: &Arc<AppState>,
    scope: &Scope,
    supervisor_session_id: &str,
    raw: &Value,
    now: DateTime<Utc>,
) -> Result<Value, Error> {
    let db = state.db().map_err(|_| sqlx::Error::PoolClosed)?;
    file_report_with(db, scope, supervisor_session_id, raw, now, true).await
}

async fn file(
    db: &PgPool,
    scope: &Scope,
    session: &str,
    raw: &Value,
    now: DateTime<Utc>,
    external_chats: bool,
) -> Result<Value, Fail> {
    let input = parse_input(raw).map_err(Fail::Refused)?;
    let key = matter_key(input.goal_id.as_deref(), &input.matter);
    let hash = text_hash(&input.message);
    let mut tx = db.begin().await?;
    let (generation, options) = supervisor(&mut tx, scope, session).await?;
    let mut goal_ok = true;
    if let Some(goal) = &input.goal_id {
        goal_ok = goal_allows_chats(&mut tx, scope, goal)
            .await?
            .ok_or_else(|| Fail::Refused("Goal not found in this workspace".into()))?;
    }
    let candidate = Candidate {
        impact: &input.impact,
        evidence: &input.evidence,
        material_change: &input.material_change,
        deadline: input.deadline,
        text_hash: &hash,
    };
    let (deliver, why) = gate(&mut tx, scope, &key, &candidate, now).await?;
    let quiet_end = if deliver {
        quiet_hours_end(&mut tx, &options, now).await?
    } else {
        None
    };
    let urgent = input.impact == "high"
        && matches!((input.deadline, quiet_end), (Some(d), Some(q)) if d <= q);
    let held = quiet_end.is_some() && !urgent;
    let sending = deliver && !held;
    let reason = if held {
        "Held for quiet hours; it is sent when they end if nothing replaced it."
    } else if sending {
        "Sending."
    } else {
        why
    };
    let id: String = sqlx::query_scalar(
        "INSERT INTO companion_reports (user_id, workspace_id, session_id, goal_id, matter_key, impact, evidence, material_change,
           deadline, text_hash, message, decision, reason, deferred_until, no_external)
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $5, $6, $7, $8,
           to_timestamp($9::float8 / 1000), $10, $11, $12, $13, to_timestamp($14::float8 / 1000), $15)
         RETURNING id::text",
    )
    .bind(&scope.user_id)
    .bind(&scope.workspace_id)
    .bind(session)
    .bind(input.goal_id.as_deref())
    .bind(&key)
    .bind(&input.impact)
    .bind(&input.evidence)
    .bind(&input.material_change)
    .bind(input.deadline.map(ms))
    .bind(&hash)
    .bind(&input.message)
    .bind(if sending { "sending" } else { "recorded" })
    .bind(reason)
    .bind(quiet_end.filter(|_| held).map(ms))
    .bind(!(goal_ok && external_chats))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    if !sending {
        let shown = if held { reason } else { why };
        return Ok(json!({ "delivered": false, "reason": shown, "reportId": id }));
    }
    let posting = Posting {
        id,
        goal_id: input.goal_id,
        message: input.message,
    };
    let notify = options.notify_chats && goal_ok && external_chats;
    post(db, scope, session, &posting, &generation, why, notify).await
}

/// `post`: a failed post never counts as telling the owner.
async fn post(
    db: &PgPool,
    scope: &Scope,
    session: &str,
    report: &Posting,
    generation: &str,
    reason: &str,
    notify_chats: bool,
) -> Result<Value, Fail> {
    match post_now(db, scope, session, report, generation, reason, notify_chats).await {
        Ok(v) => Ok(v),
        Err(e) => {
            sqlx::query(
                "UPDATE companion_reports SET decision = 'recorded', reason = 'Not sent: posting failed.'
                  WHERE id = $1::uuid AND decision = 'sending'",
            )
            .bind(&report.id)
            .execute(db)
            .await?;
            Err(Fail::Db(e))
        }
    }
}

/// Post the visible Companion-page copy (a message row with
/// `metadata.companionReport`, no visibility field), mark the report
/// delivered in the same transaction, then send the chat notice.
async fn post_now(
    db: &PgPool,
    scope: &Scope,
    session: &str,
    report: &Posting,
    generation: &str,
    reason: &str,
    notify_chats: bool,
) -> Result<Value, sqlx::Error> {
    let mut tx = db.begin().await?;
    let current: Option<String> = sqlx::query_scalar(
        "SELECT coalesce(context->>'conversationGeneration', context->>'clearedAt', '')
           FROM sessions WHERE id = $1::uuid FOR UPDATE",
    )
    .bind(session)
    .fetch_optional(&mut *tx)
    .await?;
    if current.as_deref() != Some(generation) {
        let cleared =
            "The Companion conversation was cleared; the report stays on the Companion page.";
        sqlx::query(
            "UPDATE companion_reports SET decision = 'recorded', reason = $2 WHERE id = $1::uuid",
        )
        .bind(&report.id)
        .bind(cleared)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(json!({ "delivered": false, "reason": cleared, "reportId": report.id }));
    }
    let mut meta =
        json!({ "companionReport": { "id": report.id }, "sessionGeneration": generation });
    if let Some(goal) = &report.goal_id {
        meta["companionReport"]["goalId"] = json!(goal);
    }
    let message_id: String = sqlx::query_scalar(
        "INSERT INTO messages (session_id, role, content, metadata) VALUES ($1::uuid, 'assistant', $2, $3::jsonb) RETURNING id::text",
    )
    .bind(session)
    .bind(&report.message)
    .bind(meta.to_string())
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE companion_reports SET decision = 'delivered', delivered_at = now(), reason = $2, message_id = $3::uuid WHERE id = $1::uuid",
    )
    .bind(&report.id)
    .bind(reason)
    .bind(&message_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE sessions SET message_count = message_count + 1, updated_at = now() WHERE id = $1::uuid")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if notify_chats {
        notify(db, scope, report).await;
    }
    Ok(json!({ "delivered": true, "reason": reason, "reportId": report.id }))
}

/// The owner's linked private chats (`ownerChatTargets`).
// ponytail: verified `channel_identities` only, as `delivery::allowed`
// decides ownership; legacy JSON bindings join when that check reads them.
async fn chat_targets(db: &PgPool, user: &str) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT channel_type, external_id FROM channel_identities
          WHERE user_id = $1::uuid AND verified_at IS NOT NULL AND channel_type = ANY($2)
          ORDER BY created_at, id",
    )
    .bind(user)
    .bind(EXTERNAL.map(str::to_owned).to_vec())
    .fetch_all(db)
    .await
}

/// The stored notice (its id is the report's, so a retry stores it once) and
/// the send to the owner's chats. A failure here never undoes the delivery.
async fn notify(db: &PgPool, scope: &Scope, report: &Posting) {
    let targets = match chat_targets(db, &scope.user_id).await {
        Ok(t) if !t.is_empty() => t,
        Ok(_) => return,
        Err(err) => {
            tracing::error!(%err, report = %report.id, "Companion chat targets could not be read");
            return;
        }
    };
    let mut meta = json!({
        "deliverTo": targets.iter().map(|(t, i)| format!("{t}:{i}")).collect::<Vec<_>>(),
        "href": "/companion",
    });
    if let Some(goal) = &report.goal_id {
        meta["goalId"] = json!(goal);
    }
    if let Err(err) = sqlx::query(
        "INSERT INTO notifications (id, user_id, workspace_id, type, title, body, metadata)
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'companion', 'Companion', $4, $5::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(&report.id)
    .bind(&scope.user_id)
    .bind(&scope.workspace_id)
    .bind(&report.message)
    .bind(meta.to_string())
    .execute(db)
    .await
    {
        tracing::error!(%err, report = %report.id, "Companion notice could not be stored");
    }
    deliver_to(
        db.clone(),
        scope.user_id.clone(),
        targets,
        format!("Companion\n{}", report.message),
    );
}

/// `content` to the owner's linked private chats, if they have any.
pub(super) async fn send_to_chats(db: &PgPool, user: &str, content: &str) {
    match chat_targets(db, user).await {
        Ok(targets) => deliver_to(db.clone(), user.to_owned(), targets, content.to_owned()),
        Err(err) => tracing::error!(%err, "Companion chat targets could not be read"),
    }
}

fn deliver_to(db: PgPool, user: String, targets: Vec<(String, String)>, content: String) {
    tokio::spawn(async move {
        for (kind, id) in targets {
            let (result, _) = delivery::deliver_durably(
                &db,
                &user,
                &kind,
                &id,
                &Outbound::text(content.clone()),
                "notification",
                false,
                &json!({ "type": "companion" }),
            )
            .await;
            if let Err((_, err)) = result {
                tracing::warn!(%err, kind, "Companion chat notice not delivered");
            }
        }
    });
}

type Held = (
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
    String,
    Option<i64>,
    String,
    String,
    bool,
);

/// `deliverDeferredCompanionReports`: reports whose quiet hours ended,
/// re-checking the gate (a newer report may have covered the matter).
///
/// # Errors
/// A failed query; the next tick retries.
pub(crate) async fn deliver_deferred(
    state: &Arc<AppState>,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let Ok(db) = state.db() else {
        return Ok(());
    };
    deliver_due(db, now).await
}

async fn deliver_due(db: &PgPool, now: DateTime<Utc>) -> Result<(), Error> {
    let due: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM companion_reports
          WHERE deferred_until IS NOT NULL AND deferred_until <= to_timestamp($1::float8 / 1000) AND decision = 'recorded'
          ORDER BY created_at LIMIT 50",
    )
    .bind(ms(now))
    .fetch_all(db)
    .await?;
    for id in due {
        match claim_held(db, &id, now).await {
            Ok(Some((scope, session, report, generation, reason, notify))) => {
                if let Err(Fail::Db(err)) =
                    post(db, &scope, &session, &report, &generation, reason, notify).await
                {
                    tracing::error!(%err, report = %id, "Held Companion report could not be sent");
                }
            }
            Ok(None) => {}
            Err(Fail::Db(err)) => {
                tracing::error!(%err, report = %id, "Held Companion report could not be sent");
            }
            Err(Fail::Refused(err)) => {
                tracing::error!(%err, report = %id, "Held Companion report could not be sent");
            }
        }
    }
    Ok(())
}

type Claimed = (Scope, String, Posting, String, &'static str, bool);

async fn claim_held(db: &PgPool, id: &str, now: DateTime<Utc>) -> Result<Option<Claimed>, Fail> {
    let mut tx = db.begin().await?;
    let held: Option<Held> = sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, session_id::text, goal_id::text, matter_key, impact,
                evidence, material_change, (extract(epoch FROM deadline) * 1000)::int8, text_hash, message, no_external
           FROM companion_reports WHERE id = $1::uuid AND deferred_until IS NOT NULL FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((
        user,
        ws,
        session,
        goal,
        key,
        impact,
        evidence,
        change,
        deadline,
        hash,
        message,
        no_external,
    )) = held
    else {
        return Ok(None);
    };
    let scope = Scope {
        user_id: user,
        workspace_id: ws,
    };
    sqlx::query("UPDATE companion_reports SET deferred_until = NULL WHERE id = $1::uuid")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let note = |reason: &'static str| {
        sqlx::query("UPDATE companion_reports SET reason = $2 WHERE id = $1::uuid")
            .bind(id.to_owned())
            .bind(reason)
    };
    let Some(session) = session else {
        note("Companion has no conversation to report to.")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(None);
    };
    let (generation, options) = match supervisor(&mut tx, &scope, &session).await {
        Ok(found) => found,
        // The supervisor is gone: end the hold instead of retrying forever.
        Err(Fail::Refused(_)) => {
            note("Companion supervisor is no longer active.")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if let Some(end) = quiet_hours_end(&mut tx, &options, now).await? {
        sqlx::query("UPDATE companion_reports SET deferred_until = to_timestamp($2::float8 / 1000) WHERE id = $1::uuid")
            .bind(id)
            .bind(ms(end))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(None);
    }
    let candidate = Candidate {
        impact: &impact,
        evidence: &evidence,
        material_change: &change,
        deadline: deadline.and_then(DateTime::from_timestamp_millis),
        text_hash: &hash,
    };
    let (deliver, why) = gate(&mut tx, &scope, &key, &candidate, now).await?;
    if !deliver {
        note(why).execute(&mut *tx).await?;
        tx.commit().await?;
        return Ok(None);
    }
    sqlx::query("UPDATE companion_reports SET decision = 'sending', reason = 'Sending.' WHERE id = $1::uuid")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let goal_ok = match &goal {
        Some(g) => goal_allows_chats(&mut tx, &scope, g).await?.unwrap_or(true),
        None => true,
    };
    tx.commit().await?;
    let notify = options.notify_chats && goal_ok && !no_external;
    let posting = Posting {
        id: id.to_owned(),
        goal_id: goal,
        message,
    };
    Ok(Some((scope, session, posting, generation, why, notify)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand<'a>(
        impact: &'a str,
        evidence: &'a str,
        change: &'a str,
        deadline: Option<i64>,
    ) -> Candidate<'a> {
        Candidate {
            impact,
            evidence,
            material_change: change,
            deadline: deadline.and_then(DateTime::from_timestamp_millis),
            text_hash: "new",
        }
    }

    fn prev(hash: &str, deadline: Option<i64>) -> Previous {
        Previous {
            deadline: deadline.and_then(DateTime::from_timestamp_millis),
            text_hash: hash.into(),
        }
    }

    #[test]
    fn gate_matrix_follows_node() {
        let d = |c: &Candidate<'_>, p: Option<&Previous>, n| decide_report(c, p, n).0;
        // uncertain and low never deliver, even high-impact uncertain
        assert!(!d(&cand("high", "uncertain", "none", None), None, 0));
        assert!(!d(&cand("low", "strong", "none", None), None, 0));
        // a new strong matter delivers
        assert!(d(&cand("normal", "strong", "none", None), None, 0));
        // same text hash: refused even with a material change
        assert!(!d(
            &cand("normal", "strong", "resolved", None),
            Some(&prev("new", None)),
            0
        ));
        // reported before: nothing material, or a later deadline, is refused
        let old = prev("old", Some(2000));
        assert!(!d(&cand("normal", "strong", "none", None), Some(&old), 0));
        assert!(!d(
            &cand("normal", "strong", "deadline_advanced", Some(3000)),
            Some(&old),
            0
        ));
        assert!(!d(
            &cand("normal", "strong", "deadline_advanced", None),
            Some(&old),
            0
        ));
        // an earlier deadline, or any real change, delivers
        assert!(d(
            &cand("normal", "strong", "deadline_advanced", Some(1000)),
            Some(&old),
            0
        ));
        assert!(d(
            &cand("normal", "strong", "deadline_advanced", Some(1000)),
            Some(&prev("old", None)),
            0
        ));
        for change in ["condition_changed", "new_option", "resolved"] {
            assert!(d(&cand("normal", "strong", change, None), Some(&old), 0));
        }
        // the daily cap stops all but high impact
        assert!(!d(&cand("normal", "strong", "none", None), None, DAILY_CAP));
        assert!(d(&cand("high", "strong", "none", None), None, DAILY_CAP));
        assert!(d(
            &cand("normal", "strong", "none", None),
            None,
            DAILY_CAP - 1
        ));
    }

    #[test]
    fn input_is_strict_and_matter_keys_are_stable() {
        let ok = json!({ "matter": " Deploy  Blocked! ", "impact": "high", "evidence": "strong", "message": " hi " });
        let i = parse_input(&ok).unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(i.material_change, "none");
        assert_eq!(i.message, "hi");
        assert_eq!(matter_key(None, &i.matter), "workspace:deploy-blocked-");
        assert!(parse_input(&json!({ "extra": 1, "matter": "a", "impact": "low", "evidence": "strong", "message": "m" })).is_err());
        assert!(
            parse_input(
                &json!({ "matter": "a", "impact": "huge", "evidence": "strong", "message": "m" })
            )
            .is_err()
        );
        assert!(parse_input(&json!({ "matter": "a", "impact": "low", "evidence": "strong", "message": "m", "deadline": "tomorrow" })).is_err());
        assert!(parse_input(&json!({ "matter": "a", "impact": "low", "evidence": "strong", "message": "m", "deadline": "2026-12-22T10:00:00+01:00" })).is_ok());
        // equal text after normalisation hashes equal
        assert_eq!(text_hash("Hello   World"), text_hash(" hello world "));
    }

    #[test]
    fn external_chats_need_low_protection_and_no_secret() {
        assert!(external_chats_allowed(None, &Value::Null));
        assert!(external_chats_allowed(Some(2), &json!({ "private": true })));
        assert!(!external_chats_allowed(Some(3), &Value::Null));
        assert!(!external_chats_allowed(
            Some(1),
            &json!({ "secret": "tool:x" })
        ));
    }
}

#[cfg(test)]
#[path = "reports_pg.rs"]
mod pg_tests;
