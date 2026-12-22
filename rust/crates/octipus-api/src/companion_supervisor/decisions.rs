//! `raiseIncidentDecisions` (`decisions.ts`): an escalated incident (repair
//! strategies used up, or a repeated strategy) needs the owner's decision. It
//! is asked as an ordinary approval, so it shows in the app, reaches a paired
//! phone and the owner's linked chats, where a typed reply answers it. The
//! answer is bound to the incident revision it was asked about: a reply after
//! the incident changed retries nothing.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::{Error, Scope};
use crate::AppState;
use crate::approvals::Ask;

pub(crate) const RETRY_OPTION: &str = "Try another fix";
pub(crate) const LEAVE_OPTION: &str = "Leave it";
/// How long an escalation stays answerable from chat or a phone; the
/// Companion page keeps the decision after that.
const TIMEOUT: Duration = Duration::from_hours(24);

/// An escalated incident, as the feedback sweep read it.
#[derive(Debug, Clone)]
pub(crate) struct Incident {
    pub id: String,
    pub goal_id: String,
    pub revision: i32,
    pub strategies: i64,
    pub summary: String,
}

/// Only "Try another fix" or a plain yes retries. "Leave it", "no, leave it
/// alone" or anything else retries nothing.
pub(crate) fn retry_answer(response: Option<&str>) -> bool {
    let text = response.unwrap_or_default().trim().to_lowercase();
    let text = text.trim_end_matches(|c: char| c == '.' || c == '!' || c.is_whitespace());
    [
        &*RETRY_OPTION.to_lowercase(),
        "yes",
        "y",
        "ok",
        "okay",
        "approve",
        "approved",
        "go ahead",
        "try again",
    ]
    .contains(&text)
}

/// Claim each live goal's escalation once per revision and ask it. A crash
/// before it is asked leaves the decision on the Companion page, never a
/// second prompt.
///
/// # Errors
/// A failed query; the next tick retries.
pub(crate) async fn raise(
    state: &Arc<AppState>,
    scope: &Scope,
    supervisor_session: Option<&str>,
    incidents: &[Incident],
    live_goals: &HashSet<String>,
) -> Result<(), Error> {
    let (Some(session), Ok(db)) = (supervisor_session, state.db()) else {
        return Ok(());
    };
    for incident in incidents.iter().filter(|i| live_goals.contains(&i.goal_id)) {
        let claimed = sqlx::query(
            "UPDATE companion_incidents SET decision_revision = $2, decision_request_id = NULL
              WHERE id = $1::uuid AND state = 'escalated' AND revision = $2
                AND (decision_revision IS NULL OR decision_revision <> $2)",
        )
        .bind(&incident.id)
        .bind(incident.revision)
        .execute(db)
        .await?
        .rows_affected();
        if claimed == 0 {
            continue;
        }
        let (state, db, scope, session, incident) = (
            Arc::clone(state),
            db.clone(),
            scope.clone(),
            session.to_owned(),
            incident.clone(),
        );
        tokio::spawn(async move {
            if let Err(err) = ask(&state, &db, &scope, &session, &incident).await {
                tracing::error!(%err, incident = %incident.id, "Companion decision could not be asked");
            }
        });
    }
    Ok(())
}

async fn ask(
    state: &Arc<AppState>,
    db: &PgPool,
    scope: &Scope,
    session: &str,
    incident: &Incident,
) -> Result<(), Error> {
    let why: String = incident
        .summary
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect();
    let summary = format!(
        "Companion tried {n} fix{es} for a blocked goal and stopped: {why}",
        n = incident.strategies,
        es = if incident.strategies == 1 { "" } else { "es" },
    );
    let agent = format!("companion-decision:{}", incident.id);
    let question =
        format!("Should Companion try one more, different fix? ({RETRY_OPTION} / {LEAVE_OPTION})");
    let (asked, id) = tokio::sync::oneshot::channel();
    let bind = {
        let (db, incident) = (db.clone(), incident.clone());
        tokio::spawn(async move {
            if let Ok(request) = id.await {
                let _ = sqlx::query(
                    "UPDATE companion_incidents SET decision_request_id = $3::uuid
                      WHERE id = $1::uuid AND decision_revision = $2",
                )
                .bind(&incident.id)
                .bind(incident.revision)
                .bind(request)
                .execute(&db)
                .await;
            }
        })
    };
    let answer = state
        .approvals
        .ask_with_id(
            state,
            Ask {
                user: &scope.user_id,
                session,
                agent: &agent,
                summary: &summary,
                question: &question,
                options: Some(vec![RETRY_OPTION.into(), LEAVE_OPTION.into()]),
                kind: "question",
            },
            TIMEOUT,
            CancellationToken::new(),
            Some(asked),
        )
        .await;
    let _ = bind.await;
    let Ok(answer) = answer else {
        return Ok(());
    };
    let request = answer["requestId"].as_str();
    if answer["approved"] != json!(true) || !retry_answer(answer["response"].as_str()) {
        return Ok(());
    }
    let Some(request) = request else {
        return Ok(());
    };
    if let Err(err) = crate::companion_repo::incidents::reopen(
        db,
        scope,
        &incident.goal_id,
        &incident.id,
        i64::from(incident.revision),
        Some(&format!("approval:{request}")),
        None,
    )
    .await
    {
        tracing::warn!(%err, incident = %incident.id, "Owner allowed another fix, but the incident changed first; nothing was retried");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::retry_answer;

    #[test]
    fn only_a_plain_yes_retries() {
        for yes in ["Try another fix", " yes. ", "Go ahead!", "OK", "approved"] {
            assert!(retry_answer(Some(yes)), "{yes}");
        }
        for no in [
            "Leave it",
            "no, leave it alone",
            "yes please do",
            "",
            "approve it",
        ] {
            assert!(!retry_answer(Some(no)), "{no}");
        }
        assert!(!retry_answer(None));
    }
}
