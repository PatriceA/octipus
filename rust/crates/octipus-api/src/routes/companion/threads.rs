//! `GET /api/companion/threads`: the project home's thread list. A thread is
//! a Companion goal with its linked sessions and runs, or a personal chat of
//! the workspace that belongs to no goal. The server decides the group.

use super::super::notifications::query_map;
use super::super::sessions::{live_activity, pending_sessions};
use super::super::work_state::{Activity, Evidence};
use super::{
    AppState, Arc, Bytes, Extension, Failure, HashMap, HeaderMap, Path, Principal, R, Reply, State,
    StatusCode, Stop, Value, begin, check_id, done, fail, internal, json, member, now_iso,
    object_body, scope, st,
};
use axum::extract::RawQuery;
use octipus_agent::work_plan::{StepStatus, WorkPlanState};
use serde::Deserialize;

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 200;

/// Runs, pipelines and sessions `s` the thread list may show: the owner's
/// personal chats of this workspace (`$1` user, `$2` workspace), never the
/// Companion's own conversation. A chat from before workspaces counts as the
/// default workspace's.
const OWN_CHAT: &str = "s.user_id = $1::uuid AND s.kind = 'chat' AND s.group_channel_id IS NULL
    AND (s.workspace_id = $2::uuid OR (s.workspace_id IS NULL AND EXISTS (
      SELECT 1 FROM workspaces w WHERE w.id = $2::uuid AND w.is_default)))
    AND coalesce(s.context->'companionSupervisor', 'false'::jsonb) IN ('false'::jsonb, 'null'::jsonb)
    AND s.channel_id NOT LIKE 'companion-controller:%'
    AND NOT EXISTS (SELECT 1 FROM companion_settings c WHERE c.supervisor_session_id = s.id)";

/// Whole milliseconds, as the API's timestamps are.
fn ms(column: &str) -> String {
    format!("floor(extract(epoch FROM {column}) * 1000)::bigint")
}

// ── groups ───────────────────────────────────────────────────────────────

/// In the order they are shown; [`place`] matches in the plan's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    NeedsYou,
    Review,
    Working,
    Paused,
    Idle,
    Done,
}

impl Group {
    fn key(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::NeedsYou => "needs_you",
            Self::Working => "working",
            Self::Paused => "paused",
            Self::Review => "review",
            Self::Idle => "idle",
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    status: String,
    started: i64,
    ended: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionRow {
    id: String,
    title: Option<String>,
    status: String,
    updated: i64,
    /// Belongs to no goal: a thread of its own.
    plain: bool,
    plan: Option<Value>,
    run: Option<Run>,
    pipeline: Option<Run>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Link {
    session_id: String,
    pipeline_id: Option<String>,
    active: bool,
    /// Of a link to one pipeline.
    pipeline: Option<Run>,
}

/// The newest action of a goal in one session.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Action {
    session_id: String,
    status: String,
    result: Option<String>,
    updated: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoalRow {
    id: String,
    title: String,
    state: String,
    created: i64,
    updated: i64,
    reviewed: Option<i64>,
    links: Vec<Link>,
    actions: Vec<Action>,
}

/// One session's share in its thread.
#[derive(Debug, Default)]
struct Work {
    session_id: String,
    session: String,
    pending: bool,
    live: bool,
    /// Turns waiting behind a running one.
    waiting: bool,
    run: Option<Run>,
    pipeline: Option<Run>,
    current_step: Option<String>,
    blocked_step: Option<String>,
}

impl Work {
    /// Ended work no longer speaks for the session once newer work started.
    fn settle(mut self) -> Self {
        let ended = |r: &Run| {
            matches!(r.status.as_str(), "completed" | "failed" | "stopped")
                .then_some(r.ended.unwrap_or(r.started))
        };
        if let (Some(run), Some(pipeline)) = (&self.run, &self.pipeline) {
            if ended(pipeline).is_some_and(|at| run.started > at) {
                self.pipeline = None;
            } else if ended(run).is_some_and(|at| pipeline.started > at) {
                self.run = None;
            }
        }
        self
    }

    fn evidence(&self) -> Evidence<'_> {
        Evidence {
            session: &self.session,
            pending: self.pending,
            live: self.live,
            pipeline: self.pipeline.as_ref().map(|p| p.status.as_str()),
            run: self.run.as_ref().map(|r| r.status.as_str()),
            current_step: self.current_step.as_deref(),
            blocked_step: self.blocked_step.as_deref(),
        }
    }

    /// When the last finished run ended.
    fn finished(&self) -> Option<i64> {
        [&self.run, &self.pipeline]
            .into_iter()
            .flatten()
            .filter(|r| r.status == "completed")
            .filter_map(|r| r.ended)
            .max()
    }
}

/// The goal side of a thread; `None` for a plain chat.
#[derive(Debug)]
struct GoalFacts<'a> {
    state: &'a str,
    /// Finished work after this moment waits for the owner's review.
    reviewed: i64,
    actions: &'a [Action],
}

#[derive(Debug)]
struct Placed {
    group: Group,
    queued: bool,
    text: String,
    /// The session that decided it.
    session: Option<String>,
    finished: Option<i64>,
}

/// The first group that matches: done, needs you, working, paused, ready for
/// review, idle.
fn place(goal: Option<&GoalFacts>, work: &[Work]) -> Placed {
    let finished = work.iter().filter_map(Work::finished).max();
    let put = |group, text: String, session: Option<&str>| Placed {
        group,
        queued: false,
        text,
        session: session.map(str::to_owned),
        finished,
    };
    let found = |group, by: fn(&Evidence) -> Option<Activity>| {
        work.iter().find_map(|w| {
            let evidence = w.evidence();
            by(&evidence).map(|a| put(group, evidence.text(a), Some(&w.session_id)))
        })
    };
    let state = goal.map(|g| g.state);
    match state {
        Some("completed") => return put(Group::Done, "This goal is complete.".into(), None),
        Some("cancelled") => return put(Group::Done, "This goal was cancelled.".into(), None),
        None if work.iter().any(|w| w.session == "completed") => {
            return put(Group::Done, "This session is complete.".into(), None);
        }
        _ => {}
    }

    // ── needs you ──
    if let Some(p) = found(Group::NeedsYou, |e| {
        e.needs_answer().then_some(Activity::NeedsAnswer)
    }) {
        return p;
    }
    if state == Some("needs_decision") {
        return put(
            Group::NeedsYou,
            "Companion needs your decision.".into(),
            None,
        );
    }
    if let Some(p) = found(Group::NeedsYou, |e| {
        (!e.live && e.failed()).then_some(Activity::Failed)
    }) {
        return p;
    }
    let actions = goal.map_or(&[][..], |g| g.actions);
    for action in actions {
        // A run that started after the action ended has replaced it.
        let replaced = work.iter().any(|w| {
            w.session_id == action.session_id
                && (w.live || w.run.as_ref().is_some_and(|r| r.started > action.updated))
        });
        let text = match action.status.as_str() {
            "failed" if !replaced => "The last instruction from Companion failed.",
            "unknown" if !replaced => {
                "The last instruction from Companion was interrupted. Check its session."
            }
            _ => continue,
        };
        return put(Group::NeedsYou, text.into(), Some(&action.session_id));
    }

    // ── working ──
    if let Some(p) = found(Group::Working, |e| {
        if e.live {
            Some(Activity::Live)
        } else {
            e.recorded_running().then_some(Activity::Unconfirmed)
        }
    }) {
        return p;
    }
    if let Some(action) = actions.iter().find(|a| a.status == "running") {
        let text = "Companion's instruction is being carried out.".into();
        return put(Group::Working, text, Some(&action.session_id));
    }
    let queued = actions.iter().find(|a| a.status == "queued").map(|a| {
        let text = if state == Some("paused") {
            "Waiting: this goal is paused"
        } else {
            a.result.as_deref().unwrap_or("Waiting to start")
        };
        put(Group::Working, text.to_owned(), Some(&a.session_id))
    });
    let waiting = || {
        let w = work.iter().find(|w| w.waiting)?;
        let text = "Your message waits for its turn.".into();
        Some(put(Group::Working, text, Some(&w.session_id)))
    };
    if let Some(p) = queued.or_else(waiting) {
        return Placed { queued: true, ..p };
    }

    // ── paused ──
    if state == Some("paused") {
        return put(Group::Paused, "You paused this goal.".into(), None);
    }
    if let Some(p) = found(Group::Paused, |e| {
        if e.owner_paused() {
            Some(Activity::SessionPaused)
        } else if e.pipeline_held() {
            Some(Activity::PipelineHeld)
        } else {
            e.run_stopped().then_some(Activity::RunStopped)
        }
    }) {
        return p;
    }

    // ── ready for review, idle ──
    let last = work.iter().max_by_key(|w| w.finished());
    let last = last.filter(|w| w.finished().is_some());
    let text = |a| Evidence::text(&Work::default().evidence(), a);
    let session = last.map(|w| w.session_id.as_str());
    match (goal, finished) {
        (Some(g), Some(at)) if at > g.reviewed => {
            put(Group::Review, text(Activity::Finished), session)
        }
        (_, Some(_)) => put(Group::Idle, text(Activity::Finished), session),
        _ => put(Group::Idle, text(Activity::Idle), None),
    }
}

// ── reading ──────────────────────────────────────────────────────────────

fn parse<T: serde::de::DeserializeOwned>(text: &str) -> R<T> {
    serde_json::from_str(text).map_err(|e| internal(&e.to_string()))
}

/// The goals first in line, and how many there are.
async fn read_goals(
    tx: &mut super::Tx<'_>,
    s: &super::Scope,
    urgent: &[String],
    limit: i64,
) -> R<(Vec<GoalRow>, i64)> {
    let sql = format!(
        "SELECT json_build_object('id', g.id, 'title', g.title, 'state', g.state,
             'created', {created}, 'updated', {updated}, 'reviewed', {reviewed},
             'links', coalesce((
               SELECT json_agg(json_build_object('sessionId', l.session_id, 'pipelineId', l.pipeline_id, 'active', l.active,
                 'pipeline', CASE WHEN p.id IS NOT NULL THEN json_build_object('status', p.status,
                   'started', {pipe_start}, 'ended', {pipe_end}) END) ORDER BY l.active DESC, l.created_at, l.id)
               FROM companion_session_links l
               LEFT JOIN pipelines p ON p.id = l.pipeline_id AND p.user_id = g.user_id AND p.session_id = l.session_id
               WHERE l.goal_id = g.id), '[]'),
             'actions', coalesce((
               SELECT json_agg(json_build_object('sessionId', a.session_id, 'status', a.status, 'result', a.result,
                 'updated', {action_at}) ORDER BY a.created_at DESC, a.id)
               FROM (SELECT DISTINCT ON (session_id, status IN ('queued', 'running')) * FROM companion_actions
                 WHERE goal_id = g.id AND status <> 'cancelled' AND kind <> 'request_briefing'
                 ORDER BY session_id, status IN ('queued', 'running'), (status = 'running') DESC, created_at DESC, id) a), '[]'))::text,
           count(*) OVER ()
         FROM companion_goals g
         WHERE g.user_id = $1::uuid AND g.workspace_id = $2::uuid
         ORDER BY (g.state NOT IN ('completed', 'cancelled')) DESC,
           (g.state = 'needs_decision' OR EXISTS (SELECT 1 FROM companion_session_links u
              WHERE u.goal_id = g.id AND u.active AND u.session_id::text = ANY($3))) DESC,
           g.updated_at DESC, g.id
         LIMIT $4",
        created = ms("g.created_at"),
        updated = ms("g.updated_at"),
        reviewed = ms("g.reviewed_at"),
        pipe_start = ms("p.created_at"),
        pipe_end = ms("coalesce(p.completed_at, p.updated_at)"),
        action_at = ms("a.updated_at"),
    );
    let found: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&s.user)
        .bind(&s.ws)
        .bind(urgent)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
    let total = found.first().map_or(0, |r| r.1);
    let goals = found
        .iter()
        .map(|(text, _)| parse(text))
        .collect::<R<_>>()?;
    Ok((goals, total))
}

/// The goals' sessions and the chats first in line, each with its last root
/// run and its pipeline, and how many chats there are.
async fn read_sessions(
    tx: &mut super::Tx<'_>,
    s: &super::Scope,
    linked: &[&str],
    urgent: &[String],
    limit: i64,
) -> R<(Vec<SessionRow>, i64)> {
    // A root run, as the session's own turns find it; a briefing is private.
    const ROOT_RUN: &str = "a.user_id = $1 AND a.parent_agent_id IS NULL
        AND coalesce(a.metadata->>'companionBriefing', 'false') <> 'true'
        AND (a.metadata->>'root' = 'true'
          OR (NOT (coalesce(a.metadata, '{}'::jsonb) ? 'root') AND a.role IN ('general', 'orchestrator')))";
    let sql = format!(
        "WITH held AS (
           SELECT session_id FROM pipelines WHERE user_id = $1::uuid AND status IN ('running', 'awaiting_approval', 'paused')
         ), plain AS (
           SELECT s.id, count(*) OVER () AS total FROM sessions s
           WHERE {OWN_CHAT}
             AND coalesce(s.context->'companionMaintenance', 'false'::jsonb) IN ('false'::jsonb, 'null'::jsonb)
             AND NOT EXISTS (SELECT 1 FROM companion_session_links l JOIN companion_goals g ON g.id = l.goal_id
               WHERE l.session_id = s.id AND g.user_id = $1::uuid AND g.workspace_id = $2::uuid
                 -- A chat its goal let go is its own thread again once it is used.
                 AND (l.active OR (s.id::text <> ALL($4) AND NOT EXISTS (SELECT 1 FROM agents a
                   WHERE a.session_id = s.id AND {ROOT_RUN} AND a.created_at > l.released_at))))
           ORDER BY (s.id::text = ANY($4) OR s.id IN (SELECT session_id FROM held)) DESC, s.updated_at DESC, s.id
           LIMIT $5
         ), chosen AS (
           SELECT id, true AS plain, total FROM plain
           UNION ALL SELECT DISTINCT id::uuid, false, NULL::bigint FROM unnest($3::text[]) AS linked(id)
         ), pipe AS (
           SELECT DISTINCT ON (p.session_id) p.session_id, p.status, p.created_at,
             coalesce(p.completed_at, p.updated_at) AS ended_at
           FROM pipelines p JOIN sessions s ON s.id = p.session_id AND p.workspace_id IS NOT DISTINCT FROM s.workspace_id
           WHERE p.user_id = $1::uuid AND p.session_id IN (SELECT id FROM chosen)
           ORDER BY p.session_id, CASE p.status WHEN 'awaiting_approval' THEN 0 WHEN 'running' THEN 1 WHEN 'paused' THEN 2 ELSE 3 END,
             p.created_at DESC, p.id
         )
         SELECT json_build_object('id', s.id, 'title', s.title, 'status', s.status, 'updated', {updated}, 'plain', c.plain,
             'plan', s.metadata->'workPlan',
             'run', CASE WHEN r.status IS NOT NULL THEN json_build_object('status', r.status, 'started', {run_start}, 'ended', {run_end}) END,
             'pipeline', CASE WHEN p.status IS NOT NULL THEN json_build_object('status', p.status, 'started', {pipe_start}, 'ended', {pipe_end}) END)::text,
           c.total
         FROM chosen c JOIN sessions s ON s.id = c.id
         LEFT JOIN pipe p ON p.session_id = s.id
         LEFT JOIN LATERAL (SELECT a.status, a.created_at, a.completed_at FROM agents a
           WHERE a.session_id = s.id AND {ROOT_RUN} AND a.workspace_id IS NOT DISTINCT FROM s.workspace_id
           ORDER BY a.created_at DESC, a.id DESC LIMIT 1) r ON true
         WHERE {OWN_CHAT}",
        updated = ms("s.updated_at"),
        run_start = ms("r.created_at"),
        run_end = ms("r.completed_at"),
        pipe_start = ms("p.created_at"),
        pipe_end = ms("p.ended_at"),
    );
    let found: Vec<(String, Option<i64>)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&s.user)
        .bind(&s.ws)
        .bind(linked)
        .bind(urgent)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
    let total = found.iter().find_map(|r| r.1).unwrap_or(0);
    let sessions = found
        .iter()
        .map(|(text, _)| parse(text))
        .collect::<R<_>>()?;
    Ok((sessions, total))
}

fn iso(at: i64) -> Value {
    chrono::DateTime::from_timestamp_millis(at).map_or(Value::Null, |t| {
        json!(t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
    })
}

fn title_of(title: Option<&str>) -> &str {
    title
        .filter(|t| !t.is_empty())
        .unwrap_or("Untitled session")
}

fn limit_of(raw: Option<&str>) -> R<i64> {
    match query_map(raw).get("limit") {
        None => Ok(DEFAULT_LIMIT),
        Some(text) => text
            .parse()
            .ok()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or_else(|| {
                Stop(Reply::status(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("limit must be a whole number from 1 to {MAX_LIMIT}") }),
                ))
            }),
    }
}

/// `GET /companion/threads?limit=`: up to `limit` goals and `limit` chats.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    done(threads(&state, &p, raw.as_deref()).await)
}

async fn threads(state: &AppState, p: &Principal, raw: Option<&str>) -> R<Value> {
    let s = scope(p, false)?;
    let limit = limit_of(raw)?;
    let db = state.db().map_err(|_| internal("no database"))?;
    let mut notes = vec![];
    let pending = pending_sessions(db, &s.user, &mut notes).await;
    let activity = live_activity(state, &s.user);
    let mut warnings: Vec<String> = notes.into_iter().map(str::to_owned).collect();
    let urgent: Vec<String> = pending.iter().chain(activity.keys()).cloned().collect();

    let mut tx = begin(state, &s).await?;
    let (goals, goal_total) = read_goals(&mut tx, &s, &urgent, limit).await?;
    let linked: Vec<&str> = goals
        .iter()
        .flat_map(|g| g.links.iter().map(|l| l.session_id.as_str()))
        .collect();
    let (sessions, chat_total) = read_sessions(&mut tx, &s, &linked, &urgent, limit).await?;
    tx.commit().await?;

    let mut work_of = |row: &SessionRow| {
        let step = |status| match WorkPlanState::from_stored(row.plan.as_ref()) {
            Ok(plan) => plan
                .current
                .and_then(|p| p.steps.into_iter().find(|s| s.status == status))
                .map(|s| s.title),
            Err(_) => None,
        };
        if WorkPlanState::from_stored(row.plan.as_ref()).is_err() {
            let warning = format!("Plan unavailable for {}.", title_of(row.title.as_deref()));
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        let (live, waiting) = activity.get(&row.id).copied().unwrap_or_default();
        let copy = |r: &Option<Run>| {
            r.as_ref().map(|r| Run {
                status: r.status.clone(),
                ..*r
            })
        };
        Work {
            session_id: row.id.clone(),
            session: row.status.clone(),
            pending: pending.contains(&row.id),
            live,
            waiting: waiting > 0,
            run: copy(&row.run),
            pipeline: copy(&row.pipeline),
            current_step: step(StepStatus::Working),
            blocked_step: step(StepStatus::Blocked),
        }
    };
    let by_id: HashMap<(&str, bool), &SessionRow> = sessions
        .iter()
        .map(|r| ((r.id.as_str(), r.plain), r))
        .collect();

    let mut out: Vec<(Group, i64, Value)> = vec![];
    for g in &goals {
        let mut work = vec![];
        let mut shown: Vec<Value> = vec![];
        let mut updated = g.updated;
        for link in &g.links {
            let Some(row) = by_id.get(&(link.session_id.as_str(), false)) else {
                continue;
            };
            updated = updated.max(row.updated);
            if !shown.iter().any(|v| st(v, "id") == row.id) {
                shown.push(json!({ "id": row.id, "title": title_of(row.title.as_deref()) }));
            }
            if !link.active {
                continue;
            }
            let mut w = work_of(row);
            if link.pipeline_id.is_some() {
                // The goal follows this pipeline, not the rest of the session.
                w = Work {
                    session_id: w.session_id,
                    session: w.session,
                    pending: w.pending,
                    pipeline: link.pipeline.as_ref().map(|p| Run {
                        status: p.status.clone(),
                        ..*p
                    }),
                    live: w.live
                        && link
                            .pipeline
                            .as_ref()
                            .is_some_and(|p| p.status == "running"),
                    ..Work::default()
                };
            }
            work.push(w.settle());
        }
        let placed = place(
            Some(&GoalFacts {
                state: &g.state,
                reviewed: g.reviewed.unwrap_or(g.created),
                actions: &g.actions,
            }),
            &work,
        );
        let updated = updated.max(placed.finished.unwrap_or_default());
        out.push((
            placed.group,
            updated,
            view("goal", &g.id, &g.title, updated, &placed, &shown),
        ));
    }
    for row in sessions.iter().filter(|r| r.plain) {
        let placed = place(None, &[work_of(row).settle()]);
        let title = title_of(row.title.as_deref());
        let own = [json!({ "id": row.id, "title": title })];
        out.push((
            placed.group,
            row.updated,
            view("chat", &row.id, title, row.updated, &placed, &own),
        ));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    Ok(json!({
        "observedAt": now_iso(),
        "threads": out.into_iter().map(|t| t.2).collect::<Vec<_>>(),
        "total": goal_total + chat_total,
        "limit": limit,
        "warnings": warnings,
    }))
}

fn view(
    kind: &str,
    id: &str,
    title: &str,
    updated: i64,
    placed: &Placed,
    sessions: &[Value],
) -> Value {
    json!({
        "id": id,
        "kind": kind,
        "title": title,
        "group": placed.group.key(),
        "queued": placed.queued,
        "activity": placed.text,
        "sessionId": placed.session.clone().map_or_else(
            || sessions.first().map_or(Value::Null, |s| s["id"].clone()), Value::from),
        "sessions": sessions,
        "finishedAt": placed.finished.map_or(Value::Null, iso),
        "updatedAt": iso(updated),
    })
}

/// `POST /companion/threads/{id}/reviewed`: the owner has seen the results up
/// to `through`. A run that finished since the page was read stays unreviewed.
pub(crate) async fn reviewed(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    check_id(&id)?;
    let b = object_body(&headers, &bytes)?;
    let through = member(&b, "through")?
        .as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .ok_or_else(super::invalid)?;
    done(
        async {
            let s = scope(&p, true)?;
            let mut tx = begin(&state, &s).await?;
            let at: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "UPDATE companion_goals SET reviewed_at = greatest(reviewed_at, least($4::timestamptz, now()))
                 WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid RETURNING {}",
                ms("reviewed_at")
            )))
            .bind(&id)
            .bind(&s.user)
            .bind(&s.ws)
            .bind(through.to_rfc3339())
            .fetch_optional(&mut *tx)
            .await?;
            let at = at.ok_or_else(|| fail("not_found", "Companion goal not found"))?;
            tx.commit().await?;
            Ok(json!({ "id": id, "reviewedAt": iso(at) }))
        }
        .await,
    )
}

#[cfg(test)]
mod tests;
