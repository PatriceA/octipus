//! Light threads: a Companion goal of kind `thread`, with one session and
//! without an outcome or acceptance criteria. Its owner starts it, marks it
//! done, cancels it, or makes it a full goal, which needs evidence to end.

use super::threads::{Observed, finished_at, instant};
use super::{
    AppState, Arc, Bytes, Extension, Failure, Field, HeaderMap, Issue, NewSession, Path, Place,
    Principal, R, Reply, S, Scope, Stamp, State, Tx, Value, begin, check_id, done, fail, folder,
    goal, goal_row, insert_session, internal, is_thread, journal_closed_goal, json, member, merged,
    no_templates, node_body, now_iso, object_body, project_folder, release, row, scope, session,
    session_context, st, start_message, terminal, uuid, z, zod,
};

use crate::companion_dispatch::DELEGATED_HEADER;

fn create_schema(v: Option<&Value>) -> Result<Value, Vec<Issue>> {
    z::object(
        v,
        &[
            ("requestKey", Field::Required(uuid)),
            (
                "title",
                Field::Required(|v| z::string(v, &[S::Trim, S::Min(1), S::Max(200)])),
            ),
            (
                "request",
                Field::Required(|v| z::string(v, &[S::Trim, S::Min(1), S::Max(20_000)])),
            ),
            ("projectPath", Field::Optional(folder)),
        ],
        |_| vec![],
    )
    .result()
}

fn promote_schema(v: Option<&Value>) -> Result<Value, Vec<Issue>> {
    z::object(
        v,
        &[
            (
                "outcome",
                Field::Required(|v| z::string(v, &[S::Trim, S::Min(1), S::Max(4000)])),
            ),
            (
                "acceptanceCriteria",
                Field::Required(|v| {
                    z::array(
                        v,
                        Some(1),
                        Some(50),
                        |e| z::string(e, &[S::Trim, S::Min(1), S::Max(2000)]),
                        z::no_refine,
                    )
                }),
            ),
        ],
        |_| vec![],
    )
    .result()
}

/// The conversation an agent starts a thread from.
pub(crate) struct Source {
    pub(crate) session: String,
    /// The owner's message that asked for it, as the goal's `owner_inputs`.
    pub(crate) owner_inputs: Value,
}

/// `POST /companion/threads`: the owner's own New thread. It needs no
/// supervision: the work carries no supervisor's authority.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    create_as(&state, &p, &headers, &bytes, &Stamp::default(), None).await
}

/// [`create`], from an agent's `source` and recording `stamp` on the action.
pub(crate) async fn create_as(
    state: &AppState,
    p: &Principal,
    headers: &HeaderMap,
    bytes: &[u8],
    stamp: &Stamp,
    source: Option<Source>,
) -> Result<Reply, Failure> {
    let b = node_body(headers, bytes);
    done(start(state, p, b.as_ref(), stamp, source).await)
}

async fn start(
    state: &AppState,
    p: &Principal,
    b: Option<&Value>,
    stamp: &Stamp,
    source: Option<Source>,
) -> R<Value> {
    let s = scope(p, true)?;
    let data = create_schema(b).map_err(|i| zod(&i))?;
    no_templates(&data)?;
    // A repeated request is answered with its thread, whatever the default
    // repository has become since.
    let again: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM companion_goals
          WHERE user_id = $1::uuid AND workspace_id = $2::uuid AND request_key = $3::uuid)",
    )
    .bind(&s.user)
    .bind(&s.ws)
    .bind(st(&data, "requestKey"))
    .fetch_one(state.db().map_err(|e| internal(&e.to_string()))?)
    .await?;
    let place = project_folder(state, &s, &data, !again, again).await?;
    let mut tx = begin(state, &s).await?;
    if again {
        let thread = started(&mut tx, &s, &data, &place).await?;
        tx.commit().await?;
        return Ok(thread);
    }
    let (mut level, mut labels) = (1, json!({}));
    if let Some(source) = &source {
        let from = session(&mut tx, &s, &source.session).await?;
        level = from["protectionLevel"].as_i64().unwrap_or(1);
        labels = merged([&from["flowLabel"]]);
    }
    let owner_inputs = source.as_ref().map_or_else(
        || json!([{ "text": data["request"], "origin": "form", "at": now_iso() }]),
        |s| s.owner_inputs.clone(),
    );
    // Of two requests with one key the second waits here for the first.
    let created: Option<String> = sqlx::query_scalar(
        "INSERT INTO companion_goals AS g (user_id, workspace_id, request_key, kind, title, request, outcome,
           acceptance_criteria, owner_inputs, source_session_id, protection_level, flow_label)
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'thread', $4, $5, '', '[]', $6::jsonb, $7::uuid, $8, $9::jsonb)
         ON CONFLICT (user_id, workspace_id, request_key) DO NOTHING RETURNING to_jsonb(g)::text",
    )
    .bind(&s.user)
    .bind(&s.ws)
    .bind(st(&data, "requestKey"))
    .bind(st(&data, "title"))
    .bind(st(&data, "request"))
    .bind(owner_inputs.to_string())
    .bind(source.as_ref().map(|s| s.session.as_str()))
    .bind(level)
    .bind(labels.to_string())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(created) = created else {
        let again = started(&mut tx, &s, &data, &place).await?;
        tx.commit().await?;
        return Ok(again);
    };
    let g = goal_row(&created)?;
    let action = insert_session(
        &mut tx,
        &s,
        &g,
        &NewSession {
            key: st(&data, "requestKey"),
            context: session_context(&g, &place),
            level,
            labels: labels.to_string(),
            message: start_message(&g),
            stamp,
            repair: None,
        },
    )
    .await?;
    let g = goal(&mut tx, &s, st(&g, "id"), false).await?;
    tx.commit().await?;
    Ok(receipt(&g, &action))
}

/// The thread this request key already started, for the same request.
async fn started(tx: &mut Tx<'_>, s: &Scope, data: &Value, place: &Place) -> R<Value> {
    let (g, action, context): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT to_jsonb(g)::text, to_jsonb(a)::text, se.context::text FROM companion_goals g
           LEFT JOIN companion_actions a ON a.goal_id = g.id AND a.request_key = g.request_key AND a.kind = 'start_session'
             -- Made with its thread. A goal's own first session comes later.
             AND a.created_at = g.created_at
           LEFT JOIN sessions se ON se.id = a.session_id
          WHERE g.user_id = $1::uuid AND g.workspace_id = $2::uuid AND g.request_key = $3::uuid",
    )
    .bind(&s.user)
    .bind(&s.ws)
    .bind(st(data, "requestKey"))
    .fetch_one(&mut **tx)
    .await?;
    let g = goal_row(&g)?;
    if is_thread(&g) && action.is_none() {
        return Err(fail(
            "conflict",
            "The session of this thread was deleted; start a new thread",
        ));
    }
    let context: Value = context
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or(Value::Null);
    // A thread that became a goal since is still this request's thread.
    match action {
        Some(action)
            if ["title", "request"].iter().all(|k| g[*k] == data[*k]) && place.is_of(&context) =>
        {
            Ok(receipt(&g, &row(&action)?))
        }
        _ => Err(fail(
            "conflict",
            "Request key already belongs to a different request",
        )),
    }
}

fn receipt(g: &Value, action: &Value) -> Value {
    json!({
        "id": g["id"], "sessionId": action["sessionId"], "actionId": action["id"],
        "title": g["title"], "state": g["state"], "revision": g["revision"],
    })
}

/// What done, cancel and promote answer.
fn summary(g: &Value) -> Value {
    json!({
        "id": g["id"], "kind": g["kind"], "title": g["title"], "state": g["state"], "revision": g["revision"],
    })
}

/// The goal behind `id`, locked. A chat of the list has none.
async fn locked(tx: &mut Tx<'_>, s: &Scope, id: &str) -> R<Value> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT to_jsonb(g)::text FROM companion_goals g
         WHERE g.id = $1::uuid AND g.user_id = $2::uuid AND g.workspace_id = $3::uuid FOR NO KEY UPDATE",
    )
    .bind(id)
    .bind(&s.user)
    .bind(&s.ws)
    .fetch_optional(&mut **tx)
    .await?;
    found.as_deref().map(goal_row).transpose()?.ok_or_else(|| {
        fail(
            "not_found",
            "Thread not found. A chat cannot be marked done, cancelled or made a goal",
        )
    })
}

/// End the thread `g` in `state`. Returns it.
async fn end(tx: &mut Tx<'_>, g: &Value, state: &str) -> R<Value> {
    let t: String = sqlx::query_scalar(
        "UPDATE companion_goals g SET state = $2, revision = revision + 1, updated_at = now(),
           completed_at = CASE WHEN $2 = 'completed' THEN now() END
         WHERE id = $1::uuid RETURNING to_jsonb(g)::text",
    )
    .bind(st(g, "id"))
    .bind(state)
    .fetch_one(&mut **tx)
    .await?;
    // An interrupted action would hold a place among the running ones for good.
    release(tx, st(g, "id"), &["queued", "unknown"]).await?;
    goal_row(&t)
}

/// `POST /companion/threads/{id}/done` `{through}`: the owner marks a thread
/// done. `through` is the `finishedAt` they saw: work that finished since is
/// not done unseen.
pub(crate) async fn mark_done(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    check_id(&id)?;
    let b = object_body(&headers, &bytes)?;
    let through = match member(&b, "through")? {
        Value::Null => None,
        at => Some(instant(at)?.timestamp_millis()),
    };
    done(
        async {
            let s = scope(&p, true)?;
            let db = state.db().map_err(|_| internal("no database"))?;
            let mut now = Observed::read(&state, db, &s.user).await;
            let mut tx = begin(&state, &s).await?;
            let g = locked(&mut tx, &s, &id).await?;
            if !is_thread(&g) {
                return Err(fail(
                    "conflict",
                    "This is a full goal: it completes with evidence for each acceptance criterion",
                ));
            }
            match st(&g, "state") {
                "completed" => return Ok(summary(&g)),
                "cancelled" => return Err(fail("conflict", "This thread was cancelled")),
                _ => {}
            }
            if let Some(why) = unfinished(&mut tx, &s, &g, &now).await? {
                return Err(fail("conflict", why));
            }
            let finished = finished_at(&mut tx, &s, &id, &mut now).await?;
            // Without a finished run now, one that was seen has newer work after it.
            if finished.is_some() != through.is_some() || finished > through {
                return Err(fail(
                    "conflict",
                    "This thread has newer work than you saw; refresh and look at it first",
                ));
            }
            let g = end(&mut tx, &g, "completed").await?;
            tx.commit().await?;
            journal_closed_goal(&state, &s, &g).await;
            Ok(summary(&g))
        }
        .await,
    )
}

/// Why a thread's work has not ended, if it has not.
async fn unfinished(
    tx: &mut Tx<'_>,
    s: &Scope,
    g: &Value,
    now: &Observed,
) -> R<Option<&'static str>> {
    const OWN: &str = "companion_session_links l WHERE l.goal_id = $1::uuid AND l.active";
    let (sessions, queued, unknown, running): (Vec<String>, bool, bool, bool) =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT ARRAY(SELECT l.session_id::text FROM {OWN}),
               EXISTS (SELECT 1 FROM companion_actions a WHERE a.goal_id = $1::uuid AND a.status IN ('queued', 'running')),
               -- A later run in its session has replaced an interrupted action.
               EXISTS (SELECT 1 FROM companion_actions a WHERE a.goal_id = $1::uuid AND a.status = 'unknown'
                 AND NOT EXISTS (SELECT 1 FROM agents x WHERE x.session_id = a.session_id AND x.user_id = $2
                   AND x.parent_agent_id IS NULL AND x.created_at > a.updated_at)),
               EXISTS (SELECT 1 FROM agents x WHERE x.user_id = $2 AND x.status = 'running'
                 AND x.session_id IN (SELECT l.session_id FROM {OWN}))
               OR EXISTS (SELECT 1 FROM pipelines p WHERE p.user_id::text = $2
                 AND p.status IN ('planning', 'running', 'awaiting_approval')
                 AND p.session_id IN (SELECT l.session_id FROM {OWN}))"
        )))
        .bind(st(g, "id"))
        .bind(&s.user)
        .fetch_one(&mut **tx)
        .await?;
    Ok(
        if queued || running || sessions.iter().any(|id| now.works(id)) {
            Some(
                "This thread still has work that is queued, running or waiting for your answer; let it end or cancel the thread",
            )
        } else {
            unknown.then_some(
                "The last instruction was interrupted. Continue in its session or cancel the thread",
            )
        },
    )
}

/// `POST /companion/threads/{id}/cancel`: the thread ends and its work stops.
/// Repeated, it stops what is left of that work.
pub(crate) async fn cancel(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    check_id(&id)?;
    done(
        async {
            let s = scope(&p, true)?;
            let mut tx = begin(&state, &s).await?;
            let g = locked(&mut tx, &s, &id).await?;
            if !is_thread(&g) {
                return Err(fail(
                    "conflict",
                    "This is a full goal; cancel it on the goal's own page",
                ));
            }
            match st(&g, "state") {
                "cancelled" => {
                    drop(tx);
                    stop_work(&state, &s.user, &id, Stopping::Again).await?;
                    return Ok(summary(&g));
                }
                "completed" => return Err(fail("conflict", "This thread is already done")),
                _ => {}
            }
            let g = end(&mut tx, &g, "cancelled").await?;
            tx.commit().await?;
            let stopped = stop_work(&state, &s.user, &id, Stopping::Now).await;
            journal_closed_goal(&state, &s, &g).await;
            stopped?;
            Ok(summary(&g))
        }
        .await,
    )
}

/// Whether the root run `run` carries out an instruction of the goal `goal`:
/// it began with exactly one of its actions, as that was sent, before the
/// action ended. Another goal may work in the same session later on.
pub(super) fn runs_for(run: &str, goal: &str) -> String {
    let header = DELEGATED_HEADER.replace('\'', "''");
    format!(
        "EXISTS (SELECT 1 FROM messages m JOIN companion_actions c ON c.session_id = m.session_id
           WHERE m.agent_id = {run}.id AND m.session_id = {run}.session_id AND m.role = 'user'
             AND c.goal_id = {goal}
             AND m.content = CASE WHEN starts_with(c.message, '{header}') THEN c.message
               ELSE '{header}' || E'\\n\\n' || c.message END
             AND (c.status = 'running' OR {run}.created_at <= c.updated_at))"
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stopping {
    /// The thread has just ended: all that runs or waits in its sessions.
    Now,
    /// Later: only what is left of the thread's own work, for its owner may
    /// have gone on in those sessions.
    Again,
}

/// Stop the work of the cancelled thread `goal`. It tries everything and
/// returns the first failure.
pub(super) async fn stop_work(state: &AppState, user: &str, goal: &str, when: Stopping) -> R<()> {
    let db = state.db().map_err(|e| internal(&e.to_string()))?;
    let its_run = format!(
        "(a.created_at <= l.released_at OR {})",
        runs_for("a", "l.goal_id")
    );
    let open_pipe = "p.session_id = l.session_id AND p.user_id::text = $2
        AND p.status IN ('planning', 'running', 'awaiting_approval')";
    // One that was interrupted since runs again because someone resumed it.
    let its_pipe = format!(
        "(coalesce((p.metadata->'interruption'->>'at')::timestamptz <= l.released_at, true)
          AND (p.created_at <= l.released_at
            OR EXISTS (SELECT 1 FROM agents a WHERE a.id = p.root_agent_id AND {its_run})))"
    );
    let live = "a.session_id = l.session_id AND a.user_id = $2 AND a.status = 'running'
        AND a.parent_agent_id IS NULL";
    let left: Vec<(String, Vec<String>, Vec<String>, bool)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT l.session_id::text,
               ARRAY(SELECT a.id FROM agents a WHERE {live} AND {its_run}),
               ARRAY(SELECT p.id::text FROM pipelines p WHERE {open_pipe} AND {its_pipe}),
               EXISTS (SELECT 1 FROM agents a WHERE {live} AND a.metadata->>'root' = 'true' AND NOT {its_run})
                 OR EXISTS (SELECT 1 FROM pipelines p WHERE {open_pipe} AND NOT {its_pipe})
             FROM companion_session_links l
             WHERE l.goal_id = $1::uuid AND NOT l.active AND l.ownership = 'owner' AND l.pipeline_id IS NULL"
        )))
        .bind(goal)
        .bind(user)
        .fetch_all(db)
        .await?;
    let now = when == Stopping::Now;
    if let (true, Some(host)) = (now, state.agents.get()) {
        for (session, ..) in &left {
            // The mark reaches a turn whose agent has not started yet.
            let _ = host.service.turns.stop_running(user, Some(session));
            host.service.stop_queued(session, user);
        }
    }
    let actor = octipus_agent::pipeline_walk::StopActor {
        user_id: user.to_owned(),
        event: "companion_cancel".into(),
    };
    let mut failed = None;
    for (session, runs, pipelines, others) in left {
        let anything = !(runs.is_empty() && pipelines.is_empty());
        if let Some(manager) = crate::agent_host::live_manager(state) {
            if now || (anything && !others) {
                let _ = manager.stop_session(&session, Some(user));
            } else {
                for run in runs.iter().filter(|run| manager.get(run).is_some()) {
                    manager.stop(run, true, Some(user));
                }
            }
        }
        for run in pipelines {
            if let Err(e) =
                octipus_agent::pipeline_walk::stop_pipeline(db, &run, Some(&actor), || {}).await
            {
                failed.get_or_insert(internal(&e.to_string()));
            }
        }
        if (now || !others)
            && let Err(e) = state
                .approvals
                .expire_session(state, user, &session, "The owner cancelled this thread.")
                .await
        {
            failed.get_or_insert(internal(&e.to_string()));
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Each dispatcher tick: stop what still runs for a cancelled thread, such as
/// a turn that was only just starting, or work whose stop failed.
pub(crate) async fn stop_leftovers(state: &AppState, db: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    let threads: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT g.id::text, g.user_id::text FROM companion_goals g
           JOIN companion_session_links l ON l.goal_id = g.id
          WHERE g.kind = 'thread' AND g.state = 'cancelled'
            AND NOT l.active AND l.ownership = 'owner' AND l.pipeline_id IS NULL
            AND (EXISTS (SELECT 1 FROM agents a WHERE a.session_id = l.session_id AND a.status = 'running')
              OR EXISTS (SELECT 1 FROM pipelines p WHERE p.session_id = l.session_id
                AND p.status IN ('planning', 'running', 'awaiting_approval')))
          LIMIT 100",
    )
    .fetch_all(db)
    .await?;
    for (goal, user) in threads {
        if stop_work(state, &user, &goal, Stopping::Again)
            .await
            .is_err()
        {
            tracing::warn!(
                goal,
                "Work of a cancelled thread was not stopped; trying again"
            );
        }
    }
    Ok(())
}

/// `POST /companion/threads/{id}/promote`: the thread becomes a full goal
/// with an outcome and criteria, and completes only with evidence.
pub(crate) async fn promote(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    check_id(&id)?;
    let b = node_body(&headers, &bytes);
    done(
        async {
            let s = scope(&p, true)?;
            let data = promote_schema(b.as_ref()).map_err(|i| zod(&i))?;
            no_templates(&data)?;
            let mut tx = begin(&state, &s).await?;
            let g = locked(&mut tx, &s, &id).await?;
            if terminal(&g) {
                return Err(fail("conflict", "This thread has ended"));
            }
            if !is_thread(&g) {
                let same = ["outcome", "acceptanceCriteria"]
                    .iter()
                    .all(|k| g[*k] == data[*k]);
                return if same {
                    Ok(summary(&g))
                } else {
                    Err(fail(
                        "conflict",
                        "This is already a goal with another outcome or criteria",
                    ))
                };
            }
            // The owner wrote these: later background work may cite them.
            let at = now_iso();
            let written: Vec<Value> = std::iter::once(&data["outcome"])
                .chain(data["acceptanceCriteria"].as_array().into_iter().flatten())
                .map(|text| json!({ "text": text, "origin": "form", "at": at }))
                .collect();
            let t: String = sqlx::query_scalar(
                "UPDATE companion_goals g SET kind = 'goal', outcome = $2, acceptance_criteria = $3::jsonb,
                   owner_inputs = owner_inputs || $4::jsonb, revision = revision + 1, updated_at = now()
                 WHERE id = $1::uuid RETURNING to_jsonb(g)::text",
            )
            .bind(&id)
            .bind(st(&data, "outcome"))
            .bind(data["acceptanceCriteria"].to_string())
            .bind(Value::Array(written).to_string())
            .fetch_one(&mut *tx)
            .await?;
            let promoted = goal_row(&t)?;
            // Work that has not started yet starts with the outcome and criteria.
            sqlx::query(
                "UPDATE companion_actions SET message = replace(message, $2, $3)
                  WHERE goal_id = $1::uuid AND kind = 'start_session' AND status = 'queued'",
            )
            .bind(&id)
            .bind(start_message(&g))
            .bind(start_message(&promoted))
            .execute(&mut *tx)
            .await?;
            // Kept like the session of any goal.
            sqlx::query(
                "UPDATE sessions SET pinned = true WHERE id IN (SELECT session_id FROM companion_session_links
                   WHERE goal_id = $1::uuid AND active AND origin = 'created')",
            )
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(summary(&promoted))
        }
        .await,
    )
}
