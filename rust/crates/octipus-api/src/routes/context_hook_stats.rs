//! Context-hook measurements over the caller's recent turns.
use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{RawQuery, State};
use octipus_memory::background::background_model;
use octipus_models::registry::ModelRegistry;
use octipus_models::workspace::ResolveError;
use octipus_rag::KnowledgeScope;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{EVENTS, PURPOSES, list_hooks, unauthenticated, user_id, utf16_len};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};

const MAX_ROWS: usize = 5000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Turn {
    id: String,
    event: String,
    role: Option<String>,
    channel: Option<String>,
    model: Option<String>,
    cli: Option<bool>,
    hooks: Vec<Hook>,
    tokens: i32,
    latency_ms: i32,
    knowledge_tool_calls: Option<i32>,
    notes_tool_calls: Option<i32>,
    cited_items: Option<i32>,
    used_items: Option<i32>,
    outcome: Option<String>,
    created_at: String,
    finished: bool,
}

#[allow(clippy::struct_field_names)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hook {
    id: Option<String>,
    hook: String,
    kind: String,
    status: String,
    reason: Option<String>,
    degraded: Option<String>,
    items: Vec<Item>,
    tokens: i32,
    latency_ms: i32,
    bar: Option<Bar>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    title: String,
    score: f64,
    qualified_by: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bar {
    min_similarity: f64,
    cleared: bool,
}

impl Turn {
    fn answered(&self) -> bool {
        self.outcome
            .as_deref()
            .is_none_or(|value| value == "success")
    }

    fn searched(&self) -> bool {
        self.knowledge_tool_calls.unwrap_or(0) + self.notes_tool_calls.unwrap_or(0) > 0
    }

    fn recall_status(&self) -> &str {
        ["injected", "abstained"]
            .into_iter()
            .find(|status| {
                self.hooks
                    .iter()
                    .any(|h| h.kind == "recall" && h.status == *status)
            })
            .unwrap_or("none")
    }

    fn has_passages(&self) -> bool {
        self.hooks
            .iter()
            .any(|h| h.kind == "recall" && h.status == "injected" && !h.items.is_empty())
    }

    fn recent(&self) -> Value {
        let hooks: Vec<_> = self.hooks.iter().map(|h| {
            let titles: Vec<_> = h.items.iter().map(|item| &item.title).collect();
            let mut value = json!({"hook": h.hook, "status": h.status, "titles": titles, "tokens": h.tokens});
            if let Some(reason) = h.reason.as_ref().filter(|s| !s.is_empty()) {
                value["reason"] = json!(reason);
            }
            if let Some(degraded) = h.degraded.as_ref().filter(|s| !s.is_empty()) {
                value["degraded"] = json!(degraded);
            }
            value
        }).collect();
        json!({
            "id": self.id, "event": self.event, "role": self.role, "channel": self.channel,
            "model": self.model, "cli": self.cli, "tokens": self.tokens, "latencyMs": self.latency_ms,
            "knowledgeToolCalls": self.knowledge_tool_calls, "notesToolCalls": self.notes_tool_calls,
            "citedItems": self.cited_items, "usedItems": self.used_items, "outcome": self.outcome,
            "createdAt": self.created_at, "hooks": hooks,
        })
    }
}

fn rate(n: usize, of: usize) -> Value {
    json!({ "n": n, "of": of })
}

fn usage(rows: &[&Turn]) -> Value {
    let answered: Vec<_> = rows
        .iter()
        .copied()
        .filter(|turn| turn.answered())
        .collect();
    let injected: Vec<_> = answered
        .iter()
        .copied()
        .filter(|turn| turn.has_passages())
        .collect();
    let measured: Vec<_> = injected.iter().filter_map(|turn| turn.used_items).collect();
    json!({
        "turns": answered.len(),
        "unanswered": rows.len() - answered.len(),
        "injected": rate(injected.len(), answered.len()),
        "searched": rate(answered.iter().filter(|t| t.searched()).count(), answered.len()),
        "cited": rate(injected.iter().filter(|t| t.cited_items.unwrap_or(0) > 0).count(), injected.len()),
        "used": rate(measured.iter().filter(|n| **n > 0).count(), measured.len()),
    })
}

fn round_mean(values: impl Iterator<Item = f64>, precision: f64) -> Option<f64> {
    let (sum, count) = values.fold((0.0, 0_u32), |(sum, count), value| (sum + value, count + 1));
    (count > 0).then(|| (sum / f64::from(count) * precision).round() / precision)
}

fn hook_stats(id: &str, first: &Hook, hooks: &[&Hook]) -> Value {
    let injected: Vec<_> = hooks.iter().filter(|h| h.status == "injected").collect();
    let qualified = |name| {
        injected
            .iter()
            .flat_map(|h| &h.items)
            .filter_map(|i| i.qualified_by.as_ref())
            .flatten()
            .filter(|q| q.as_str() == name)
            .count()
    };
    let abstained = hooks.iter().filter(|h| h.status == "abstained").count();
    let skipped = hooks.iter().filter(|h| h.status == "skipped").count();
    let top = hooks.iter().filter_map(|h| {
        h.items
            .iter()
            .filter(|item| {
                item.qualified_by
                    .as_ref()
                    .is_none_or(|q| q.iter().any(|q| q == "similarity"))
            })
            .map(|item| item.score)
            .reduce(f64::max)
    });
    let reasons = |reason| {
        hooks
            .iter()
            .filter(|h| h.reason.as_deref() == Some(reason))
            .count()
    };
    json!({
        "id": id, "hook": first.hook, "kind": first.kind,
        "runs": hooks.len(), "injected": injected.len(), "abstained": abstained, "skipped": skipped,
        "errors": hooks.len() - injected.len() - abstained - skipped,
        "avgTokens": round_mean(injected.iter().map(|h| f64::from(h.tokens)), 1.0).unwrap_or(0.0),
        "avgLatencyMs": round_mean(hooks.iter().filter(|h| h.status != "skipped").map(|h| f64::from(h.latency_ms)), 1.0).unwrap_or(0.0),
        "avgTopScore": round_mean(top, 1000.0),
        "degraded": hooks.iter().filter(|h| h.degraded.as_ref().is_some_and(|s| !s.is_empty())).count(),
        "budgetSpent": reasons("budget_spent"), "commitFailed": reasons("commit_failed"),
        "qualified": { "similarity": qualified("similarity"), "coverage": qualified("coverage"), "identifier": qualified("identifier") },
    })
}

fn group<'a, K: Clone + Eq + std::hash::Hash, T>(
    items: impl Iterator<Item = &'a T>,
    key: impl Fn(&T) -> K,
) -> Vec<(K, Vec<&'a T>)> {
    let mut groups: Vec<(K, Vec<&T>)> = Vec::new();
    let mut indexes = HashMap::new();
    for item in items {
        let key = key(item);
        let index = *indexes.entry(key.clone()).or_insert_with(|| {
            groups.push((key, Vec::new()));
            groups.len() - 1
        });
        groups[index].1.push(item);
    }
    groups
}

async fn calibration(
    db: &PgPool,
    user: &str,
    hooks: &[(String, Vec<&Hook>)],
) -> Result<Vec<Value>, Failure> {
    if !hooks
        .iter()
        .flat_map(|(_, hs)| hs)
        .any(|h| h.kind == "recall" && h.bar.is_some())
    {
        return Ok(Vec::new());
    }
    let configs = list_hooks(db, user).await?;
    let mut warnings = Vec::new();
    for (id, runs) in hooks {
        let Some(hook) = configs
            .iter()
            .find(|h| h["id"] == *id && h["kind"] == "recall")
        else {
            continue;
        };
        let config = &hook["config"];
        let threshold = config["minSimilarity"].as_f64().unwrap_or(0.45);
        let bars: Vec<_> = runs
            .iter()
            .filter(|h| h.kind == "recall" && h.degraded.as_ref().is_none_or(String::is_empty))
            .filter_map(|h| h.bar.as_ref())
            .filter(|bar| bar.min_similarity.to_bits() == threshold.to_bits())
            .collect();
        let searched = bars.len();
        let found = bars.iter().filter(|bar| bar.cleared).count();
        if searched < 30 {
            continue;
        }
        let (verdict, meaning) = if found * 100 >= searched * 95 {
            (
                "injects_nearly_always",
                "Its minSimilarity may be too low for your embedding model, so passages that do not help cost tokens on every turn.",
            )
        } else if found * 100 <= searched * 5 {
            let purposes = config["purposes"].as_array().map_or_else(
                || PURPOSES.map(str::to_owned).to_vec(),
                |items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                },
            );
            let scope = KnowledgeScope::Personal {
                user_id: user.into(),
                workspace_id: None,
            };
            if !octipus_rag::has_readable_rows(
                db,
                &scope,
                &purposes,
                !config["includeProductDocs"].as_bool().unwrap_or(false),
            )
            .await
            .map_err(|err| Failure::internal(err.to_string()))?
            {
                continue;
            }
            (
                "injects_almost_never",
                "If your notes and documents cover what you ask, its minSimilarity is likely too high for your embedding model.",
            )
        } else {
            continue;
        };
        let Some(first) = runs.first() else { continue };
        let name = &first.hook;
        let builtin = hook["builtin"] == "knowledge-recall";
        let pct = (found * 100 + searched / 2) / searched;
        let check = if builtin {
            "Run the threshold sweep below with your own questions and apply the value it recommends.".to_owned()
        } else {
            format!(
                "Run the threshold sweep below with your own questions (it uses Knowledge recall's other settings) and set the value it recommends as {name}'s minSimilarity."
            )
        };
        warnings.push(json!({
            "id": id, "hook": name, "verdict": verdict, "found": rate(found, searched), "builtin": builtin,
            "message": format!("{name} found a passage that cleared its minSimilarity on {pct}% of the {searched} messages it searched. {meaning} {check}"),
        }));
    }
    Ok(warnings)
}

/// What is stored, and what keeps new facts from it in `workspace`.
async fn memory(state: &AppState, db: &PgPool, user: &str, workspace: Option<&str>) -> Value {
    let facts: i64 =
        match sqlx::query_scalar("SELECT count(*) FROM memories_active WHERE user_id = $1::uuid")
            .bind(user)
            .fetch_one(db)
            .await
        {
            Ok(facts) => facts,
            Err(err) => {
                tracing::warn!(%err, %user, "context hooks: memory status could not be read");
                return json!({"facts": 0, "missing": []});
            }
        };
    let registry = ModelRegistry::new(db.clone());
    let (background, embedding) = tokio::join!(
        background_model(db, user, workspace),
        registry.get_model_for_topic("embedding"),
    );
    let mut missing = Vec::new();
    // One the workspace sets but nobody can use is shown in its setup.
    if matches!(background, Ok(None) | Err(ResolveError::Db(_))) {
        missing.push("background_model");
    }
    if embedding.ok().flatten().is_none() {
        missing.push("embedding_model");
    }
    if let Some(native) = &state.native
        && let Some(settings) = native.settings().current().await
        && settings
            .service
            .get("memory.extractionCadence")
            .and_then(Value::as_str)
            == Some("off")
    {
        missing.push("extraction_off");
    }
    json!({ "facts": facts, "missing": missing })
}

pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    let params = super::super::notifications::query_map(query.as_deref());
    let raw = params.get("days").map_or("", String::as_str);
    if utf16_len(raw) > 4 {
        return Err(Failure::Validation("query".into()));
    }
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated());
    };
    let days = raw
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|d| !d.is_nan() && *d != 0.0)
        .unwrap_or(30.0)
        .clamp(1.0, 90.0);
    let db = state.db()?;
    let result: Vec<String> = sqlx::query_scalar(
        "SELECT json_build_object(
            'id', id, 'event', event, 'role', role, 'channel', channel, 'model', model, 'cli', cli,
            'hooks', hooks, 'tokens', tokens, 'latencyMs', latency_ms,
            'knowledgeToolCalls', knowledge_tool_calls, 'notesToolCalls', notes_tool_calls,
            'citedItems', cited_items, 'usedItems', used_items, 'outcome', outcome,
            'createdAt', to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
            'finished', finished_at IS NOT NULL)::text
         FROM context_turns
         WHERE user_id = $1::uuid AND created_at >= now() - $2::float8 * interval '1 day'
         ORDER BY created_at DESC LIMIT 5001",
    )
    .bind(user).bind(days).fetch_all(db).await?;
    let sampled = result.len() > MAX_ROWS;
    let turns = result
        .iter()
        .take(MAX_ROWS)
        .map(|row| {
            serde_json::from_str::<Turn>(row).map_err(|err| Failure::internal(err.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let hooks = group(turns.iter().flat_map(|t| &t.hooks), |h| {
        h.id.clone().unwrap_or_else(|| format!("name:{}", h.hook))
    });
    let by_hook: Vec<_> = hooks
        .iter()
        .filter_map(|(id, runs)| runs.first().map(|first| hook_stats(id, first, runs)))
        .collect();
    let finished: Vec<_> = turns.iter().filter(|t| t.finished).collect();
    let overall = usage(&finished);
    let searched_after = |status| {
        let rows: Vec<_> = finished
            .iter()
            .filter(|t| t.answered() && t.recall_status() == status)
            .collect();
        rate(rows.iter().filter(|t| t.searched()).count(), rows.len())
    };
    let mut models = group(finished.iter().copied().filter(|t| t.answered()), |t| {
        (t.model.as_deref().unwrap_or("unknown").to_owned(), t.cli)
    });
    models.sort_by_key(|(_, rows)| std::cmp::Reverse(rows.len()));
    let by_model: Vec<_> = models
        .into_iter()
        .map(|((model, cli), rows)| {
            let mut report = usage(&rows);
            report["model"] = json!(model);
            report["cli"] = json!(cli);
            report
        })
        .collect();
    let by_event: Vec<_> = EVENTS
        .into_iter()
        .filter_map(|event| {
            let rows: Vec<_> = finished
                .iter()
                .copied()
                .filter(|t| t.event == event)
                .collect();
            let mut report = usage(&rows);
            report["event"] = json!(event);
            (report["turns"].as_u64().unwrap_or(0) > 0).then_some(report)
        })
        .collect();
    Ok(Reply::ok(json!({
        "days": octipus_models::js::number(days), "turns": turns.len(), "sampled": sampled,
        "byHook": by_hook, "searched": overall["searched"], "unanswered": overall["unanswered"],
        "searchedAfterInjection": searched_after("injected"), "searchedAfterAbstain": searched_after("abstained"),
        "cited": overall["cited"], "used": overall["used"], "byModel": by_model, "byEvent": by_event,
        "calibration": calibration(db, user, &hooks).await?,
        "recent": turns.iter().take(25).map(Turn::recent).collect::<Vec<_>>(),
        "memory": memory(&state, db, user, principal.workspace_id()).await,
    })))
}
