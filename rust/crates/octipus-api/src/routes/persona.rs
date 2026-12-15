//! `/api/persona` (src/api/routes/persona.ts): the per-user persona over the
//! assistant profile (`profiles` row with `category = 'assistant'`,
//! src/core/personas/repository.ts), the commands the routes run
//! (src/core/personas/commands.ts) and `resolvePersonaForUser`
//! (src/core/personas/resolver.ts).
//!
//! The preset registry, the built-in role names and the companion
//! appearance values are captured from Node as data
//! (`contract/persona.json`, `contract/scripts/persona.ts`). Node reads the
//! profile row on every call and caches nothing else that changes, so a
//! native write needs no side effect beyond the row.
//!
//! Node keeps ([`to_node`]): the arm routes for a role that is not a
//! built-in (Node's role registry changes at runtime), paths with percent
//! escapes, and bodies that are not plain JSON within the buffer limit.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use octipus_models::js;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::settings::js_number;
use crate::pipeline::{Failure, Principal, Reply, js_trim};

const PERSONA_JSON: &str = include_str!("../../../../../contract/persona.json");
const TONES: &[&str] = &[
    "dry",
    "playful",
    "neutral",
    "professional",
    "terse",
    "verbose",
];
const NARRATIONS: &[&str] = &["off", "minimal", "chatty"];

// ── captured data ────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    presets: Vec<Preset>,
    builtin_roles: Vec<String>,
    companion: Companion,
}

#[derive(Debug, Deserialize)]
struct Companion {
    forms: Vec<String>,
    colors: Vec<String>,
    default: Value,
}

/// One preset as the Zod `Persona` schema returns it.
#[derive(Debug, Deserialize)]
struct Preset {
    id: String,
    is_default: bool,
    display_name: String,
    name: String,
    pronouns: String,
    tone: String,
    persona_prompt: String,
    signature_phrases: Vec<String>,
    narration_templates: Map<String, Value>,
    defaults: Defaults,
}

#[derive(Debug, Deserialize)]
struct Defaults {
    narration: String,
}

impl Data {
    fn get(&self, id: &str) -> Option<&Preset> {
        self.presets.iter().find(|p| p.id == id)
    }

    /// `getDefault()`: the `octipus` preset (checked when loading).
    fn base(&self) -> &Preset {
        self.get("octipus").unwrap_or(&self.presets[0])
    }

    fn is_appearance(&self, v: &Value) -> bool {
        let str_in = |key: &str, set: &[String]| {
            v.get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| set.iter().any(|x| x == s))
        };
        v.is_object()
            && str_in("form", &self.companion.forms)
            && str_in("color", &self.companion.colors)
    }
}

/// The captured data; `None` (logged) hands the whole group to Node.
fn data() -> Option<&'static Data> {
    static DATA: OnceLock<Option<Data>> = OnceLock::new();
    DATA.get_or_init(|| match serde_json::from_str::<Data>(PERSONA_JSON) {
        // The registry refuses to load without its base persona.
        Ok(d) if d.get("octipus").is_some() => Some(d),
        Ok(_) => {
            tracing::error!("contract/persona.json has no octipus preset");
            None
        }
        Err(err) => {
            tracing::error!(%err, "contract/persona.json unreadable");
            None
        }
    })
    .as_ref()
}

/// The presets as the narration bridge reads them: id → (persona name,
/// default narration, templates); empty when the data is unreadable.
pub(crate) fn narration_presets() -> HashMap<String, (String, String, HashMap<String, String>)> {
    data()
        .map(|d| {
            d.presets
                .iter()
                .map(|p| {
                    let templates = p
                        .narration_templates
                        .iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                        .collect();
                    (
                        p.id.clone(),
                        (p.name.clone(), p.defaults.narration.clone(), templates),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

// ── hand-over ────────────────────────────────────────────────────────────

/// Whether `/api/persona{rest}` reads a body the front must check first.
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    matches!(
        (method.as_str(), rest),
        ("PATCH", "") | ("PUT", "/appearance") | ("POST", "/facts")
    ) || (method == Method::PUT && rest.starts_with("/arms/"))
}

/// Whether Node answers this `/api/persona…` request; `body` is the
/// buffered body of a [`reads_body`] request. Decided before the pipeline.
pub(crate) fn to_node(method: &Method, rest: &str, headers: &HeaderMap, body: &[u8]) -> bool {
    let Some(data) = data() else { return true };
    // Percent escapes: Node decodes the parameter; keep one decoder.
    if rest.contains('%') {
        return true;
    }
    if let Some(role) = rest.strip_prefix("/arms/")
        && !data.builtin_roles.contains(&role.to_lowercase())
    {
        return true;
    }
    reads_body(method, rest) && json_body(headers, body).is_none()
}

/// `application/json` body as `JSON.parse` gives it, else `None`.
pub(crate) fn json_body(headers: &HeaderMap, body: &[u8]) -> Option<Value> {
    let ct = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    if !ct.to_ascii_lowercase().starts_with("application/json") {
        return None;
    }
    serde_json::from_slice(body).ok().map(js::normalize)
}

// ── profile rows ─────────────────────────────────────────────────────────

/// One `ProfileFact`; other members (`source`, `learnedAt`) ride along.
// ponytail: a fact whose key or value is not a string (only other code could
// write one into an assistant profile) fails the read with 500 where Node
// carries on; a `Value` model if such rows ever appear.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Fact {
    key: String,
    value: String,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

impl Fact {
    fn new(key: &str, value: &str, source: &str, now: &str) -> Self {
        let mut rest = Map::new();
        rest.insert("source".into(), source.into());
        rest.insert("learnedAt".into(), now.into());
        Self {
            key: key.into(),
            value: value.into(),
            rest,
        }
    }
}

struct Profile {
    id: String,
    name: String,
    facts: Vec<Fact>,
}

/// `new Date().toISOString()`: the `learnedAt` text and the `updated_at` value.
fn now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

const PROFILE_COLUMNS: &str = "id::text, name, COALESCE(facts, '[]'::jsonb)::text";

fn profile(row: Option<(String, String, String)>) -> Result<Option<Profile>, Failure> {
    row.map(|(id, name, facts)| {
        let facts = serde_json::from_str(&facts).map_err(|e| Failure::internal(e.to_string()))?;
        Ok(Profile { id, name, facts })
    })
    .transpose()
}

/// `findForUser`.
async fn find_for_user(db: &PgPool, user: &str) -> Result<Option<Profile>, Failure> {
    let row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PROFILE_COLUMNS} FROM profiles WHERE user_id = $1::uuid AND category = 'assistant' LIMIT 1"
    )))
    .bind(user)
    .fetch_optional(db)
    .await?;
    profile(row)
}

/// `findById`.
async fn find_by_id(db: &PgPool, id: &str) -> Result<Option<Profile>, Failure> {
    let row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PROFILE_COLUMNS} FROM profiles WHERE id = $1::uuid LIMIT 1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    profile(row)
}

fn facts_json(facts: &[Fact]) -> Result<String, Failure> {
    serde_json::to_string(facts).map_err(|e| Failure::internal(e.to_string()))
}

/// `update(profiles).set({ facts, updatedAt: new Date() })`; false when the row is gone.
async fn set_facts(db: &PgPool, id: &str, facts: &[Fact], now: &str) -> Result<bool, Failure> {
    let updated: Option<i32> = sqlx::query_scalar(
        "UPDATE profiles SET facts = $2::jsonb, updated_at = $3::timestamptz WHERE id = $1::uuid RETURNING 1",
    )
    .bind(id)
    .bind(facts_json(facts)?)
    .bind(now)
    .fetch_optional(db)
    .await?;
    Ok(updated.is_some())
}

/// `upsertFact`: the fact moves to the end with a fresh `learnedAt`.
async fn upsert_fact(
    db: &PgPool,
    id: &str,
    key: &str,
    value: &str,
    source: &str,
) -> Result<bool, Failure> {
    let Some(p) = find_by_id(db, id).await? else {
        return Ok(false);
    };
    let now = now();
    let mut facts: Vec<Fact> = p.facts.into_iter().filter(|f| f.key != key).collect();
    facts.push(Fact::new(key, value, source, &now));
    set_facts(db, id, &facts, &now).await
}

/// `removeFact`.
async fn remove_fact(db: &PgPool, id: &str, key: &str) -> Result<(), Failure> {
    if let Some(p) = find_by_id(db, id).await? {
        let facts: Vec<Fact> = p.facts.into_iter().filter(|f| f.key != key).collect();
        set_facts(db, id, &facts, &now()).await?;
    }
    Ok(())
}

/// `ensureProfile`: the user's assistant profile, created from the base preset.
async fn ensure_profile(db: &PgPool, data: &Data, user: &str) -> Result<Profile, Failure> {
    if let Some(p) = find_for_user(db, user).await? {
        return Ok(p);
    }
    let base = data.base();
    let now = now();
    let facts = [
        ("preset_id", base.id.as_str()),
        ("pronouns", &base.pronouns),
        ("tone", &base.tone),
        ("narration", &base.defaults.narration),
    ]
    .map(|(k, v)| Fact::new(k, v, "system", &now));
    let row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO profiles (user_id, name, category, relationship, is_user_profile, facts)
         VALUES ($1::uuid, $2, 'assistant', 'self', false, $3::jsonb) RETURNING {PROFILE_COLUMNS}"
    )))
    .bind(user)
    .bind(&base.name)
    .bind(facts_json(&facts)?)
    .fetch_one(db)
    .await?;
    profile(Some(row))?.ok_or_else(|| Failure::internal("insert returned no row"))
}

// ── fields and resolution ────────────────────────────────────────────────

/// `PersonaProfileRepository.toFields`.
struct Fields<'a> {
    preset_id: &'a str,
    pronouns: &'a str,
    tone: &'a str,
    narration: &'a str,
    extras: Vec<&'a str>,
}

fn find<'a>(facts: &'a [Fact], key: &str) -> Option<&'a str> {
    facts
        .iter()
        .find(|f| f.key == key)
        .map(|f| f.value.as_str())
}

fn fields(facts: &[Fact]) -> Fields<'_> {
    Fields {
        preset_id: find(facts, "preset_id").unwrap_or("octipus"),
        pronouns: find(facts, "pronouns").unwrap_or("it/we"),
        tone: find(facts, "tone").unwrap_or("dry"),
        narration: find(facts, "narration").unwrap_or("minimal"),
        extras: facts
            .iter()
            .filter(|f| f.key.starts_with("extra:"))
            .map(|f| f.value.as_str())
            .collect(),
    }
}

/// `toFields(profile).armPresets`, as the plain object Node builds: a
/// repeated role keeps its first position with the last value, and
/// `__proto__` (an assignment that sets no property) is left out.
fn arms(profile: Option<&Profile>) -> Value {
    let mut out = Map::new();
    for f in profile.map(|p| p.facts.as_slice()).unwrap_or_default() {
        if let Some(role) = f.key.strip_prefix("arm:")
            && role != "__proto__"
        {
            out.insert(role.to_owned(), f.value.clone().into());
        }
    }
    Value::Object(out)
}

/// `a || b` for strings.
fn or<'a>(a: &'a str, b: &'a str) -> &'a str {
    if a.is_empty() { b } else { a }
}

/// `ResolvedPersona` as `resolvePersonaForUser` returns it.
struct Resolved {
    preset: &'static Preset,
    profile_id: Option<String>,
    appearance: Option<Value>,
    name: String,
    pronouns: String,
    tone: String,
    narration: String,
    user_facts: Vec<String>,
}

/// `resolvePersonaForUser`: a failed profile read falls back to the base
/// persona, as Node's `catch` does.
async fn resolve(db: &PgPool, data: &'static Data, user: &str) -> Resolved {
    let base = data.base();
    let mut r = Resolved {
        preset: base,
        profile_id: None,
        appearance: None,
        name: base.name.clone(),
        pronouns: base.pronouns.clone(),
        tone: base.tone.clone(),
        narration: base.defaults.narration.clone(),
        user_facts: vec![],
    };
    let profile = match find_for_user(db, user).await {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(%err, user, "persona resolve: profile lookup failed — using base");
            None
        }
    };
    let Some(p) = profile else { return r };
    r.profile_id = Some(p.id.clone());
    if let Some(stored) = find(&p.facts, "appearance").filter(|s| !s.is_empty()) {
        match serde_json::from_str::<Value>(stored) {
            Ok(v) if data.is_appearance(&v) => {
                r.appearance = Some(json!({ "form": v["form"], "color": v["color"] }));
            }
            _ => tracing::warn!(user, "Ignoring invalid stored companion appearance"),
        }
    }
    r.name.clone_from(&p.name);
    let f = fields(&p.facts);
    r.preset = data.get(f.preset_id).unwrap_or_else(|| {
        tracing::warn!(
            user,
            preset_id = f.preset_id,
            "user persona preset not found in registry — falling back to base"
        );
        base
    });
    r.tone = or(f.tone, &r.preset.tone).to_owned();
    r.narration = or(f.narration, &r.preset.defaults.narration).to_owned();
    r.pronouns = or(f.pronouns, &r.preset.pronouns).to_owned();
    r.user_facts = f.extras.iter().map(|s| (*s).to_owned()).collect();
    r
}

impl Resolved {
    /// The whole object (PATCH, facts, reset); `undefined` members left out.
    fn full(&self) -> Value {
        let mut o = Map::new();
        o.insert("id".into(), self.preset.id.clone().into());
        if let Some(id) = &self.profile_id {
            o.insert("profileId".into(), id.clone().into());
        }
        if let Some(a) = &self.appearance {
            o.insert("appearance".into(), a.clone());
        }
        o.insert("name".into(), self.name.clone().into());
        o.insert("pronouns".into(), self.pronouns.clone().into());
        o.insert("tone".into(), self.tone.clone().into());
        o.insert("promptBlock".into(), self.prompt_block().into());
        o.insert("narration".into(), self.narration.clone().into());
        o.insert(
            "narrationTemplates".into(),
            Value::Object(self.preset.narration_templates.clone()),
        );
        o.insert(
            "signaturePhrases".into(),
            json!(self.preset.signature_phrases),
        );
        o.insert("userFacts".into(), json!(self.user_facts));
        o.insert("presetId".into(), self.preset.id.clone().into());
        Value::Object(o)
    }

    /// `renderPromptBlock`.
    fn prompt_block(&self) -> String {
        let rendered = replace_all(&self.preset.persona_prompt, "{{name}}", &self.name, false);
        let rendered = replace_all(&rendered, "{{pronouns}}", &self.pronouns, false);
        let rendered = replace_all(&rendered, "{{tone}}", &self.tone, false);
        let rendered = replace_all(&rendered, "Octipus", &self.name, true);
        let mut block = format!("--- PERSONA ---\n{}", js_trim(&rendered));
        if !self.user_facts.is_empty() {
            block.push_str("\n\nADDITIONAL FACTS THE USER HAS SET ABOUT YOU:\n");
            for f in &self.user_facts {
                block.push_str("- ");
                block.push_str(js_trim(f));
                block.push('\n');
            }
        }
        block.push_str("\n--- END PERSONA ---\n\n");
        block
    }
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `s.replaceAll(needle, replacement)`, or with `word` the regex
/// `/\bneedle\b/g` (ASCII word boundaries). The replacement is a pattern
/// (`GetSubstitution`): `$$`, `$&`, `` $` `` and `$'` expand, anything else
/// (no capture groups) stays literal.
fn replace_all(s: &str, needle: &str, replacement: &str, word: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for (start, _) in s.match_indices(needle) {
        let end = start + needle.len();
        // `match_indices` never overlaps; neither can two "Octipus".
        if word
            && ((start > 0 && is_word(bytes[start - 1]))
                || bytes.get(end).copied().is_some_and(is_word))
        {
            continue;
        }
        out.push_str(&s[last..start]);
        let mut rest = replacement;
        while let Some(i) = rest.find('$') {
            out.push_str(&rest[..i]);
            let tail = &rest[i + 1..];
            match tail.as_bytes().first() {
                Some(b'$') => out.push('$'),
                Some(b'&') => out.push_str(needle),
                Some(b'`') => out.push_str(&s[..start]),
                Some(b'\'') => out.push_str(&s[end..]),
                _ => {
                    out.push('$');
                    rest = tail;
                    continue;
                }
            }
            rest = &tail[1..];
        }
        out.push_str(rest);
        last = end;
    }
    out.push_str(&s[last..]);
    out
}

// ── commands (src/core/personas/commands.ts) ────────────────────────────

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.split(/\s+/)` of a trimmed string.
fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}'))
        .filter(|w| !w.is_empty())
}

/// `/persona name <X>`.
async fn rename(db: &PgPool, data: &Data, user: &str, name: &str) -> Result<String, Failure> {
    // `.replace(/^["']|["']$/g, '')`: one quote at each end.
    let t = js_trim(name);
    let t = t.strip_prefix(['"', '\'']).unwrap_or(t);
    let clean = t.strip_suffix(['"', '\'']).unwrap_or(t);
    if clean.is_empty() {
        return Ok("Provide a new name. Example: `/persona name Adam`".into());
    }
    if utf16_len(clean) > 40 {
        return Ok("Name too long (max 40 chars).".into());
    }
    let p = ensure_profile(db, data, user).await?;
    let updated: Option<i32> = sqlx::query_scalar(
        "UPDATE profiles SET name = $2, updated_at = $3::timestamptz WHERE id = $1::uuid RETURNING 1",
    )
    .bind(&p.id)
    .bind(clean)
    .bind(now())
    .fetch_optional(db)
    .await?;
    Ok(if updated.is_some() {
        format!("Renamed to **{clean}**. The arms remain unchanged. Continue.")
    } else {
        "Rename failed — profile vanished mid-call. Try again.".into()
    })
}

/// `/persona tone <tone>`.
async fn set_tone(db: &PgPool, data: &Data, user: &str, value: &str) -> Result<String, Failure> {
    let clean = js_trim(value).to_lowercase();
    if !TONES.contains(&clean.as_str()) {
        return Ok(format!(
            "Unknown tone \"{clean}\". Valid: dry | playful | neutral | professional | terse | verbose."
        ));
    }
    let p = ensure_profile(db, data, user).await?;
    upsert_fact(db, &p.id, "tone", &clean, "system").await?;
    Ok(format!("Tone set to **{clean}**."))
}

/// `/persona narration <off|min|chat>`.
async fn set_narration(
    db: &PgPool,
    data: &Data,
    user: &str,
    value: &str,
) -> Result<String, Failure> {
    let clean = js_trim(value).to_lowercase();
    let expand = match clean.as_str() {
        "min" => "minimal",
        "chat" => "chatty",
        c => c,
    };
    if !NARRATIONS.contains(&expand) {
        return Ok(format!(
            "Unknown narration value \"{clean}\". Valid: off | minimal | chatty."
        ));
    }
    let p = ensure_profile(db, data, user).await?;
    upsert_fact(db, &p.id, "narration", expand, "system").await?;
    Ok(format!("Narration set to **{expand}**."))
}

/// `/persona say <fact>`.
async fn add_fact(db: &PgPool, data: &Data, user: &str, fact: &str) -> Result<String, Failure> {
    let clean = js_trim(fact);
    if utf16_len(clean) < 4 {
        return Ok(
            "Provide a longer fact. Example: `/persona say always answer in bullets`".into(),
        );
    }
    if utf16_len(clean) > 280 {
        return Ok(
            "Fact too long (max 280 chars). Split into multiple `/persona say` calls.".into(),
        );
    }
    let p = ensure_profile(db, data, user).await?;
    // `addExtraFact`: the next index after the largest numeric `extra:<n>`.
    if let Some(row) = find_by_id(db, &p.id).await? {
        let next = row
            .facts
            .iter()
            .filter_map(|f| f.key.strip_prefix("extra:"))
            .filter_map(js_number)
            .reduce(f64::max)
            .map_or(0.0, |max| max + 1.0);
        let now = now();
        let mut facts = row.facts;
        facts.push(Fact::new(
            &format!("extra:{}", js::number_to_string(next)),
            clean,
            "user",
            &now,
        ));
        set_facts(db, &p.id, &facts, &now).await?;
    }
    Ok("Noted. The fact has been added to the persona.".into())
}

/// `/persona reset`.
async fn reset_persona(db: &PgPool, data: &Data, user: &str) -> Result<String, Failure> {
    let p = ensure_profile(db, data, user).await?;
    let now = now();
    let facts = [
        ("preset_id", "octipus"),
        ("pronouns", "it/we"),
        ("tone", "dry"),
        ("narration", "minimal"),
    ]
    .map(|(k, v)| Fact::new(k, v, "system", &now));
    sqlx::query(
        "UPDATE profiles SET name = 'Octipus', facts = $2::jsonb, updated_at = $3::timestamptz WHERE id = $1::uuid",
    )
    .bind(&p.id)
    .bind(facts_json(&facts)?)
    .bind(&now)
    .execute(db)
    .await?;
    Ok("Persona reset to Octipus default. Tone: dry. Narration: minimal.".into())
}

/// `/persona arm <role> <preset|off>`; [`to_node`] already left every
/// non-built-in role to Node.
async fn set_arm(db: &PgPool, data: &Data, user: &str, args: &str) -> Result<String, Failure> {
    let mut w = words(js_trim(args));
    let role = w.next().unwrap_or_default().to_lowercase();
    let preset = w.next().unwrap_or_default().to_lowercase();
    if role.is_empty() || preset.is_empty() {
        return Ok("Usage: `/persona arm <role> <preset|off>`. Example: `/persona arm review terse-engineer`.".into());
    }
    if !data.builtin_roles.contains(&role) {
        return Err(Failure::internal(
            "a non-built-in role reached a native arm route",
        ));
    }
    let p = ensure_profile(db, data, user).await?;
    let key = format!("arm:{role}");
    if matches!(preset.as_str(), "off" | "none" | "clear") {
        remove_fact(db, &p.id, &key).await?;
        return Ok(format!(
            "**{role}** no longer has its own voice — it runs with no persona, as before."
        ));
    }
    let Some(found) = data.get(&preset) else {
        return Ok(format!(
            "Preset \"{preset}\" not found. Use `/persona personas` to list."
        ));
    };
    upsert_fact(db, &p.id, &key, &found.id, "user").await?;
    Ok(format!(
        "**{role}** now speaks as **{}** ({}, tone: {}).",
        found.id, found.display_name, found.tone
    ))
}

/// `/persona use <preset_id>`.
async fn use_preset(
    db: &PgPool,
    data: &Data,
    user: &str,
    preset_id: &str,
) -> Result<String, Failure> {
    let clean = js_trim(preset_id);
    if clean.is_empty() {
        return Ok(
            "Provide a preset id. Example: `/persona use mentor`. Use `/persona personas` to list."
                .into(),
        );
    }
    let Some(preset) = data.get(clean) else {
        return Ok(format!(
            "Preset \"{clean}\" not found. Use `/persona personas` to list."
        ));
    };
    let p = ensure_profile(db, data, user).await?;
    for (key, value) in [
        ("preset_id", &preset.id),
        ("tone", &preset.tone),
        ("pronouns", &preset.pronouns),
        ("narration", &preset.defaults.narration),
    ] {
        upsert_fact(db, &p.id, key, value, "system").await?;
    }
    Ok(format!(
        "Switched to preset **{}** ({}).",
        preset.id, preset.display_name
    ))
}

/// `handlePersonaCommand`: `/persona [subcommand] [args...]` of the gateway
/// command registry, as the text shown to the user.
///
/// # Errors
/// The persona data is unreadable or the database fails.
pub(crate) async fn command(db: &PgPool, user: &str, raw_args: &str) -> Result<String, String> {
    let data = data().ok_or("persona data unreadable")?;
    let args = js_trim(raw_args);
    let fail = |e: Failure| e.to_string();
    if args.is_empty() || args == "show" {
        ensure_profile(db, data, user).await.map_err(fail)?;
        let p = resolve(db, data, user).await;
        let mut lines = vec![
            format!("**Active persona**: {} ({})", p.name, p.preset.id),
            format!(
                "Tone: {}   Narration: {}   Pronouns: {}",
                p.tone, p.narration, p.pronouns
            ),
        ];
        if !p.user_facts.is_empty() {
            lines.push(String::new());
            lines.push("Self-facts you added:".into());
            lines.extend(p.user_facts.iter().map(|f| format!("  • {f}")));
        }
        return Ok(lines.join("\n"));
    }
    let sub = words(args).next().unwrap_or_default();
    let rest = js_trim(&args[sub.len()..]);
    let out = match sub.to_lowercase().as_str() {
        "name" => rename(db, data, user, rest).await,
        "tone" => set_tone(db, data, user, rest).await,
        "narration" => set_narration(db, data, user, rest).await,
        "say" => add_fact(db, data, user, rest).await,
        "reset" => reset_persona(db, data, user).await,
        "personas" | "list" => Ok(format!(
            "Available personas:\n{}",
            data.presets
                .iter()
                .map(|p| format!(
                    "  • **{}** — {} (tone: {}){}",
                    p.id,
                    p.display_name,
                    p.tone,
                    if p.is_default { "  _default_" } else { "" }
                ))
                .collect::<Vec<_>>()
                .join("\n")
        )),
        "use" => use_preset(db, data, user, rest).await,
        "arms" => {
            let profile = find_for_user(db, user).await.map_err(fail)?;
            let arms = arms(profile.as_ref());
            let entries = arms.as_object().map(Map::iter).into_iter().flatten();
            let lines: Vec<String> = entries
                .map(|(role, preset)| {
                    format!("  • **{role}** → {}", preset.as_str().unwrap_or_default())
                })
                .collect();
            Ok(if lines.is_empty() {
                "No arm has its own voice yet — every specialist runs with no persona. Bind one with `/persona arm <role> <preset>`.".into()
            } else {
                format!("Arms with their own voice:\n{}", lines.join("\n"))
            })
        }
        "arm" => {
            // ponytail: ROLE_CONFIGS here is the built-in roles of
            // contract/persona.json; an install's own role folders are not
            // known to Rust yet (the same split as `to_node`).
            let role = words(rest).next().unwrap_or_default().to_lowercase();
            if !role.is_empty()
                && words(rest).nth(1).is_some()
                && !data.builtin_roles.contains(&role)
            {
                let mut roles: Vec<&str> = data.builtin_roles.iter().map(String::as_str).collect();
                roles.sort_unstable();
                return Ok(format!(
                    "Unknown role \"{role}\". Valid roles: {}.",
                    roles.join(", ")
                ));
            }
            set_arm(db, data, user, rest).await
        }
        _ => Ok(format!(
            "Unknown persona subcommand: `{sub}`. Available:\n  `/persona`                — show current persona\n  `/persona name <X>`       — rename\n  `/persona tone <tone>`    — set tone (dry|playful|neutral|professional|terse|verbose)\n  `/persona narration <X>`  — off | minimal | chatty\n  `/persona say <fact>`     — add a self-fact\n  `/persona reset`          — restore Octipus default\n  `/persona personas`       — list available presets\n  `/persona use <preset>`   — switch to a different preset\n  `/persona arms`           — show which arms have their own voice\n  `/persona arm <role> <preset|off>` — shadow one arm's voice"
        )),
    };
    out.map_err(fail)
}

// ── routes ───────────────────────────────────────────────────────────────

struct Ctx<'a> {
    db: &'a PgPool,
    data: &'static Data,
}

fn ctx(state: &AppState) -> Result<Ctx<'_>, Failure> {
    Ok(Ctx {
        db: state.db()?,
        data: data().ok_or_else(|| Failure::internal("persona data unreadable"))?,
    })
}

/// The caller's id, or the route's own 401 (`!user || user.id === 'system'`).
fn user_id(p: &Principal) -> Result<&str, Reply> {
    match &p.user {
        Some(u) if u.id != "system" => Ok(&u.id),
        _ => Err(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "unauthenticated" }),
        )),
    }
}

/// The body as an object (JSON checked by [`to_node`]); else the route schema's 422.
fn body(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(Failure::Validation("body".into())),
    }
}

/// An optional `t.String({ minLength, maxLength })` member (UTF-16 lengths).
fn opt_string<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if (min..=max).contains(&utf16_len(s)) => Ok(Some(s)),
        Some(_) => Err(Failure::Validation("body".into())),
    }
}

/// `typeof v === 'string' && v.length > 0`.
fn given(v: Option<&str>) -> Option<&str> {
    v.filter(|s| !s.is_empty())
}

fn required_string<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<&'a str, Failure> {
    opt_string(b, key, min, max)?.ok_or_else(|| Failure::Validation("body".into()))
}

macro_rules! user_or_reply {
    ($p:expr) => {
        match user_id(&$p) {
            Ok(u) => u,
            Err(reply) => return Ok(reply),
        }
    };
}

/// `GET /api/persona`.
pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = user_or_reply!(p);
    let c = ctx(&state)?;
    let r = resolve(c.db, c.data, user).await;
    Ok(Reply::ok(json!({
        "id": r.preset.id,
        "presetId": r.preset.id,
        "name": r.name,
        "appearance": r.appearance.unwrap_or_else(|| c.data.companion.default.clone()),
        "pronouns": r.pronouns,
        "tone": r.tone,
        "narration": r.narration,
        "signaturePhrases": r.preset.signature_phrases,
        "userFacts": r.user_facts,
    })))
}

/// `GET /api/persona/presets`.
pub(crate) async fn presets(State(state): State<Arc<AppState>>) -> Result<Reply, Failure> {
    let c = ctx(&state)?;
    let presets: Vec<Value> = c
        .data
        .presets
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "displayName": p.display_name,
                "name": p.name,
                "pronouns": p.pronouns,
                "tone": p.tone,
                "isDefault": p.is_default,
                "narration": p.defaults.narration,
                "signaturePhrases": p.signature_phrases,
            })
        })
        .collect();
    Ok(Reply::ok(json!({ "presets": presets })))
}

/// `PATCH /api/persona` `{ name?, tone?, narration?, presetId? }`.
pub(crate) async fn patch(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let name = opt_string(&b, "name", 1, 40)?;
    let tone = opt_string(&b, "tone", 0, usize::MAX)?;
    let narration = opt_string(&b, "narration", 0, usize::MAX)?;
    let preset_id = opt_string(&b, "presetId", 0, usize::MAX)?;
    let user = user_or_reply!(p);
    let c = ctx(&state)?;
    let mut messages: Vec<String> = vec![];
    if let Some(v) = given(preset_id) {
        messages.push(use_preset(c.db, c.data, user, v).await?);
    }
    if let Some(v) = given(name) {
        messages.push(rename(c.db, c.data, user, v).await?);
    }
    if let Some(v) = given(tone) {
        messages.push(set_tone(c.db, c.data, user, v).await?);
    }
    if let Some(v) = given(narration) {
        messages.push(set_narration(c.db, c.data, user, v).await?);
    }
    if messages.is_empty() {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "no fields to update" }),
        ));
    }
    let persona = resolve(c.db, c.data, user).await.full();
    Ok(Reply::ok(
        json!({ "messages": messages, "persona": persona }),
    ))
}

/// `PUT /api/persona/appearance` `{ form, color }` (no other members).
pub(crate) async fn appearance(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let c = ctx(&state)?;
    let closed = b.keys().all(|k| k == "form" || k == "color");
    if !closed || !c.data.is_appearance(&Value::Object(b.clone())) {
        return Err(Failure::Validation("body".into()));
    }
    let user = user_or_reply!(p);
    let appearance = Value::Object(b);
    let profile = ensure_profile(c.db, c.data, user).await?;
    if !upsert_fact(
        c.db,
        &profile.id,
        "appearance",
        &js::stringify(&appearance),
        "user",
    )
    .await?
    {
        return Ok(Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": "Persona changed while saving. Please try again." }),
        ));
    }
    Ok(Reply::ok(json!({ "appearance": appearance })))
}

/// `POST /api/persona/facts` `{ fact }`.
pub(crate) async fn add_fact_route(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let fact = required_string(&b, "fact", 4, 280)?;
    let user = user_or_reply!(p);
    let c = ctx(&state)?;
    let text = add_fact(c.db, c.data, user, fact).await?;
    if text.contains("longer fact") || text.contains("too long") {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": text }),
        ));
    }
    let persona = resolve(c.db, c.data, user).await.full();
    Ok(Reply::ok(json!({ "message": text, "persona": persona })))
}

/// `DELETE /api/persona/facts/{idx}`: the idx-th `extra:` fact.
pub(crate) async fn delete_fact(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(idx): Path<String>,
) -> Result<Reply, Failure> {
    let user = user_or_reply!(p);
    let c = ctx(&state)?;
    let idx = match js_number(&idx) {
        Some(n) if n.is_finite() && n >= 0.0 => n,
        _ => {
            return Ok(Reply::status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "invalid index" }),
            ));
        }
    };
    let Some(profile) = find_for_user(c.db, user).await? else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "no persona profile" }),
        ));
    };
    // `array[idx]`: only an integral index names an element (`-0` is `0`).
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let target = (idx.fract() == 0.0 && idx < 1e15)
        .then(|| {
            profile
                .facts
                .iter()
                .filter(|f| f.key.starts_with("extra:"))
                .nth(idx as usize)
        })
        .flatten()
        .map(|f| f.key.clone());
    let Some(target) = target else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "fact not found" }),
        ));
    };
    let remaining: Vec<Fact> = profile
        .facts
        .into_iter()
        .filter(|f| f.key != target)
        .collect();
    set_facts(c.db, &profile.id, &remaining, &now()).await?;
    let persona = resolve(c.db, c.data, user).await.full();
    Ok(Reply::ok(json!({ "persona": persona })))
}

/// `GET /api/persona/arms`.
pub(crate) async fn list_arms(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = user_or_reply!(p);
    let c = ctx(&state)?;
    let profile = find_for_user(c.db, user).await?;
    Ok(Reply::ok(json!({ "arms": arms(profile.as_ref()) })))
}

/// `PUT /api/persona/arms/{role}` `{ presetId }`: 400 with the command's
/// text unless the stored binding of `role` (as written) is `presetId`.
pub(crate) async fn put_arm(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(role): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let preset_id = required_string(&b, "presetId", 1, usize::MAX)?;
    let user = user_or_reply!(p);
    let c = ctx(&state)?;
    let text = set_arm(c.db, c.data, user, &format!("{role} {preset_id}")).await?;
    let profile = find_for_user(c.db, user).await?;
    let arms = arms(profile.as_ref());
    if arms.get(&role).and_then(Value::as_str) != Some(preset_id) {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": text }),
        ));
    }
    Ok(Reply::ok(json!({ "message": text, "arms": arms })))
}

/// `DELETE /api/persona/arms/{role}`.
pub(crate) async fn delete_arm(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(role): Path<String>,
) -> Result<Reply, Failure> {
    let user = user_or_reply!(p);
    let c = ctx(&state)?;
    let text = set_arm(c.db, c.data, user, &format!("{role} off")).await?;
    let profile = find_for_user(c.db, user).await?;
    Ok(Reply::ok(
        json!({ "message": text, "arms": arms(profile.as_ref()) }),
    ))
}

/// `POST /api/persona/reset`.
pub(crate) async fn reset(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = user_or_reply!(p);
    let c = ctx(&state)?;
    let text = reset_persona(c.db, c.data, user).await?;
    let persona = resolve(c.db, c.data, user).await.full();
    Ok(Reply::ok(json!({ "message": text, "persona": persona })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_data_loads_with_its_base_preset() {
        let d = data().unwrap();
        assert_eq!(d.base().id, "octipus");
        assert!(d.builtin_roles.iter().any(|r| r == "review"));
        assert!(d.is_appearance(&json!({ "form": "ink", "color": "coral" })));
        assert!(!d.is_appearance(&json!({ "form": "ink", "color": "toString" })));
        assert!(!d.is_appearance(&json!(["ink", "coral"])));
    }

    #[test]
    fn replace_all_follows_get_substitution_and_word_boundaries() {
        assert_eq!(
            replace_all("Hi {{name}}!", "{{name}}", "A$$B", false),
            "Hi A$B!"
        );
        assert_eq!(
            replace_all("x{{name}}y", "{{name}}", "[$&|$`|$']", false),
            "x[{{name}}|x|y]y"
        );
        assert_eq!(
            replace_all("a{{name}}", "{{name}}", "$1$<n>$", false),
            "a$1$<n>$"
        );
        assert_eq!(
            replace_all(
                "Octipus, octipus.yaml, Octipus_x, Octipus.",
                "Octipus",
                "Ada",
                true
            ),
            "Ada, octipus.yaml, Octipus_x, Ada."
        );
        assert_eq!(
            replace_all("OctipusOctipus Octipus", "Octipus", "N", true),
            "OctipusOctipus N"
        );
    }

    #[test]
    fn arms_keep_first_position_and_skip_proto() {
        let f = |k: &str, v: &str| Fact::new(k, v, "user", "t");
        let p = Profile {
            id: String::new(),
            name: String::new(),
            facts: vec![
                f("arm:qa", "a"),
                f("arm:__proto__", "b"),
                f("tone", "dry"),
                f("arm:review", "c"),
                f("arm:qa", "d"),
            ],
        };
        assert_eq!(arms(Some(&p)).to_string(), r#"{"qa":"d","review":"c"}"#);
        assert_eq!(arms(None), json!({}));
    }

    #[test]
    fn hand_over_keeps_runtime_roles_escapes_and_odd_bodies_with_node() {
        let json_ct = {
            let mut h = HeaderMap::new();
            h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            h
        };
        let put = Method::PUT;
        assert!(!to_node(
            &put,
            "/arms/Review",
            &json_ct,
            br#"{"presetId":"x"}"#
        ));
        assert!(to_node(
            &put,
            "/arms/no-such-role",
            &json_ct,
            br#"{"presetId":"x"}"#
        ));
        assert!(to_node(&Method::DELETE, "/arms/constructor", &json_ct, b""));
        assert!(!to_node(
            &Method::DELETE,
            "/arms/qa",
            &HeaderMap::new(),
            b""
        ));
        assert!(to_node(
            &Method::DELETE,
            "/facts/%31",
            &HeaderMap::new(),
            b""
        ));
        assert!(to_node(
            &Method::PATCH,
            "",
            &HeaderMap::new(),
            br#"{"name":"x"}"#
        ));
        assert!(to_node(&Method::PATCH, "", &json_ct, b"{bad"));
        assert!(!to_node(&Method::PATCH, "", &json_ct, b"[]"));
        assert!(!to_node(&Method::POST, "/reset", &HeaderMap::new(), b""));
    }

    #[test]
    fn prompt_block_renders_rename_and_facts() {
        let d = data().unwrap();
        let r = Resolved {
            preset: d.base(),
            profile_id: None,
            appearance: None,
            name: "Ada".into(),
            pronouns: "she".into(),
            tone: "dry".into(),
            narration: "off".into(),
            user_facts: vec!["  be brief ".into()],
        };
        let block = r.prompt_block();
        assert!(block.starts_with("--- PERSONA ---\n"));
        assert!(!block.contains("{{name}}"));
        assert!(block.ends_with("\n\nADDITIONAL FACTS THE USER HAS SET ABOUT YOU:\n- be brief\n\n--- END PERSONA ---\n\n"));
    }
    #[test]
    fn string_validation_uses_utf16_and_distinguishes_absent_from_null() {
        let valid = json!({"name": "🦀".repeat(20)});
        let valid = valid.as_object().unwrap();
        assert_eq!(
            utf16_len(opt_string(valid, "name", 1, 40).unwrap().unwrap()),
            40
        );
        assert_eq!(opt_string(valid, "absent", 1, 40).unwrap(), None);
        for value in [
            json!(null),
            json!(false),
            json!(40),
            json!([]),
            json!({}),
            json!(""),
            json!("🦀".repeat(21)),
        ] {
            let b = json!({"name": value});
            assert!(opt_string(b.as_object().unwrap(), "name", 1, 40).is_err());
        }
        assert!(required_string(&Map::new(), "fact", 4, 280).is_err());
        assert!(body(&Bytes::from_static(b"null")).is_err());
        assert!(body(&Bytes::from_static(b"[]")).is_err());
        assert!(body(&Bytes::from_static(b"{}")).is_ok());
    }

    #[test]
    fn persona_words_follow_javascript_whitespace_boundaries() {
        assert_eq!(
            words("\u{feff}qa\u{a0}mentor\u{2028}off").collect::<Vec<_>>(),
            ["qa", "mentor", "off"]
        );
        assert_eq!(
            words("qa\u{85}mentor").collect::<Vec<_>>(),
            ["qa\u{85}mentor"]
        );
        assert_eq!(given(Some("")), None);
        assert_eq!(given(Some(" ")), Some(" "));
    }
}
