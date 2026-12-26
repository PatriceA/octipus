//! `GET /api/companion/threads`: the project home's thread list. A thread is
//! a Companion goal, full or light, with its linked sessions and runs, or a
//! personal chat of the workspace that belongs to no goal. The server decides
//! the group.
//!
//! `GET /api/me/workspaces/overview` counts the same groups for every
//! workspace at once, so all reading here takes a set of workspaces.

use super::super::notifications::query_map;
use super::super::sessions::{live_activity, pending_sessions};
use super::super::work_state::{Activity, Evidence};
use super::{
    AppState, Arc, Bytes, Extension, Failure, HashMap, HeaderMap, Path, Principal, R, Reply, State,
    StatusCode, Stop, Value, begin, check_id, done, fail, internal, json, member, now_iso,
    object_body, scope, st,
};
use axum::extract::RawQuery;
use chrono::Datelike;
use octipus_agent::work_plan::{StepStatus, WorkPlanState};
use serde::Deserialize;
use std::collections::HashSet;

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 200;

/// Runs, pipelines and sessions `s` the thread list may show: the owner's
/// personal chats of these workspaces (`$1` user, `$2` workspaces), never the
/// Companion's own conversation. A chat from before workspaces counts as the
/// default workspace's.
pub(crate) const OWN_CHAT: &str = "s.user_id = $1::uuid AND s.kind = 'chat' AND s.group_channel_id IS NULL
    AND (s.workspace_id = ANY($2::text[]::uuid[]) OR (s.workspace_id IS NULL AND EXISTS (
      SELECT 1 FROM workspaces w WHERE w.id = ANY($2::text[]::uuid[]) AND w.is_default)))
    AND coalesce(s.context->'companionSupervisor', 'false'::jsonb) IN ('false'::jsonb, 'null'::jsonb)
    AND s.channel_id NOT LIKE 'companion-controller:%'
    AND NOT EXISTS (SELECT 1 FROM companion_settings c WHERE c.supervisor_session_id = s.id)";

/// The workspace of an [`OWN_CHAT`].
pub(crate) const HOME: &str = "coalesce(s.workspace_id,
    (SELECT w.id FROM workspaces w WHERE w.id = ANY($2::text[]::uuid[]) AND w.is_default))";

/// Chats and goals that may be in `needs you` or `working`: everything except
/// what [`place`] can only call done, paused, ready for review or idle. It may
/// let through more, never less; `$4` are the sessions with live work or an
/// open request. A new reason in [`place`] belongs here too. `IN`, not
/// `EXISTS`: Postgres reads both lists once either way, but takes `EXISTS` for
/// a read per chat, and then spends a second on compiling the query (JIT).
const MAY_COUNT_CHAT: &str = "(s.id::text = ANY($4) OR s.status = 'failed'
    OR s.metadata #> '{workPlan,current,steps}' @> '[{\"status\":\"blocked\"}]'
    OR s.id IN (SELECT p.session_id FROM pipelines p WHERE p.user_id = $1::uuid
      AND p.status IN ('awaiting_approval', 'failed', 'running', 'planning'))
    OR s.id IN (SELECT a.session_id FROM agents a WHERE a.user_id = $1
      AND a.status IN ('failed', 'running')))";
const MAY_COUNT_GOAL: &str = "state NOT IN ('completed', 'cancelled')";

/// Which goals and chats to read.
#[derive(Clone, Copy)]
enum Pick<'a> {
    /// The first so many of each.
    First(i64),
    /// All that may need the owner or be working.
    Counted,
    /// One goal, by its checked id.
    One(&'a str),
}

impl Pick<'_> {
    fn limit(self) -> Option<i64> {
        match self {
            Self::First(n) => Some(n),
            Self::Counted | Self::One(_) => None,
        }
    }
    /// Whether Postgres may keep the plan. A kept plan does not know the
    /// workspaces and converts the list of them again for every chat, which
    /// took three times as long with 60 workspaces and 20,000 chats.
    fn planned_once(self) -> bool {
        matches!(self, Self::First(_))
    }
    fn goals(self) -> String {
        match self {
            Self::First(_) => "true".into(),
            Self::Counted => MAY_COUNT_GOAL.into(),
            Self::One(id) => format!("id = '{id}'::uuid"),
        }
    }
    fn chats(self) -> &'static str {
        match self {
            Self::First(_) => "true",
            Self::Counted => MAY_COUNT_CHAT,
            Self::One(_) => "false",
        }
    }
}

/// A root run `a` of the user `$1`, as the session's own turns find it; a
/// briefing is private.
const ROOT_RUN: &str = "a.user_id = $1 AND a.parent_agent_id IS NULL
    AND coalesce(a.metadata->>'companionBriefing', 'false') <> 'true'
    AND (a.metadata->>'root' = 'true'
      OR (NOT (coalesce(a.metadata, '{}'::jsonb) ? 'root') AND a.role IN ('general', 'orchestrator')))";

/// The pipeline that speaks for its session: an open one, else the newest.
const PIPELINE_FIRST: &str = "CASE p.status WHEN 'awaiting_approval' THEN 0 WHEN 'running' THEN 1 WHEN 'paused' THEN 2 ELSE 3 END,
    p.created_at DESC, p.id";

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
    workspace: String,
    title: Option<String>,
    status: String,
    updated: i64,
    /// Belongs to no goal: a thread of its own.
    plain: bool,
    snoozed: bool,
    settled: bool,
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
    created: i64,
    updated: i64,
}

impl Action {
    /// The owner held its work, so it did not fail: the session is paused, or
    /// its last run is the action's own and was stopped. Every turn without
    /// an answer is stored as failed.
    fn held(&self, w: &Work) -> bool {
        w.session == "paused"
            || w.run.as_ref().is_some_and(|r| {
                r.status == "stopped" && (self.created..=self.updated).contains(&r.started)
            })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoalRow {
    id: String,
    /// `goal`, or `thread` for a light one.
    kind: String,
    workspace: String,
    title: String,
    state: String,
    created: i64,
    updated: i64,
    reviewed: Option<i64>,
    links: Vec<Link>,
    actions: Vec<Action>,
    /// What became of a light thread's last cancelled action.
    dropped: Option<String>,
}

#[derive(Clone, Copy, Debug)]
enum Aside {
    Snoozed,
    Settled,
}

/// One session's share in its thread.
#[derive(Debug, Default)]
struct Work {
    session_id: String,
    session: String,
    /// The owner set the session aside.
    aside: Option<Aside>,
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
    kind: &'a str,
    state: &'a str,
    /// Finished work after this moment waits for the owner's review.
    reviewed: i64,
    actions: &'a [Action],
    /// Why its last cancelled action did not run.
    dropped: Option<&'a str>,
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
    let kind = goal.map_or("goal", |g| g.kind);
    let light = kind == "thread";
    match state {
        Some("completed") => {
            let text = if light {
                "You marked this thread done."
            } else {
                "This goal is complete."
            };
            return put(Group::Done, text.into(), None);
        }
        Some("cancelled") => {
            return put(Group::Done, format!("This {kind} was cancelled."), None);
        }
        None if work.iter().any(|w| w.session == "completed") => {
            return put(Group::Done, "This session is complete.".into(), None);
        }
        _ => {}
    }

    // A chat its owner set aside stays so, but for a question that waits for them.
    if goal.is_none() && !work.iter().any(|w| w.evidence().needs_answer()) {
        match work.iter().find_map(|w| w.aside) {
            Some(Aside::Settled) => {
                return put(Group::Done, "You settled this session.".into(), None);
            }
            Some(Aside::Snoozed) => {
                return put(Group::Paused, "You snoozed this session.".into(), None);
            }
            None => {}
        }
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
        let mut own = work.iter().filter(|w| w.session_id == action.session_id);
        // A run that started after the action ended has replaced it.
        let replaced = own
            .clone()
            .any(|w| w.live || w.run.as_ref().is_some_and(|r| r.started > action.updated));
        let text = match action.status.as_str() {
            "failed" if !replaced && !own.any(|w| action.held(w)) => {
                "The last instruction from Companion failed."
            }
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
            format!("Waiting: this {kind} is paused")
        } else {
            a.result.as_deref().unwrap_or("Waiting to start").to_owned()
        };
        put(Group::Working, text, Some(&a.session_id))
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
        return put(Group::Paused, format!("You paused this {kind}."), None);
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
        // It never ran: say why instead of nothing.
        (Some(g), None) if g.dropped.is_some() && work.iter().all(|w| w.run.is_none()) => put(
            Group::Idle,
            g.dropped.unwrap_or_default().to_owned(),
            work.first().map(|w| w.session_id.as_str()),
        ),
        _ => put(Group::Idle, text(Activity::Idle), None),
    }
}

// ── reading ──────────────────────────────────────────────────────────────

fn parse<T: serde::de::DeserializeOwned>(text: &str) -> R<T> {
    serde_json::from_str(text).map_err(|e| internal(&e.to_string()))
}

/// The goals first in line, and how many there are. In line: what needs the
/// owner, results to review, work, the rest, and ended goals last; within
/// each the latest activity first. This only picks the goals to read:
/// [`place`] decides the group.
async fn read_goals(
    tx: &mut super::Tx<'_>,
    user: &str,
    workspaces: &[String],
    urgent: &[String],
    pick: Pick<'_>,
) -> R<(Vec<GoalRow>, i64)> {
    let sql = format!(
        "WITH goal AS MATERIALIZED (
           SELECT * FROM companion_goals WHERE user_id = $1::uuid AND workspace_id = ANY($2::text[]::uuid[]) AND {picked}
         ), link AS MATERIALIZED (
           SELECT l.* FROM companion_session_links l JOIN goal g ON g.id = l.goal_id
         ), run AS (
           SELECT DISTINCT ON (a.session_id) a.session_id, a.status::text, a.created_at, a.completed_at
           FROM agents a JOIN sessions s ON s.id = a.session_id AND a.workspace_id IS NOT DISTINCT FROM s.workspace_id
           WHERE a.session_id IN (SELECT session_id FROM link WHERE active AND pipeline_id IS NULL) AND {ROOT_RUN}
           ORDER BY a.session_id, a.created_at DESC, a.id DESC
         ), pipe AS (
           SELECT p.id, p.session_id, p.status::text, p.updated_at, coalesce(p.completed_at, p.updated_at) AS ended_at,
             row_number() OVER (PARTITION BY p.session_id ORDER BY {PIPELINE_FIRST}) AS place
           FROM pipelines p WHERE p.user_id = $1::uuid AND p.session_id IN (SELECT session_id FROM link WHERE active)
         ), act AS (
           SELECT DISTINCT ON (a.goal_id, a.session_id, a.status IN ('queued', 'running'))
             a.goal_id, a.session_id, a.status, a.updated_at
           FROM companion_actions a JOIN goal g ON g.id = a.goal_id
           WHERE a.status <> 'cancelled' AND a.kind <> 'request_briefing'
           ORDER BY a.goal_id, a.session_id, a.status IN ('queued', 'running'), a.created_at DESC, a.id
         ), work AS (
           SELECT l.goal_id, greatest(s.updated_at, r.created_at, r.completed_at, p.updated_at) AS at,
             l.active AND (s.id::text = ANY($3) OR s.status = 'failed' OR r.status = 'failed'
               OR p.status IN ('awaiting_approval', 'failed')
               OR (l.pipeline_id IS NULL AND s.metadata #> '{{workPlan,current,steps}}' @> '[{{\"status\":\"blocked\"}}]')) AS needs,
             r.status = 'running' OR p.status IN ('planning', 'running', 'paused') AS works,
             greatest(CASE r.status WHEN 'completed' THEN r.completed_at END,
               CASE p.status WHEN 'completed' THEN p.ended_at END) AS finished
           FROM link l JOIN sessions s ON s.id = l.session_id AND s.user_id = $1::uuid
           LEFT JOIN run r ON l.active AND l.pipeline_id IS NULL AND r.session_id = l.session_id
           LEFT JOIN pipe p ON l.active AND p.session_id = l.session_id
             AND CASE WHEN l.pipeline_id IS NULL THEN p.place = 1 ELSE p.id = l.pipeline_id END
           UNION ALL
           SELECT a.goal_id, a.updated_at,
             a.status IN ('failed', 'unknown') AND NOT coalesce(r.created_at > a.updated_at, false),
             a.status IN ('queued', 'running'), NULL
           FROM act a LEFT JOIN run r ON r.session_id = a.session_id
         ), sums AS (
           SELECT goal_id, max(at) AS at, bool_or(needs) AS needs, bool_or(works) AS works, max(finished) AS finished
           FROM work GROUP BY goal_id
         ), first AS (
           SELECT g.id, count(*) OVER () AS total, row_number() OVER (ORDER BY CASE
               WHEN g.state IN ('completed', 'cancelled') THEN 4
               WHEN g.state = 'needs_decision' OR w.needs THEN 0
               WHEN w.works THEN 2
               -- As exact as the mark, which is in milliseconds.
               WHEN date_trunc('milliseconds', w.finished) > date_trunc('milliseconds', coalesce(g.reviewed_at, g.created_at)) THEN 1
               ELSE 3 END, greatest(g.updated_at, w.at) DESC, g.id) AS place
           FROM goal g LEFT JOIN sums w ON w.goal_id = g.id
           ORDER BY place LIMIT $4
         )
         SELECT json_build_object('id', g.id, 'kind', g.kind, 'workspace', g.workspace_id, 'title', g.title, 'state', g.state,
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
                 'created', {action_from}, 'updated', {action_at}) ORDER BY a.created_at DESC, a.id)
               FROM (SELECT DISTINCT ON (session_id, status IN ('queued', 'running')) * FROM companion_actions
                 WHERE goal_id = g.id AND status <> 'cancelled' AND kind <> 'request_briefing'
                 ORDER BY session_id, status IN ('queued', 'running'), (status = 'running') DESC, created_at DESC, id) a), '[]'),
             'dropped', CASE WHEN g.kind = 'thread' THEN (SELECT c.result FROM companion_actions c
               WHERE c.goal_id = g.id AND c.status = 'cancelled' AND c.kind <> 'request_briefing'
               ORDER BY c.created_at DESC, c.id LIMIT 1) END)::text,
           f.total
         FROM first f JOIN goal g ON g.id = f.id
         ORDER BY f.place",
        picked = pick.goals(),
        created = ms("g.created_at"),
        updated = ms("g.updated_at"),
        reviewed = ms("g.reviewed_at"),
        pipe_start = ms("p.created_at"),
        pipe_end = ms("coalesce(p.completed_at, p.updated_at)"),
        action_from = ms("a.created_at"),
        action_at = ms("a.updated_at"),
    );
    let found: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user)
        .bind(workspaces)
        .bind(urgent)
        .bind(pick.limit())
        .persistent(pick.planned_once())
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
    user: &str,
    workspaces: &[String],
    linked: &[&str],
    urgent: &[String],
    pick: Pick<'_>,
) -> R<(Vec<SessionRow>, i64)> {
    let sql = format!(
        "WITH piped AS (
           SELECT session_id, max(updated_at) AS at, bool_or(status IN ('running', 'awaiting_approval', 'paused')) AS held
           FROM pipelines WHERE user_id = $1::uuid GROUP BY session_id
         ), plain AS (
           SELECT s.id, count(*) OVER () AS total
           FROM sessions s LEFT JOIN piped ON piped.session_id = s.id
           WHERE {OWN_CHAT} AND {picked}
             AND coalesce(s.context->'companionMaintenance', 'false'::jsonb) IN ('false'::jsonb, 'null'::jsonb)
             AND NOT EXISTS (SELECT 1 FROM companion_session_links l JOIN companion_goals g ON g.id = l.goal_id
               WHERE l.session_id = s.id AND g.user_id = $1::uuid AND g.workspace_id = {HOME}
                 -- A chat its goal let go is its own thread again once it is
                 -- used, or work from before that ends. A light thread ends
                 -- with its work, which may take a moment to stop.
                 AND (l.active OR ((g.kind = 'thread' OR (s.id::text <> ALL($4) AND NOT coalesce(piped.at > l.released_at, false)))
                   AND NOT EXISTS (SELECT 1 FROM agents a WHERE a.session_id = s.id AND {ROOT_RUN}
                     -- Its last instruction may only just have been starting.
                     AND NOT (g.kind = 'thread' AND {its_run})
                     AND greatest(a.created_at, CASE WHEN g.kind <> 'thread' THEN a.completed_at END) > l.released_at))))
           ORDER BY (s.id::text = ANY($4) OR coalesce(piped.held, false)) DESC, s.updated_at DESC, s.id
           LIMIT $5
         ), chosen AS (
           SELECT id, true AS plain, total FROM plain
           UNION ALL SELECT DISTINCT id::uuid, false, NULL::bigint FROM unnest($3::text[]) AS linked(id)
         ), pipe AS (
           SELECT DISTINCT ON (p.session_id) p.session_id, p.status, p.created_at,
             coalesce(p.completed_at, p.updated_at) AS ended_at
           FROM pipelines p JOIN sessions s ON s.id = p.session_id AND p.workspace_id IS NOT DISTINCT FROM s.workspace_id
           WHERE p.user_id = $1::uuid AND p.session_id IN (SELECT id FROM chosen)
           ORDER BY p.session_id, {PIPELINE_FIRST}
         )
         SELECT json_build_object('id', s.id, 'workspace', {HOME}, 'title', s.title, 'status', s.status, 'updated', {updated}, 'plain', c.plain,
             'snoozed', coalesce(s.snoozed_until > now(), false), 'settled', s.settled_at IS NOT NULL,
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
        picked = pick.chats(),
        its_run = super::light::runs_for("a", "g.id"),
        updated = ms("s.updated_at"),
        run_start = ms("r.created_at"),
        run_end = ms("r.completed_at"),
        pipe_start = ms("p.created_at"),
        pipe_end = ms("p.ended_at"),
    );
    let found: Vec<(String, Option<i64>)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user)
        .bind(workspaces)
        .bind(linked)
        .bind(urgent)
        .bind(pick.limit())
        .persistent(pick.planned_once())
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

/// What the process and the pending lists say about the user's sessions.
pub(super) struct Observed {
    pending: HashSet<String>,
    activity: HashMap<String, (bool, usize)>,
    warnings: Vec<String>,
}

impl Observed {
    pub(super) async fn read(state: &AppState, db: &sqlx::PgPool, user: &str) -> Self {
        let mut notes = vec![];
        let pending = pending_sessions(db, user, &mut notes).await;
        Self {
            pending,
            activity: live_activity(state, user),
            warnings: notes.into_iter().map(str::to_owned).collect(),
        }
    }

    /// Whether a turn runs or waits in the session now.
    pub(super) fn works(&self, session: &str) -> bool {
        self.activity.contains_key(session)
    }

    fn sessions(&self) -> Vec<String> {
        self.pending
            .iter()
            .chain(self.activity.keys())
            .cloned()
            .collect()
    }
}

struct Thread {
    workspace: String,
    group: Group,
    updated: i64,
    finished: Option<i64>,
    view: Value,
}

/// The `finishedAt` the list shows for the goal `id`, a checked id.
pub(super) async fn finished_at(
    tx: &mut super::Tx<'_>,
    s: &super::Scope,
    id: &str,
    seen: &mut Observed,
) -> R<Option<i64>> {
    let own = std::slice::from_ref(&s.ws);
    let (found, _) = read(tx, &s.user, own, seen, Pick::One(id)).await?;
    Ok(found.first().and_then(|t| t.finished))
}

async fn threads(state: &AppState, p: &Principal, raw: Option<&str>) -> R<Value> {
    let s = scope(p, false)?;
    let limit = limit_of(raw)?;
    let db = state.db().map_err(|_| internal("no database"))?;
    let mut seen = Observed::read(state, db, &s.user).await;
    let mut tx = begin(state, &s).await?;
    let own = std::slice::from_ref(&s.ws);
    let (mut out, total) = read(&mut tx, &s.user, own, &mut seen, Pick::First(limit)).await?;
    tx.commit().await?;
    out.sort_by(|a, b| a.group.cmp(&b.group).then(b.updated.cmp(&a.updated)));
    Ok(json!({
        "observedAt": now_iso(),
        "threads": out.into_iter().map(|t| t.view).collect::<Vec<_>>(),
        "total": total,
        "limit": limit,
        "warnings": seen.warnings,
    }))
}

/// How many threads of a workspace need the owner, and how many are working.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Counts {
    pub(crate) needs_you: usize,
    pub(crate) working: usize,
}

/// The [`Counts`] of the user's own personal `workspaces`, as the thread list
/// of each would show them without its limit, and what could not be read. A
/// workspace without either is not in the map.
pub(crate) async fn counts(
    state: &AppState,
    user: &str,
    workspaces: &[String],
) -> Result<(HashMap<String, Counts>, Vec<String>), Reply> {
    let (threads, warnings) = counted(state, user, workspaces).await?;
    let mut counts: HashMap<String, Counts> = HashMap::new();
    for t in threads {
        match t.group {
            Group::NeedsYou => counts.entry(t.workspace).or_default().needs_you += 1,
            Group::Working => counts.entry(t.workspace).or_default().working += 1,
            _ => {}
        }
    }
    Ok((counts, warnings))
}

/// The threads of `workspaces` that need the owner, newest first, each with
/// its `workspaceId`, and what could not be read.
pub(crate) async fn needing_you(
    state: &AppState,
    user: &str,
    workspaces: &[String],
) -> Result<(Vec<Value>, Vec<String>), Reply> {
    let (mut threads, warnings) = counted(state, user, workspaces).await?;
    threads.retain(|t| t.group == Group::NeedsYou);
    threads.sort_by_key(|t| std::cmp::Reverse(t.updated));
    let items = threads
        .into_iter()
        .map(|mut t| {
            t.view["workspaceId"] = json!(t.workspace);
            t.view
        })
        .collect();
    Ok((items, warnings))
}

/// Every thread of `workspaces` that may need the owner or be working.
async fn counted(
    state: &AppState,
    user: &str,
    workspaces: &[String],
) -> Result<(Vec<Thread>, Vec<String>), Reply> {
    let read = async {
        let db = state.db().map_err(|_| internal("no database"))?;
        let mut seen = Observed::read(state, db, user).await;
        let mut tx = db.begin().await?;
        let (threads, _) = read(&mut tx, user, workspaces, &mut seen, Pick::Counted).await?;
        tx.commit().await?;
        Ok((threads, seen.warnings))
    };
    read.await.map_err(|Stop(reply)| reply)
}

/// The picked threads of `workspaces` with their groups, unsorted, and how
/// many goals and chats there are to pick from.
async fn read(
    tx: &mut super::Tx<'_>,
    user: &str,
    workspaces: &[String],
    seen: &mut Observed,
    pick: Pick<'_>,
) -> R<(Vec<Thread>, i64)> {
    let urgent = seen.sessions();
    let (goals, goal_total) = read_goals(tx, user, workspaces, &urgent, pick).await?;
    let linked: Vec<&str> = goals
        .iter()
        .flat_map(|g| g.links.iter().map(|l| l.session_id.as_str()))
        .collect();
    let (sessions, chat_total) =
        read_sessions(tx, user, workspaces, &linked, &urgent, pick).await?;
    Ok((group_all(&goals, &sessions, seen), goal_total + chat_total))
}

fn group_all(goals: &[GoalRow], sessions: &[SessionRow], seen: &mut Observed) -> Vec<Thread> {
    let Observed {
        pending,
        activity,
        warnings,
    } = seen;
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
            aside: (row.settled.then_some(Aside::Settled))
                .or(row.snoozed.then_some(Aside::Snoozed)),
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

    let mut out: Vec<Thread> = vec![];
    for g in goals {
        let mut work = vec![];
        let mut shown: Vec<Value> = vec![];
        let mut updated = g.updated;
        for link in &g.links {
            let Some(row) = by_id
                .get(&(link.session_id.as_str(), false))
                .filter(|row| row.workspace == g.workspace)
            else {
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
                kind: &g.kind,
                state: &g.state,
                reviewed: g.reviewed.unwrap_or(g.created),
                actions: &g.actions,
                dropped: g.dropped.as_deref(),
            }),
            &work,
        );
        let updated = updated.max(placed.finished.unwrap_or_default());
        out.push(Thread {
            workspace: g.workspace.clone(),
            group: placed.group,
            updated,
            finished: placed.finished,
            view: view(&g.kind, &g.id, &g.title, updated, &placed, &shown),
        });
    }
    for row in sessions.iter().filter(|r| r.plain) {
        let placed = place(None, &[work_of(row).settle()]);
        let title = title_of(row.title.as_deref());
        let own = [json!({ "id": row.id, "title": title })];
        out.push(Thread {
            workspace: row.workspace.clone(),
            group: placed.group,
            updated: row.updated,
            finished: placed.finished,
            view: view("chat", &row.id, title, row.updated, &placed, &own),
        });
    }
    out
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
        "sessionId": if kind == "chat" { Some(id) } else { placed.session.as_deref() },
        "sessions": sessions,
        "finishedAt": placed.finished.map_or(Value::Null, iso),
        "updatedAt": iso(updated),
    })
}

/// A time in a request's body.
pub(super) fn instant(v: &Value) -> Result<chrono::DateTime<chrono::Utc>, Failure> {
    v.as_str()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.to_utc())
        // The database has no year 0.
        .filter(|t| t.year() > 0)
        .ok_or_else(super::invalid)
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
    let through = instant(member(&b, "through")?)?;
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
