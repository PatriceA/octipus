//! `/api/skills/exchange/*` (src/api/routes/skills.ts, src/skills/exchange.ts,
//! src/skills/exchange-import.ts, src/skills/registries.ts).
//!
//! Parses pasted bundles, legacy JSON and Markdown, checks publisher trust,
//! and writes each installation and its audit entries in one transaction.

mod bundle;
mod registry;

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use octipus_plugins::signing::SignatureFile;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::notes::{body_object, rows, utf16_len};
use super::notifications::query_map;
use super::skill_registry::{is_external, parse_skill_md_keys};
use super::skills::{VISIBLE, all_skills, reach, snapshot};
use crate::AppState;
use crate::host_schema::{self, Field, S};
use crate::pipeline::settings::Settings;
use crate::pipeline::{Failure, Principal, Reply, User, js_trim};
use octipus_rag::workspace_rule;

const FORMAT: &str = "octipus-skill-bundle";
/// `MAX_BUNDLE_BYTES`.
const MAX_BUNDLE_BYTES: usize = 1024 * 1024;
/// `MAX_BUNDLE_SKILLS`.
const MAX_BUNDLE_SKILLS: usize = 50;
const UNSIGNED_EXPORT_NOTE: &str = "Unsigned: this Octipus holds no publisher signing key (publisher keys stay offline, as for plugin packages). Sign the file with `octi plugin sign-skill-bundle <file> --key <publisher.key>`; an importer trusts it when that key is in their plugins.trustedPublishers.";
/// `BUNDLE_SKILL_FIELDS`, the canonical order.
const LISTS: [&str; 4] = ["principles", "bestPractices", "antiPatterns", "frameworks"];

async fn settings(state: &AppState) -> Result<Arc<Settings>, Failure> {
    let unavailable = || Failure::internal("Skill exchange settings unavailable");
    let native = state.native.as_ref().ok_or_else(unavailable)?;
    native.settings().current().await.ok_or_else(unavailable)
}

fn status(code: StatusCode, error: &str) -> Reply {
    Reply::status(code, json!({ "error": error }))
}

fn not_authenticated() -> Reply {
    status(StatusCode::UNAUTHORIZED, "Not authenticated")
}

/// `toBundleSkill`: the canonical fields of a row, nulls defaulted.
pub(crate) fn bundle_skill(row: &Value) -> Value {
    let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or_default();
    let mut out = Map::new();
    for key in ["name", "category", "description", "content"] {
        out.insert(key.into(), Value::String(text(key).to_owned()));
    }
    for key in LISTS {
        let list = row.get(key).filter(|v| v.is_array()).cloned();
        out.insert(key.into(), list.unwrap_or_else(|| json!([])));
    }
    // Only when declared, so other bundles keep their content hash.
    if !text("examplePrompt").is_empty() {
        out.insert(
            "examplePrompt".into(),
            Value::String(text("examplePrompt").to_owned()),
        );
    }
    Value::Object(out)
}

/// `bundleContentHash`: sha256 of `JSON.stringify({ format, version, skills })`.
fn content_hash(skills: &[Value]) -> String {
    let canonical = json!({ "format": FORMAT, "version": 1, "skills": skills });
    let digest = Sha256::digest(canonical.to_string().as_bytes());
    format!("sha256:{digest:x}")
}

/// `GET /api/skills/exchange/export?ids`: an unsigned bundle of the named
/// skills, in the order asked (duplicates once).
pub(crate) async fn export(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let Some(given) = q
        .get("ids")
        .filter(|v| (1..=20_000).contains(&utf16_len(v)))
    else {
        return Err(Failure::Validation("query".into()));
    };
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let mut ids: Vec<String> = vec![];
    for id in given.split(',').map(js_trim).filter(|s| !s.is_empty()) {
        if !ids.iter().any(|i| i == id) {
            ids.push(id.to_owned());
        }
    }
    if ids.is_empty() {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            "Name the skills to export: ids=<id>,<id>",
        ));
    }
    if ids.len() > MAX_BUNDLE_SKILLS {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            &format!("A bundle carries at most {MAX_BUNDLE_SKILLS} skills; export fewer at a time"),
        ));
    }
    if ids.iter().any(|id| is_external(id)) {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            "Mounted skills are not exported: they can carry supporting files a bundle has no room for. Copy their SKILL.md folder instead.",
        ));
    }
    let ws = reach(&principal, raw.as_deref());
    let found = visible_skills(state.db()?, user, &ids, ws.as_deref()).await?;
    if found.len() != ids.len() {
        return Ok(status(
            StatusCode::NOT_FOUND,
            &format!(
                "{} of the requested skills were not found",
                ids.len() - found.len()
            ),
        ));
    }
    let by_id: HashMap<&str, &Value> = found
        .iter()
        .map(|r| (r["id"].as_str().unwrap_or_default(), r))
        .collect();
    let skills: Vec<Value> = ids
        .iter()
        .filter_map(|id| by_id.get(id.as_str()))
        .map(|r| bundle_skill(r))
        .collect();
    let hash = content_hash(&skills);
    Ok(Reply::ok(json!({
        "bundle": {
            "format": FORMAT,
            "version": 1,
            "skills": skills,
            "contentHash": hash,
            "signature": null,
        },
        "signed": false,
        "note": UNSIGNED_EXPORT_NOTE,
    })))
}

/// The rows of `ids` the caller may read from the workspace `ws`, with their
/// ids.
pub(crate) async fn visible_skills(
    db: &sqlx::PgPool,
    user: &User,
    ids: &[String],
    ws: Option<&str>,
) -> Result<Vec<Value>, Failure> {
    let columns = "json_build_object('id', s.id, 'name', s.name, 'category', s.category,
        'description', s.description, 'content', s.content, 'principles', s.principles,
        'bestPractices', s.best_practices, 'antiPatterns', s.anti_patterns,
        'frameworks', s.frameworks, 'examplePrompt', s.example_prompt)::text";
    let texts: Vec<String> = if user.is_admin {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {columns} FROM skills s WHERE s.id = ANY($1) AND {}",
            workspace_rule("s.workspace_id", "$2")
        )))
        .bind(ids)
        .bind(ws)
        .fetch_all(db)
        .await?
    } else {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {columns} FROM skills s WHERE s.id = ANY($2) AND {VISIBLE} AND {}",
            workspace_rule("s.workspace_id", "$3")
        )))
        .bind(&user.id)
        .bind(ids)
        .bind(ws)
        .fetch_all(db)
        .await?
    };
    rows(&texts)
}

/// The names (as [`name_key`]) the caller already has a skill under.
pub(crate) async fn taken_names(
    state: &AppState,
    user: &User,
) -> Result<std::collections::HashSet<String>, Failure> {
    Ok(collisions(state, &user.id, user.is_admin, &[])
        .await?
        .into_keys()
        .collect())
}

/// Writes a [`validate_skill`]ed skill as `owner`'s own; its id.
pub(crate) async fn insert_skill(
    tx: &mut sqlx::PgConnection,
    name: &str,
    s: &Value,
    owner: Option<&str>,
    in_person: bool,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO skills (id, name, category, description, content, principles,
            best_practices, anti_patterns, frameworks, is_system, user_id, org_id,
            owner_edited_at, example_prompt)
         VALUES (gen_random_uuid()::text, $1, $2, $3, $4, $5::jsonb, $6::jsonb,
            $7::jsonb, $8::jsonb, false, $9::uuid, NULL,
            CASE WHEN $10 THEN now() END, $11)
         RETURNING id",
    )
    .bind(name)
    .bind(s["category"].as_str())
    .bind(s["description"].as_str())
    .bind(s["content"].as_str())
    .bind(s["principles"].to_string())
    .bind(s["bestPractices"].to_string())
    .bind(s["antiPatterns"].to_string())
    .bind(s["frameworks"].to_string())
    .bind(owner)
    .bind(in_person)
    .bind(s["examplePrompt"].as_str())
    .fetch_one(tx)
    .await
}

/// `GET /api/skills/exchange/registry?q&tag`.
pub(crate) async fn registry(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let too_long = |k: &str, max: usize| q.get(k).is_some_and(|v| utf16_len(v) > max);
    if too_long("q", 200) || too_long("tag", 32) {
        return Err(Failure::Validation("query".into()));
    }
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    Ok(Reply::ok(
        registry::list(
            &state,
            &user.id,
            q.get("q").map_or("", String::as_str),
            q.get("tag").map_or("", String::as_str),
        )
        .await?,
    ))
}

/// A refused import (`SkillBundleError`).
pub(crate) struct Refusal(StatusCode, pub(crate) String);

impl Refusal {
    fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }

    fn reply(self) -> Reply {
        status(self.0, &self.1)
    }
}

/// A parsed import: its skills (canonical), content hash and warnings.
struct Import {
    skills: Vec<Value>,
    hash: String,
    warnings: Vec<String>,
    source: &'static str,
    signature: Option<SignatureFile>,
    url: Option<String>,
    registry: Option<registry::Source>,
}

impl Import {
    /// The skills an earlier install of this registry listing wrote.
    fn installed(&self) -> &[String] {
        self.registry
            .as_ref()
            .map_or(&[], registry::Source::installed_skills)
    }
}

fn no_control(s: &str) -> bool {
    !s.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}')
}

/// `TEXT_CONTROL`: tabs and line breaks only.
fn text_control(s: &str) -> bool {
    !s.chars()
        .any(|c| (c <= '\u{1f}' && !matches!(c, '\t' | '\n' | '\r')) || c == '\u{7f}')
}

fn non_blank(s: &str) -> bool {
    !js_trim(s).is_empty()
}

const BLANK: &str = "must not be blank";
const ONE_LINE: &str = "must be one line without control characters";
const TEXT_MESSAGE: &str = "must not contain control characters other than tab and line breaks";

/// `skillNameSchema`.
fn name_schema(v: Option<&Value>) -> host_schema::Parsed {
    host_schema::string(
        v,
        &[
            S::Min(1),
            S::Max(200),
            S::Refine(non_blank, BLANK),
            S::Refine(no_control, ONE_LINE),
        ],
    )
}

fn category_schema(v: Option<&Value>) -> host_schema::Parsed {
    host_schema::string(
        v,
        &[
            S::Min(1),
            S::Max(64),
            S::Refine(non_blank, BLANK),
            S::Refine(no_control, ONE_LINE),
        ],
    )
}

fn description_schema(v: Option<&Value>) -> host_schema::Parsed {
    host_schema::string(
        v,
        &[
            S::Max(2000),
            S::Refine(text_control, TEXT_MESSAGE),
            S::Refine(non_blank, BLANK),
        ],
    )
}

fn content_schema(v: Option<&Value>) -> host_schema::Parsed {
    host_schema::string(
        v,
        &[S::Max(256 * 1024), S::Refine(text_control, TEXT_MESSAGE)],
    )
}

fn example_schema(v: Option<&Value>) -> host_schema::Parsed {
    host_schema::string(v, &[S::Max(8000), S::Refine(text_control, TEXT_MESSAGE)])
}

fn list_item(v: Option<&Value>) -> host_schema::Parsed {
    host_schema::string(v, &[S::Max(2000), S::Refine(text_control, TEXT_MESSAGE)])
}

fn list_schema(v: Option<&Value>) -> host_schema::Parsed {
    host_schema::array(v, None, Some(100), list_item, host_schema::no_refine)
}

/// `describeIssues`: the first five issues as `path: message`.
fn describe(issues: &[host_schema::Issue]) -> String {
    let messages = host_schema::messages(issues);
    issues
        .iter()
        .zip(messages)
        .take(5)
        .map(|(issue, message)| {
            let path = issue.path();
            let place = if path.is_empty() {
                "bundle".to_owned()
            } else {
                let joined: String = path
                    .iter()
                    .map(|p| match p {
                        Value::String(s) => format!(".{s}"),
                        other => format!("[{other}]"),
                    })
                    .collect();
                joined.strip_prefix('.').unwrap_or(&joined).to_owned()
            };
            format!("{place}: {message}")
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// `strictSkill`: a SKILL.md's fields, defaulted, through `bundleSkillSchema`.
fn strict_skill(parsed: super::skill_registry::Parsed, which: &str) -> Result<Value, Refusal> {
    let list = |l: Option<Vec<String>>| json!(l.unwrap_or_default());
    let input = json!({
        "name": parsed.name,
        "category": parsed.category,
        "description": parsed.description,
        "content": parsed.content.unwrap_or_default(),
        "principles": list(parsed.principles),
        "bestPractices": list(parsed.best_practices),
        "antiPatterns": list(parsed.anti_patterns),
        "frameworks": list(parsed.frameworks),
    });
    let mut input = input;
    if let Some(example) = parsed.example_prompt {
        input["examplePrompt"] = json!(example);
    }
    validate_skill(&input, which)
}

pub(crate) fn validate_skill(input: &Value, which: &str) -> Result<Value, Refusal> {
    let shape = [
        ("name", Field::Required(name_schema)),
        ("category", Field::Required(category_schema)),
        ("description", Field::Required(description_schema)),
        ("content", Field::Required(content_schema)),
        ("principles", Field::Required(list_schema)),
        ("bestPractices", Field::Required(list_schema)),
        ("antiPatterns", Field::Required(list_schema)),
        ("frameworks", Field::Required(list_schema)),
        ("examplePrompt", Field::Optional(example_schema)),
    ];
    host_schema::object(Some(input), &shape, |_| vec![])
        .result()
        .map_err(|issues| {
            Refusal::bad(format!(
                "Not a valid skill ({which}): {}",
                describe(&issues)
            ))
        })
}

/// The `LEGACY_MARKDOWN_SEPARATOR` split: `\n---\n\n` right before a
/// frontmatter that opens with `name:`.
fn split_skills(md: &str) -> Vec<&str> {
    const SEP: &str = "\n---\n\n";
    let mut chunks = vec![];
    let (mut start, mut from) = (0, 0);
    while let Some(i) = md[from..].find(SEP).map(|i| from + i) {
        if md[i + SEP.len()..].starts_with("---\nname:") {
            chunks.push(&md[start..i]);
            start = i + SEP.len();
            from = start;
        } else {
            from = i + 1;
        }
    }
    chunks.push(&md[start..]);
    chunks
}

/// The lower-cased trimmed name skills collide by.
pub(crate) fn name_key(name: &str) -> String {
    js_trim(name).to_lowercase()
}

/// `parseSkillMdImport` + `unsignedImport`.
fn parse_skill_md_import(md: &str) -> Result<Import, Refusal> {
    if md.len() > MAX_BUNDLE_BYTES {
        return Err(Refusal::bad(format!(
            "The SKILL.md is {} bytes; at most {MAX_BUNDLE_BYTES} are read",
            md.len()
        )));
    }
    let chunks = split_skills(md);
    if chunks.len() > MAX_BUNDLE_SKILLS {
        return Err(Refusal::bad(format!(
            "At most {MAX_BUNDLE_SKILLS} skills are imported at once; this has {}",
            chunks.len()
        )));
    }
    let mut ignored: Vec<String> = vec![];
    let mut skills = vec![];
    for (i, chunk) in chunks.iter().enumerate() {
        let which = if chunks.len() == 1 {
            "The SKILL.md".to_owned()
        } else {
            format!("Skill {}", i + 1)
        };
        let Some((parsed, keys)) = parse_skill_md_keys(chunk) else {
            return Err(Refusal::bad(format!(
                "{which} has no name or no description in its frontmatter (both are required by the agentskills.io spec)"
            )));
        };
        for key in keys {
            if !["name", "description", "category", "example-prompt"].contains(&key.as_str())
                && !ignored.contains(&key)
            {
                ignored.push(key);
            }
        }
        skills.push(strict_skill(parsed, &which.to_lowercase())?);
    }
    let mut seen: Vec<String> = vec![];
    for s in &skills {
        let name = s["name"].as_str().unwrap_or_default();
        let key = name_key(name);
        if seen.contains(&key) {
            return Err(Refusal::bad(format!(
                "The bundle names \"{name}\" twice; skill names in a bundle are unique"
            )));
        }
        seen.push(key);
    }
    let warnings = if ignored.is_empty() {
        vec![]
    } else {
        let listed: Vec<String> = ignored.iter().map(|k| format!("\"{k}\"")).collect();
        vec![format!(
            "Frontmatter {} not imported: Octipus stores a skill's name, category, description, example prompt and body only, and an imported skill grants no tools",
            listed.join(", ")
        )]
    };
    let hash = content_hash(&skills);
    Ok(Import {
        skills,
        hash,
        warnings,
        source: "skill_md",
        signature: None,
        url: None,
        registry: None,
    })
}

fn import_text<'a>(body: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, Failure> {
    body.get(key)
        .map(|value| {
            value
                .as_str()
                .filter(|s| (1..=MAX_BUNDLE_BYTES).contains(&utf16_len(s)))
                .ok_or_else(|| Failure::Validation("body".into()))
        })
        .transpose()
}

fn import_url(body: &Map<String, Value>) -> Result<Option<&str>, Failure> {
    body.get("url")
        .map(|value| {
            value
                .as_str()
                .filter(|url| (9..=2000).contains(&utf16_len(url)) && url.starts_with("https://"))
                .ok_or_else(|| Failure::Validation("body".into()))
        })
        .transpose()
}

struct Sources<'a> {
    md: Option<&'a str>,
    json: Option<&'a str>,
    url: Option<&'a str>,
    registry: Option<registry::Request>,
}

impl<'a> Sources<'a> {
    fn from(body: &'a Map<String, Value>) -> Result<Self, Failure> {
        Ok(Self {
            md: import_text(body, "skillMd")?,
            json: import_text(body, "bundle")?,
            url: import_url(body)?,
            registry: registry::request(body)?,
        })
    }

    fn downloads(&self) -> bool {
        self.url.is_some() || self.registry.is_some()
    }

    async fn read(self, state: &AppState, user: &User) -> Result<Result<Import, Refusal>, Failure> {
        let Self {
            md,
            json,
            url,
            registry,
        } = self;
        Ok(match (md, json, url, registry) {
            (Some(text), None, None, None) => parse_skill_md_import(text),
            (None, Some(text), None, None) => bundle::parse(text),
            (None, None, Some(url), None) if user.is_admin => bundle::download(url).await,
            (None, None, Some(_), None) => Err(Refusal(
                StatusCode::FORBIDDEN,
                "Only an administrator imports skills from a URL; download the bundle and upload it instead".into(),
            )),
            (None, None, None, Some(request)) => return registry::read(state, &user.id, request).await,
            _ => Err(Refusal::bad(
                "Give exactly one of bundle (the JSON text), skillMd (a SKILL.md), url (an https bundle) or registry (a registry listing)",
            )),
        })
    }
}

pub(crate) fn may_write(scopes: &[String]) -> bool {
    scopes.is_empty()
        || scopes
            .iter()
            .any(|scope| scope == "api:admin" || scope == "api:write")
}
/// `SkillImportCollision`.
#[derive(Clone)]
struct Collision {
    id: String,
    name: String,
    kind: &'static str,
    can_replace: bool,
}

impl Collision {
    fn json(&self) -> Value {
        json!({ "id": self.id, "name": self.name, "kind": self.kind, "canReplace": self.can_replace })
    }

    fn whose(&self) -> String {
        if self.kind == "own" {
            "your".into()
        } else {
            format!("a {}", self.kind)
        }
    }
}

/// `collisions(actor)`: what the caller sees by lower-case name; their own
/// copy wins a clash. An import applies to everything, so a skill of one
/// workspace is no clash, unless it is one of `installed`: those the same
/// registry listing brought in before. They are what an update changes,
/// wherever their owner moved them, so they go before a general skill.
async fn collisions(
    state: &AppState,
    user_id: &str,
    admin: bool,
    installed: &[String],
) -> Result<HashMap<String, Collision>, Failure> {
    let snap = snapshot(state).await?;
    let owner = (user_id != "system").then_some(user_id);
    let mut out: HashMap<String, Collision> = HashMap::new();
    let before = |id: &str| installed.iter().any(|known| known == id);
    let mut all = all_skills(state, &snap, Some(user_id), None).await?;
    // The last own one of a name wins.
    all.sort_by_key(|row| before(row["id"].as_str().unwrap_or_default()));
    for row in all {
        let id = row["id"].as_str().unwrap_or_default().to_owned();
        if !row["workspaceId"].is_null() && !before(&id) {
            continue;
        }
        let kind = if is_external(&id) {
            "mounted"
        } else if row["isSystem"] == true {
            "system"
        } else if row["userId"].as_str() == owner {
            "own"
        } else {
            "shared"
        };
        let name = row["name"].as_str().unwrap_or_default().to_owned();
        let key = name_key(&name);
        if out.contains_key(&key) && kind != "own" {
            continue;
        }
        out.insert(
            key,
            Collision {
                id,
                name,
                kind,
                can_replace: kind != "mounted" && (admin || kind == "own"),
            },
        );
    }
    Ok(out)
}

/// `POST /api/skills/exchange/preview`: written nowhere.
pub(crate) async fn preview(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let sources = Sources::from(&b)?;
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    if sources.downloads() && !may_write(&user.scopes) {
        return Ok(status(
            StatusCode::FORBIDDEN,
            "This token lacks the api:write scope a download needs",
        ));
    }
    let mut import = match sources.read(&state, user).await? {
        Ok(i) => i,
        Err(r) => return Ok(r.reply()),
    };
    let trust = bundle::trust(&state, &import).await?;
    import.warnings.extend(trust.warning);
    let existing = collisions(&state, &user.id, user.is_admin, import.installed()).await?;
    let skills: Vec<Value> = import
        .skills
        .iter()
        .map(|skill| {
            let key = name_key(skill["name"].as_str().unwrap_or_default());
            json!({ "skill": skill, "collision": existing.get(&key).map(Collision::json) })
        })
        .collect();
    Ok(Reply::ok(json!({
        "source": import.source,
        "url": import.url,
        "registry": import.registry.as_ref().map(registry::Source::preview),
        "contentHash": import.hash,
        "signature": trust.view,
        "installable": trust.refusal.is_none(),
        "refusal": trust.refusal,
        "warnings": import.warnings,
        "skills": skills,
    })))
}

/// One `SkillImportDecision`.
struct Decision {
    name: String,
    action: String,
    new_name: Option<String>,
    skill_id: Option<String>,
}

/// The `decisions` schema: at most 50 of the union of four objects.
fn decisions(b: &Map<String, Value>) -> Result<Vec<Decision>, Failure> {
    let invalid = || Failure::Validation("body".into());
    let Some(list) = b.get("decisions") else {
        return Ok(vec![]);
    };
    let list = list.as_array().ok_or_else(invalid)?;
    if list.len() > MAX_BUNDLE_SKILLS {
        return Err(invalid());
    }
    let string = |o: &Map<String, Value>, k: &str, min: usize, max: usize| {
        o.get(k)
            .and_then(Value::as_str)
            .filter(|s| (min..=max).contains(&utf16_len(s)))
            .map(str::to_owned)
    };
    list.iter()
        .map(|d| {
            let o = d.as_object().ok_or_else(invalid)?;
            let name = string(o, "name", 0, 200).ok_or_else(invalid)?;
            let action = o.get("action").and_then(Value::as_str).unwrap_or_default();
            let (new_name, skill_id) = match action {
                "create" | "skip" => (None, None),
                "rename" => (
                    Some(string(o, "newName", 0, 200).ok_or_else(invalid)?),
                    None,
                ),
                "replace" => (
                    None,
                    Some(string(o, "skillId", 1, 512).ok_or_else(invalid)?),
                ),
                _ => return Err(invalid()),
            };
            Ok(Decision {
                name,
                action: action.to_owned(),
                new_name,
                skill_id,
            })
        })
        .collect()
}

/// The write one bundle skill gets.
enum Plan {
    Create(usize, String),
    Replace(usize, Collision),
    Skip(usize),
}

/// `plan`: every decision checked before anything is written.
fn plan(
    import: &Import,
    decisions: &[Decision],
    existing: &HashMap<String, Collision>,
) -> Result<Vec<Plan>, Refusal> {
    let names: Vec<&str> = import
        .skills
        .iter()
        .map(|s| s["name"].as_str().unwrap_or_default())
        .collect();
    let mut by_name: HashMap<&str, &Decision> = HashMap::new();
    for d in decisions {
        if !names.contains(&d.name.as_str()) {
            return Err(Refusal::bad(format!(
                "A decision names \"{}\", which is not a skill in the bundle",
                d.name
            )));
        }
        if by_name.insert(&d.name, d).is_some() {
            return Err(Refusal::bad(format!("Two decisions name \"{}\"", d.name)));
        }
    }
    let mut taken: Vec<String> = names.iter().map(|n| name_key(n)).collect();
    let mut plans = vec![];
    for (index, name) in names.iter().enumerate() {
        let collision = existing.get(&name_key(name));
        let decision = by_name.get(name);
        match decision.map_or("create", |d| d.action.as_str()) {
            "skip" => plans.push(Plan::Skip(index)),
            "rename" => {
                let new_name = decision
                    .and_then(|d| d.new_name.clone())
                    .unwrap_or_default();
                if let Err(issues) = name_schema(Some(&Value::String(new_name.clone()))).result() {
                    let first = host_schema::messages(&issues).into_iter().next();
                    return Err(Refusal::bad(format!(
                        "The new name for \"{name}\" {}",
                        first.as_deref().unwrap_or("is not valid")
                    )));
                }
                let key = name_key(&new_name);
                if let Some(clash) = existing.get(&key) {
                    return Err(Refusal(
                        StatusCode::CONFLICT,
                        format!(
                            "The new name \"{new_name}\" is taken by the skill \"{}\"",
                            clash.name
                        ),
                    ));
                }
                if taken.contains(&key) {
                    return Err(Refusal(
                        StatusCode::CONFLICT,
                        format!(
                            "The new name \"{new_name}\" is used by another skill in this import"
                        ),
                    ));
                }
                taken.push(key);
                plans.push(Plan::Create(index, new_name));
            }
            "replace" => {
                let Some(collision) = collision else {
                    return Err(Refusal::bad(format!(
                        "\"{name}\" collides with no skill; there is nothing to replace"
                    )));
                };
                if decision.and_then(|d| d.skill_id.as_deref()) != Some(collision.id.as_str()) {
                    return Err(Refusal::bad(format!(
                        "\"{name}\" can replace only the skill it collides with (\"{}\")",
                        collision.name
                    )));
                }
                if !collision.can_replace {
                    let message = if collision.kind == "mounted" {
                        format!(
                            "\"{}\" is a mounted SKILL.md, read-only in Octipus; rename or skip the imported skill",
                            collision.name
                        )
                    } else {
                        format!(
                            "Only its owner or an administrator replaces \"{}\"; rename or skip the imported skill",
                            collision.name
                        )
                    };
                    return Err(Refusal(StatusCode::FORBIDDEN, message));
                }
                plans.push(Plan::Replace(index, collision.clone()));
            }
            _ => {
                if let Some(c) = collision {
                    return Err(Refusal(
                        StatusCode::CONFLICT,
                        format!(
                            "\"{name}\" has the same name as {} skill \"{}\": choose skip, rename or replace for it",
                            c.whose(),
                            c.name
                        ),
                    ));
                }
                plans.push(Plan::Create(index, (*name).to_owned()));
            }
        }
    }
    Ok(plans)
}

/// `POST /api/skills/exchange/install`: the source read again,
/// the previewed hash required, every write and its audit row in one
/// transaction under the caller's advisory lock.
pub(crate) async fn install(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let sources = Sources::from(&b)?;
    let expected = b
        .get("contentHash")
        .and_then(Value::as_str)
        .filter(|hash| bundle::is_hash(hash, "sha256:"))
        .ok_or_else(|| Failure::Validation("body".into()))?;
    let decisions = decisions(&b)?;
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    if !may_write(&user.scopes) {
        return Ok(status(
            StatusCode::FORBIDDEN,
            "This token lacks the api:write scope",
        ));
    }
    let import = match sources.read(&state, user).await? {
        Ok(import) => import,
        Err(refusal) => return Ok(refusal.reply()),
    };
    match install_import(&state, &principal, import, expected, &decisions).await? {
        Ok(result) => Ok(Reply::ok(result)),
        Err(refusal) => Ok(refusal.reply()),
    }
}

#[allow(clippy::too_many_lines)] // one transaction, in `installImport` order
async fn install_import(
    state: &AppState,
    principal: &Principal,
    import: Import,
    expected: &str,
    decisions: &[Decision],
) -> Result<Result<Value, Refusal>, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(Err(Refusal(
            StatusCode::UNAUTHORIZED,
            "Not authenticated".into(),
        )));
    };
    let trust = bundle::trust(state, &import).await?;
    if import.hash != expected {
        return Ok(Err(Refusal(
            StatusCode::CONFLICT,
            format!(
                "The source now hashes to {}, not to the {expected} that was previewed; preview it again",
                import.hash
            ),
        )));
    }
    if let Some(refusal) = trust.refusal {
        return Ok(Err(Refusal::bad(refusal)));
    }
    let existing = collisions(state, &user.id, user.is_admin, import.installed()).await?;
    let plans = match plan(&import, decisions, &existing) {
        Ok(p) => p,
        Err(r) => return Ok(Err(r)),
    };
    let owner = (user.id != "system").then_some(user.id.as_str());
    let in_person = principal.is_in_person_write();
    let hidden: Vec<String> = match owner {
        None => vec![],
        Some(u) => {
            sqlx::query_scalar("SELECT skill_id FROM hidden_skills WHERE user_id = $1")
                .bind(u)
                .fetch_all(state.db()?)
                .await?
        }
    };
    let creating: Vec<String> = {
        let mut keys: Vec<String> = vec![];
        for p in &plans {
            if let Plan::Create(_, name) = p {
                let key = name_key(name);
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        keys
    };
    let mut tx = state.db()?.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("skill-import:{}", owner.unwrap_or("system")))
        .execute(&mut *tx)
        .await?;
    if !creating.is_empty() {
        let found: Vec<(String, String)> = match owner {
            None => {
                sqlx::query_as(
                    "SELECT s.id, s.name FROM skills s WHERE lower(trim(s.name)) = ANY($1)
                       AND (s.is_system OR s.user_id IS NULL)",
                )
                .bind(&creating)
                .fetch_all(&mut *tx)
                .await?
            }
            Some(u) => {
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT s.id, s.name FROM skills s WHERE lower(trim(s.name)) = ANY($2)
                       AND s.workspace_id IS NULL AND {VISIBLE}"
                )))
                .bind(u)
                .bind(&creating)
                .fetch_all(&mut *tx)
                .await?
            }
        };
        let taken: Vec<String> = found
            .into_iter()
            .filter(|(id, _)| !hidden.contains(id))
            .map(|(_, name)| format!("\"{name}\""))
            .collect();
        if !taken.is_empty() {
            let verb = if taken.len() == 1 { "is" } else { "are" };
            return Ok(Err(Refusal(
                StatusCode::CONFLICT,
                format!(
                    "{} {verb} taken by a skill created since the preview; preview the import again",
                    taken.join(", ")
                ),
            )));
        }
    }
    let (mut created, mut replaced, mut skipped) = (vec![], vec![], vec![]);
    for p in &plans {
        match p {
            Plan::Skip(i) => skipped.push(import.skills[*i]["name"].clone()),
            Plan::Create(i, name) => {
                let s = &import.skills[*i];
                let id = insert_skill(&mut tx, name, s, owner, in_person).await?;
                created.push(json!({ "id": id, "name": name }));
            }
            Plan::Replace(i, target) => {
                let s = &import.skills[*i];
                // `skillRepository.update`: a changed name or description
                // drops the embedding for the backfill.
                let updated = sqlx::query(
                    "UPDATE skills SET name = $2, category = $3, description = $4, content = $5,
                        principles = $6::jsonb, best_practices = $7::jsonb,
                        anti_patterns = $8::jsonb, frameworks = $9::jsonb,
                        example_prompt = $11,
                        owner_edited_at = CASE WHEN $10 THEN now() ELSE owner_edited_at END,
                        description_embedding = CASE WHEN name IS DISTINCT FROM $2
                            OR description IS DISTINCT FROM $4 THEN NULL ELSE description_embedding END,
                        description_hash = CASE WHEN name IS DISTINCT FROM $2
                            OR description IS DISTINCT FROM $4 THEN NULL ELSE description_hash END,
                        updated_at = now()
                     WHERE id = $1",
                )
                .bind(&target.id)
                .bind(s["name"].as_str())
                .bind(s["category"].as_str())
                .bind(s["description"].as_str())
                .bind(s["content"].as_str())
                .bind(s["principles"].to_string())
                .bind(s["bestPractices"].to_string())
                .bind(s["antiPatterns"].to_string())
                .bind(s["frameworks"].to_string())
                .bind(in_person && target.kind == "own")
                .bind(s["examplePrompt"].as_str())
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if updated == 0 {
                    return Ok(Err(Refusal(
                        StatusCode::CONFLICT,
                        format!(
                            "The skill \"{}\" no longer exists; preview the import again",
                            target.name
                        ),
                    )));
                }
                replaced.push(json!({ "id": target.id, "name": s["name"] }));
            }
        }
    }
    // `auditImport`: one row per skill written.
    let audited = created
        .iter()
        .map(|s| ("skill_imported", s))
        .chain(replaced.iter().map(|s| ("skill_replaced_by_import", s)));
    for (op, s) in audited {
        let mut details = json!({
            "op": op, "name": s["name"], "source": import.source, "contentHash": import.hash,
            "signature": trust.view["status"], "publisher": trust.view["publisher"], "keyId": trust.view["keyId"],
        });
        if let Some(actor_id) = &user.actor_user_id {
            details["actorUserId"] = json!(actor_id);
        }
        if let Some(url) = &import.url {
            details["url"] = json!(url);
        }
        if let Some(registry) = &import.registry {
            registry.audit(&mut details);
        }
        sqlx::query(
            "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
             VALUES ($1, 'settings_changed', 'skill', $2, $3::jsonb)",
        )
        .bind(&user.id)
        .bind(s["id"].as_str())
        .bind(details.to_string())
        .execute(&mut *tx)
        .await?;
    }
    // `detachReplacedSkills`: a replaced skill no longer counts as installed
    // from the registry listing it came from.
    let replaced_ids: Vec<&str> = replaced.iter().filter_map(|s| s["id"].as_str()).collect();
    if !replaced_ids.is_empty() {
        sqlx::query(
            "UPDATE skill_registry_installs SET skill_ids = COALESCE(
                (SELECT jsonb_agg(x ORDER BY o) FROM jsonb_array_elements_text(skill_ids)
                   WITH ORDINALITY AS e(x, o) WHERE x <> ALL($2)), '[]'::jsonb)
              WHERE owner_key = $1 AND EXISTS (
                SELECT 1 FROM jsonb_array_elements_text(skill_ids) AS e(x) WHERE x = ANY($2))",
        )
        .bind(&user.id)
        .bind(&replaced_ids)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(registry) = &import.registry {
        let ids = created
            .iter()
            .chain(&replaced)
            .filter_map(|row| row["id"].as_str())
            .collect::<Vec<_>>();
        registry::record(&mut tx, &user.id, registry, &import.hash, &ids).await?;
    }
    tx.commit().await?;
    Ok(Ok(json!({
        "created": created,
        "replaced": replaced,
        "skipped": skipped,
        "contentHash": import.hash,
        "signature": trust.view,
    })))
}

/// For `crate::hostile`.
#[cfg(test)]
pub(crate) fn hostile_input(text: &str) -> bool {
    bundle::parse(text).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MD: &str = "---\nname: Conformance imported skill\ndescription: Imported through the skill exchange\n---\n\n# Imported\n\nUse it in conformance only.\n";

    #[test]
    fn skill_md_import_matches_node() {
        let Ok(i) = parse_skill_md_import(MD) else {
            panic!("refused")
        };
        assert_eq!(i.skills.len(), 1);
        assert_eq!(i.skills[0]["category"], "general");
        assert_eq!(
            i.skills[0]["content"],
            "# Imported\n\nUse it in conformance only."
        );
        assert!(i.warnings.is_empty());
        // JSON.stringify of the canonical form, hashed by Node's bundleContentHash.
        let text = format!(
            "{{\"format\":\"octipus-skill-bundle\",\"version\":1,\"skills\":[{}]}}",
            "{\"name\":\"Conformance imported skill\",\"category\":\"general\",\"description\":\"Imported through the skill exchange\",\"content\":\"# Imported\\n\\nUse it in conformance only.\",\"principles\":[],\"bestPractices\":[],\"antiPatterns\":[],\"frameworks\":[]}"
        );
        assert_eq!(
            i.hash,
            format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
        );
    }

    #[test]
    fn several_skills_warnings_and_refusals() {
        let two = "---\nname: A\ndescription: a\nlicense: MIT\nallowed-tools: x\n---\nbody\n---\n\n---\nname: B\ndescription: b\n---\nmore";
        assert_eq!(split_skills(two).len(), 2);
        let Ok(i) = parse_skill_md_import(two) else {
            panic!("refused")
        };
        assert_eq!(
            i.warnings,
            vec![
                "Frontmatter \"license\", \"allowed-tools\" not imported: Octipus stores a skill's name, category, description, example prompt and body only, and an imported skill grants no tools"
            ]
        );
        // A rule inside a body does not split.
        assert_eq!(split_skills("a\n---\n\nb").len(), 1);
        let dup =
            "---\nname: A\ndescription: a\n---\nx\n---\n\n---\nname: a \ndescription: b\n---\ny";
        assert!(parse_skill_md_import(dup).is_err_and(
            |r| r.1 == "The bundle names \"a\" twice; skill names in a bundle are unique"
        ));
        assert!(parse_skill_md_import("no frontmatter").is_err_and(|r| r.1
            == "The SKILL.md has no name or no description in its frontmatter (both are required by the agentskills.io spec)"));
        let long = format!("---\nname: {}\ndescription: d\n---\n", "n".repeat(201));
        assert!(parse_skill_md_import(&long).is_err_and(|r| r.1
            == "Not a valid skill (the skill.md): name: Too big: expected string to have <=200 characters"));
    }
}
