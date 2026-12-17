//! Automatic inbox triage, scheduled by the module sweep.

use std::{collections::VecDeque, sync::LazyLock};

use super::{
    apply_outcome, current_run, everyday_row, get_settings, keep_for_triage, store_key, stored,
    triage_inbox,
};
use crate::routes::email::{
    MErr, Mail, Sel, cut,
    imap::{self, Scope},
    iso, mailbox, now_ms, parse_ms,
};
use crate::routes::oauth_rest::other_accounts;
use crate::{AppState, pipeline::Failure};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

const EVERY_MS: i64 = 5 * 60_000;
const MAX_BACKOFF_MS: i64 = 60 * 60_000;
const LOOK: usize = 25;
const BUDGET: usize = 20;
const TRIED_MAX: usize = 500;
const NO_MODEL: &str = "No model can triage: bind an API or local model to the everyday lane.";

#[derive(Default)]
struct Schedule {
    next_at: i64,
    failures: u32,
    tried: VecDeque<(String, String)>,
    last_error: Option<String>,
}

static SCHEDULES: LazyLock<Mutex<HashMap<String, Schedule>>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Outcome {
    triaged: usize,
    archived: usize,
    skipped: usize,
}

pub(crate) async fn sweep(state: &Arc<AppState>) -> Result<usize, Failure> {
    let native = super::super::native(state)?;
    let Some(settings) = native.settings().current().await else {
        return Ok(0);
    };
    if !crate::routes::modules::effective(&settings.modules_enabled).contains("inbox") {
        return Ok(0);
    }
    let Ok(mut schedules) = SCHEDULES.try_lock() else {
        return Ok(0);
    };
    let channel = settings
        .service
        .get("emailChannel.accountId")
        .and_then(Value::as_str)
        .map(octipus_models::js::trim)
        .unwrap_or_default();
    let users: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, preferences #>> '{emailTriage,autoSince}' FROM users
         WHERE preferences #>> '{emailTriage,auto}' = 'true'",
    )
    .fetch_all(&native.db)
    .await?;
    let now = now_ms();
    let mut total = 0;
    for (user, since) in users {
        let schedule = schedules.entry(user.clone()).or_default();
        if schedule.next_at > now || current_run(&user)["finished"] == false {
            continue;
        }
        let mut outcome = Outcome::default();
        if everyday_row(&native.db, &user).await.is_err() {
            schedule.next_at = now + EVERY_MS;
            if schedule.last_error.as_deref() != Some(NO_MODEL) {
                schedule.last_error = Some(NO_MODEL.into());
                record(&native.db, &user, now, &outcome, Some(NO_MODEL)).await;
            }
            continue;
        }
        let result = async {
            let mail = Mail::of(state, &user).await?;
            run(
                &mail,
                since.as_deref().and_then(parse_ms),
                channel,
                schedule,
                &mut outcome,
            )
            .await
        }
        .await;
        match result {
            Ok(worked) => {
                schedule.failures = 0;
                schedule.next_at = now + EVERY_MS;
                if worked {
                    schedule.last_error = None;
                    record(&native.db, &user, now, &outcome, None).await;
                }
            }
            Err(err) => {
                schedule.failures = schedule.failures.saturating_add(1);
                schedule.next_at = now + backoff(schedule.failures);
                let error = cut(err.msg(), 200);
                schedule.last_error = Some(error.into());
                tracing::warn!(
                    user,
                    failures = schedule.failures,
                    "email: automatic triage failed"
                );
                record(&native.db, &user, now, &outcome, Some(error)).await;
            }
        }
        total += outcome.triaged;
    }
    Ok(total)
}

fn backoff(failures: u32) -> i64 {
    (EVERY_MS * (1_i64 << failures.min(4))).min(MAX_BACKOFF_MS)
}

async fn sources(mail: &Mail, channel: &str) -> Result<Vec<(String, Mail)>, MErr> {
    let mut sources = Vec::new();
    for provider in mail.connected().await {
        sources.push((provider.to_owned(), mail.clone()));
        for account in other_accounts(&mail.db, &mail.user, provider)
            .await
            .unwrap_or_default()
        {
            let selection = Sel {
                provider: provider.into(),
                account,
            };
            sources.push((provider.into(), mail.with_sel(Some(selection))));
        }
    }
    let personal_accounts: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM mail_accounts WHERE user_id = $1::uuid
         AND workspace_id IS NULL AND enabled AND id::text <> $2
         ORDER BY created_at",
    )
    .bind(&mail.user)
    .bind(channel)
    .fetch_all(&mail.db)
    .await?;
    sources.extend(
        personal_accounts
            .into_iter()
            .map(|id| (format!("imap:{id}"), mail.clone())),
    );
    Ok(sources)
}

async fn run(
    mail: &Mail,
    since: Option<i64>,
    channel: &str,
    schedule: &mut Schedule,
    outcome: &mut Outcome,
) -> Result<bool, MErr> {
    let settings = get_settings(&mail.db, &mail.user).await?;
    let settings = settings["settings"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let instructions = settings
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let scope = Scope::personal(&mail.user);
    let mut work = Vec::new();
    let mut budget = BUDGET;
    for (mailbox, source) in sources(mail, channel).await? {
        let key = store_key(&source, &mailbox);
        let (items, skipped) = if let Some(account) = mailbox.strip_prefix("imap:") {
            keep_for_triage(
                &source,
                imap::newest(&source.db, &scope, account, LOOK).await?,
            )
            .await?
        } else {
            let options = mailbox::ListOptions {
                folder: "inbox".into(),
                limit: LOOK,
                ..Default::default()
            };
            let page = mailbox::list_messages(&source, &mailbox, options, true).await?;
            (page["items"].as_array().cloned().unwrap_or_default(), 0)
        };
        outcome.skipped += skipped;
        let mut fresh = Vec::new();
        let mut ids = Vec::new();
        for item in items {
            let Some(id) = item["id"].as_str() else {
                continue;
            };
            if schedule
                .tried
                .iter()
                .any(|(previous, tried)| previous == &key && tried == id)
            {
                continue;
            }
            let received = item["receivedAt"].as_str().filter(|s| !s.is_empty());
            if let (Some(since), Some(received)) = (since, received)
                && parse_ms(received).is_none_or(|at| at < since)
            {
                continue;
            }
            ids.push(id.to_owned());
            fresh.push(item);
        }
        let done = stored(&source, &key, &ids).await?;
        let todo: Vec<_> = fresh
            .into_iter()
            .zip(ids)
            .filter(|(_, id)| !done.contains_key(id))
            .take(budget)
            .collect();
        if !todo.is_empty() {
            budget -= todo.len();
            work.push((mailbox, source, key, todo));
        }
        if budget == 0 {
            break;
        }
    }
    let worked = !work.is_empty();
    for (mailbox, source, key, todo) in work {
        let (items, ids): (Vec<_>, Vec<_>) = todo.into_iter().unzip();
        let answers = triage_inbox(&source, &key, &items, instructions, None, &|_, _| {}).await?;
        let (_, _, archived, _) = apply_outcome(&source, &mailbox, &answers, &settings).await;
        outcome.triaged += answers.len();
        outcome.archived += archived.len();
        schedule
            .tried
            .extend(ids.into_iter().map(|id| (key.clone(), id)));
        schedule
            .tried
            .drain(..schedule.tried.len().saturating_sub(TRIED_MAX));
    }
    Ok(worked)
}

async fn record(db: &PgPool, user: &str, at: i64, outcome: &Outcome, error: Option<&str>) {
    let mut result =
        json!({ "at": iso(at), "triaged": outcome.triaged, "archived": outcome.archived });
    if outcome.skipped > 0 {
        result["skipped"] = outcome.skipped.into();
    }
    if let Some(error) = error {
        result["error"] = error.into();
    }
    if let Err(err) = sqlx::query(
        "UPDATE users SET preferences = jsonb_set(COALESCE(preferences, '{}'::jsonb), '{emailTriage}',
              COALESCE(preferences -> 'emailTriage', '{}'::jsonb) || jsonb_build_object('lastAuto', $2::text::jsonb))
         WHERE id = $1::uuid",
    )
    .bind(user)
    .bind(result.to_string())
    .execute(db)
    .await
    {
        tracing::warn!(user, %err, "email: could not record automatic triage outcome");
    }
}

#[cfg(test)]
#[path = "../../../../tests/common/mod.rs"]
mod common;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::Native;
    use octipus_core::config::Env;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(
            [0, 1, 2, 3, 4, u32::MAX].map(backoff),
            [300_000, 600_000, 1_200_000, 2_400_000, 3_600_000, 3_600_000]
        );
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn automatic_triage_requires_module_and_user_opt_in() {
        let (pg, _, pool) = common::start_pg().await;
        sqlx::query(
            "INSERT INTO users (username, preferences) VALUES
             ('auto-on', '{\"emailTriage\": {\"auto\": true}}'),
             ('auto-off', '{\"emailTriage\": {\"auto\": false}}')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category)
                     VALUES ('modules.enabled', '[]', 'json', 'modules')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let state = || {
            Arc::new(
                AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
                    .unwrap()
                    .with_native(Native::new(pool.clone(), Env::new())),
            )
        };
        let recorded = || {
            sqlx::query_as::<_, (String, String)>(
                "SELECT username, preferences #>> '{emailTriage,lastAuto,error}'
                 FROM users WHERE preferences #>> '{emailTriage,lastAuto,error}' IS NOT NULL",
            )
            .fetch_all(&pool)
        };
        assert_eq!(sweep(&state()).await.unwrap(), 0);
        assert!(recorded().await.unwrap().is_empty());

        sqlx::query("UPDATE settings SET value = '[\"inbox\"]' WHERE key = 'modules.enabled'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(sweep(&state()).await.unwrap(), 0);
        assert_eq!(
            recorded().await.unwrap(),
            [("auto-on".into(), NO_MODEL.into())]
        );
        pool.close().await;
        drop(pg);
    }
}
