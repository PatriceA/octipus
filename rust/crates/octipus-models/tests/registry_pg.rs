//! Differential test of `registry.rs` and `provider_settings.rs` against Node
//! (tests/registry-peer.ts) over tests/fixtures/registry-parity.json, on a
//! throwaway Postgres migrated with the repository's migrations:
//!
//! - the `cost_log` rows `logUsageWithCost` writes for the scripted turns
//!   (pricing lookup by exact name, ambiguous model id, install-only model id
//!   next to a personal row, provider filter, extension-free misses);
//! - the usage aggregates over seeded rows;
//! - `applyProviderSettings`, `resolveModelKey` (vault replaced by the
//!   fixture's map, sponsored turns included) and the providers' install key.
//!
//! Needs Docker and the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use octipus_models::registry::{
    KeyVault, ModelConfigRow, ModelRegistry, Sponsor, UsageCall, provider_api_key,
    resolve_model_key,
};
use octipus_models::{
    CachePolicy, Funding, ProviderSettings, Request, ToolSpec, UsageOptions,
    apply_provider_settings,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/registry-parity.json")
}

fn node(url: &str, args: &[&str]) -> Value {
    let peer = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/registry-peer.ts");
    let out = common::node_command(url, &peer)
        .arg(fixture_path())
        .args(args)
        .output()
        .expect("the repository's node_modules (tsx) is required");
    assert!(
        out.status.success(),
        "Node peer {args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

/// Numbers compared as doubles: Node prints `0`, serde `0.0`.
fn v(x: impl serde::Serialize) -> Value {
    f64s(serde_json::to_value(x).unwrap())
}

fn f64s(v: Value) -> Value {
    match v {
        Value::Number(n) => json!(n.as_f64().unwrap()),
        Value::Array(a) => Value::Array(a.into_iter().map(f64s).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, f64s(v))).collect()),
        v => v,
    }
}

fn fill(v: &Value, session: &str, owner: &str) -> Value {
    serde_json::from_str(
        &v.to_string()
            .replace("SESSION", session)
            .replace("OWNER", owner),
    )
    .unwrap()
}

async fn start() -> (common::Pg, PgPool) {
    let pg = common::Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let dir = common::repo_root().join(octipus_db::MIGRATIONS_DIR);
    let migrations = octipus_db::read_migrations(&dir).unwrap();
    let mut conn = pool.acquire().await.unwrap();
    octipus_db::migrate(&mut conn, &migrations).await.unwrap();
    drop(conn);
    (pg, pool)
}

async fn seed_rows(pool: &PgPool, fx: &Value, owner: &str) {
    for r in fx["rows"].as_array().unwrap() {
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, cost_per_input_token,
                cost_per_output_token, metadata, owner_user_id)
             VALUES ($1, $2, $3, $4::real, $5::real, $6::jsonb, $7::uuid)",
        )
        .bind(r["name"].as_str().unwrap().replace("OWNER", owner))
        .bind(r["provider"].as_str())
        .bind(r["model_id"].as_str())
        .bind(r["cost_in"].to_string())
        .bind(r["cost_out"].to_string())
        .bind(r["metadata"].to_string())
        .bind(r["owner"].as_bool().unwrap_or(false).then_some(owner))
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn logged(pool: &PgPool, user: &str) -> Vec<Value> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT json_build_object('agent', agent_id, 'model', model_name, 'in', input_tokens,
            'out', output_tokens, 'cached', cached_input_tokens, 'created', cache_creation_tokens,
            'cost', total_cost::text, 'type', request_type, 'metadata', metadata,
            'session', session_id, 'workspace', workspace_id, 'funding', funding)::text
         FROM cost_log WHERE user_id = $1::uuid ORDER BY created_at, agent_id",
    )
    .bind(user)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|r| f64s(serde_json::from_str(r).unwrap()))
        .collect()
}

fn usage_options(o: &Value, agent: String) -> UsageOptions {
    let s = |k: &str| o[k].as_str().map(str::to_owned);
    UsageOptions {
        session_id: s("sessionId"),
        agent_id: s("agentId").or(Some(agent)),
        request_type: s("requestType"),
        metadata: o["metadata"].as_object().cloned(),
        cached_input_tokens: o["cachedInputTokens"].as_u64(),
        cache_creation_tokens: o["cacheCreationTokens"].as_u64(),
        reported_cost: o.get("reportedCost").cloned(),
        usage_available: o["usageAvailable"].as_bool(),
        workspace_id: s("workspaceId"),
        funding: o["funding"].as_str().map(|f| match f {
            "sponsor" => Funding::Sponsor,
            "install" => Funding::Install,
            _ => Funding::Own,
        }),
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one database, three sections
async fn registry_matches_node() {
    let fx: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture_path()).unwrap()).unwrap();
    let (pg, pool) = start().await;
    let owner: String = sqlx::query_scalar(
        "INSERT INTO users (username) VALUES ('registry-owner') RETURNING id::text",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    seed_rows(&pool, &fx, &owner).await;
    let session = "6f1d1c0e-1111-4222-8333-944455556666";
    let (node_user, rust_user) = (
        "00000000-0000-0000-0000-00000000000a",
        "00000000-0000-0000-0000-00000000000b",
    );
    let registry = ModelRegistry::new(pool.clone());
    let mut diffs = Vec::new();

    // ── cost_log rows ──
    node(&pg.url, &["turns", node_user, &owner, session]);
    for (i, t) in fx["turns"].as_array().unwrap().iter().enumerate() {
        let t = fill(t, session, &owner);
        let o = &t["options"];
        let call = UsageCall {
            user_id: rust_user,
            model_name: t["model"].as_str().unwrap(),
            input_tokens: t["input"].as_u64().unwrap(),
            output_tokens: t["output"].as_u64().unwrap(),
            provider: o["provider"].as_str(),
            lookup_by_model_id: o["lookupByModelId"].as_bool().unwrap_or(false),
        };
        registry
            .log_usage_with_cost(&call, usage_options(o, i.to_string()))
            .await
            .unwrap();
    }
    let (n, r) = (
        logged(&pool, node_user).await,
        logged(&pool, rust_user).await,
    );
    assert_eq!(n.len(), fx["turns"].as_array().unwrap().len());
    assert_eq!(n.len(), r.len());
    for (i, (n, r)) in n.iter().zip(&r).enumerate() {
        if n != r {
            diffs.push(format!("turn {i}:\n  node {n}\n  rust {r}"));
        }
    }

    // ── usage aggregates ──
    sqlx::query("DELETE FROM cost_log")
        .execute(&pool)
        .await
        .unwrap();
    let stats_user = "00000000-0000-0000-0000-00000000000c";
    for (i, s) in fx["seeded"].as_array().unwrap().iter().enumerate() {
        sqlx::query(
            "INSERT INTO cost_log (user_id, session_id, model_name, input_tokens, output_tokens,
                cached_input_tokens, cache_creation_tokens, total_cost, metadata, created_at)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8::real, $9::jsonb,
                now() - make_interval(days => $10))",
        )
        .bind(stats_user)
        .bind((i % 2 == 0).then_some(session))
        .bind(s["model"].as_str())
        .bind(s["input"].as_i64())
        .bind(s["output"].as_i64())
        .bind(s["cached"].as_i64())
        .bind(s["creation"].as_i64())
        .bind(s["cost"].to_string())
        .bind(s["metadata"].to_string())
        .bind(i32::try_from(s["days_ago"].as_i64().unwrap()).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    }
    // Another user's row: in the global totals only.
    sqlx::query(
        "INSERT INTO cost_log (user_id, model_name, input_tokens, output_tokens, total_cost)
         VALUES ('00000000-0000-0000-0000-00000000000d', 'z', 1000, 1, 4.5)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let since = (chrono::Utc::now() - chrono::Duration::days(3))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let node_stats = f64s(node(&pg.url, &["stats", stats_user, session, &since]));
    let rust_stats = json!({
        "user": v(registry.get_user_stats(stats_user, None).await.unwrap()),
        "userSince": v(registry.get_user_stats(stats_user, Some(&since)).await.unwrap()),
        "byModel": v(registry.get_user_stats_by_model(stats_user, None).await.unwrap()),
        "byModelSince": v(registry.get_user_stats_by_model(stats_user, Some(&since)).await.unwrap()),
        "daily": v(registry.get_daily_usage(stats_user, 30).await.unwrap()),
        "daily3": v(registry.get_daily_usage(stats_user, 3).await.unwrap()),
        "session": v(registry.get_session_stats(session).await.unwrap()),
        "global": v(registry.get_global_stats(None).await.unwrap()),
        "globalSince": v(registry.get_global_stats(Some(&since)).await.unwrap()),
        "nobody": v(registry.get_user_stats("00000000-0000-0000-0000-00000000dead", None).await.unwrap()),
    });
    for (k, n) in node_stats.as_object().unwrap() {
        if &rust_stats[k] != n {
            diffs.push(format!("stats {k}:\n  node {n}\n  rust {}", rust_stats[k]));
        }
    }

    // ── provider settings and keys ──
    let node_pure = node(&pg.url, &["pure"]);
    let rust_pure = pure(&fx).await;
    for section in ["settings", "keys", "providerKeys"] {
        let (n, r) = (
            node_pure[section].as_array().unwrap(),
            rust_pure[section].as_array().unwrap(),
        );
        assert_eq!(n.len(), r.len(), "{section} count");
        for (i, (n, r)) in n.iter().zip(r).enumerate() {
            if n != r {
                diffs.push(format!("{section} {i}:\n  node {n}\n  rust {r}"));
            }
        }
    }

    pool.close().await;
    drop(pg);
    assert!(
        diffs.is_empty(),
        "{} diffs:\n{}",
        diffs.len(),
        diffs.join("\n")
    );
}

struct FixtureVault {
    entries: HashMap<String, String>,
    broken: Vec<String>,
}

impl KeyVault for FixtureVault {
    async fn get_by_name(&self, owner: &str, name: &str) -> Result<Option<String>, String> {
        if self.broken.iter().any(|b| b == name) {
            return Err(format!("vault unreadable: {name}"));
        }
        Ok(self.entries.get(&format!("{owner}/{name}")).cloned())
    }
}

fn row(r: &Value) -> ModelConfigRow {
    let s = |k: &str| r[k].as_str().map(str::to_owned);
    ModelConfigRow {
        id: String::new(),
        name: s("name").unwrap(),
        provider: s("provider").unwrap(),
        model_id: String::new(),
        endpoint: None,
        api_key_ref: s("apiKeyRef"),
        org_id: None,
        owner_user_id: s("ownerUserId"),
        max_tokens: 0,
        context_window: 0,
        supports_vision: false,
        supports_audio_input: false,
        supports_tools: true,
        supports_streaming: true,
        default_temperature: None,
        default_top_p: None,
        default_max_tokens: None,
        topics: None,
        priority: 0,
        topic_roles: json!({}),
        cost_per_input_token: 0.0,
        cost_per_output_token: 0.0,
        is_enabled: true,
        is_default: false,
        metadata: json!({}),
    }
}

fn tool(name: &str) -> ToolSpec {
    let parameters = match name {
        "strict" => {
            json!({ "type": "object", "properties": { "q": { "type": "string" } }, "required": ["q"], "additionalProperties": false })
        }
        "loose" => {
            json!({ "type": "object", "properties": { "q": { "type": "string" }, "n": { "type": "integer" } }, "required": ["q"] })
        }
        _ => json!({
            "type": "object",
            "properties": { "o": { "type": "object", "properties": { "a": { "type": ["string", "null"] } }, "required": ["a"], "additionalProperties": false } },
            "required": ["o"],
            "additionalProperties": false,
        }),
    };
    ToolSpec {
        name: name.into(),
        description: name.into(),
        parameters,
        strict: false,
    }
}

fn policy(p: Option<&str>) -> Option<CachePolicy> {
    match p? {
        "default" => Some(CachePolicy::Default),
        "off" => Some(CachePolicy::Off),
        "session" => Some(CachePolicy::Session),
        _ => None,
    }
}

async fn pure(fx: &Value) -> Value {
    let mut settings = Vec::new();
    for c in fx["settings"].as_array().unwrap() {
        let req = Request {
            model: c["model"].as_str().unwrap().into(),
            max_tokens: c["maxTokens"].as_u64().map(|m| u32::try_from(m).unwrap()),
            extra_body: c["extraBody"].as_object().cloned().unwrap_or_default(),
            cache_policy: policy(c["cachePolicy"].as_str()),
            session_id: c["sessionId"].as_str().map(str::to_owned),
            user_id: c["userId"].as_str().map(str::to_owned),
            tools: c["tools"]
                .as_array()
                .map(|t| t.iter().map(|n| tool(n.as_str().unwrap())).collect())
                .unwrap_or_default(),
            ..Request::default()
        };
        let s = ProviderSettings::from_metadata(&json!({ "providerSettings": c["settings"] }));
        let native = c["anthropicNative"].as_bool() != Some(false);
        settings.push(
            match apply_provider_settings(&req, c["provider"].as_str().unwrap(), s.as_ref(), native)
            {
                Ok(r) => json!({ "ok": {
                    "extraBody": Value::Object(r.extra_body),
                    "cachePolicy": match r.cache_policy {
                        None => Value::Null,
                        Some(CachePolicy::Default) => json!("default"),
                        Some(CachePolicy::Off) => json!("off"),
                        Some(CachePolicy::Session) => json!("session"),
                    },
                    "strict": r.tools.iter().map(|t| t.strict).collect::<Vec<_>>(),
                } }),
                Err(e) => json!({ "error": e }),
            },
        );
    }

    let vault = FixtureVault {
        entries: fx["vault"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect(),
        broken: fx["vaultBroken"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b.as_str().unwrap().to_owned())
            .collect(),
    };
    let answer = |r: Result<Option<String>, String>| match r {
        Ok(k) => json!({ "ok": k }),
        Err(e) => json!({ "error": e }),
    };
    let mut keys = Vec::new();
    for c in fx["keys"].as_array().unwrap() {
        let sponsor = c["sponsor"].as_object().map(|s| Sponsor {
            user_id: s["userId"].as_str().unwrap().into(),
            models: s["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m.as_str().unwrap().into())
                .collect(),
        });
        let r = resolve_model_key(
            &vault,
            &row(&c["row"]),
            c["requester"].as_str(),
            sponsor.as_ref(),
        )
        .await
        .map_err(|e| e.to_string());
        keys.push(answer(r));
    }

    let mut provider_keys = Vec::new();
    for c in fx["providerKeys"].as_array().unwrap() {
        let env: Map<String, Value> = c["env"].as_object().cloned().unwrap_or_default();
        let k = provider_api_key(&vault, c["provider"].as_str().unwrap(), None, |name| {
            env.get(name).and_then(Value::as_str).map(str::to_owned)
        })
        .await;
        provider_keys.push(answer(Ok(k)));
    }
    json!({ "settings": settings, "keys": keys, "providerKeys": provider_keys })
}
