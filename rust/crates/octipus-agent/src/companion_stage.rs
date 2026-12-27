//! Supervised-goal stage budgets for the pipeline walker
//! (`src/core/companion/scheduling.ts`: `reserveCompanionStage`,
//! `releaseCompanionStage`, `companionSpend` for one goal).
//!
//! A pipeline whose session a companion goal owns, and whose goal carries an
//! explicit `token_budget`, reserves a slice of what is left of that budget
//! for each stage, under the same workspace row lock as companion turns and
//! wakes. Less than 1000 tokens left waits: the walker pauses the run at the
//! stage and keeps its checkpoint.

use sqlx::{PgPool, Postgres, Transaction};

/// `CompanionBudgetWaitError`'s message.
pub const BUDGET_WAIT: &str =
    "Explicit supervised goal token budget is reserved or exhausted; checkpoint preserved.";

/// The smallest stage slice worth starting (`cap < 1000` waits).
const MIN_STAGE_TOKENS: i64 = 1000;

/// What a stage may spend under its supervising goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageReservation {
    /// No owning goal with an explicit budget: the stage keeps its own cap.
    None,
    /// Reserved; the stage's token cap for this visit.
    Cap(i64),
    /// Actual spend has exhausted the goal's usable budget.
    Exhausted,
    /// Nothing worth starting is left: pause with [`BUDGET_WAIT`].
    Wait,
}

/// The goal that owns a pipeline's session (or the pipeline itself), with
/// its scope.
struct Goal {
    user_id: String,
    session_id: String,
    workspace_id: String,
    id: String,
    budget: Option<i32>,
}

/// The active owning goal of `pipeline_id` (`None` outside a workspace or
/// unsupervised). `lock` takes the workspace row lock companion turns and
/// wakes take first.
async fn supervising_goal(
    tx: &mut Transaction<'_, Postgres>,
    pipeline_id: &str,
    lock: bool,
) -> Result<Option<Goal>, sqlx::Error> {
    let scope: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT user_id::text, session_id::text, workspace_id::text FROM pipelines WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((user_id, session_id, Some(workspace_id))) = scope else {
        return Ok(None);
    };
    if lock {
        sqlx::query("SELECT id FROM workspaces WHERE id = $1::uuid FOR UPDATE")
            .bind(&workspace_id)
            .execute(&mut **tx)
            .await?;
    }
    let goal: Option<(String, Option<i32>)> = sqlx::query_as(
        "SELECT g.id::text, g.token_budget FROM companion_goals g
           JOIN companion_session_links l ON l.goal_id = g.id
          WHERE l.session_id = $1::uuid AND (l.pipeline_id IS NULL OR l.pipeline_id = $2::uuid)
            AND l.active AND l.ownership = 'owner'
            AND g.user_id = $3::uuid AND g.workspace_id = $4::uuid
            AND g.state IN ('active', 'queued', 'waiting')
          LIMIT 1",
    )
    .bind(&session_id)
    .bind(pipeline_id)
    .bind(&user_id)
    .bind(&workspace_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(goal.map(|(id, budget)| Goal {
        user_id,
        session_id,
        workspace_id,
        id,
        budget,
    }))
}

/// The node-boundary pause summary when the supervising goal's explicit
/// budget is spent.
pub const BUDGET_EXHAUSTED: &str = "Explicit supervised goal token budget exhausted. Checkpoint preserved; update the goal budget to continue.";

/// `companionRemainingBudget(scope, goalId) < 1000` for the goal owning the
/// run, checked at every node boundary (reservations are not counted here;
/// a goal without a budget never runs out).
///
/// # Errors
/// A database failure.
pub async fn exhausted(db: &PgPool, pipeline_id: &str) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let Some(Goal {
        user_id,
        workspace_id,
        id,
        budget: Some(budget),
        ..
    }) = supervising_goal(&mut tx, pipeline_id, false).await?
    else {
        return Ok(false);
    };
    let spent = goal_spend(&mut tx, &user_id, &workspace_id, &id).await?;
    Ok((i64::from(budget) - spent).max(0) < MIN_STAGE_TOKENS)
}

/// `companionSpend(scope, goalId)`: tokens charged to the goal's owned
/// sessions while they were owned (cost log rows, plus agents without one).
async fn goal_spend(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    workspace_id: &str,
    goal_id: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "WITH owned AS (
           SELECT l.session_id, l.created_at, l.released_at FROM companion_session_links l
             JOIN companion_goals g ON g.id = l.goal_id
            WHERE l.ownership = 'owner' AND g.user_id = $1::uuid AND g.workspace_id = $2::uuid AND g.id = $3::uuid)
         SELECT coalesce(sum(used), 0)::bigint FROM (
           SELECT greatest(c.input_tokens + c.output_tokens - coalesce(c.cached_input_tokens, 0), 0)::bigint AS used
             FROM cost_log c
            WHERE c.user_id = $1::uuid AND c.workspace_id = $2::uuid
              AND EXISTS(SELECT 1 FROM owned o WHERE o.session_id = c.session_id AND o.created_at <= c.created_at
                           AND (o.released_at IS NULL OR c.created_at <= o.released_at))
           UNION ALL
           SELECT coalesce(a.billable_tokens, a.total_tokens, 0)::bigint FROM agents a
            WHERE a.user_id = $1::uuid::text AND a.workspace_id = $2::uuid
              AND NOT EXISTS(SELECT 1 FROM cost_log c WHERE c.agent_id = a.id AND c.user_id = $1::uuid)
              AND EXISTS(SELECT 1 FROM owned o WHERE o.session_id = a.session_id AND o.created_at <= a.created_at
                           AND (o.released_at IS NULL OR a.created_at <= o.released_at))
         ) usage",
    )
    .bind(user_id)
    .bind(workspace_id)
    .bind(goal_id)
    .fetch_one(&mut **tx)
    .await
}

/// `reserveCompanionStage`: reserve this stage's slice of the owning goal's
/// explicit budget for `pipeline_id` (replacing its previous reservation).
/// `requested` is the stage's own `maxTokens`. A pipeline outside a
/// workspace is never supervised.
///
/// # Errors
/// A database failure.
pub async fn reserve(
    db: &PgPool,
    pipeline_id: &str,
    requested: Option<i64>,
) -> Result<StageReservation, sqlx::Error> {
    let (db, id) = (db.clone(), pipeline_id.to_owned());
    crate::pipeline_walk::undisturbed(async move { reserve_tx(&db, &id, requested).await }).await
}

async fn reserve_tx(
    db: &PgPool,
    pipeline_id: &str,
    requested: Option<i64>,
) -> Result<StageReservation, sqlx::Error> {
    let mut tx = db.begin().await?;
    let Some(goal) = supervising_goal(&mut tx, pipeline_id, true).await? else {
        return Ok(StageReservation::None);
    };
    let Goal {
        user_id,
        session_id,
        workspace_id,
        id: goal_id,
        budget,
    } = goal;
    // Supervising an existing pipeline never replaces its own budget; only
    // an explicit per-goal cap adds a limit.
    let Some(budget) = budget else {
        return Ok(StageReservation::None);
    };
    let spent = goal_spend(&mut tx, &user_id, &workspace_id, &goal_id).await?;
    if i64::from(budget) - spent < MIN_STAGE_TOKENS {
        return Ok(StageReservation::Exhausted);
    }
    let others: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(tokens), 0)::bigint FROM companion_stage_reservations
          WHERE goal_id = $1::uuid AND pipeline_id <> $2::uuid",
    )
    .bind(&goal_id)
    .bind(pipeline_id)
    .fetch_one(&mut *tx)
    .await?;
    let actions: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(coalesce(token_cap, 0)), 0)::bigint FROM companion_actions
          WHERE goal_id = $1::uuid AND session_id <> $2::uuid AND status IN ('running', 'unknown')",
    )
    .bind(&goal_id)
    .bind(&session_id)
    .fetch_one(&mut *tx)
    .await?;
    let left = i64::from(budget) - spent - others - actions;
    let cap = requested.map_or(left, |r| r.min(left)).max(0);
    if cap < MIN_STAGE_TOKENS {
        return Ok(StageReservation::Wait);
    }
    sqlx::query(
        "INSERT INTO companion_stage_reservations (pipeline_id, goal_id, tokens) VALUES ($1::uuid, $2::uuid, $3)
         ON CONFLICT (pipeline_id) DO UPDATE SET tokens = EXCLUDED.tokens, created_at = now()",
    )
    .bind(pipeline_id)
    .bind(&goal_id)
    // `cap` is at most the goal's i32 budget.
    .bind(i32::try_from(cap).unwrap_or(i32::MAX))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StageReservation::Cap(cap))
}

/// `releaseCompanionStage`.
///
/// # Errors
/// A database failure.
pub async fn release(db: &PgPool, pipeline_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM companion_stage_reservations WHERE pipeline_id = $1::uuid")
        .bind(pipeline_id)
        .execute(db)
        .await
        .map(drop)
}
