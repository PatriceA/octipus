//! `resolve.rs` and the registry's visibility queries against Node's saved
//! answers (`node-answers/resolve.json`) on a throwaway Postgres migrated with
//! the repository's migrations.
//!
//! Seeds admins, install-access members (allowed, refused, inactive), a
//! sponsor, two orgs, install rows (system-wide, org-scoped, disabled,
//! default, backup, legacy `topics`, shared and unshared CLI rows, an adapter
//! without a space mode) and personal rows with bindings, then compares
//! every case of the matrix: by topic (backup, default fallback, space,
//! commenter, sponsor), by name and model id, `getModelVisibleTo`,
//! `getModelByModelIdVisibleTo`, `getModelsForUser` and `isRegisteredModel`.
//!
//! Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::HashMap;

use octipus_models::registry::{ModelConfigRow, ModelRegistry, Sponsor};
use octipus_models::resolve::{
    Requester, SpaceRole, is_registered_model, resolve_by_name, resolve_by_topic,
};
use octipus_models::workspace::ResolveError;
use serde_json::{Value, json};
use sqlx::PgPool;

/// Model ids whose CLI adapter has a shared-space mode in Node's
/// `CLI_SPACE_MODES` (Claude Code, Codex CLI); `cli/vibe` has none.
fn cli_space_mode(model_id: &str) -> bool {
    model_id.starts_with("cli/claude") || model_id.starts_with("cli/codex")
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

async fn id(pool: &PgPool, sql: &str) -> String {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(name, provider, model_id, org, owner, enabled, default, topic_roles, topics, metadata)`.
type Seed = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    bool,
    bool,
    Value,
    Vec<&'static str>,
    Value,
);

fn seeds() -> Vec<Seed> {
    let shared = json!({"cliAgent": {"sharedUse": true}});
    let none = json!({});
    vec![
        (
            "install-build",
            "openai",
            "gpt-build",
            None,
            None,
            true,
            false,
            json!({"build": "primary", "everyday": "primary"}),
            vec![],
            none.clone(),
        ),
        (
            "install-build-backup",
            "openai",
            "gpt-backup",
            None,
            None,
            true,
            false,
            json!({"build": "backup", "research": "backup"}),
            vec![],
            none.clone(),
        ),
        (
            "install-default",
            "openai",
            "gpt-default",
            None,
            None,
            true,
            true,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "install-vision",
            "openai",
            "gpt-vision",
            None,
            None,
            true,
            false,
            json!({"vision": "primary"}),
            vec![],
            none.clone(),
        ),
        (
            "install-legacy-ocr",
            "openai",
            "gpt-ocr",
            None,
            None,
            true,
            false,
            json!({}),
            vec!["ocr"],
            none.clone(),
        ),
        (
            "install-off",
            "openai",
            "gpt-off",
            None,
            None,
            false,
            false,
            json!({"background": "primary"}),
            vec![],
            none.clone(),
        ),
        (
            "org-a-model",
            "openai",
            "gpt-oa",
            Some("A"),
            None,
            true,
            false,
            json!({"research": "primary"}),
            vec![],
            none.clone(),
        ),
        (
            "org-b-model",
            "openai",
            "gpt-ob",
            Some("B"),
            None,
            true,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "dup-install",
            "openai",
            "dup-id",
            None,
            None,
            true,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "cli-shared",
            "cli",
            "cli/claude-code",
            None,
            None,
            true,
            false,
            json!({"verify": "primary"}),
            vec![],
            shared.clone(),
        ),
        (
            "cli-unshared",
            "cli",
            "cli/codex",
            None,
            None,
            true,
            false,
            json!({"verify": "backup", "background": "primary"}),
            vec![],
            none.clone(),
        ),
        (
            "cli-vibe",
            "cli",
            "cli/vibe",
            None,
            None,
            true,
            false,
            json!({}),
            vec![],
            shared,
        ),
        (
            "u/member/mine",
            "openai",
            "gpt-mine",
            None,
            Some("member"),
            true,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "u/member/dup",
            "openai",
            "dup-id",
            None,
            Some("member"),
            true,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "u/member/cli",
            "cli",
            "cli/claude-code",
            None,
            Some("member"),
            true,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "u/member/off",
            "openai",
            "gpt-member-off",
            None,
            Some("member"),
            false,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "u/denied/aoff",
            "openai",
            "gpt-denied-off",
            None,
            Some("denied"),
            false,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "u/denied/own",
            "openai",
            "gpt-denied",
            None,
            Some("denied"),
            true,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "u/denied/cli",
            "cli",
            "cli/codex",
            None,
            Some("denied"),
            true,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "u/sponsor/s1",
            "openai",
            "gpt-s1",
            None,
            Some("sponsor"),
            true,
            false,
            json!({}),
            vec![],
            none.clone(),
        ),
        (
            "u/sponsor/cli",
            "cli",
            "cli/claude-code",
            None,
            Some("sponsor"),
            true,
            false,
            json!({}),
            vec![],
            none,
        ),
    ]
}

/// `(user, topic, model)` personal bindings.
const BINDINGS: [(&str, &str, &str); 6] = [
    ("member", "build", "u/member/mine"),
    ("member", "verify", "u/member/cli"),
    ("member", "research", "u/member/off"),
    ("denied", "research", "u/denied/own"),
    ("sponsor", "everyday", "u/sponsor/s1"),
    ("sponsor", "build", "u/sponsor/cli"),
];

async fn seed(pool: &PgPool) -> HashMap<&'static str, String> {
    let mut ids = HashMap::new();
    for (key, flags) in [
        ("admin", "is_admin => true"),
        ("member", "install_models => true"),
        ("denied", "install_models => false"),
        ("inactive", "is_active => false"),
        ("sponsor", "install_models => true"),
        ("sponsorDenied", "install_models => false"),
    ] {
        let (col, val) = flags.split_once(" => ").unwrap();
        let sql = format!(
            "INSERT INTO users (username, {col}) VALUES ('resolve-{key}', {val}) RETURNING id::text"
        );
        ids.insert(key, id(pool, &sql).await);
    }
    for org in ["A", "B"] {
        let sql = format!(
            "INSERT INTO organizations (slug, name) VALUES ('org-{org}', 'Org {org}') RETURNING id::text"
        );
        ids.insert(org, id(pool, &sql).await);
    }
    for (org, user) in [("A", "member"), ("A", "denied"), ("B", "admin")] {
        sqlx::query("INSERT INTO org_members (org_id, user_id) VALUES ($1::uuid, $2::uuid)")
            .bind(&ids[org])
            .bind(&ids[user])
            .execute(pool)
            .await
            .unwrap();
    }
    for (name, provider, model_id, org, owner, enabled, default, roles, topics, metadata) in seeds()
    {
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, org_id, owner_user_id, is_enabled,
                is_default, topic_roles, topics, metadata)
             VALUES ($1, $2, $3, $4::uuid, $5::uuid, $6, $7, $8::jsonb, $9, $10::jsonb)",
        )
        .bind(name)
        .bind(provider)
        .bind(model_id)
        .bind(org.map(|o| &ids[o]))
        .bind(owner.map(|o| &ids[o]))
        .bind(enabled)
        .bind(default)
        .bind(roles.to_string())
        .bind(topics)
        .bind(metadata.to_string())
        .execute(pool)
        .await
        .unwrap();
    }
    for (user, topic, model) in BINDINGS {
        sqlx::query(
            "INSERT INTO user_model_bindings (user_id, topic, model_name) VALUES ($1::uuid, $2, $3)",
        )
        .bind(&ids[user])
        .bind(topic)
        .bind(model)
        .execute(pool)
        .await
        .unwrap();
    }
    ids
}

/// The case matrix, user and sponsor keys replaced by their ids.
fn cases(ids: &HashMap<&'static str, String>) -> Vec<Value> {
    let user = |k: &str| ids.get(k).map_or_else(|| json!(k), |v| json!(v));
    let users = ["admin", "member", "denied", "inactive", "sponsor", "system"];
    let sponsors = [
        Value::Null,
        json!({"userId": ids["sponsor"], "models": ["u/sponsor/s1", "u/sponsor/cli"]}),
        json!({"userId": ids["sponsorDenied"], "models": []}),
        json!({"userId": ids["denied"], "models": ["u/denied/own", "u/denied/cli"]}),
    ];
    let spaces = [
        (false, Value::Null),
        (true, Value::Null),
        (true, json!("owner")),
        (true, json!("editor")),
        (true, json!("commenter")),
        (true, json!("viewer")),
        (true, json!("guest")),
    ];
    let topics = [
        "build",
        "coding",
        "everyday",
        "verify",
        "qa",
        "research",
        "background",
        "vision",
        "ocr",
        "image_generation",
        "transcription",
        "speech",
        "embedding",
        "decision",
        "",
        "BUILD",
        "nope",
    ];
    let mut names: Vec<&str> = seeds().iter().map(|s| s.0).collect();
    names.extend(seeds().iter().map(|s| s.2));
    names.extend(["unknown", "u/nobody/x"]);
    names.sort_unstable();
    names.dedup();

    let mut out = Vec::new();
    for u in users.iter().map(|u| user(u)).chain([Value::Null]) {
        for sponsor in &sponsors {
            for (in_space, role) in &spaces {
                for topic in topics {
                    for (backup, fallback) in
                        [(false, false), (true, false), (false, true), (true, true)]
                    {
                        out.push(json!({"op": "topic", "userId": u, "topic": topic, "backup": backup,
                            "fallbackToDefault": fallback, "inSpace": in_space, "spaceRole": role, "sponsor": sponsor}));
                    }
                }
                if u.is_null() {
                    continue;
                }
                for name in &names {
                    out.push(
                        json!({"op": "name", "userId": u, "name": name, "inSpace": in_space,
                        "spaceRole": role, "sponsor": sponsor}),
                    );
                }
            }
        }
        if u.is_null() {
            continue;
        }
        out.push(json!({"op": "forUser", "userId": u}));
        for name in &names {
            for op in ["visible", "visibleById", "registered"] {
                out.push(json!({"op": op, "userId": u, "name": name}));
            }
        }
    }
    out
}

async fn rust(registry: &ModelRegistry, c: &Value) -> Value {
    let s = |k: &str| c[k].as_str();
    let sponsor = c["sponsor"].as_object().map(|o| Sponsor {
        user_id: o["userId"].as_str().unwrap().to_owned(),
        models: o["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m.as_str().unwrap().to_owned())
            .collect(),
    });
    let who = Requester {
        user_id: s("userId"),
        in_space: c["inSpace"].as_bool().unwrap_or(false),
        space_role: s("spaceRole").map(|r| SpaceRole::parse(r).unwrap()),
        sponsor: sponsor.as_ref(),
        workspace: None,
        role: None,
    };
    let name = |r: Result<Option<ModelConfigRow>, _>| match r {
        Ok(row) => json!(row.map(|r| r.name)),
        Err(_) => json!("error"),
    };
    let (user, arg) = (
        s("userId").unwrap_or_default(),
        s("name").unwrap_or_default(),
    );
    match s("op").unwrap() {
        "topic" => name(
            resolve_by_topic(
                registry,
                &cli_space_mode,
                who,
                s("topic").unwrap(),
                c["backup"].as_bool().unwrap(),
                c["fallbackToDefault"].as_bool().unwrap(),
            )
            .await
            .map_err(|e| match e {
                ResolveError::Db(e) => e,
                e @ ResolveError::Workspace(_) => panic!("{e}"),
            }),
        ),
        "name" => name(resolve_by_name(registry, &cli_space_mode, who, user, arg).await),
        "visible" => name(registry.get_model_visible_to(arg, user).await),
        "visibleById" => name(registry.get_model_by_model_id_visible_to(arg, user).await),
        "forUser" => match registry.get_models_for_user(user).await {
            Ok(rows) => json!(rows.into_iter().map(|r| r.name).collect::<Vec<_>>()),
            Err(_) => json!("error"),
        },
        "registered" => match is_registered_model(registry, arg, user).await {
            Ok(b) => json!(b),
            Err(_) => json!("error"),
        },
        op => panic!("unknown op {op}"),
    }
}

/// Node's saved answers. Many callers get the same answers, so `who` names
/// the table each one shares: for `topic` the row per topic (plain, backup,
/// default fallback, both), for `name` the row per asked name.
struct Node(Value);

impl Node {
    fn load() -> Self {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/node-answers/resolve.json"
        );
        Self(serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap())
    }

    /// The answer to case `c`, its ids replaced by the users' names.
    fn answer(&self, c: &Value) -> Value {
        let s = |v: &Value, or: &str| v.as_str().unwrap_or(or).to_owned();
        let (op, user) = (s(&c["op"], ""), s(&c["userId"], "none"));
        let found = match op.as_str() {
            "topic" | "name" => {
                let sponsor = s(&c["sponsor"]["userId"], "none");
                let space = if c["inSpace"] == true {
                    s(&c["spaceRole"], "yes")
                } else {
                    "no".to_owned()
                };
                let who = format!("{op}: user {user}, sponsor {sponsor}, space {space}");
                let table = self.0["who"][&who].as_str();
                let table = &self.0[table.unwrap_or_else(|| panic!("no saved answers: {who}"))];
                if op == "topic" {
                    let nth = usize::from(c["backup"] == true)
                        + 2 * usize::from(c["fallbackToDefault"] == true);
                    table[s(&c["topic"], "")].get(nth)
                } else {
                    table.get(s(&c["name"], ""))
                }
            }
            "forUser" => self.0.get(format!("forUser: {user}")),
            _ => self.0[format!("{op}: {user}")].get(s(&c["name"], "")),
        };
        found
            .unwrap_or_else(|| panic!("no saved answer: {c}"))
            .clone()
    }
}

#[tokio::test]
async fn resolve_matches_node() {
    let (pg, pool) = start().await;
    let ids = seed(&pool).await;
    let cases = cases(&ids);
    let registry = ModelRegistry::new(pool.clone());
    let names: HashMap<&str, &str> = ids.iter().map(|(k, v)| (v.as_str(), *k)).collect();
    let mut diffs = Vec::new();
    let mut resolved = 0;
    let node = Node::load();
    for c in &cases {
        let readable = names
            .iter()
            .fold(c.to_string(), |s, (id, k)| s.replace(id, k));
        let want = node.answer(&serde_json::from_str(&readable).unwrap());
        let got = names
            .iter()
            .fold(rust(&registry, c).await.to_string(), |s, (id, k)| {
                s.replace(id, k)
            });
        let got: Value = serde_json::from_str(&got).unwrap();
        if want.is_string() && want != "error" {
            resolved += 1;
        }
        if got != want {
            diffs.push(format!("{readable}\n  node {want}\n  rust {got}"));
        }
    }
    pool.close().await;
    drop(pg);
    assert!(
        diffs.is_empty(),
        "{} of {} cases differ:\n{}",
        diffs.len(),
        cases.len(),
        diffs.join("\n")
    );
    // The matrix must exercise real resolutions, not only refusals.
    assert!(resolved > 500, "only {resolved} cases resolved a row");
    eprintln!(
        "{} cases equal to Node, {resolved} resolved a row",
        cases.len()
    );
}
