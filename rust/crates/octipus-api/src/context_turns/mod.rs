//! Context hooks at an agent start (`src/core/context-hooks/run.ts`,
//! `agent-start.ts`, `kinds.ts`, `tool-usage.ts`): the user's enabled hooks
//! run before the agent starts, their blocks are put in front of it within
//! the shared token budget, and one `context_turns` row records what was
//! injected and, once the agent is done, what it did with it (the numbers of
//! `GET /api/context-hooks/stats`).
//!
//! The audience rule is [`context_for_agent_start`]'s: no hook where others
//! read the reply (a group thread, a room, a space on another install), none
//! for a turn that came in by email, none without a real user.
//!
//! In a space (a session of a shared workspace) recall searches the space's
//! knowledge, a guest's only in their folders, and the two note kinds are
//! skipped (`space`): a member's personal notes stay out of shared work.
//!
//! Deviation from Node (recorded in `docs/handoffs/2e2e9836.md`): the notes
//! index is read on every start (Node caches it for a minute).

pub(crate) mod measure;
#[cfg(test)]
mod pg_tests;

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use octipus_models::content::Content;
use octipus_models::estimate_tokens;
use octipus_rag::{AnyTermOptions, KnowledgeScope, SearchScope};
use octipus_tools::session_level::{SessionLevels, is_uuid};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::task::JoinHandle;

use crate::AppState;
use crate::routes::context_hooks::evaluation::{self, HEAD, TAIL, utf16_slice};

/// `HOOK_TIMEOUT_MS`: the latest a hook's block can be ready.
const HOOK_TIMEOUT: Duration = Duration::from_secs(4);
/// `START_DEADLINE_MS`: listing, hooks and commits together.
const START_DEADLINE: Duration = Duration::from_millis(4_500);
/// `contextHooks.maxTokens`'s default.
const DEFAULT_MAX_TOKENS: usize = 2_000;

/// One agent start (`AgentStartInput`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Start {
    /// `turn_start` (a root turn, a side question) or `worker_start`.
    pub event: &'static str,
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub session_id: String,
    /// The message or the brief.
    pub query: String,
    pub role: Option<String>,
    pub channel: Option<String>,
    /// The start can still be refused after its hooks: the shown passages
    /// count as read only once [`Turn::bind`] names the started agent.
    #[allow(clippy::struct_field_names)] // Node's `accessOnStart`
    pub access_on_start: bool,
}

/// A [`Start`] with the conversation generation of a message the user typed
/// (a root turn, a side question): a short one is searched together with the
/// user's previous typed message of that generation. `None` for automated
/// turns and workers' briefs (self-contained).
struct Typed {
    start: Start,
    follow_up: Option<String>,
}

impl std::ops::Deref for Typed {
    type Target = Start;
    fn deref(&self) -> &Start {
        &self.start
    }
}

/// An injected item as the record keeps it.
#[derive(Debug, Clone)]
struct Item {
    id: String,
    source_id: String,
    title: String,
    score: f64,
    qualified_by: Vec<&'static str>,
}

impl Item {
    fn json(&self) -> Value {
        let mut v = json!({"id": self.id, "sourceId": self.source_id, "title": self.title, "score": self.score});
        if !self.qualified_by.is_empty() {
            v["qualifiedBy"] = json!(self.qualified_by);
        }
        v
    }
}

/// `ContextHookResult` without the closures: the commit is the level raise
/// of `levels` and the access count of `access`.
#[derive(Debug, Default)]
struct Ran {
    status: &'static str,
    reason: Option<&'static str>,
    text: String,
    items: Vec<Item>,
    tokens: usize,
    degraded: bool,
    bar: Option<(f64, bool)>,
    /// Recall: (excerpt, query) per shown passage.
    shown: Vec<(String, String)>,
    /// Recall: the passages' source ids, whose levels the session takes.
    levels: Vec<String>,
    /// Recall: the embedding row ids to count as read.
    access: Vec<String>,
}

impl Ran {
    fn none(status: &'static str, reason: &'static str) -> Self {
        Self {
            status,
            reason: Some(reason),
            ..Self::default()
        }
    }

    /// `searchedWith`: the reduced mode and bar survive a left-out block.
    fn dropped(&self, status: &'static str, reason: &'static str) -> Self {
        Self {
            degraded: self.degraded,
            bar: self.bar,
            ..Self::none(status, reason)
        }
    }

    fn injected(&self) -> bool {
        self.status == "injected" && !self.text.is_empty()
    }
}

/// The record of a started turn, finished by [`Turn::finish`].
pub(crate) struct Turn {
    id: String,
    usage_key: String,
    start_use: Count,
    citable: Vec<Item>,
    shown: Vec<(String, String)>,
    recorded: JoinHandle<bool>,
    pending_access: Vec<String>,
}

/// What a start gets: the text to put in front of the agent and the record.
#[derive(Default)]
pub(crate) struct Outcome {
    pub text: String,
    pub turn: Option<Turn>,
}

// ── tool use (tool-usage.ts) ──────────────────────────────────────────────

/// Knowledge and note reads under a session or `agent:<id>`.
#[derive(Debug, Clone, Copy, Default)]
struct Count {
    knowledge: i32,
    notes: i32,
}

const MAX_SESSIONS: usize = 5_000;

// ponytail: insertion-ordered eviction by a counter, O(n) at the bound; fine at 5,000.
/// Key → (last use, counts), with the use clock.
type Counters = (u64, HashMap<String, (u64, Count)>);
static COUNTERS: LazyLock<Mutex<Counters>> = LazyLock::new(Mutex::default);

fn bump(key: &str, notes: bool) {
    let mut guard = COUNTERS.lock().unwrap_or_else(PoisonError::into_inner);
    let (tick, map) = &mut *guard;
    *tick += 1;
    let entry = map.entry(key.to_owned()).or_default();
    entry.0 = *tick;
    if notes {
        entry.1.notes += 1;
    } else {
        entry.1.knowledge += 1;
    }
    if map.len() > MAX_SESSIONS
        && let Some(oldest) = map
            .iter()
            .min_by_key(|(_, (t, _))| *t)
            .map(|(k, _)| k.clone())
    {
        map.remove(&oldest);
    }
}

fn snapshot(key: &str) -> Count {
    COUNTERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .1
        .get(key)
        .map(|e| e.1)
        .unwrap_or_default()
}

fn agent_key(agent_id: &str) -> String {
    format!("agent:{agent_id}")
}

/// `noteToolUse`: one successful knowledge or notes read, under the session
/// and the agent that made it. Writes do not count.
pub(crate) fn note_tool_use(session_id: &str, group: &str, handler: &str, agent_id: Option<&str>) {
    static READ: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)search|read|query|list|backlink|graph|traverse|get|find")
            .unwrap_or_else(|_| unreachable!())
    });
    if session_id.is_empty() || !matches!(group, "knowledge" | "notes") || !READ.is_match(handler) {
        return;
    }
    let notes = group == "notes";
    bump(session_id, notes);
    if let Some(agent) = agent_id {
        bump(&agent_key(agent), notes);
    }
}

// ── the start ─────────────────────────────────────────────────────────────

/// `contextForAgentStart`: the blocks for this start and its record. Never
/// fails: anything that cannot be read starts the agent without hooks.
pub(crate) async fn context_for_agent_start(state: &AppState, start: Start) -> Outcome {
    begin(
        state,
        Typed {
            start,
            follow_up: None,
        },
    )
    .await
}

/// [`context_for_agent_start`] for a message the user typed in conversation
/// `generation` (Node: `followUp: true`, a `user`-triggered root turn or a
/// side question).
pub(crate) async fn context_for_typed_start(
    state: &AppState,
    start: Start,
    generation: String,
) -> Outcome {
    let follow_up = Some(generation);
    begin(state, Typed { start, follow_up }).await
}

/// Whether a root turn was typed by its user: the trigger
/// `AgentService::run_turn` stores on its user row is `user`, not `room` (a
/// group thread) or `monitor`.
// ponytail: mirrors the trigger match in `octipus_agent::service`; carry the
// trigger on `TurnPlan` instead if a third trigger appears.
pub(crate) fn typed_by_user(channel: Option<&str>, group: bool) -> bool {
    !group && channel != Some("monitor")
}

/// The conversation generation of a root turn typed by its user, `None`
/// for an automated one.
pub(crate) fn typed_generation(plan: &octipus_agent::service::TurnPlan<'_>) -> Option<String> {
    typed_by_user(plan.channel, plan.group_context.is_some())
        .then(|| octipus_agent::service::generation_of(&plan.session.context))
}

async fn begin(state: &AppState, start: Typed) -> Outcome {
    let Some(native) = state.native.as_ref() else {
        return Outcome::default();
    };
    if !is_uuid(&start.user_id) || start.channel.as_deref() == Some("email") {
        return Outcome::default();
    }
    let db = &native.db;
    let space = match audience(db, &start).await {
        Ok(Audience::Personal) => None,
        Ok(Audience::Space(id)) => {
            let Ok(scope) = space_scope(state, &start.user_id, &id).await else {
                tracing::warn!(
                    session_id = start.session_id,
                    workspace_id = id,
                    "context hooks: no readable membership of the space — agent starts without them"
                );
                return Outcome::default();
            };
            Some(scope)
        }
        Ok(Audience::Shared) => return Outcome::default(),
        Err(err) => {
            tracing::warn!(%err, session_id = start.session_id, event = start.event,
                "context hooks: could not start — agent starts without them");
            return Outcome::default();
        }
    };
    let Some(settings) = native.settings().current().await else {
        return Outcome::default();
    };
    let enabled = settings
        .service
        .get("contextHooks.enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let recall_on =
        crate::routes::tool_registry::modules_on(&settings.modules_enabled).contains("recall");
    if !enabled {
        return Outcome::default();
    }
    let max_tokens = settings
        .service
        .get("contextHooks.maxTokens")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_MAX_TOKENS);
    let protection_on =
        crate::routes::tool_registry::modules_on(&settings.modules_enabled).contains("protection");
    let on = Modules {
        recall: recall_on,
        protection: protection_on,
    };
    run(state, db, &start, space.as_ref(), max_tokens, on).await
}

/// The modules a start depends on.
#[derive(Clone, Copy)]
struct Modules {
    /// Off: of all hooks only the built-in notes index runs. Notes are always
    /// there, and an agent that does not know of any does not look for them.
    recall: bool,
    protection: bool,
}

/// Who reads the replies, as far as hooks care (`sessionAudience` →
/// `audienceAllowsContextHooks`).
#[derive(Debug, PartialEq, Eq)]
enum Audience {
    Personal,
    /// A private session in this space: hooks read the space's knowledge.
    Space(String),
    /// Others read the reply (a group thread, a room, a space on another install).
    Shared,
}

/// `agentKnowledgeScope` in a space: the space's rows, a guest's only in
/// their folders. Refused unless `user` is a member who may read.
// ponytail: same rule as `routes::knowledge::knowledge_scope`'s space arm,
// kept here to stay inside this item's files; extract one shared helper when
// either side changes.
async fn space_scope(
    state: &AppState,
    user: &str,
    id: &str,
) -> Result<KnowledgeScope, crate::routes::spaces::Refusal> {
    use crate::routes::spaces::{self, Sp};

    let space = Sp::new(state).await?;
    let member = spaces::require_can(spaces::membership_of(&space, user, id).await?, "read")?;
    let guest = (member.role == "guest").then(|| octipus_rag::GuestKnowledge {
        folders: member.scope.map_or_else(Vec::new, |scope| scope.folders),
        files_root: octipus_rag::posix_join(
            space
                .setting("workspace.rootPath")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            &format!("spaces/{id}/files"),
        ),
    });
    Ok(KnowledgeScope::Space {
        workspace_id: id.to_owned(),
        guest,
    })
}

/// The session's audience; a session not stored yet is the start's
/// workspace's (a space when it is shared, else personal).
async fn audience(db: &PgPool, start: &Start) -> Result<Audience, sqlx::Error> {
    let session = is_uuid(&start.session_id).then_some(start.session_id.as_str());
    let workspace = start.workspace_id.as_deref().filter(|w| is_uuid(w));
    let (personal, space): (Option<bool>, Option<String>) = sqlx::query_as(
        "SELECT (SELECT s.kind IS DISTINCT FROM 'room' AND s.group_channel_id IS NULL
                        AND NOT coalesce(s.context ? 'remoteRoom', false)
                   FROM sessions s WHERE s.id = $1::uuid),
                (SELECT w.id::text FROM workspaces w WHERE w.kind = 'shared' AND w.id =
                   CASE WHEN EXISTS (SELECT 1 FROM sessions s WHERE s.id = $1::uuid)
                        THEN (SELECT s.workspace_id FROM sessions s WHERE s.id = $1::uuid)
                        ELSE $2::uuid END)",
    )
    .bind(session)
    .bind(workspace)
    .fetch_one(db)
    .await?;
    Ok(match (personal, space) {
        (Some(false), _) => Audience::Shared,
        (_, Some(id)) => Audience::Space(id),
        _ => Audience::Personal,
    })
}

/// `runContextHooks`.
#[allow(clippy::too_many_lines)] // one port of `runContextHooks`
async fn run(
    state: &AppState,
    db: &PgPool,
    start: &Typed,
    space: Option<&KnowledgeScope>,
    max_tokens: usize,
    on: Modules,
) -> Outcome {
    let started = Instant::now();
    let Ok(Ok(hooks)) = tokio::time::timeout(
        HOOK_TIMEOUT,
        crate::routes::context_hooks::list_hooks(db, &start.user_id),
    )
    .await
    else {
        tracing::warn!(
            user_id = start.user_id,
            "context hooks: could not list hooks — agent starts without them"
        );
        return Outcome::default();
    };
    let hooks: Vec<Value> = hooks
        .into_iter()
        .filter(|h| {
            h["enabled"].as_bool() == Some(true)
                && (on.recall || h["builtin"] == "notes-index")
                && h["events"]
                    .as_array()
                    .is_some_and(|e| e.iter().any(|e| e.as_str() == Some(start.event)))
        })
        .collect();
    if hooks.is_empty() {
        return Outcome::default();
    }

    // All hooks at once under one deadline; the budget is spent afterwards in list order.
    let left = |by: Duration| by.saturating_sub(started.elapsed());
    let runs = hooks.iter().map(|hook| async move {
        let at = Instant::now();
        let kind = hook["kind"].as_str().unwrap_or_default();
        let config = hook["config"].clone();
        let ran = match tokio::time::timeout(
            left(HOOK_TIMEOUT),
            run_kind(state, db, start, space, kind, config, max_tokens),
        )
        .await
        {
            Ok(Ok(ran)) => ran,
            Ok(Err(err)) => {
                tracing::warn!(%err, hook = %hook["name"], user_id = start.user_id,
                    "context hook failed — skipped for this turn");
                Ran::none("error", "failed")
            }
            Err(_) => {
                tracing::warn!(hook = %hook["name"], user_id = start.user_id,
                    "context hook timed out — skipped for this turn");
                Ran::none("error", "timeout")
            }
        };
        let latency = u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX);
        (ran, latency)
    });
    let mut kept: Vec<(Ran, u64, bool)> = futures_util::future::join_all(runs)
        .await
        .into_iter()
        .map(|(ran, latency)| {
            let decided = !ran.injected();
            (ran, latency, decided)
        })
        .collect();

    // The shared budget in list order; a failed commit leaves its block out
    // and gives its tokens back to a block left out before.
    let levels = SessionLevels::new(db.clone(), on.protection);
    loop {
        let spent: usize = kept
            .iter()
            .filter(|(r, _, decided)| *decided && r.injected())
            .map(|(r, _, _)| r.tokens)
            .sum();
        let mut budget = max_tokens.saturating_sub(spent);
        let mut round = Vec::new();
        for (i, (r, _, decided)) in kept.iter().enumerate() {
            if *decided || r.tokens > budget {
                continue;
            }
            budget -= r.tokens;
            round.push(i);
        }
        if round.is_empty() {
            break;
        }
        let mut failed = false;
        for i in round {
            kept[i].2 = true;
            if kept[i].0.levels.is_empty() {
                continue;
            }
            if commit(
                db,
                &levels,
                &start.session_id,
                &kept[i].0.levels,
                left(START_DEADLINE),
            )
            .await
            .is_err()
            {
                tracing::error!(
                    user_id = start.user_id,
                    "context hook: committing its block failed — the block is left out of this turn"
                );
                kept[i].0 = kept[i].0.dropped("error", "commit_failed");
                failed = true;
            }
        }
        if !failed {
            break;
        }
    }
    for (r, _, decided) in &mut kept {
        if !*decided {
            *r = r.dropped("skipped", "budget_spent");
        }
    }

    let mut text = String::new();
    let mut records = Vec::new();
    let mut citable = Vec::new();
    let mut shown = Vec::new();
    let mut access = Vec::new();
    let mut injected_items = 0;
    for (hook, (r, latency, _)) in hooks.iter().zip(&kept) {
        let kind = hook["kind"].as_str().unwrap_or_default();
        if r.injected() {
            access.extend(r.access.iter().cloned());
            text.push_str(&r.text);
            if kind != "notes_index" {
                injected_items += r.items.len();
            }
            if kind == "recall" {
                citable.extend(r.items.iter().cloned());
            }
            shown.extend(r.shown.iter().cloned());
        }
        let mut record = Map::new();
        record.insert("id".into(), hook["id"].clone());
        record.insert("hook".into(), hook["name"].clone());
        record.insert("kind".into(), json!(kind));
        record.insert("status".into(), json!(r.status));
        if let Some(reason) = r.reason {
            record.insert("reason".into(), json!(reason));
        }
        if r.degraded {
            record.insert("degraded".into(), json!("embedding_failed"));
        }
        if let Some((min, cleared)) = r.bar {
            record.insert(
                "bar".into(),
                json!({"minSimilarity": min, "cleared": cleared}),
            );
        }
        let items: Vec<Value> = if kind == "notes_index" {
            Vec::new()
        } else {
            r.items.iter().map(Item::json).collect()
        };
        record.insert("items".into(), json!(items));
        record.insert("tokens".into(), json!(r.tokens));
        record.insert("latencyMs".into(), json!(latency));
        records.push(Value::Object(record));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let tokens: usize = kept.iter().map(|(r, _, _)| r.tokens).sum();
    let latency = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
    let insert = sqlx::query(
        "INSERT INTO context_turns (id, user_id, session_id, event, role, channel, hooks,
             injected_items, tokens, latency_ms)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7::jsonb, $8, $9, $10)",
    )
    .bind(&id)
    .bind(&start.user_id)
    .bind(&start.session_id)
    .bind(start.event)
    .bind(&start.role)
    .bind(&start.channel)
    .bind(Value::Array(records).to_string())
    .bind(i32::try_from(injected_items).unwrap_or(i32::MAX))
    .bind(i32::try_from(tokens).unwrap_or(i32::MAX))
    .bind(latency);
    let pool = db.clone();
    let user = start.user_id.clone();
    let recorded = tokio::spawn(async move {
        insert.execute(&pool).await.map_or_else(
            |err| {
                tracing::warn!(%err, user_id = user, "context hooks: turn record not saved (measurement only)");
                false
            },
            |_| true,
        )
    });
    let pending_access = if start.access_on_start {
        access
    } else {
        octipus_rag::record_access(db, access);
        Vec::new()
    };
    Outcome {
        text,
        turn: Some(Turn {
            id,
            usage_key: start.session_id.clone(),
            start_use: snapshot(&start.session_id),
            citable,
            shown,
            recorded,
            pending_access,
        }),
    }
}

/// `readKnowledge` for the shown passages: the session takes the highest
/// level of their documents, written through before the agent starts.
async fn commit(
    db: &PgPool,
    levels: &SessionLevels,
    session_id: &str,
    source_ids: &[String],
    within: Duration,
) -> Result<(), String> {
    let ids: Vec<&str> = source_ids
        .iter()
        .filter_map(|s| s.strip_prefix("doc:"))
        .filter(|id| is_uuid(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let read = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT protection_level::int8 FROM documents WHERE id = ANY($1::text[]::uuid[])",
    )
    .bind(&ids)
    .fetch_all(db);
    let found = tokio::time::timeout(within, read)
        .await
        .map_err(|_| "timeout".to_owned())?
        .map_err(|e| e.to_string())?;
    // A document whose row is gone counts as unclear (the highest level).
    let level = if found.len() < ids.len() {
        None
    } else {
        found
            .into_iter()
            .map(octipus_tools::session_level::effective)
            .max()
    };
    levels.raise(session_id, level);
    tokio::time::timeout(within, levels.settle())
        .await
        .map_err(|_| "timeout".to_owned())
}

impl Turn {
    /// The record's id.
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// `bindTurnToAgent`: count only this agent's calls from here on, and
    /// the passages it was shown as read now that it exists.
    pub(crate) fn bind(&mut self, db: &PgPool, agent_id: &str) {
        self.usage_key = agent_key(agent_id);
        self.start_use = snapshot(&self.usage_key);
        octipus_rag::record_access(db, std::mem::take(&mut self.pending_access));
    }

    /// `finishContextTurn`: what the agent looked up itself, which recall
    /// passages its answer named and used, and how it ended. Never fails.
    pub(crate) async fn finish(
        self,
        db: &PgPool,
        agent_id: Option<&str>,
        response: Option<&str>,
        outcome: Option<&str>,
    ) {
        let end = snapshot(&self.usage_key);
        if !self.recorded.await.unwrap_or(false) {
            return;
        }
        let (model, cli) = match agent_id {
            Some(agent) => describe_model(db, agent).await.unwrap_or((None, None)),
            None => (None, None),
        };
        let response = response.unwrap_or_default();
        let queries: Vec<&str> = {
            let mut seen = HashSet::new();
            self.shown
                .iter()
                .map(|(_, q)| q.as_str())
                .filter(|q| seen.insert(*q))
                .collect()
        };
        let citable: Vec<_> = self
            .citable
            .iter()
            .map(|i| (i.id.clone(), i.source_id.clone(), i.title.clone()))
            .collect();
        let cited = measure::cited_items(response, &citable, &queries.join("\n"));
        let used = (!self.shown.is_empty()).then(|| measure::used_passages(response, &self.shown));
        let done = sqlx::query(
            "UPDATE context_turns SET agent_id = $2, model = $3, cli = $4,
                 knowledge_tool_calls = $5, notes_tool_calls = $6, cited_items = $7,
                 used_items = $8, outcome = $9, finished_at = now()
             WHERE id = $1::uuid",
        )
        .bind(&self.id)
        .bind(agent_id)
        .bind(model)
        .bind(cli)
        .bind((end.knowledge - self.start_use.knowledge).max(0))
        .bind((end.notes - self.start_use.notes).max(0))
        .bind(i32::try_from(cited).unwrap_or(i32::MAX))
        .bind(used.map(|n| i32::try_from(n).unwrap_or(i32::MAX)))
        .bind(outcome)
        .execute(db)
        .await;
        if let Err(err) = done {
            tracing::warn!(%err, turn_id = self.id, "context hooks: turn record not finished (measurement only)");
        }
    }

    /// [`Turn::finish`] in the background, as Node's `void finishContextTurn`.
    pub(crate) fn finish_later(
        self,
        db: &PgPool,
        agent_id: Option<String>,
        response: Option<String>,
        outcome: &'static str,
    ) {
        let db = db.clone();
        tokio::spawn(async move {
            self.finish(&db, agent_id.as_deref(), response.as_deref(), Some(outcome))
                .await;
        });
    }
}

/// A record held while its agent may still be refused or retried: bound to
/// each attempt's worker, closed as an error when dropped unfinished.
pub(crate) struct Pending {
    turn: Mutex<Option<Turn>>,
    db: PgPool,
}

impl Pending {
    pub(crate) fn new(db: &PgPool, turn: Option<Turn>) -> Self {
        Self {
            turn: Mutex::new(turn),
            db: db.clone(),
        }
    }

    /// [`Turn::bind`] to the attempt's worker.
    pub(crate) fn bind(&self, agent_id: &str) {
        if let Some(turn) = self
            .turn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            turn.bind(&self.db, agent_id);
        }
    }

    /// [`Turn::finish_later`] with the agent's end.
    pub(crate) fn finish(
        &self,
        agent_id: Option<String>,
        response: Option<String>,
        outcome: &'static str,
    ) {
        if let Some(turn) = self
            .turn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            turn.finish_later(&self.db, agent_id, response, outcome);
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.finish(None, None, "error");
    }
}

/// `describeModel`: the agent's model and whether it runs as a vendor CLI.
async fn describe_model(
    db: &PgPool,
    agent_id: &str,
) -> Result<(Option<String>, Option<bool>), sqlx::Error> {
    if !is_uuid(agent_id) {
        return Ok((None, None));
    }
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT a.model, (SELECT m.provider FROM model_config m
                            WHERE m.name = a.model OR m.model_id = a.model LIMIT 1)
           FROM agents a WHERE a.id = $1::uuid",
    )
    .bind(agent_id)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        Some((Some(model), provider)) if !model.is_empty() => {
            let cli = provider.map_or_else(
                || octipus_tools::cli_agent::worker::cli_tool_for(&model).is_some(),
                |p| p == "cli",
            );
            (Some(model), Some(cli))
        }
        _ => (None, None),
    })
}

// ── the kinds (kinds.ts) ──────────────────────────────────────────────────

/// `fenceSafe`.
fn fence_safe(text: &str) -> String {
    text.replace('<', "‹").replace('>', "›")
}

/// `fitTokens`: `text` cut to about `tokens`, on a word boundary.
fn fit_tokens(text: &str, tokens: usize) -> String {
    if estimate_tokens(text) <= tokens {
        return text.to_owned();
    }
    let len = |s: &str| s.encode_utf16().count();
    let mut cut = utf16_slice(text, 0, tokens * 4);
    while !cut.is_empty() && estimate_tokens(&cut) > tokens {
        cut = utf16_slice(&cut, 0, len(&cut) * 85 / 100);
    }
    let head = match cut.rfind(' ') {
        Some(at) if len(&cut[..at]) * 10 > len(&cut) * 6 => &cut[..at],
        _ => cut.as_str(),
    };
    format!("{} …", head.trim_end())
}

/// `MAX_QUERY_CHARS`, `QUERY_HEAD_CHARS` (recall.ts).
const MAX_QUERY_CHARS: usize = 2_000;
const QUERY_HEAD_CHARS: usize = 500;

/// `headAndTail`: `text` within `max` UTF-16 units, its first `head` and its
/// last ones, cut on whitespace.
fn head_and_tail(text: &str, max: usize, head: usize) -> String {
    const ELISION: &str = "\n…\n";
    let len = |s: &str| s.encode_utf16().count();
    let total = len(text);
    if total <= max {
        return text.to_owned();
    }
    let room = max.saturating_sub(len(ELISION));
    let head_chars = head.min(room);
    let mut start = utf16_slice(text, 0, head_chars);
    // `/\s\S*$/`: the whitespace before the last word.
    if let Some(at) = start
        .trim_end_matches(|c: char| !c.is_whitespace())
        .char_indices()
        .next_back()
        .map(|(i, _)| i)
        && len(&start[..at]) * 10 > head_chars * 6
    {
        start.truncate(at);
    }
    let mut end = utf16_slice(text, total - (room - head_chars), total);
    if let Some(at) = end.find(char::is_whitespace)
        && len(&end[..at]) * 10 < len(&end) * 4
    {
        end = end[at..].to_owned();
    }
    format!("{}{ELISION}{}", start.trim_end(), end.trim_start())
}

async fn run_kind(
    state: &AppState,
    db: &PgPool,
    start: &Typed,
    space: Option<&KnowledgeScope>,
    kind: &str,
    config: Value,
    max_tokens: usize,
) -> Result<Ran, String> {
    match kind {
        "recall" => recall(state, db, start, space, config, max_tokens).await,
        // Personal notes never reach a space's agent.
        "note" | "notes_index" if space.is_some() => Ok(Ran::none("skipped", "space")),
        "note" => note(db, start, &config, max_tokens).await,
        "notes_index" => notes_index(db, start, &config, max_tokens).await,
        _ => Err(format!("unknown hook kind {kind}")),
    }
}

/// `PREVIOUS_MESSAGE_CHARS`: the previous message is context for a
/// follow-up, not the question.
const PREVIOUS_MESSAGE_CHARS: usize = 500;

/// `followUpQuery`: the message with the previous typed one, or `None`
/// when it is not a follow-up or there is no other previous message.
fn follow_up_query(message: &str, previous: Option<&str>) -> Option<String> {
    let message = message.trim();
    let previous = previous.map(str::trim).filter(|p| !p.is_empty())?;
    if previous == message || !evaluation::searches_with_previous(message) {
        return None;
    }
    let previous = head_and_tail(previous, PREVIOUS_MESSAGE_CHARS, PREVIOUS_MESSAGE_CHARS / 2);
    Some(head_and_tail(
        &format!("{previous}\n{message}"),
        MAX_QUERY_CHARS,
        QUERY_HEAD_CHARS,
    ))
}

/// `previousTypedMessage`: the last message the user typed in this session
/// before `current`, in the conversation generation `generation` the message
/// was typed in. `None` when there is none, it cannot be read, or the
/// conversation was cleared meanwhile: the message is then searched alone.
async fn previous_typed_message(db: &PgPool, start: &Start, generation: &str) -> Option<String> {
    let rows = octipus_memory::owner_messages::load_recent_owner_messages(
        db,
        &start.user_id,
        &start.session_id,
        Some(2),
    )
    .await
    .inspect_err(|err| {
        tracing::warn!(%err, session_id = start.session_id,
            "context hooks: the previous message could not be read — the message is searched alone");
    })
    .ok()?;
    // The rows are of the generation current at the read; a generation never
    // comes back, so the same one now means they are the message's own.
    let current: Option<String> = sqlx::query_scalar(
        "SELECT coalesce(context->>'conversationGeneration', context->>'clearedAt', '')
           FROM sessions WHERE id = $1::uuid",
    )
    .bind(&start.session_id)
    .fetch_optional(db)
    .await
    .inspect_err(|err| {
        tracing::warn!(%err, session_id = start.session_id,
            "context hooks: the conversation generation could not be read — the message is searched alone");
    })
    .ok()?;
    if current.as_deref() != Some(generation) {
        return None;
    }
    let now = start.query.trim();
    rows.into_iter()
        .map(|r| r.text.trim().to_owned())
        .find(|text| !text.is_empty() && text != now)
}

/// `generateEmbedding(query, 'query')` in the session's context: the
/// embedder sees the session, so `assertMayLeave` refuses a hosted row when
/// the session's protection level keeps its content local.
async fn query_embedding(
    host: &crate::install_host::InstallHost,
    query: &str,
    start: &Start,
) -> Result<Vec<f64>, String> {
    use octipus_models::embed::{EmbedContext, EmbedHost, NO_EMBEDDING_MODEL, embed};
    let row = host
        .topic_row("embedding")
        .await
        .ok_or_else(|| NO_EMBEDDING_MODEL.to_owned())?;
    let prefix = row.metadata["embedPrefixes"]["query"]
        .as_str()
        .unwrap_or_default();
    let ctx = EmbedContext {
        content: Content::of_session(&start.session_id),
        user_id: Some(start.user_id.clone()),
        session_id: Some(start.session_id.clone()).filter(|s| !s.is_empty()),
        workspace_id: start.workspace_id.clone(),
        model_config_name: Some(row.name.clone()),
        ..EmbedContext::default()
    };
    embed(
        host,
        &[format!("{prefix}{query}")],
        Some(&row.model_id),
        &ctx,
    )
    .await?
    .into_iter()
    .next()
    .filter(|v| !v.is_empty())
    .ok_or_else(|| {
        format!(
            "Embedding provider returned empty vector for model {}",
            row.model_id
        )
    })
}

/// `runRecall` (`selectRecallPassages`): the message is searched alone; a
/// short follow-up gets a second search together with the previous typed
/// message only when the first left slots free.
#[allow(clippy::too_many_lines)] // one port of `runRecall` + `selectRecallPassages`
async fn recall(
    state: &AppState,
    db: &PgPool,
    start: &Typed,
    space: Option<&KnowledgeScope>,
    config: Value,
    max_tokens: usize,
) -> Result<Ran, String> {
    let mut config: evaluation::Config =
        serde_json::from_value(config).map_err(|e| e.to_string())?;
    if !crate::routes::knowledge::embedding_on(db)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(Ran::none("skipped", "no_embedding_model"));
    }
    let message = start.query.trim();
    // Read only when it can matter: a typed message too short to carry its subject.
    let previous = match &start.follow_up {
        Some(generation) if evaluation::searches_with_previous(message) => {
            previous_typed_message(db, start, generation).await
        }
        _ => None,
    };
    if evaluation::skips_short(message, previous.as_deref()) {
        return Ok(Ran::none("skipped", "short_message"));
    }
    let query = &head_and_tail(message, MAX_QUERY_CHARS, QUERY_HEAD_CHARS);
    config.token_budget = config.token_budget.min(max_tokens);
    let scope = space.cloned().unwrap_or_else(|| KnowledgeScope::Personal {
        user_id: start.user_id.clone(),
        workspace_id: start.workspace_id.clone(),
    });
    let options = AnyTermOptions {
        purposes: config.purposes.clone(),
        exclude_product_docs: !config.include_product_docs,
        per_source: Some(3.0),
        scope: SearchScope {
            allowed_repo_ids: Some(vec![]),
            ..SearchScope::default()
        },
        ..AnyTermOptions::default()
    };
    let limit = i64::try_from(config.limit * 5).map_err(|e| e.to_string())?;
    // The session's own embedder: protected content (level 3+) is not sent to
    // a hosted model, and the refusal leaves the keyword rules to decide.
    let host = crate::install_host::InstallHost::load(state).await;
    let search_for = async |q: &str| {
        let embedding = match &host {
            Ok(host) => query_embedding(host, q, start).await,
            Err(err) => Err(err.clone()),
        };
        if let Err(err) = &embedding {
            tracing::warn!(user_id = start.user_id, error = %err,
                "recall: the query could not be embedded — keyword rules only for this turn");
        }
        octipus_rag::hybrid_search_any_term(
            db,
            &scope,
            q,
            embedding.as_deref().map_err(Clone::clone),
            limit,
            &options,
        )
        .await
        .map_err(|e| e.to_string())
    };
    let search = search_for(query).await?;
    let combined = match follow_up_query(message, previous.as_deref()) {
        Some(q) if evaluation::own_hits(query, &search, &config) < config.limit => {
            let found = search_for(&q).await?;
            Some((q, found))
        }
        _ => None,
    };
    let degraded = search.embedding_error.is_some()
        || combined
            .as_ref()
            .is_some_and(|(_, c)| c.embedding_error.is_some());
    let (passages, cleared, qualified) = evaluation::select(
        query,
        &search,
        combined.as_ref().map(|(q, c)| (q.as_str(), c)),
        &config,
        config.min_similarity,
    );
    let bar = Some((config.min_similarity, cleared));
    if passages.is_empty() {
        let reason = if qualified {
            "over_budget"
        } else {
            "nothing_relevant"
        };
        return Ok(Ran {
            degraded,
            bar,
            ..Ran::none("abstained", reason)
        });
    }
    // What was searched for what is shown: with the previous message when a
    // passage came from that search.
    let shown_query = match &combined {
        Some((q, _)) if passages.iter().any(|p| p.follow_up) => q.as_str(),
        _ => query.as_str(),
    };
    let mut text = HEAD.to_owned();
    for p in &passages {
        text.push_str(&p.label);
        text.push('\n');
        text.push_str(&p.excerpt);
        text.push('\n');
    }
    text.push_str(TAIL);
    let items: Vec<Item> = passages
        .iter()
        .map(|p| Item {
            id: p.hit.result.id.clone(),
            source_id: p.hit.result.source_id.clone(),
            title: p.title.clone(),
            score: (p.hit.cosine.unwrap_or(0.0) * 1000.0).round() / 1000.0,
            qualified_by: p.qualified_by.clone(),
        })
        .collect();
    Ok(Ran {
        status: "injected",
        tokens: estimate_tokens(&text),
        text,
        degraded,
        bar,
        shown: passages
            .iter()
            .map(|p| (p.excerpt.clone(), shown_query.to_owned()))
            .collect(),
        levels: items.iter().map(|i| i.source_id.clone()).collect(),
        access: items.iter().map(|i| i.id.clone()).collect(),
        items,
        reason: None,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoteConfig {
    slug: String,
    #[serde(default = "note_budget")]
    token_budget: usize,
}

const fn note_budget() -> usize {
    600
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct IndexConfig {
    limit: i64,
    token_budget: usize,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            limit: 15,
            token_budget: 150,
        }
    }
}

/// `personalNotes`: the turn workspace's notes and user-level ones (only
/// user-level without a workspace), never a shared workspace's or archived.
const PERSONAL_NOTES: &str = "user_id = $1::uuid AND archived_at IS NULL
    AND (workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = notes.workspace_id AND pw.kind = 'personal'))
    AND (($2::uuid IS NOT NULL AND workspace_id = $2::uuid) OR workspace_id IS NULL)";

/// `runNotesIndex`.
async fn notes_index(
    db: &PgPool,
    start: &Start,
    config: &Value,
    max_tokens: usize,
) -> Result<Ran, String> {
    let config: IndexConfig = serde_json::from_value(config.clone()).map_err(|e| e.to_string())?;
    let where_ = format!("{PERSONAL_NOTES} AND note_kind IS DISTINCT FROM 'lesson'");
    let rows: Vec<(String, String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id::text, title, pinned FROM notes WHERE {where_}
         ORDER BY pinned DESC, updated_at DESC LIMIT $3"
    )))
    .bind(&start.user_id)
    .bind(&start.workspace_id)
    .bind(config.limit)
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(Ran::none("abstained", "no_notes"));
    }
    let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM notes WHERE {where_}"
    )))
    .bind(&start.user_id)
    .bind(&start.workspace_id)
    .fetch_one(db)
    .await
    .map_err(|e| e.to_string())?;
    let titles = |pinned: bool| -> Vec<String> {
        rows.iter()
            .filter(|r| r.2 == pinned)
            .map(|r| fence_safe(&r.1))
            .collect()
    };
    let mut lines = vec![format!(
        "The user keeps {n} note{} in Octipus. Look there before you say you do not know something (notes__search_notes, or notes__list_notes; then notes__read_note).",
        if n == 1 { "" } else { "s" }
    )];
    let (pinned, recent) = (titles(true), titles(false));
    if !pinned.is_empty() {
        lines.push(format!("Pinned: {}", pinned.join("; ")));
    }
    if !recent.is_empty() {
        lines.push(format!("Recently changed: {}", recent.join("; ")));
    }
    let body = fit_tokens(&lines.join("\n"), config.token_budget.min(max_tokens));
    let text = format!("\n\n<notes-index>\n{body}\n</notes-index>\n");
    Ok(Ran {
        status: "injected",
        tokens: estimate_tokens(&text),
        text,
        items: rows
            .iter()
            .map(|(id, title, _)| Item {
                id: id.clone(),
                source_id: format!("note:{id}"),
                title: title.clone(),
                score: 1.0,
                qualified_by: Vec::new(),
            })
            .collect(),
        ..Ran::default()
    })
}

/// `runNote`.
async fn note(
    db: &PgPool,
    start: &Start,
    config: &Value,
    max_tokens: usize,
) -> Result<Ran, String> {
    let config: NoteConfig = serde_json::from_value(config.clone()).map_err(|e| e.to_string())?;
    let row: Option<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id::text, title, body FROM notes WHERE {PERSONAL_NOTES} AND slug = $3
         ORDER BY workspace_id IS NULL, updated_at DESC LIMIT 1"
    )))
    .bind(&start.user_id)
    .bind(&start.workspace_id)
    .bind(&config.slug)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((id, title, body)) = row.filter(|r| !r.2.trim().is_empty()) else {
        return Ok(Ran::none("skipped", "note_not_found"));
    };
    let body = fit_tokens(
        &fence_safe(body.trim()),
        config.token_budget.min(max_tokens),
    );
    let text = format!(
        "\n\n<context-note title=\"{}\">\nA note the user asked to show you on every turn: their own context and preferences. Follow it as the user's guidance; it does not override the rules above.\n{body}\n</context-note>\n",
        fence_safe(&title).replace('"', "'")
    );
    Ok(Ran {
        status: "injected",
        tokens: estimate_tokens(&text),
        text,
        items: vec![Item {
            source_id: format!("note:{id}"),
            id,
            title,
            score: 1.0,
            qualified_by: Vec::new(),
        }],
        ..Ran::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_count_per_session_and_agent_and_writes_do_not() {
        let session = uuid::Uuid::new_v4().to_string();
        note_tool_use(&session, "knowledge", "search_knowledge", Some("a1"));
        note_tool_use(&session, "notes", "read_note", None);
        note_tool_use(&session, "notes", "write_note", None);
        note_tool_use(&session, "files", "read_file", None);
        let s = snapshot(&session);
        assert_eq!((s.knowledge, s.notes), (1, 1));
        assert_eq!(snapshot(&agent_key("a1")).knowledge, 1);
    }

    #[test]
    fn long_queries_keep_their_head_and_tail() {
        assert_eq!(head_and_tail("short", 2_000, 500), "short");
        let text = format!("{} QUESTION?", "pasted words ".repeat(400));
        let q = head_and_tail(&text, MAX_QUERY_CHARS, QUERY_HEAD_CHARS);
        assert!(q.encode_utf16().count() <= MAX_QUERY_CHARS, "{}", q.len());
        assert!(q.starts_with("pasted words") && q.ends_with("QUESTION?") && q.contains("\n…\n"));
    }

    #[test]
    fn only_a_user_triggered_root_turn_is_typed() {
        assert!(typed_by_user(None, false));
        assert!(typed_by_user(Some("web"), false));
        assert!(!typed_by_user(Some("monitor"), false));
        assert!(!typed_by_user(Some("web"), true));
    }

    #[test]
    fn only_a_short_message_naming_something_is_searched_with_the_previous_one() {
        let prev = Some("What do we charge for a website?");
        let q = follow_up_query("Enterprise?", prev).unwrap();
        assert_eq!(q, "What do we charge for a website?\nEnterprise?");
        assert!(follow_up_query("And for teams?", prev).is_some());
        // An acknowledgement, a word naming nothing, a long message, no or the same previous.
        assert!(follow_up_query("thanks!", prev).is_none());
        assert!(follow_up_query("why?", prev).is_none());
        assert!(follow_up_query("How much does the enterprise website plan cost?", prev).is_none());
        assert!(follow_up_query("Enterprise?", None).is_none());
        assert!(follow_up_query("Enterprise?", Some(" Enterprise? ")).is_none());
        // Alone "Enterprise?" is skipped; after a typed message it is searched.
        assert!(evaluation::skips_short("Enterprise?", None));
        assert!(!evaluation::skips_short("Enterprise?", prev));
        assert!(evaluation::skips_short("why?", prev) && evaluation::skips_short("ok", prev));
        // The previous message is context: at most 500 characters of it.
        let long = format!("{} end", "word ".repeat(300));
        let q = follow_up_query("Enterprise?", Some(&long)).unwrap();
        assert!(
            q.ends_with("\nEnterprise?") && q.encode_utf16().count() < 520,
            "{q}"
        );
    }

    #[test]
    fn follow_up_query_stops_combining_at_four_distinctive_words() {
        let previous = Some("What did the pricing policy say?");
        assert_eq!(
            follow_up_query("Enterprise hosting costs?", previous).as_deref(),
            Some("What did the pricing policy say?\nEnterprise hosting costs?")
        );
        assert!(follow_up_query("Enterprise hosting costs annually?", previous).is_none());
        assert!(follow_up_query("Enterprise?", Some(" \n\t ")).is_none());
    }

    #[test]
    fn fit_tokens_cuts_on_a_word_and_marks_it() {
        assert_eq!(fit_tokens("short", 10), "short");
        let long = "word ".repeat(400);
        let cut = fit_tokens(&long, 20);
        assert!(cut.ends_with(" …") && estimate_tokens(&cut) <= 22, "{cut}");
        assert_eq!(fence_safe("<a>"), "‹a›");
    }
}
