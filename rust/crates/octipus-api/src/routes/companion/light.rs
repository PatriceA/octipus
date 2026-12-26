//! Light threads: a Companion goal of kind `thread`, with one session and
//! without an outcome or acceptance criteria. Its owner starts it, marks it
//! done, cancels it, or makes it a full goal, which needs evidence to end.

use super::threads::{Observed, finished_at, instant};
use super::{
    AppState, Arc, Bytes, Extension, Failure, Field, HeaderMap, Issue, NewSession, Path, Principal,
    R, Reply, S, Scope, Stamp, State, Tx, Value, begin, check_id, done, fail, goal, goal_row,
    insert_session, internal, is_thread, journal_closed_goal, json, member, merged, no_templates,
    node_body, now_iso, object_body, project_folder, release, row, scope, session, session_context,
    st, start_message, stop_owned_session, terminal, uuid, z, zod,
};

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
            (
                "projectPath",
                Field::Optional(|v| z::string(v, &[S::Min(1), S::Max(2000)])),
            ),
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
    let project_path = project_folder(state, &s, &data).await?;
    let mut tx = begin(state, &s).await?;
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
        let again = started(&mut tx, &s, &data, project_path.as_ref()).await?;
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
            context: session_context(&g, project_path),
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
async fn started(
    tx: &mut Tx<'_>,
    s: &Scope,
    data: &Value,
    project_path: Option<&Value>,
) -> R<Value> {
    let (g, action, context): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT to_jsonb(g)::text, to_jsonb(a)::text, se.context::text FROM companion_goals g
           LEFT JOIN companion_actions a ON a.goal_id = g.id AND a.request_key = g.request_key AND a.kind = 'start_session'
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
            if ["title", "request"].iter().all(|k| g[*k] == data[*k])
                && context.get("projectPath") == project_path =>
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
         WHERE g.id = $1::uuid AND g.user_id = $2::uuid AND g.workspace_id = $3::uuid FOR UPDATE",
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

/// End the thread `g` in `state`. Returns it and the sessions it owned.
async fn end(tx: &mut Tx<'_>, g: &Value, state: &str) -> R<(Value, Vec<String>)> {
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
    let sessions = release(tx, st(g, "id"), &["queued", "unknown"]).await?;
    Ok((goal_row(&t)?, sessions))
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
            let (g, _) = end(&mut tx, &g, "completed").await?;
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
                "cancelled" => return Ok(summary(&g)),
                "completed" => return Err(fail("conflict", "This thread is already done")),
                _ => {}
            }
            let (g, sessions) = end(&mut tx, &g, "cancelled").await?;
            tx.commit().await?;
            journal_closed_goal(&state, &s, &g).await;
            stop_work(&state, &s, &sessions).await?;
            Ok(summary(&g))
        }
        .await,
    )
}

/// Stop what runs or waits in a cancelled thread's `sessions`. A turn that
/// the dispatcher is only just starting is stopped by its next tick.
pub(super) async fn stop_work(state: &AppState, s: &Scope, sessions: &[String]) -> R<()> {
    for session in sessions {
        if let Some(host) = state.agents.get() {
            // The mark reaches a turn whose agent has not started yet.
            let _ = host.service.turns.stop_running(&s.user, Some(session));
            host.service.stop_queued(session, &s.user);
        }
        stop_owned_session(
            state,
            s,
            session,
            "companion_cancel",
            "The owner cancelled this thread.",
        )
        .await?;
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
            // Kept like the session of any goal.
            sqlx::query(
                "UPDATE sessions SET pinned = true WHERE id IN (SELECT session_id FROM companion_session_links
                   WHERE goal_id = $1::uuid AND active AND origin = 'created')",
            )
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(summary(&goal_row(&t)?))
        }
        .await,
    )
}
