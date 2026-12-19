//! System-data seeds: the port of `seedPresetTemplates`, `seedSkills`,
//! `seedSkillTopicAssignments` and `seedRoles` (src/db/seed-*.ts), in the
//! order and with the idempotent rules Node's boot applies (src/index.ts).
//!
//! The shipped data is `contract/seeds.json`, captured from the Node code by
//! `contract/scripts/seeds.ts`. A database seeded by either side and then
//! re-seeded by the other ends in the same state (conformance `npm run seeds`).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};

const SEEDS_JSON: &str = include_str!("../../../../contract/seeds.json");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Seeds {
    presets: Vec<Preset>,
    skills: Vec<Skill>,
    skill_topic_assignments: Assignments,
    roles: Vec<BuiltinRole>,
    retired_tool_ids: Retired,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Preset {
    name: String,
    description: String,
    parameters: Option<Vec<Value>>,
    steps: Vec<Value>,
}

#[derive(Deserialize)]
struct Skill {
    /// The row a first boot inserts, without timestamps.
    row: Value,
    /// The seven fields a later boot re-applies (`shippedFields`).
    shipped: Value,
}

#[derive(Deserialize)]
struct Assignments {
    defaults: Vec<Assignment>,
    retired: Vec<Assignment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Assignment {
    skill_id: String,
    topic: String,
    #[serde(default = "yes")]
    is_active: bool,
}

const fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuiltinRole {
    role: String,
    tool_ids: Option<Vec<String>>,
    core_tool_ids: Option<Vec<String>>,
    critical_rules: Option<Vec<String>>,
    read_only: Option<bool>,
    description: Option<String>,
    default_topic: String,
    system_prompt_template: String,
}

#[derive(Deserialize)]
struct Retired {
    ids: Vec<String>,
    prefixes: Vec<String>,
}

impl Retired {
    /// `isRetiredToolId`. A non-string id is never retired.
    fn is_retired(&self, id: &Value) -> bool {
        id.as_str().is_some_and(|id| {
            self.ids.iter().any(|r| r == id)
                || self.prefixes.iter().any(|p| id.starts_with(p.as_str()))
        })
    }
}

/// A seed step failed.
#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    /// `contract/seeds.json` does not match the expected shape.
    #[error("seed data is malformed: {0}")]
    Data(#[from] serde_json::Error),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// The seed steps, in Node's boot order.
const STEPS: [&str; 4] = [
    "preset-templates",
    "skills",
    "skill-topic-assignments",
    "roles",
];

/// The same connection failure again, for the next step's report
/// (`sqlx::Error` is not `Clone`).
fn again(err: &sqlx::Error) -> sqlx::Error {
    match err {
        sqlx::Error::PoolClosed => sqlx::Error::PoolClosed,
        sqlx::Error::PoolTimedOut => sqlx::Error::PoolTimedOut,
        other => sqlx::Error::Protocol(other.to_string()),
    }
}

/// Run every seed in Node's boot order. Like Node's `seedStep`, a failing
/// step is logged and does not stop the others; the failures are returned.
pub async fn seed(db: &PgPool) -> Vec<(&'static str, SeedError)> {
    // One connection, as Node's sequential seed: rows inserted from rotating
    // pool connections land on alternating pages (each backend keeps its own
    // insert target block), and every unordered read then lists them in that
    // order instead of Node's.
    let mut conn = match db.acquire().await {
        Ok(conn) => conn,
        // No connection, so no step ran: each reports it, as Node's
        // `seedStep` would for every step against a dead database.
        Err(err) => {
            tracing::error!(error = %err, "System-data seed failed — no database connection");
            return STEPS.iter().map(|s| (*s, again(&err).into())).collect();
        }
    };
    let db = &mut *conn;
    let seeds = match serde_json::from_str::<Seeds>(SEEDS_JSON) {
        Ok(seeds) => seeds,
        Err(err) => return vec![("data", err.into())],
    };
    let mut failed = Vec::new();
    for (step, result) in [
        (
            "preset-templates",
            seed_presets(&mut *db, &seeds.presets).await,
        ),
        ("skills", seed_skills(&mut *db, &seeds.skills).await),
        (
            "skill-topic-assignments",
            seed_assignments(&mut *db, &seeds.skill_topic_assignments).await,
        ),
        (
            "roles",
            seed_roles(&mut *db, &seeds.roles, &seeds.retired_tool_ids).await,
        ),
    ] {
        if let Err(err) = result {
            tracing::error!(step, error = %err, "System-data seed failed — continuing");
            failed.push((step, err));
        }
    }
    failed
}

// ---------------------------------------------------------------- presets

/// JS truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `JSON.stringify(canonical(value))`: keys sorted by UTF-16 code unit,
/// arrays in order, numbers as JavaScript prints them.
fn canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                canonical_json(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_json(item, out);
            }
            out.push(']');
        }
        // ponytail: JS prints an integral double without `.0`; other floats
        // use serde's shortest form, which matches JS except for exponent
        // edge cases (>= 1e21, < 1e-6). Steps hold no such numbers.
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 1e21 => {
                let _ = write!(out, "{f:.0}");
            }
            _ => out.push_str(&n.to_string()),
        },
        other => out.push_str(&other.to_string()),
    }
}

/// `stepsHash`.
fn steps_hash(steps: &[Value]) -> String {
    let mut json = String::new();
    canonical_json(&Value::Array(steps.to_vec()), &mut json);
    Sha256::digest(json.as_bytes())
        .iter()
        .fold(String::new(), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

#[derive(Debug, PartialEq)]
enum Reconcile {
    Noop,
    Adopt(String),
    Refresh(String),
    Backfill(Vec<Value>),
}

/// `planPresetReconcile`.
fn plan_reconcile(
    stored: &[Value],
    stored_shipped_hash: Option<&str>,
    shipped: &[Value],
) -> Reconcile {
    let stored_hash = steps_hash(stored);
    let shipped_hash = steps_hash(shipped);
    if stored_hash == shipped_hash {
        return if stored_shipped_hash == Some(shipped_hash.as_str()) {
            Reconcile::Noop
        } else {
            Reconcile::Adopt(shipped_hash)
        };
    }
    if stored_shipped_hash.is_some_and(|h| !h.is_empty() && h == stored_hash) {
        return Reconcile::Refresh(shipped_hash);
    }
    match backfill(stored, shipped) {
        Some(steps) => Reconcile::Backfill(steps),
        None => Reconcile::Noop,
    }
}

/// `planProducesArtifactsBackfill`: add the gating flags a stored step lacks
/// (key absent; an explicit value, `false` or `null` included, is kept).
/// `None` when nothing changed.
fn backfill(stored: &[Value], shipped: &[Value]) -> Option<Vec<Value>> {
    let name = |s: &Value| s.get("name").cloned();
    let flagged = |flag: &str| -> HashSet<Option<String>> {
        shipped
            .iter()
            .filter(|s| truthy(s.get(flag)))
            .map(|s| name(s).map(|n| n.to_string()))
            .collect()
    };
    let flags = [
        "producesArtifacts",
        "runsCommands",
        "readOnly",
        "mechanical",
        "hostServices",
    ];
    let sets: Vec<(&str, HashSet<Option<String>>)> =
        flags.iter().map(|f| (*f, flagged(f))).collect();
    let auditors: HashMap<Option<String>, &Value> = shipped
        .iter()
        .filter(|s| s.get("stageType").and_then(Value::as_str) == Some("qa_validation"))
        .map(|s| (name(s).map(|n| n.to_string()), s))
        .collect();
    let mut changed = false;
    let steps = stored
        .iter()
        .map(|step| {
            // ponytail: a non-object step is kept as is (JS would spread it).
            let Some(obj) = step.as_object() else {
                return step.clone();
            };
            let key = name(step).map(|n| n.to_string());
            let mut next: Map<String, Value> = obj.clone();
            for (flag, set) in &sets {
                if !next.contains_key(*flag) && set.contains(&key) {
                    next.insert((*flag).to_owned(), Value::Bool(true));
                    changed = true;
                }
            }
            let auditor = auditors.get(&key);
            if let Some(auditor) = auditor
                && !next.contains_key("stageType")
            {
                changed = true;
                next.insert("stageType".into(), "qa_validation".into());
                if let Some(target) = auditor.get("retryTargetStage")
                    && !next.contains_key("retryTargetStage")
                {
                    next.insert("retryTargetStage".into(), target.clone());
                }
            }
            if let Some(cmd) = auditor.and_then(|a| a.get("verifyCommand"))
                && !next.contains_key("verifyCommand")
            {
                changed = true;
                next.insert("verifyCommand".into(), cmd.clone());
            }
            Value::Object(next)
        })
        .collect();
    changed.then_some(steps)
}

fn json_array(text: Option<String>) -> Result<Vec<Value>, serde_json::Error> {
    match text {
        Some(t) => Ok(serde_json::from_str::<Option<Vec<Value>>>(&t)?.unwrap_or_default()),
        None => Ok(Vec::new()),
    }
}

async fn seed_presets(db: &mut PgConnection, presets: &[Preset]) -> Result<(), SeedError> {
    for preset in presets {
        let row: Option<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id::text, steps::text, parameters::text, shipped_hash
             FROM pipeline_templates WHERE name = $1 LIMIT 1",
        )
        .bind(&preset.name)
        .fetch_optional(&mut *db)
        .await?;
        let Some((id, steps, parameters, shipped_hash)) = row else {
            sqlx::query(
                "INSERT INTO pipeline_templates (name, description, is_preset, user_id, steps, parameters, shipped_hash)
                 VALUES ($1, $2, true, NULL, $3::jsonb, COALESCE($4::jsonb, '[]'::jsonb), $5)",
            )
            .bind(&preset.name)
            .bind(&preset.description)
            .bind(Value::Array(preset.steps.clone()).to_string())
            .bind(preset.parameters.as_ref().map(|p| Value::Array(p.clone()).to_string()))
            .bind(steps_hash(&preset.steps))
            .execute(&mut *db)
            .await?;
            tracing::info!(template = preset.name, "Seeded preset pipeline template");
            continue;
        };
        reconcile_preset(
            &mut *db,
            preset,
            &id,
            &steps,
            parameters,
            shipped_hash.as_deref(),
        )
        .await?;
    }
    Ok(())
}

/// `reconcilePreset`.
async fn reconcile_preset(
    db: &mut PgConnection,
    preset: &Preset,
    id: &str,
    steps: &str,
    parameters: Option<String>,
    shipped_hash: Option<&str>,
) -> Result<(), SeedError> {
    if let Some(shipped) = preset.parameters.as_ref().filter(|p| !p.is_empty()) {
        let mut existing = json_array(parameters)?;
        let known: Vec<Option<Value>> = existing.iter().map(|p| p.get("key").cloned()).collect();
        let missing: Vec<Value> = shipped
            .iter()
            .filter(|p| !known.contains(&p.get("key").cloned()))
            .cloned()
            .collect();
        if !missing.is_empty() {
            existing.extend(missing);
            sqlx::query("UPDATE pipeline_templates SET parameters = $2::jsonb, updated_at = now() WHERE id = $1::uuid")
                .bind(id)
                .bind(Value::Array(existing).to_string())
                .execute(&mut *db)
                .await?;
            tracing::info!(
                template = preset.name,
                "Added new recipe parameters to a preset"
            );
        }
    }
    let stored = json_array(Some(steps.to_owned()))?;
    let (sql, steps, hash) = match plan_reconcile(&stored, shipped_hash, &preset.steps) {
        Reconcile::Noop => return Ok(()),
        Reconcile::Adopt(hash) => (
            "UPDATE pipeline_templates SET shipped_hash = $3 WHERE id = $1::uuid",
            None,
            Some(hash),
        ),
        Reconcile::Refresh(hash) => (
            "UPDATE pipeline_templates SET steps = $2::jsonb, shipped_hash = $3, updated_at = now() WHERE id = $1::uuid",
            Some(preset.steps.clone()),
            Some(hash),
        ),
        Reconcile::Backfill(steps) => (
            "UPDATE pipeline_templates SET steps = $2::jsonb, updated_at = now() WHERE id = $1::uuid",
            Some(steps),
            None,
        ),
    };
    sqlx::query(sql)
        .bind(id)
        .bind(steps.map(|s| Value::Array(s).to_string()))
        .bind(hash)
        .execute(&mut *db)
        .await?;
    Ok(())
}

// ----------------------------------------------------------------- skills

async fn seed_skills(db: &mut PgConnection, skills: &[Skill]) -> Result<(), SeedError> {
    let ids: Vec<&str> = skills
        .iter()
        .filter_map(|s| s.row.get("id")?.as_str())
        .collect();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, jsonb_build_object('category', category, 'content', coalesce(content, ''),
           'description', description, 'principles', principles, 'bestPractices', best_practices,
           'antiPatterns', anti_patterns, 'frameworks', frameworks)::text
         FROM skills WHERE id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *db)
    .await?;
    let stored: HashMap<String, Value> = rows
        .into_iter()
        .map(|(id, fields)| Ok((id, serde_json::from_str(&fields)?)))
        .collect::<Result<_, serde_json::Error>>()?;
    for skill in skills {
        let id = skill
            .row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match stored.get(id) {
            Some(current) if *current == skill.shipped => {}
            Some(_) => {
                sqlx::query(
                    "UPDATE skills SET category = s->>'category', content = s->>'content',
                       description = s->>'description', principles = s->'principles',
                       best_practices = s->'bestPractices', anti_patterns = s->'antiPatterns',
                       frameworks = s->'frameworks', updated_at = now()
                     FROM (SELECT $2::jsonb AS s) shipped WHERE id = $1",
                )
                .bind(id)
                .bind(skill.shipped.to_string())
                .execute(&mut *db)
                .await?;
            }
            None => {
                sqlx::query(
                    "INSERT INTO skills SELECT * FROM jsonb_populate_record(NULL::skills,
                       $1::jsonb || jsonb_build_object('created_at', now(), 'updated_at', now()))",
                )
                .bind(skill.row.to_string())
                .execute(&mut *db)
                .await?;
                tracing::info!(skill = id, "Seeded skill");
            }
        }
    }
    Ok(())
}

async fn seed_assignments(
    db: &mut PgConnection,
    assignments: &Assignments,
) -> Result<(), SeedError> {
    for retired in &assignments.retired {
        sqlx::query("DELETE FROM skill_topic_assignments WHERE skill_id = $1 AND topic = $2")
            .bind(&retired.skill_id)
            .bind(&retired.topic)
            .execute(&mut *db)
            .await?;
    }
    for a in &assignments.defaults {
        sqlx::query(
            "INSERT INTO skill_topic_assignments (skill_id, topic, is_active)
             SELECT $1, $2, $3 WHERE NOT EXISTS
               (SELECT 1 FROM skill_topic_assignments WHERE skill_id = $1 AND topic = $2)",
        )
        .bind(&a.skill_id)
        .bind(&a.topic)
        .bind(a.is_active)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

// ------------------------------------------------------------------ roles

struct RoleRow {
    customized: bool,
    is_system: bool,
    tool_ids: String,
    system_prompt_template: String,
    core_tool_ids: Option<String>,
    critical_rules: Option<String>,
    read_only: bool,
    description: Option<String>,
    default_topic: String,
}

/// The fields `seedRoles` writes to an existing row; `None` = unchanged.
#[derive(Default, Debug, PartialEq)]
struct RoleUpdate {
    tool_ids: Option<Vec<Value>>,
    system_prompt_template: Option<String>,
    core_tool_ids: Option<Vec<String>>,
    critical_rules: Option<Vec<String>>,
    read_only: Option<bool>,
    #[allow(clippy::option_option)] // Some(None): set NULL
    description: Option<Option<String>>,
    default_topic: Option<String>,
}

/// `Array.prototype.join(sep)` over JSON values.
fn join(items: &[Value], sep: &str) -> String {
    items
        .iter()
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(sep)
}

/// The update rules of `seedRoles` for an existing row.
fn plan_role(
    existing: &RoleRow,
    config: &BuiltinRole,
    retired: &Retired,
) -> Result<RoleUpdate, serde_json::Error> {
    let mut update = RoleUpdate::default();
    if !existing.customized {
        let stored = json_array(Some(existing.tool_ids.clone()))?;
        let mut kept: Vec<Value> = Vec::new();
        for id in stored.iter().filter(|id| !retired.is_retired(id)) {
            if !kept.contains(id) {
                kept.push(id.clone());
            }
        }
        let new_tools: Vec<Value> = config
            .tool_ids
            .iter()
            .flatten()
            .map(|id| Value::String(id.clone()))
            .filter(|id| !kept.contains(id))
            .collect();
        if !new_tools.is_empty() || kept.len() != stored.len() {
            kept.extend(new_tools);
            update.tool_ids = Some(kept);
        }
        if existing.is_system {
            if config.system_prompt_template != existing.system_prompt_template {
                update.system_prompt_template = Some(config.system_prompt_template.clone());
            }
            let as_values = |v: &Option<Vec<String>>| -> Vec<Value> {
                v.iter()
                    .flatten()
                    .map(|s| Value::String(s.clone()))
                    .collect()
            };
            let core = json_array(existing.core_tool_ids.clone())?;
            if join(&core, ",") != join(&as_values(&config.core_tool_ids), ",") {
                update.core_tool_ids = Some(config.core_tool_ids.clone().unwrap_or_default());
            }
            let rules = json_array(existing.critical_rules.clone())?;
            if join(&rules, "\0") != join(&as_values(&config.critical_rules), "\0") {
                update.critical_rules = Some(config.critical_rules.clone().unwrap_or_default());
            }
            let read_only = config.read_only.unwrap_or(false);
            if existing.read_only != read_only {
                update.read_only = Some(read_only);
            }
            if existing.description.as_deref().unwrap_or("")
                != config.description.as_deref().unwrap_or("")
            {
                update.description = Some(config.description.clone());
            }
        }
    }
    // Not gated on `customized`: a system role's lane follows the code.
    if existing.is_system && config.default_topic != existing.default_topic {
        update.default_topic = Some(config.default_topic.clone());
    }
    Ok(update)
}

fn json_text<T: serde::Serialize>(v: Option<&T>) -> Option<String> {
    v.map(|v| serde_json::to_value(v).unwrap_or(Value::Null).to_string())
}

async fn seed_roles(
    db: &mut PgConnection,
    roles: &[BuiltinRole],
    retired: &Retired,
) -> Result<(), SeedError> {
    for config in roles {
        type Row = (
            bool,
            bool,
            String,
            String,
            Option<String>,
            Option<String>,
            bool,
            Option<String>,
            String,
        );
        let existing: Option<Row> = sqlx::query_as(
            "SELECT customized, is_system, tool_ids::text, system_prompt_template, core_tool_ids::text,
               critical_rules::text, read_only, description, default_topic
             FROM roles WHERE role = $1 LIMIT 1",
        )
        .bind(&config.role)
        .fetch_optional(&mut *db)
        .await?;
        let existing = existing.map(|r| RoleRow {
            customized: r.0,
            is_system: r.1,
            tool_ids: r.2,
            system_prompt_template: r.3,
            core_tool_ids: r.4,
            critical_rules: r.5,
            read_only: r.6,
            description: r.7,
            default_topic: r.8,
        });
        let Some(existing) = existing else {
            sqlx::query(
                "INSERT INTO roles (role, tool_ids, core_tool_ids, critical_rules, read_only, description,
                   default_topic, system_prompt_template, is_system)
                 VALUES ($1, COALESCE($2::jsonb, '[]'::jsonb), $3::jsonb, $4::jsonb, $5, $6, $7, $8, true)",
            )
            .bind(&config.role)
            .bind(json_text(config.tool_ids.as_ref()))
            .bind(json_text(Some(&config.core_tool_ids.clone().unwrap_or_default())))
            .bind(json_text(Some(&config.critical_rules.clone().unwrap_or_default())))
            .bind(config.read_only.unwrap_or(false))
            .bind(&config.description)
            .bind(&config.default_topic)
            .bind(&config.system_prompt_template)
            .execute(&mut *db)
            .await?;
            tracing::info!(role = config.role, "Seeded role to database");
            continue;
        };
        let u = plan_role(&existing, config, retired)?;
        if u == RoleUpdate::default() {
            continue;
        }
        sqlx::query(
            "UPDATE roles SET
               tool_ids = COALESCE($2::jsonb, tool_ids),
               system_prompt_template = COALESCE($3, system_prompt_template),
               core_tool_ids = COALESCE($4::jsonb, core_tool_ids),
               critical_rules = COALESCE($5::jsonb, critical_rules),
               read_only = COALESCE($6, read_only),
               description = CASE WHEN $7 THEN $8 ELSE description END,
               default_topic = COALESCE($9, default_topic)
             WHERE role = $1",
        )
        .bind(&config.role)
        .bind(json_text(u.tool_ids.as_ref()))
        .bind(u.system_prompt_template)
        .bind(json_text(u.core_tool_ids.as_ref()))
        .bind(json_text(u.critical_rules.as_ref()))
        .bind(u.read_only)
        .bind(u.description.is_some())
        .bind(u.description.flatten())
        .bind(u.default_topic)
        .execute(&mut *db)
        .await?;
        tracing::info!(role = config.role, "Updated role from code");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seeds() -> Seeds {
        serde_json::from_str(SEEDS_JSON).unwrap()
    }

    #[test]
    fn preset_hashes_equal_the_hashes_node_stored() {
        let raw: Value = serde_json::from_str(SEEDS_JSON).unwrap();
        let presets = raw["presets"].as_array().unwrap();
        assert!(!presets.is_empty());
        for p in presets {
            let steps = p["steps"].as_array().unwrap();
            assert_eq!(
                steps_hash(steps),
                p["shippedHash"].as_str().unwrap(),
                "{}",
                p["name"]
            );
        }
    }

    #[test]
    fn canonical_json_sorts_keys_and_prints_numbers_like_js() {
        let mut out = String::new();
        canonical_json(
            &serde_json::from_str(r#"{"b":[1.0,2.5,{"z":null,"a":"\u001f"}],"a":true}"#).unwrap(),
            &mut out,
        );
        assert_eq!(out, r#"{"a":true,"b":[1,2.5,{"a":"\u001f","z":null}]}"#);
    }

    #[test]
    fn canonical_json_uses_utf16_key_order_and_keeps_nested_array_order() {
        let mut out = String::new();
        canonical_json(
            &json!({"\u{e000}": [2, 1], "😀": {"z": false, "a": null}}),
            &mut out,
        );
        // UTF-16 puts the emoji's high surrogate before U+E000.
        assert_eq!(out, "{\"😀\":{\"a\":null,\"z\":false},\"\u{e000}\":[2,1]}");
    }

    #[test]
    fn backfill_keeps_explicit_null_false_and_unmatched_user_steps() {
        let shipped = vec![json!({
            "name": "verify", "producesArtifacts": true, "readOnly": true,
            "stageType": "qa_validation", "retryTargetStage": "build", "verifyCommand": "check"
        })];
        let stored = vec![
            json!({"name": "verify", "producesArtifacts": null, "readOnly": false,
                "stageType": null, "verifyCommand": ""}),
            json!({"name": "user-only", "prompt": "mine"}),
        ];
        assert_eq!(backfill(&stored, &shipped), None);
        assert_eq!(plan_reconcile(&stored, None, &shipped), Reconcile::Noop);
    }

    #[test]
    fn reconcile_covers_every_branch() {
        let shipped = vec![
            json!({"name": "build", "producesArtifacts": true, "runsCommands": true}),
            json!({"name": "verify", "stageType": "qa_validation", "retryTargetStage": "build", "verifyCommand": "{{param.verifyCommand}}", "readOnly": true}),
        ];
        let hash = steps_hash(&shipped);
        assert_eq!(
            plan_reconcile(&shipped, Some(&hash), &shipped),
            Reconcile::Noop
        );
        assert_eq!(
            plan_reconcile(&shipped, None, &shipped),
            Reconcile::Adopt(hash.clone())
        );
        let old = vec![json!({"name": "build"})];
        assert_eq!(
            plan_reconcile(&old, Some(&steps_hash(&old)), &shipped),
            Reconcile::Refresh(hash)
        );
        // Edited: flags backfilled, an explicit `false` kept.
        let edited = vec![
            json!({"name": "build", "producesArtifacts": false, "prompt": "mine"}),
            json!({"name": "verify", "prompt": "mine"}),
        ];
        let Reconcile::Backfill(steps) = plan_reconcile(&edited, None, &shipped) else {
            panic!()
        };
        assert_eq!(
            steps[0],
            json!({"name": "build", "producesArtifacts": false, "runsCommands": true, "prompt": "mine"})
        );
        assert_eq!(
            steps[1],
            json!({"name": "verify", "prompt": "mine", "readOnly": true, "stageType": "qa_validation", "retryTargetStage": "build", "verifyCommand": "{{param.verifyCommand}}"})
        );
        assert_eq!(plan_reconcile(&steps, None, &shipped), Reconcile::Noop);
    }

    fn row(tool_ids: &str) -> RoleRow {
        RoleRow {
            customized: false,
            is_system: true,
            tool_ids: tool_ids.into(),
            system_prompt_template: "p".into(),
            core_tool_ids: Some(r#"["a"]"#.into()),
            critical_rules: None,
            read_only: false,
            description: None,
            default_topic: "coding".into(),
        }
    }

    fn role() -> BuiltinRole {
        BuiltinRole {
            role: "coding".into(),
            tool_ids: Some(vec!["a".into(), "b".into()]),
            core_tool_ids: Some(vec!["a".into()]),
            critical_rules: None,
            read_only: None,
            description: None,
            default_topic: "coding".into(),
            system_prompt_template: "p".into(),
        }
    }

    #[test]
    fn role_updates_follow_seed_roles() {
        let retired = seeds().retired_tool_ids;
        assert_eq!(
            plan_role(&row(r#"["a","b"]"#), &role(), &retired).unwrap(),
            RoleUpdate::default()
        );
        // Retired ids and duplicates dropped, user additions kept, new ids appended.
        let u = plan_role(
            &row(r#"["x","gitlab","connector:j","connector_call_tool","x","a"]"#),
            &role(),
            &retired,
        )
        .unwrap();
        assert_eq!(u.tool_ids, Some(vec![json!("x"), json!("a"), json!("b")]));
        // A customized row only follows the default topic.
        let mut custom = row("[]");
        custom.customized = true;
        custom.system_prompt_template = "mine".into();
        custom.default_topic = "analysis".into();
        let u = plan_role(&custom, &role(), &retired).unwrap();
        assert_eq!(
            u,
            RoleUpdate {
                default_topic: Some("coding".into()),
                ..RoleUpdate::default()
            }
        );
        // Description '' and NULL are the same; a removed one is set to NULL.
        let mut described = row(r#"["a","b"]"#);
        described.description = Some("old".into());
        assert_eq!(
            plan_role(&described, &role(), &retired)
                .unwrap()
                .description,
            Some(None)
        );
    }
}
