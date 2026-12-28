//! `/api/notes` writes and single-note reads in the personal scope
//! (src/api/routes/notes.ts over `NoteService`, src/core/knowledge/notes.ts):
//! save, capture, the daily note, move, archive, restore, hard delete,
//! `GET /notes/{id}` and its suggestions. The `[[wikilink]]`/`#tag` parser
//! (src/core/knowledge/wikilink.ts), the edge sync of
//! `KnowledgeLinkRepository`, and the re-index of a note without an
//! embedding model (its earlier chunks dropped, the note recorded for the
//! catch-up, `src/core/rag/index-backlog.ts`).
//!
//! A save normalizes its to-do markers and reconciles the to-dos whose
//! lines it ticked ([`note_lines::reconcile`]); a write carrying a
//! credential template is Node's policy refusal (500); a capture day is
//! read as `normalizeDay` reads it ([`normalize_day`]).
//!
//! In a space ([`super::notes::Area`]) each route works on the space's
//! notes as Node's `SpaceNoteRepo`: the role is checked before a write, a
//! note's text is written through the live document hub
//! ([`super::notes_space::write_text`]) with a revision, and a note open in
//! an editor reads as its live text.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use octipus_models::content::Content;
use octipus_rag::{sha256_hex, slugify};
use regress::Regex;
use serde_json::{Map, Value, json};
// Every dynamic SQL string below interpolates only constants of this module
// and of `notes`.
use sqlx::{AssertSqlSafe, PgPool, Postgres, QueryBuilder};

use super::knowledge::embedding_on;
use super::notes::{
    Area, OWNER, PERSONAL, PERSONAL_DAY, PERSONAL_SLUG, ROW_JSON, area_or_reply, body_object,
    by_slug, by_slug_in, day_exists, day_shape, opt_str, personal, rows, utf16_len,
};
use super::notes_space::{self, Space};
use super::notifications::query_map;
use super::tasks::note_lines;
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply, js_trim};
use octipus_collab::hub::{Origin, RevisionKind};

/// A to-do marker's prefix (src/shared/note-todos.ts).
pub(crate) const MARKER: &str = "^todo-";

/// `INDEX_DEBOUNCE_MS`: a deferred re-index runs this long after the last save.
const INDEX_DEBOUNCE: Duration = Duration::from_secs(5);

/// `notInSharedWorkspace` of an `embeddings` (`e`) row.
const E_NOT_IN_SPACE: &str = "(e.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = e.workspace_id AND pw.kind = 'personal'))";

/// `linkScope` of a personal scope on `knowledge_links` (`k`): `$1` user.
pub(crate) const K_PERSONAL: &str = "k.user_id = $1::uuid
    AND (k.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = k.workspace_id AND pw.kind = 'personal'))";

macro_rules! scope_or_reply {
    ($p:expr) => {
        match personal(&$p) {
            Ok((user, ws)) => Scope { user, ws },
            Err(reply) => return Ok(reply),
        }
    };
}

/// A personal scope: the user and the request's workspace.
#[derive(Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) user: &'a str,
    pub(crate) ws: Option<&'a str>,
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn not_found() -> Reply {
    Reply::status(StatusCode::NOT_FOUND, json!({ "error": "Note not found" }))
}

/// A string member of a note row (`""` when absent or null).
pub(crate) fn text<'a>(note: &'a Value, key: &str) -> &'a str {
    note.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `linkScope` of a member's space scope on `knowledge_links` (`k`): `$1` space.
const K_SPACE: &str = "k.workspace_id = $1::uuid";

/// `assertNoCredentialTemplates`: a `{{secret:` or `${vault.` in any
/// string or key.
pub(crate) fn carries_template(value: &Value) -> bool {
    static TEMPLATE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"\{\{\s*secret\s*:|\$\{\s*vault\s*\.", "i").ok());
    let hit = |s: &str| TEMPLATE.as_ref().is_none_or(|re| re.find(s).is_some());
    match value {
        Value::String(s) => hit(s),
        Value::Array(items) => items.iter().any(carries_template),
        Value::Object(m) => m.iter().any(|(k, v)| hit(k) || carries_template(v)),
        _ => false,
    }
}

/// `normalizeDay(day ?? today)`: a `YYYY-MM-DD` day must exist; anything
/// else is read as `new Date(day)` and taken as its UTC day. `None`: the
/// route's `Invalid date for daily note`.
// ponytail: `new Date` here reads the ISO forms clients send
// ([`super::spaces::parse_js_date`]); V8's free forms ("Dec 5 2026") are
// refused. Port its legacy parser if a client is seen sending one.
pub(crate) fn normalize_day(day: Option<&str>) -> Option<String> {
    let Some(day) = day else { return Some(today()) };
    if day_shape(day) {
        return day_exists(day).then(|| day.to_owned());
    }
    let ms = super::spaces::parse_js_date(day)?;
    #[allow(clippy::cast_possible_truncation)]
    let at = chrono::DateTime::from_timestamp_millis(ms as i64)?;
    Some(at.format("%Y-%m-%d").to_string())
}

pub(crate) fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

// ── wikilink.ts ──────────────────────────────────────────────────────────

/// One `[[wikilink]]`: its canonical `ref` and the alias after `|`.
#[derive(Debug, PartialEq, Eq)]
struct WikiLink {
    target: String,
    r#ref: String,
    alias: Option<String>,
}

struct Patterns {
    fence: Regex,
    inline: Regex,
    wikilink: Regex,
    tag: Regex,
    frontmatter: Regex,
}

fn patterns() -> Result<&'static Patterns, Failure> {
    static P: LazyLock<Result<Patterns, String>> = LazyLock::new(|| {
        let re = |p: &str| Regex::new(p).map_err(|e| e.to_string());
        Ok(Patterns {
            fence: re(r"(^|\n)[ \t]*(```|~~~)[\s\S]*?\2(?=\n|$)")?,
            inline: re(r"`[^`\n]*`")?,
            wikilink: re(r"\[\[([^\]]+?)\]\]")?,
            tag: re(r"(?:^|\s)#([a-zA-Z0-9_/-]*[a-zA-Z_/-][a-zA-Z0-9_/-]*)")?,
            frontmatter: re(r"^﻿?---\n[\s\S]*?\n---\n?")?,
        })
    });
    P.as_ref().map_err(|e| Failure::internal(e.clone()))
}

/// `replace(re, f)` with a global pattern.
fn replace_all(re: &Regex, s: &str, f: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for m in re.find_iter(s) {
        let r = m.range();
        out.push_str(&s[last..r.start]);
        out.push_str(&f(&s[r.clone()]));
        last = r.end;
    }
    out.push_str(&s[last..]);
    out
}

/// `stripCode`: fenced blocks become their newlines, inline code a space.
fn strip_code(p: &Patterns, markdown: &str) -> String {
    let fenced = replace_all(&p.fence, markdown, |m| "\n".repeat(m.matches('\n').count()));
    replace_all(&p.inline, &fenced, |_| " ".to_owned())
}

/// `stripFrontmatter`: a leading `--- … ---` block is not parsed for links.
fn strip_frontmatter<'a>(p: &Patterns, body: &'a str) -> &'a str {
    p.frontmatter
        .find(body)
        .map_or(body, |m| &body[m.range().end..])
}

/// `parseLinks`: the wikilinks (by ref+alias+heading, first kept) and the
/// lower-cased tags, outside code.
fn parse_links(p: &Patterns, markdown: &str) -> (Vec<WikiLink>, Vec<String>) {
    let text = strip_code(p, markdown);
    let mut links = vec![];
    let mut seen = HashSet::new();
    for m in p.wikilink.find_iter(&text) {
        let Some(inner) = m.group(1) else { continue };
        let mut rest = &text[inner];
        let mut alias = None;
        if let Some(pipe) = rest.find('|') {
            alias = Some(js_trim(&rest[pipe + 1..]).to_owned()).filter(|a| !a.is_empty());
            rest = &rest[..pipe];
        }
        let mut heading = None;
        if let Some(hash) = rest.find('#') {
            heading = Some(js_trim(&rest[hash + 1..]).to_owned()).filter(|h| !h.is_empty());
            rest = &rest[..hash];
        }
        let target = js_trim(rest).to_owned();
        let r#ref = slugify(&target);
        if r#ref.is_empty() || !seen.insert((r#ref.clone(), alias.clone(), heading)) {
            continue;
        }
        links.push(WikiLink {
            target,
            r#ref,
            alias,
        });
    }
    let mut tags = vec![];
    for m in p.tag.find_iter(&text) {
        let Some(g) = m.group(1) else { continue };
        let mut tag = String::new();
        for c in text[g].to_ascii_lowercase().chars() {
            if !(c == '/' && tag.ends_with('/')) {
                tag.push(c);
            }
        }
        let tag = tag.trim_matches('/').to_owned();
        if !tag.is_empty() && !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    (links, tags)
}

// ── repository ───────────────────────────────────────────────────────────

/// `getById` under the personal workspace rule.
pub(crate) async fn note_by_id(
    db: &PgPool,
    s: Scope<'_>,
    id: &str,
) -> Result<Option<Value>, Failure> {
    note_in(db, PERSONAL, (s.user, s.ws), id).await
}

/// [`note_by_id`] under `rule` ([`Area::rule`]).
pub(crate) async fn note_in(
    db: &PgPool,
    rule: &str,
    (user, ws): (&str, Option<&str>),
    id: &str,
) -> Result<Option<Value>, Failure> {
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notes n WHERE n.id = $3::uuid AND {rule} LIMIT 1"
    )))
    .bind(user)
    .bind(ws)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `getByIds` under the personal workspace rule (unordered, as Drizzle's).
pub(crate) async fn notes_by_ids(
    db: &PgPool,
    s: Scope<'_>,
    ids: &[String],
) -> Result<Vec<Value>, Failure> {
    notes_in(db, PERSONAL, (s.user, s.ws), ids).await
}

/// [`notes_by_ids`] under `rule`.
async fn notes_in(
    db: &PgPool,
    rule: &str,
    (user, ws): (&str, Option<&str>),
    ids: &[String],
) -> Result<Vec<Value>, Failure> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notes n WHERE {rule} AND n.id = ANY($3::uuid[])"
    )))
    .bind(user)
    .bind(ws)
    .bind(ids)
    .fetch_all(db)
    .await?;
    rows(&texts)
}

/// `resolveSlug`: the note at `slug`, else the active one moved away from it.
pub(crate) async fn resolve_slug(
    db: &PgPool,
    s: Scope<'_>,
    slug: &str,
) -> Result<Option<Value>, Failure> {
    resolve_slug_in(db, PERSONAL_SLUG, (s.user, s.ws), slug).await
}

/// [`resolve_slug`] under `rule`.
async fn resolve_slug_in(
    db: &PgPool,
    rule: &str,
    (user, ws): (&str, Option<&str>),
    slug: &str,
) -> Result<Option<Value>, Failure> {
    if let Some(note) = by_slug_in(db, rule, (user, ws), slug).await? {
        return Ok(Some(note));
    }
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notes n WHERE {rule} AND n.archived_at IS NULL
           AND (n.frontmatter -> 'movedFrom') @> $3::jsonb
         ORDER BY n.workspace_id IS NULL, n.created_at, n.id LIMIT 1"
    )))
    .bind(user)
    .bind(ws)
    .bind(json!([slug]).to_string())
    .fetch_optional(db)
    .await?;
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `releaseMovedFrom`: take `slug` out of every other note's `movedFrom`.
async fn release_moved_from(
    db: &PgPool,
    s: Scope<'_>,
    slug: &str,
    keep: &str,
) -> Result<(), Failure> {
    release_moved_from_in(db, PERSONAL, (s.user, s.ws), slug, keep).await
}

/// [`release_moved_from`] under `rule`.
async fn release_moved_from_in(
    db: &PgPool,
    rule: &str,
    (user, ws): (&str, Option<&str>),
    slug: &str,
    keep: &str,
) -> Result<(), Failure> {
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE notes n SET frontmatter = jsonb_set(n.frontmatter, '{{movedFrom}}'::text[], (n.frontmatter -> 'movedFrom') - $3::text)
         WHERE {rule} AND (n.frontmatter -> 'movedFrom') @> $4::jsonb AND n.id <> $5::uuid"
    )))
    .bind(user)
    .bind(ws)
    .bind(slug)
    .bind(json!([slug]).to_string())
    .bind(keep)
    .execute(db)
    .await?;
    Ok(())
}

/// `noteMovedFrom`: the string members of `frontmatter.movedFrom`.
fn moved_from(note: &Value) -> Vec<String> {
    note.pointer("/frontmatter/movedFrom")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
}

// ── knowledge links ──────────────────────────────────────────────────────

/// `syncWikilinks`: the note's `wikilink` edges become its links and tags.
async fn sync_wikilinks(
    db: &PgPool,
    note: &Value,
    links: &[WikiLink],
    tags: &[String],
    agent: Option<&str>,
) -> Result<(usize, usize), Failure> {
    // (link type, to type, ref, label) by `${linkType}:${ref}`, first position kept.
    let mut desired: Vec<(&str, Option<&str>, &str, Option<&str>)> = vec![];
    let mut at: HashMap<(&str, &str), usize> = HashMap::new();
    for link in links {
        let entry = (
            "references",
            None,
            link.r#ref.as_str(),
            link.alias.as_deref(),
        );
        if let Some(&i) = at.get(&("references", link.r#ref.as_str())) {
            desired[i] = entry;
        } else {
            at.insert(("references", link.r#ref.as_str()), desired.len());
            desired.push(entry);
        }
    }
    for tag in tags {
        if at.insert(("tagged", tag.as_str()), desired.len()).is_none() {
            desired.push(("tagged", Some("tag"), tag.as_str(), None));
        }
    }
    let (user, ws, id) = (
        text(note, "userId"),
        note.get("workspaceId").and_then(Value::as_str),
        text(note, "id"),
    );
    let existing: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id::text, link_type, to_ref FROM knowledge_links
         WHERE user_id = $1::uuid AND from_type = 'note' AND from_id = $2::uuid AND origin = 'wikilink'",
    )
    .bind(user)
    .bind(id)
    .fetch_all(db)
    .await?;
    let have: HashSet<(&str, &str)> = existing
        .iter()
        .map(|(_, t, r)| (t.as_str(), r.as_str()))
        .collect();
    let remove: Vec<String> = existing
        .iter()
        .filter(|(_, t, r)| !at.contains_key(&(t.as_str(), r.as_str())))
        .map(|(id, _, _)| id.clone())
        .collect();
    let add: Vec<_> = desired
        .iter()
        .filter(|(t, _, r, _)| !have.contains(&(*t, *r)))
        .collect();
    if !remove.is_empty() {
        sqlx::query("DELETE FROM knowledge_links WHERE id = ANY($1::uuid[])")
            .bind(&remove)
            .execute(db)
            .await?;
    }
    if !add.is_empty() {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "INSERT INTO knowledge_links (user_id, workspace_id, from_type, from_id, to_type, to_id, to_ref,
               link_type, label, origin, created_by_agent_id) ",
        );
        qb.push_values(&add, |mut row, (link_type, to_type, to_ref, label)| {
            row.push_bind(user)
                .push_unseparated("::uuid")
                .push_bind(ws)
                .push_unseparated("::uuid")
                .push("'note'")
                .push_bind(id)
                .push_unseparated("::uuid")
                .push_bind(*to_type)
                .push("NULL")
                .push_bind(*to_ref)
                .push_bind(*link_type)
                .push_bind(*label)
                .push("'wikilink'")
                .push_bind(agent);
        });
        qb.push(" ON CONFLICT DO NOTHING");
        qb.build().execute(db).await?;
    }
    Ok((add.len(), remove.len()))
}

/// `resolveTo` (exact): bind the space's ghost edges to `ref` (and take back
/// a guessed binding of a `wikilink` edge) to the note `to`.
async fn resolve_to(db: &PgPool, space: &str, r#ref: &str, to: &str) -> Result<(), Failure> {
    resolve_edges(db, (K_SPACE, space), None, r#ref, to).await
}

/// [`resolve_to`] of a personal note `to`: a note of a workspace takes only
/// that workspace's edges, one that applies to everything takes any.
async fn resolve_personal(db: &PgPool, user: &str, r#ref: &str, to: &Value) -> Result<(), Failure> {
    let ws = to.get("workspaceId").and_then(Value::as_str);
    resolve_edges(db, (K_PERSONAL, user), ws, r#ref, text(to, "id")).await
}

/// `pred`: the link scope's predicate over `$1`, and `$1` (the user for
/// [`K_PERSONAL`], the space for [`K_SPACE`]). `ws`: only this workspace's
/// edges; its note comes before one that applies to everything, as in a
/// lookup by slug. A `wikilink` edge bound to a note its own workspace does
/// not reach counts as open, unless its workspace has a note of that name for
/// it.
async fn resolve_edges(
    db: &PgPool,
    (pred, key): (&str, &str),
    ws: Option<&str>,
    r#ref: &str,
    to: &str,
) -> Result<(), Failure> {
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE knowledge_links k SET to_type = 'note', to_id = $3::uuid,
           confidence = CASE WHEN k.origin = 'wikilink' THEN NULL ELSE k.confidence END,
           updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE {pred} AND ($4::uuid IS NULL OR k.workspace_id = $4::uuid) AND k.to_ref = $2
           AND (k.to_id IS NULL OR (k.origin = 'wikilink' AND (k.confidence IS NOT NULL
             OR (k.to_type = 'note'
               AND EXISTS (SELECT 1 FROM notes far WHERE far.id = k.to_id
                 AND ($4::uuid IS NOT NULL OR far.workspace_id IS NOT NULL)
                 AND far.workspace_id IS DISTINCT FROM k.workspace_id)
               AND ($4::uuid IS NOT NULL OR NOT EXISTS (SELECT 1 FROM notes own
                 WHERE own.workspace_id = k.workspace_id AND own.slug = k.to_ref AND own.id <> $3::uuid))))))
           AND k.link_type <> 'tagged'"
    )))
    .bind(key)
    .bind(r#ref)
    .bind(to)
    .bind(ws)
    .execute(db)
    .await?;
    Ok(())
}

/// `relink` (step 2 of `save`): the note's edges, the ghosts waiting for its
/// slug, and its outgoing links to notes that exist. The similarity guess
/// for the rest (`resolveGhostRefs`) is not made here. A link resolves in the
/// note's own workspace, then among the notes that apply to everything,
/// whatever workspace the save was made from.
async fn relink(
    db: &PgPool,
    user: &str,
    note: &Value,
    links: &[WikiLink],
    tags: &[String],
    agent: Option<&str>,
    carries: &Content,
) -> Result<(usize, usize), Failure> {
    let counts = sync_wikilinks(db, note, links, tags, agent).await?;
    let (id, slug) = (text(note, "id"), text(note, "slug"));
    let s = Scope {
        user,
        ws: note.get("workspaceId").and_then(Value::as_str),
    };
    resolve_personal(db, user, slug, note).await?;
    let mut refs: Vec<&str> = vec![];
    for link in links {
        if !refs.contains(&link.r#ref.as_str()) {
            refs.push(&link.r#ref);
        }
    }
    for r in refs.into_iter().filter(|r| *r != slug) {
        if let Some(target) = resolve_slug(db, s, r).await? {
            resolve_personal(db, user, r, &target).await?;
        }
    }
    let carries = carries
        .clone()
        .and(crate::note_embed::note_content(db, note).await);
    // A guess that fails is never a failed save (Node logs and goes on).
    let outgoing: Vec<&WikiLink> = links.iter().filter(|l| l.r#ref != slug).collect();
    if let Err(err) = resolve_ghost_refs(db, s, id, &outgoing, &carries).await {
        tracing::warn!(%err, component = "notes", note_id = id, "Ghost-link resolution pass failed — links left unresolved");
    }
    Ok(counts)
}

/// link-resolver.ts `MAX_REFS_PER_SAVE`, `MAX_CANDIDATES`,
/// `MIN_CANDIDATE_SIMILARITY`.
const MAX_GUESSED_REFS: usize = 5;
const MAX_CANDIDATES: usize = 3;
const MIN_CANDIDATE_SIMILARITY: f64 = 0.35;

/// link-resolver.ts `RESOLVER_SYSTEM_PROMPT` (after the security preamble).
const RESOLVER_PROMPT: &str = r#"You resolve a wiki-style link to an existing note. You are given the LINK TEXT
an author wrote inside [[double brackets]], and a numbered list of CANDIDATE
note titles. Choose the candidate that refers to THE SAME THING the link text
names — a different wording, spelling, or pluralisation of the same subject.

Choose null when no candidate is the same thing. Being related, being about the
same broad topic, or being the obvious "parent" subject is NOT the same thing —
a wrong link is worse than no link, so prefer null when unsure.

Output ONLY valid JSON, no prose, no markdown fences:

{ "match": <candidate number> | null }"#;

/// `parseResolverMatch`: a 1-based candidate number, or `None`.
fn parse_resolver_match(raw: &str, count: usize) -> Option<usize> {
    let t = raw.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```JSON"))
        .or_else(|| t.strip_prefix("```"))
        .unwrap_or(t);
    let t = t.trim().strip_suffix("```").unwrap_or(t).trim();
    let m = serde_json::from_str::<Value>(t)
        .ok()?
        .get("match")
        .cloned()?;
    let n = match m {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => js_trim(&s).parse().ok()?,
        _ => return None,
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let i = n as usize;
    (n.fract() == 0.0 && n >= 1.0 && i <= count).then_some(i)
}

/// `LinkResolverService.resolveGhostRefs` for a personal note: each ghost
/// ref (no note at its slug) gets one similarity guess — candidates from the
/// note embeddings, adjudicated by the decision model, else the `background`
/// model. A chosen note fills `to_id` on the ghost edges with the candidate's
/// score as `confidence`, so an exact slug later takes the binding back.
///
/// ponytail: personal notes only; space-note saves keep exact binding. Add
/// the space store's scope here when space outlines need guessed links.
async fn resolve_ghost_refs(
    db: &PgPool,
    s: Scope<'_>,
    note_id: &str,
    links: &[&WikiLink],
    carries: &Content,
) -> Result<(), Failure> {
    let mut by_ref: Vec<(&str, &str)> = Vec::new();
    for l in links {
        if !by_ref.iter().any(|(r, _)| *r == l.r#ref) {
            by_ref.push((&l.r#ref, &l.target));
        }
    }
    if by_ref.is_empty() || !embedding_on(db).await.unwrap_or(false) {
        return Ok(());
    }
    let Some(state) = crate::note_embed::bound_state() else {
        return Ok(());
    };
    let Some(row) = octipus_memory::background::background_model(db, s.user, s.ws)
        .await
        .inspect_err(
            |err| tracing::warn!(%err, component = "link-resolver", "Ghost links left unresolved"),
        )
        .ok()
        .flatten()
        .filter(|r| r.provider != "cli" && !r.model_id.is_empty())
    else {
        tracing::debug!(
            component = "link-resolver",
            "No model bound to the \"background\" topic — ghost links left unresolved"
        );
        return Ok(());
    };
    let mut examined = 0;
    for (r, target) in by_ref {
        if resolve_slug(db, s, r).await?.is_some() {
            continue;
        }
        if examined >= MAX_GUESSED_REFS {
            break;
        }
        examined += 1;
        if let Err(err) = guess_one(db, &state, &row, s, note_id, r, target, carries).await {
            tracing::warn!(%err, component = "link-resolver", note_id, r#ref = r, "Ghost-link resolution failed for one ref");
        }
    }
    Ok(())
}

/// `resolveOne`. `carries`: what the note with the link carries.
#[allow(clippy::too_many_arguments)] // `resolveOne`'s own arguments
async fn guess_one(
    db: &PgPool,
    state: &Arc<AppState>,
    row: &octipus_models::registry::ModelConfigRow,
    s: Scope<'_>,
    note_id: &str,
    r: &str,
    target: &str,
    carries: &Content,
) -> Result<(), String> {
    let knowledge = octipus_rag::KnowledgeScope::Personal {
        user_id: s.user.to_owned(),
        workspace_id: s.ws.map(str::to_owned),
    };
    #[allow(clippy::cast_possible_wrap)]
    let hits = crate::note_embed::hybrid(
        db,
        &knowledge,
        target,
        (MAX_CANDIDATES * 4) as i64,
        MIN_CANDIDATE_SIMILARITY,
        true,
        carries.clone(),
    )
    .await?;
    // `selectCandidates`: distinct named notes, best first, never itself.
    let mut blocked: Vec<(String, String, f64)> = Vec::new();
    for hit in hits {
        let Some(id) = hit.source_id.strip_prefix("note:") else {
            continue;
        };
        let Some(title) = hit.metadata["title"].as_str().filter(|t| !t.is_empty()) else {
            continue;
        };
        if id == note_id || blocked.iter().any(|(b, _, _)| b == id) {
            continue;
        }
        blocked.push((id.to_owned(), title.to_owned(), hit.similarity));
        if blocked.len() >= MAX_CANDIDATES {
            break;
        }
    }
    // The candidates themselves are the authority on the workspace boundary.
    let ids: Vec<String> = blocked.iter().map(|b| b.0.clone()).collect();
    let mut in_scope: Vec<String> = Vec::new();
    // The titles go into the same call: the highest level counts.
    let mut carries = carries.clone();
    for n in notes_by_ids(db, s, &ids).await.map_err(|e| e.to_string())? {
        if n["workspaceId"].as_str() == s.ws {
            carries = carries.and(crate::note_embed::note_content(db, &n).await);
            in_scope.push(text(&n, "id").to_owned());
        }
    }
    let candidates: Vec<_> = blocked
        .into_iter()
        .filter(|b| in_scope.contains(&b.0))
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let chosen = match decided(state, target, &candidates, &carries).await {
        Some(label) => label,
        None => llm_resolve(state, row, s, target, &candidates, carries).await?,
    };
    let Some(n) = chosen else {
        return Ok(());
    };
    let (to, title, similarity) = &candidates[n - 1];
    let bound = sqlx::query(AssertSqlSafe(format!(
        "UPDATE knowledge_links k SET to_type = 'note', to_id = $3::uuid, confidence = $4,
           updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE {K_PERSONAL} AND k.to_ref = $2 AND k.to_id IS NULL AND k.origin = 'wikilink'
           AND k.link_type <> 'tagged' AND ($5::uuid IS NULL OR k.workspace_id = $5::uuid)"
    )))
    .bind(s.user)
    .bind(r)
    .bind(to)
    .bind(similarity)
    .bind(s.ws)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    if bound > 0 {
        tracing::info!(component = "link-resolver", note_id, r#ref = r, bound_to = %to, %title, similarity, edges = bound, "Bound ghost wikilink to an existing note by similarity");
    }
    Ok(())
}

/// The decision model's pick (`RESOLVER_LIVE`): `Some(None)` for `none`,
/// `None` when it has no confident answer.
async fn decided(
    state: &Arc<AppState>,
    target: &str,
    candidates: &[(String, String, f64)],
    carries: &Content,
) -> Option<Option<usize>> {
    let host = crate::install_host::InstallHost::load(state).await.ok()?;
    let mut criteria: Map<String, Value> = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| ((i + 1).to_string(), Value::String(c.1.clone())))
        .collect();
    criteria.insert("none".into(), "none of these notes is the same thing as the link text (merely related or the broader parent subject does not count)".into());
    let mut questions = Map::new();
    questions.insert("match".into(), json!({ "type": "choice", "instructions": "Which existing note title names THE SAME THING as the wiki link text — a different wording, spelling or pluralisation of the same subject?", "criteria": criteria }));
    let answers = host
        .decide(
            crate::install_host::decision::RESOLVER,
            carries,
            json!({ "linkText": target }),
            questions,
        )
        .await?;
    let label = answers.get("match").filter(|a| a["type"] == "choice")?["choice"]
        .as_str()?
        .to_owned();
    Some(if label == "none" {
        None
    } else {
        label.parse().ok()
    })
}

/// `llmResolve`: the `background` model, billed as install work.
async fn llm_resolve(
    state: &Arc<AppState>,
    row: &octipus_models::registry::ModelConfigRow,
    s: Scope<'_>,
    target: &str,
    candidates: &[(String, String, f64)],
    carries: Content,
) -> Result<Option<usize>, String> {
    use octipus_agent::ChatModel;
    use octipus_models::{Message, Request, UsageOptions};
    let (row, model) =
        crate::agent_host::KeyedProvider::for_job(state, row.clone(), carries, s.user).await?;
    let list: Vec<String> = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{}. {}", i + 1, c.1))
        .collect();
    let request = Request {
        model: row.model_id.clone(),
        messages: vec![
            Message::system(format!(
                "{}\n\n{RESOLVER_PROMPT}",
                octipus_agent::prompt::SECURITY_PREAMBLE
            )),
            Message::user(format!(
                "LINK TEXT:\n{target}\n\nCANDIDATES:\n{}",
                list.join("\n")
            )),
        ],
        temperature: Some(0.0),
        max_tokens: Some(50),
        user_id: Some(s.user.to_owned()),
        ..Request::default()
    };
    let done = model.complete(&request).await.map_err(|e| e.message)?;
    let u = &done.usage;
    let logged = octipus_models::registry::ModelRegistry::new(
        state.db().map_err(|e| e.to_string())?.clone(),
    )
    .log_usage_with_cost(
        &octipus_models::registry::UsageCall {
            user_id: s.user,
            model_name: &row.name,
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            provider: Some(&row.provider),
            lookup_by_model_id: false,
        },
        UsageOptions {
            cached_input_tokens: u.cache_read_tokens,
            cache_creation_tokens: Some(u.cache_creation_tokens),
            usage_available: Some(u.available),
            workspace_id: s.ws.map(str::to_owned),
            funding: Some(row.job_funding()),
            ..Default::default()
        },
    )
    .await;
    if let Err(err) = logged {
        tracing::error!(%err, "Usage persistence failed");
    }
    Ok(parse_resolver_match(&done.content, candidates.len()))
}

/// `deleteForEntity('note', id)`: its edges go, edges to it become ghosts.
pub(crate) async fn delete_edges(db: &PgPool, id: &str) -> Result<(), Failure> {
    sqlx::query("DELETE FROM knowledge_links WHERE from_type = 'note' AND from_id = $1::uuid")
        .bind(id)
        .execute(db)
        .await?;
    sqlx::query(
        "UPDATE knowledge_links SET to_id = NULL, to_type = NULL,
           updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE to_type = 'note' AND to_id = $1::uuid",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

// ── index ────────────────────────────────────────────────────────────────

/// `notePurposeFor`.
pub(crate) fn purpose(kind: &str) -> &'static str {
    if kind == "lesson" { "lesson" } else { "note" }
}

/// `deleteChunks`: the note's chunks under every note purpose, by its owner.
pub(crate) async fn delete_chunks(db: &PgPool, note: &Value) -> Result<(), sqlx::Error> {
    sqlx::query(AssertSqlSafe(format!(
        "DELETE FROM embeddings e WHERE e.purpose IN ('note', 'lesson') AND e.source_id = $1
           AND e.user_id = $2::uuid AND (e.workspace_id = $3::uuid OR {E_NOT_IN_SPACE})"
    )))
    .bind(format!("note:{}", text(note, "id")))
    .bind(text(note, "userId"))
    .bind(note.get("workspaceId").and_then(Value::as_str))
    .execute(db)
    .await?;
    Ok(())
}

/// What an update of the note `n` adds to the origins its text has: the
/// conversations `$ids` and the level `$level` (`protection_policy::origins_of`).
/// They are never shown: a private chat's id is nobody else's to see.
macro_rules! add_origins {
    ($ids:literal, $level:literal) => {
        concat!(
            "written_in = ARRAY(SELECT DISTINCT o FROM unnest(n.written_in || ",
            $ids,
            "::uuid[]) o), written_level = greatest(n.written_level, ",
            $level,
            "::smallint)"
        )
    };
}

/// Why a note is not in the search index after a save, when its protection
/// level is the reason.
type NotIndexed = Option<String>;

/// `reindex`: with an embedding model the note's chunks are replaced
/// (`indexChunks`, false and logged on failure). Without one the earlier
/// chunks go and a non-empty note is recorded for the catch-up
/// (`recordSkipped`). One the embedding model may not read at its level is
/// recorded as well, with the reason; its earlier chunks stay as long as its
/// text is still the one they hold.
async fn reindex(db: &PgPool, note: &Value) -> (bool, NotIndexed) {
    let id = text(note, "id");
    let empty = js_trim(text(note, "body")).is_empty();
    if !embedding_on(db).await.unwrap_or(false) {
        if let Err(err) = delete_chunks(db, note).await {
            tracing::warn!(%err, note_id = id, "Could not remove the earlier chunks of an edited note");
        }
        if !empty {
            record_unindexed(db, note, None).await;
        }
        return (empty, None);
    }
    let content = crate::note_embed::note_content(db, note).await;
    if !empty && let Some(why) = crate::note_embed::refused(&content).await {
        let source = format!("note:{id}");
        let outdated = octipus_rag::is_outdated(db, &source, text(note, "body"), None).await;
        if outdated.unwrap_or(true)
            && let Err(err) = delete_chunks(db, note).await
        {
            tracing::warn!(%err, note_id = id, "Could not remove the earlier chunks of an edited note");
        }
        return (false, Some(leave_out(db, note, why).await));
    }
    let indexed = match delete_chunks(db, note).await {
        Err(err) => Err(err.to_string()),
        Ok(()) if empty => Ok(()),
        Ok(()) => {
            let kind = note
                .get("noteKind")
                .and_then(Value::as_str)
                .unwrap_or("note");
            crate::note_embed::index_note(db, note, purpose(kind), content.clone()).await
        }
    };
    let Err(err) = indexed else {
        return (true, None);
    };
    // Its level can have risen since it was checked.
    if let Some(why) = crate::note_embed::refused(&content).await {
        return (false, Some(leave_out(db, note, why).await));
    }
    tracing::warn!(%err, component = "notes", note_id = id, "Note saved and linked, but re-index failed (no embedding model?) — note will not appear in semantic search until re-indexed");
    (false, None)
}

/// Records a note no embedding model in use may read; the reason.
async fn leave_out(db: &PgPool, note: &Value, why: String) -> String {
    tracing::info!(note_id = text(note, "id"), %why, "Note saved, but its protection level keeps it from the embedding model; it is indexed once a local one is bound");
    record_unindexed(db, note, Some(&why)).await;
    why
}

/// `recordSkipped`: `note` waits for the catch-up; `refused`: until a model may
/// read it.
async fn record_unindexed(db: &PgPool, note: &Value, refused: Option<&str>) {
    let id = text(note, "id");
    let recorded = sqlx::query(
        "INSERT INTO index_backlog (kind, source_id, owner_user_id, workspace_id, purpose, metadata, last_error)
         VALUES ('note', $1, $2::uuid, $3::uuid, NULL, $4::jsonb, $5)
         ON CONFLICT (kind, source_id) DO UPDATE SET owner_user_id = EXCLUDED.owner_user_id,
           workspace_id = EXCLUDED.workspace_id, purpose = NULL, metadata = EXCLUDED.metadata,
           attempts = 0, last_error = EXCLUDED.last_error",
    )
    .bind(id)
    .bind(text(note, "userId"))
    .bind(note.get("workspaceId").and_then(Value::as_str))
    .bind(if refused.is_some() { crate::note_embed::REFUSED } else { "{}" })
    .bind(refused)
    .execute(db)
    .await;
    if let Err(err) = recorded {
        tracing::warn!(%err, note_id = id, "Could not record the note for catch-up indexing");
    }
}

/// `refreshSpaceNote`: a live space note's body-derived tags, edges and
/// index from its stored body (the hub calls it on last leave and every
/// `spaces.docReindexMinutes`). Tags not derived from `previous` are kept.
/// The body indexed, or None when the note is gone.
///
/// As Node, the ticks a to-do could not write into the note before are
/// made now (`healNoteLines`, through the hub as the editor; needs `state`),
/// then the note is relinked in the space's link scope: its edges, the
/// ghosts waiting for its slug and its links to notes that exist.
pub(crate) async fn refresh_space_note(
    state: Option<&AppState>,
    db: &PgPool,
    id: &str,
    editor: &str,
    previous: &str,
) -> Result<Option<String>, Failure> {
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notes n JOIN workspaces w ON w.id = n.workspace_id
         WHERE n.id = $1::uuid AND w.kind = 'shared' LIMIT 1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some(note) = rows(&row.into_iter().collect::<Vec<_>>())?.pop() else {
        return Ok(None);
    };
    let p = patterns()?;
    let body = text(&note, "body").to_owned();
    let (links, parsed) = parse_links(p, strip_frontmatter(p, &body));
    let (_, before) = parse_links(p, strip_frontmatter(p, previous));
    let mut tags: Vec<String> = vec![];
    let kept = note["tags"].as_array().into_iter().flatten();
    for tag in kept
        .filter_map(Value::as_str)
        .filter(|t| !before.iter().any(|b| b == t))
        .map(str::to_owned)
        .chain(parsed)
    {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    let updated: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE notes n SET tags = $2, updated_at = now() WHERE n.id = $1::uuid RETURNING {ROW_JSON}"
    )))
    .bind(id)
    .bind(&tags)
    .fetch_optional(db)
    .await?;
    let current = rows(&updated.into_iter().collect::<Vec<_>>())?
        .pop()
        .unwrap_or(note);
    let ws = text(&current, "workspaceId").to_owned();
    if let Some(state) = state {
        let space = notes_space::Space {
            ws: ws.clone(),
            user: editor.to_owned(),
            role: "editor".to_owned(),
            archived: false,
            folders: None,
        };
        if let Some(lines) = notes_space::lines_of(state, &space).await {
            note_lines::heal_space(db, &lines, id).await;
        }
    }
    sync_wikilinks(db, &current, &links, &tags, None).await?;
    let slug = text(&current, "slug").to_owned();
    resolve_to(db, &ws, &slug, id).await?;
    let mut refs: Vec<&str> = vec![];
    for link in &links {
        if !refs.contains(&link.r#ref.as_str()) && link.r#ref != slug {
            refs.push(&link.r#ref);
        }
    }
    for r in refs {
        if let Some(target) = space_slug_target(db, &ws, r).await? {
            resolve_to(db, &ws, r, &target).await?;
        }
    }
    reindex(db, &current).await;
    Ok(Some(body))
}

/// `resolveSlug` in a space: the note at `r`, else the active one moved
/// away from it.
async fn space_slug_target(db: &PgPool, ws: &str, r: &str) -> Result<Option<String>, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT id::text FROM notes n WHERE n.workspace_id = $1::uuid
           AND (n.slug = $2 OR (n.archived_at IS NULL AND (n.frontmatter -> 'movedFrom') @> $3::jsonb))
         ORDER BY n.slug = $2 DESC, n.created_at, n.id LIMIT 1",
    )
    .bind(ws)
    .bind(r)
    .bind(json!([r]).to_string())
    .fetch_optional(db)
    .await?)
}

/// Deferred re-indexes (`deferIndex`): the newest save of a note wins.
static PENDING: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Mutex::default);
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Deferred re-indexes not yet finished, by generation. Node's timers fire
/// in the order they were set and run on one thread, so the catch-up rows of
/// two notes saved a moment apart are recorded in save order. Here the two
/// tasks woke in the same timer tick and ran side by side: the second note
/// could reach `index_backlog` first, the catch-up then embedded it first,
/// and its older `created_at` put it ahead in a semantic search tie (Lesson
/// one / Session learning, item 0b02b7f4). Each task now waits its turn.
static IN_FLIGHT: LazyLock<Mutex<BTreeSet<u64>>> = LazyLock::new(Mutex::default);
static TURN: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// A deferred re-index's place in [`IN_FLIGHT`], given up when its task ends
/// or is dropped (a runtime shut down mid-sleep), so no later one waits forever.
struct Turn(u64);

impl Turn {
    fn take() -> Self {
        let mut in_flight = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        // Numbered under the lock: a smaller generation is always in the set
        // before a larger one can look for it.
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
        in_flight.insert(generation);
        Self(generation)
    }

    /// Resolves once every earlier deferred re-index has finished.
    async fn wait(&self) {
        loop {
            // Registered before the check, so a release in between is not missed.
            let released = TURN.notified();
            if IN_FLIGHT
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .first()
                == Some(&self.0)
            {
                return;
            }
            released.await;
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
        TURN.notify_waiters();
    }
}

/// `scheduleReindex`: re-index the note once it has been quiet for
/// [`INDEX_DEBOUNCE`], from its row as it is then. In-process, as Node's.
///
/// A later body write re-arms the timer (one per note, as Node's); the
/// earlier one stands down, so the catch-up order of the note's backlog row
/// stays Node's (item df06c7a4). A write that leaves the body as it was
/// (pin, move) does not re-arm it.
fn schedule_reindex(db: &PgPool, note: &Value) {
    let turn = Turn::take();
    let generation = turn.0;
    let (id, user) = (text(note, "id").to_owned(), text(note, "userId").to_owned());
    let ws = note
        .get("workspaceId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let sha = text(note, "bodySha256").to_owned();
    PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id.clone(), generation);
    let db = db.clone();
    tokio::spawn(async move {
        tokio::time::sleep(INDEX_DEBOUNCE).await;
        turn.wait().await;
        {
            let mut pending = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
            if pending.get(&id) != Some(&generation) {
                return;
            }
            pending.remove(&id);
        }
        // `notes.getById(userId, id)`: the owner's, in any personal workspace;
        // else, for a space note, the note in its space.
        let row: Result<Option<String>, _> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM notes n WHERE n.id = $2::uuid
               AND ({OWNER} OR n.workspace_id = $3::uuid) LIMIT 1"
        )))
        .bind(&user)
        .bind(&id)
        .bind(ws.as_deref())
        .fetch_optional(&db)
        .await;
        match row.map(|r| r.map(|t| serde_json::from_str::<Value>(&t))) {
            Ok(Some(Ok(note))) if text(&note, "bodySha256") == sha => {
                reindex(&db, &note).await;
            }
            Ok(Some(Ok(_))) => {
                tracing::debug!(
                    note_id = id,
                    "Body rewritten by Node since this save: its re-index is Node's"
                );
            }
            Ok(None) => {}
            Ok(Some(Err(err))) => {
                tracing::warn!(%err, note_id = id, "Deferred re-index of a note failed");
            }
            Err(err) => {
                tracing::warn!(%err, note_id = id, "Deferred re-index of a note failed; it is searchable by its earlier text until the next save");
            }
        }
    });
}

fn cancel_reindex(id: &str) {
    PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(id);
}

// ── NoteService.save ─────────────────────────────────────────────────────

/// A personal `SaveNoteInput`. `id` and
/// `slug` are `None` when absent or empty (JavaScript truthiness).
#[derive(Default)]
pub(crate) struct SaveInput<'a> {
    pub(crate) id: Option<&'a str>,
    pub(crate) slug: Option<&'a str>,
    pub(crate) title: &'a str,
    pub(crate) body: Option<&'a str>,
    pub(crate) note_kind: Option<&'a str>,
    pub(crate) note_date: Option<&'a str>,
    pub(crate) tags: Vec<String>,
    pub(crate) frontmatter: Option<Map<String, Value>>,
    pub(crate) create_only: bool,
    pub(crate) if_sha: Option<&'a str>,
    pub(crate) defer_index: bool,
    /// `createdByAgentId`: stamped on a new note and on the edges written.
    pub(crate) created_by_agent_id: Option<&'a str>,
    /// Refuse ([`Refused::Markers`]) a save whose old or new body carries a
    /// to-do marker (the agent tool's own choice).
    pub(crate) refuse_markers: bool,
    /// What the text carries: its level decides which models index it. Every
    /// save says it; the default is unclear.
    pub(crate) carries: Content,
}

/// How the to-dos of the lines a save ticks follow (`reconcileNoteTasks`).
#[derive(Default, Clone, Copy)]
pub(crate) struct TaskSync<'a> {
    /// `skipTaskSync`: a to-do's own tick reaching its line, no reconcile back.
    pub(crate) skip: bool,
    /// `actor`: who the reconciled to-dos are audited to (`None`: the owner).
    pub(crate) actor: Option<note_lines::Who<'a>>,
    /// Where their `tasks.changed` go (`None`: nobody listens).
    pub(crate) state: Option<&'a AppState>,
}

/// A save that wrote nothing.
pub(crate) enum Refused {
    /// `Note … not found for this user`.
    NotFound,
    /// `NoteExistsError` (create-only).
    Exists { id: String, slug: String },
    /// `StaleWriteError('unknown_base')` with the stored sha.
    Stale(String),
    /// A unique-index race on the slug.
    Duplicate,
    /// A to-do marker in the old or new body (`refuse_markers`).
    Markers,
    /// `assertNoCredentialTemplates` on the assembled input (a capture's
    /// body includes the daily note's stored text).
    Credentials,
}

pub(crate) struct Saved {
    pub(crate) note: Value,
    pub(crate) created: bool,
    pub(crate) indexed: bool,
    pub(crate) not_indexed: NotIndexed,
    queued: bool,
    pub(crate) links: (usize, usize),
}

impl Saved {
    fn into_json(self) -> Value {
        let mut out = Map::new();
        out.insert("note".into(), self.note);
        out.insert("created".into(), self.created.into());
        out.insert("indexed".into(), self.indexed.into());
        if self.queued {
            out.insert("indexQueued".into(), true.into());
        }
        out.insert(
            "links".into(),
            json!({ "added": self.links.0, "removed": self.links.1 }),
        );
        out.insert("merged".into(), false.into());
        Value::Object(out)
    }
}

/// `NoteService.save` in a personal scope.
pub(crate) async fn save(
    db: &PgPool,
    s: Scope<'_>,
    input: SaveInput<'_>,
) -> Result<Result<Saved, Refused>, Failure> {
    save_with(db, s, input, TaskSync::default()).await
}

/// [`save`] with how the to-dos its ticks reconcile follow.
// One pipeline, kept in Node's order.
#[allow(clippy::too_many_lines)]
pub(crate) async fn save_with(
    db: &PgPool,
    s: Scope<'_>,
    input: SaveInput<'_>,
    sync: TaskSync<'_>,
) -> Result<Result<Saved, Refused>, Failure> {
    let hit = |t: &str| carries_template(&Value::String(t.to_owned()));
    if hit(input.title)
        || input.body.is_some_and(hit)
        || input.tags.iter().any(|t| hit(t))
        || input
            .frontmatter
            .as_ref()
            .is_some_and(|m| m.iter().any(|(k, v)| hit(k) || carries_template(v)))
    {
        return Ok(Err(Refused::Credentials));
    }
    let p = patterns()?;
    // `movedFrom` is written by `move` alone.
    let frontmatter = input.frontmatter.map(|mut m| {
        m.remove("movedFrom");
        m
    });
    let normalized: String;
    let mut body = input.body.unwrap_or_default();
    let mut sha = sha256_hex(body);
    let desired = match (input.slug, input.id) {
        (Some(slug), _) => Some(slugify(slug)),
        (None, Some(_)) => None,
        (None, None) => Some(slugify(input.title)),
    };
    let existing = if let Some(id) = input.id {
        match note_by_id(db, s, id).await? {
            Some(note) => Some(note),
            None => return Ok(Err(Refused::NotFound)),
        }
    } else if let Some(slug) = desired.as_deref().filter(|d| !d.is_empty()) {
        // A day's note is the workspace's own, however it is written.
        let rule = if slug.strip_prefix("daily/").is_some_and(day_shape) {
            PERSONAL_DAY
        } else {
            PERSONAL_SLUG
        };
        by_slug_in(db, rule, (s.user, s.ws), slug).await?
    } else {
        None
    };
    if let Some(e) = &existing {
        if input.create_only {
            return Ok(Err(Refused::Exists {
                id: text(e, "id").to_owned(),
                slug: text(e, "slug").to_owned(),
            }));
        }
        if input
            .if_sha
            .is_some_and(|want| text(e, "bodySha256") != want)
        {
            return Ok(Err(Refused::Stale(text(e, "bodySha256").to_owned())));
        }
    }
    let (origins, origin_level) = crate::protection_policy::origins_of(&input.carries);
    if input.refuse_markers
        && (body.contains(MARKER)
            || existing
                .as_ref()
                .is_some_and(|e| text(e, "body").contains(MARKER)))
    {
        return Ok(Err(Refused::Markers));
    }
    // Every to-do marker names one line and one link (`normalizeMarkers`).
    if input.body.is_some() && body.contains(MARKER) {
        let known = match &existing {
            Some(e) => note_lines::anchors_of(db, text(e, "id")).await?,
            None => HashSet::new(),
        };
        let next = note_lines::normalize_markers(body, &known);
        if next != body {
            normalized = next;
            body = &normalized;
            sha = sha256_hex(body);
        }
    }
    // The text before this write, for the to-dos its ticks reconcile.
    let before = existing
        .as_ref()
        .filter(|_| !sync.skip)
        .map(|e| text(e, "body").to_owned());
    let (links, parsed_tags) = parse_links(p, strip_frontmatter(p, body));
    let tags = input.tags;
    let mut unique: Vec<String> = vec![];
    for tag in tags.into_iter().chain(parsed_tags) {
        if !unique.contains(&tag) {
            unique.push(tag);
        }
    }
    let tags = unique;

    let (mut note, created) = if let Some(e) = existing {
        let id = text(&e, "id");
        let unchanged = text(&e, "bodySha256") == sha;
        let kind = input.note_kind.unwrap_or(text(&e, "noteKind"));
        let frontmatter = frontmatter.map(|mut m| {
            let moved = moved_from(&e);
            if !moved.is_empty() {
                m.insert("movedFrom".into(), json!(moved));
            }
            Value::Object(m).to_string()
        });
        let origins_sql = add_origins!("$11", "$12");
        // `ifSha256` is the UPDATE's own condition too.
        let updated: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "UPDATE notes n SET title = $3, body = $4, body_sha256 = $5,
               frontmatter = coalesce($6::jsonb, n.frontmatter), tags = $7::text[], note_kind = $8,
               note_date = coalesce($9::date, n.note_date), {origins_sql},
               updated_at = date_trunc('milliseconds', clock_timestamp())
             WHERE n.id = $2::uuid AND {OWNER} AND ($10::text IS NULL OR n.body_sha256 = $10)
             RETURNING {ROW_JSON}"
        )))
        .bind(s.user)
        .bind(id)
        .bind(input.title)
        .bind(body)
        .bind(&sha)
        .bind(frontmatter)
        .bind(&tags)
        .bind(kind)
        .bind(input.note_date)
        .bind(input.if_sha)
        .bind(&origins)
        .bind(origin_level)
        .fetch_optional(db)
        .await?;
        let Some(updated) = updated else {
            if input.if_sha.is_some()
                && let Some(now) = note_by_id(db, s, id).await?
            {
                return Ok(Err(Refused::Stale(text(&now, "bodySha256").to_owned())));
            }
            return Err(Failure::internal(format!(
                "Note {id} vanished during update"
            )));
        };
        let note = rows(&[updated])?.pop().unwrap_or(Value::Null);
        // Unchanged body (and purpose): metadata refreshed, no re-link or
        // re-index; `indexed` reports the chunks there are.
        if unchanged && purpose(text(&e, "noteKind")) == purpose(text(&note, "noteKind")) {
            let indexed = js_trim(body).is_empty() || {
                let n: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
                    "SELECT count(*) FROM embeddings e WHERE e.purpose = $1 AND e.source_id = $2
                       AND e.user_id = $3::uuid AND {E_NOT_IN_SPACE}"
                )))
                .bind(purpose(text(&note, "noteKind")))
                .bind(format!("note:{id}"))
                .bind(s.user)
                .fetch_one(db)
                .await?;
                n > 0
            };
            return Ok(Ok(Saved {
                note,
                created: false,
                indexed,
                not_indexed: None,
                queued: false,
                links: (0, 0),
            }));
        }
        (note, false)
    } else {
        let inserted: Result<String, sqlx::Error> = sqlx::query_scalar(AssertSqlSafe(format!(
            "INSERT INTO notes AS n (user_id, workspace_id, slug, title, body, body_sha256, frontmatter,
               tags, note_kind, note_date, created_by_agent_id, written_in, written_level)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7::jsonb, $8::text[], $9, $10::date, $11,
               ARRAY(SELECT unnest($12::uuid[]) UNION SELECT session_id FROM agents WHERE id = $11), $13::smallint)
             RETURNING {ROW_JSON}"
        )))
        .bind(s.user)
        .bind(s.ws)
        .bind(desired.unwrap_or_else(|| slugify(input.title)))
        .bind(input.title)
        .bind(body)
        .bind(&sha)
        .bind(Value::Object(frontmatter.unwrap_or_default()).to_string())
        .bind(&tags)
        .bind(input.note_kind.unwrap_or("note"))
        .bind(input.note_date)
        .bind(input.created_by_agent_id)
        .bind(&origins)
        .bind(origin_level)
        .fetch_one(db)
        .await;
        match inserted {
            Ok(row) => (rows(&[row])?.pop().unwrap_or(Value::Null), true),
            Err(err) if is_unique_violation(&err) => return Ok(Err(Refused::Duplicate)),
            Err(err) => return Err(err.into()),
        }
    };

    // A ticked or unticked line made a to-do: the to-do follows (never
    // fails the save); answer with the note as it is now.
    if let Some(before) = before.filter(|b| b != body) {
        let id = text(&note, "id").to_owned();
        let who = sync.actor.unwrap_or(note_lines::Who {
            user: s.user,
            on_behalf_of: None,
        });
        let at = note_lines::TaskScope::Personal { owner: s.user };
        note_lines::reconcile(sync.state, db, at, &id, (&before, body), who).await;
        if let Some(now) = note_by_id(db, s, &id).await?
            && text(&now, "bodySha256") != text(&note, "bodySha256")
        {
            note = now;
        }
    }
    let counts = relink(
        db,
        s.user,
        &note,
        &links,
        &tags,
        input.created_by_agent_id,
        &input.carries,
    )
    .await?;
    if input.defer_index {
        schedule_reindex(db, &note);
        return Ok(Ok(Saved {
            note,
            created,
            indexed: false,
            not_indexed: None,
            queued: true,
            links: counts,
        }));
    }
    cancel_reindex(text(&note, "id"));
    let (indexed, not_indexed) = reindex(db, &note).await;
    Ok(Ok(Saved {
        note,
        created,
        indexed,
        not_indexed,
        queued: false,
        links: counts,
    }))
}

/// `NoteService.save` of a new note in a space, create-only (Node's
/// `newNoteFor` in a space): `user` writes it into the space `ws`. Nothing
/// existing is written, so no hub merge is needed. The caller has checked
/// `can('write')` (`assertNoteAccess`). The new note's id.
pub(crate) async fn create_in_space(
    db: &PgPool,
    (ws, user): (&str, &str),
    slug: &str,
    title: &str,
    body: &str,
    (input_tags, frontmatter): (&[String], &Map<String, Value>),
    carries: Content,
) -> Result<Result<String, Refused>, Failure> {
    let hit = |t: &str| carries_template(&Value::String(t.to_owned()));
    if hit(title)
        || hit(body)
        || input_tags.iter().any(|t| hit(t))
        || frontmatter
            .iter()
            .any(|(k, v)| hit(k) || carries_template(v))
    {
        return Ok(Err(Refused::Credentials));
    }
    // ponytail: no `spaces.noteMaxBytes` check; a to-do's note (a title of
    // at most 200 characters) is far below it. Add it with a general save.
    let mut body = body.replace("\r\n", "\n").replace('\r', "\n");
    if body.contains(MARKER) {
        body = note_lines::normalize_markers(&body, &HashSet::new());
    }
    let slug = slugify(slug);
    if !slug.is_empty()
        && let Some((id, slug)) = sqlx::query_as::<_, (String, String)>(
            "SELECT id::text, slug FROM notes WHERE workspace_id = $1::uuid AND slug = $2 LIMIT 1",
        )
        .bind(ws)
        .bind(&slug)
        .fetch_optional(db)
        .await?
    {
        return Ok(Err(Refused::Exists { id, slug }));
    }
    let sha = sha256_hex(&body);
    let (origins, origin_level) = crate::protection_policy::origins_of(&carries);
    let p = patterns()?;
    let (links, parsed) = parse_links(p, strip_frontmatter(p, &body));
    let mut tags: Vec<String> = vec![];
    for tag in input_tags.iter().cloned().chain(parsed) {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    let inserted: Result<String, sqlx::Error> = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO notes AS n (user_id, workspace_id, slug, title, body, body_sha256, frontmatter, tags, note_kind,
           written_in, written_level)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $8::jsonb, $7::text[], 'note', $9::uuid[], $10::smallint)
         RETURNING {ROW_JSON}"
    )))
    .bind(user)
    .bind(ws)
    .bind(&slug)
    .bind(title)
    .bind(&body)
    .bind(&sha)
    .bind(&tags)
    .bind(Value::Object(frontmatter.clone()).to_string())
    .bind(&origins)
    .bind(origin_level)
    .fetch_one(db)
    .await;
    let note = match inserted {
        Ok(row) => rows(&[row])?.pop().unwrap_or(Value::Null),
        Err(err) if is_unique_violation(&err) => return Ok(Err(Refused::Duplicate)),
        Err(err) => return Err(err.into()),
    };
    let id = text(&note, "id").to_owned();
    sqlx::query(
        "INSERT INTO note_revisions (note_id, workspace_id, body, body_sha256, authors, origin)
         VALUES ($1::uuid, $2::uuid, $3, $4, ARRAY[$5::uuid], 'external')",
    )
    .bind(&id)
    .bind(ws)
    .bind(&body)
    .bind(&sha)
    .bind(user)
    .execute(db)
    .await?;
    // `relink` in the space's link scope.
    sync_wikilinks(db, &note, &links, &tags, None).await?;
    resolve_to(db, ws, &slug, &id).await?;
    let mut refs: Vec<&str> = vec![];
    for link in &links {
        if !refs.contains(&link.r#ref.as_str()) && link.r#ref != slug {
            refs.push(&link.r#ref);
        }
    }
    for r in refs {
        // `resolveSlug` in the space: the note at `r`, else the active one moved away from it.
        let target: Option<String> = sqlx::query_scalar(
            "SELECT id::text FROM notes n WHERE n.workspace_id = $1::uuid
               AND (n.slug = $2 OR (n.archived_at IS NULL AND (n.frontmatter -> 'movedFrom') @> $3::jsonb))
             ORDER BY n.slug = $2 DESC, n.created_at, n.id LIMIT 1",
        )
        .bind(ws)
        .bind(r)
        .bind(json!([r]).to_string())
        .fetch_optional(db)
        .await?;
        if let Some(target) = target {
            resolve_to(db, ws, r, &target).await?;
        }
    }
    schedule_reindex(db, &note);
    Ok(Ok(id))
}

/// `getOrCreateDaily`: the workspace's own note of the day
/// ([`PERSONAL_DAY`]), else one made from the template (create-only: a note
/// written meanwhile is kept).
async fn get_or_create_daily(db: &PgPool, s: Scope<'_>, day: &str) -> Result<Value, Failure> {
    let slug = format!("daily/{day}");
    if let Some(note) = by_slug_in(db, PERSONAL_DAY, (s.user, s.ws), &slug).await? {
        return Ok(note);
    }
    let made = save(
        db,
        s,
        SaveInput {
            slug: Some(&slug),
            title: day,
            body: Some(&daily_template(day)),
            note_kind: Some("daily"),
            note_date: Some(day),
            create_only: true,
            carries: Content::unprotected(),
            ..SaveInput::default()
        },
    )
    .await?;
    match made {
        Ok(saved) => Ok(saved.note),
        Err(Refused::Exists { id, .. }) => note_by_id(db, s, &id).await?.ok_or_else(|| {
            Failure::internal(format!("Daily note {slug} vanished while opening it"))
        }),
        // Made by another request between the lookup and the insert.
        Err(Refused::Duplicate) => by_slug_in(db, PERSONAL_DAY, (s.user, s.ws), &slug)
            .await?
            .ok_or_else(|| {
                Failure::internal(format!("Daily note {slug} vanished while opening it"))
            }),
        Err(_) => Err(Failure::internal(format!(
            "Daily note {slug} was not created"
        ))),
    }
}

fn daily_template(day: &str) -> String {
    format!("# {day}\n\n## Notes\n\n## Tasks\n")
}

fn invalid_date(day: &str) -> Reply {
    Reply::status(
        StatusCode::BAD_REQUEST,
        json!({ "error": format!("Invalid date for daily note: {day}") }),
    )
}

fn exists(id: &str, slug: &str) -> Reply {
    Reply::status(
        StatusCode::CONFLICT,
        json!({ "error": format!("A note already exists at {slug}"), "code": "exists", "id": id, "slug": slug }),
    )
}

fn stale(sha: &str) -> Reply {
    Reply::status(
        StatusCode::CONFLICT,
        json!({
            "error": "The note changed since it was read; read it again and reapply the change",
            "code": "stale",
            "currentSha256": sha,
        }),
    )
}

fn archived(id: &str, slug: &str) -> Reply {
    Reply::status(
        StatusCode::CONFLICT,
        json!({
            "error": format!("The note at {slug} is archived: restore it, or start a fresh one"),
            "code": "archived",
            "id": id,
        }),
    )
}

// ── routes ───────────────────────────────────────────────────────────────

/// An optional `t.String({ pattern: '^[0-9a-f]{64}$' })` member.
fn opt_sha<'a>(b: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, Failure> {
    let v = opt_str(b, key)?;
    if v.is_some_and(|v| {
        v.len() != 64
            || !v
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }) {
        return Err(invalid());
    }
    Ok(v)
}

fn opt_bool(b: &Map<String, Value>, key: &str) -> Result<Option<bool>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(invalid()),
    }
}

/// An admin acting as the user: the to-dos a save ticks are audited to
/// them, for the user (`principal.actorUserId`).
fn acting_for(p: &Principal) -> Option<note_lines::Who<'_>> {
    let user = p.user.as_ref()?;
    let actor = user.actor_user_id.as_deref().filter(|a| *a != user.id)?;
    Some(note_lines::Who {
        user: actor,
        on_behalf_of: Some(&user.id),
    })
}

/// `POST /api/notes`: create or update a personal note.
pub(crate) async fn save_route(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let id = opt_str(&b, "id")?;
    let slug = opt_str(&b, "slug")?;
    let Some(Value::String(title)) = b.get("title") else {
        return Err(invalid());
    };
    let body = opt_str(&b, "body")?;
    let note_kind = opt_str(&b, "noteKind")?;
    let tags = match b.get("tags") {
        None => vec![],
        Some(Value::Array(items)) => items
            .iter()
            .map(|t| t.as_str().map(str::to_owned).ok_or_else(invalid))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid()),
    };
    let frontmatter = match b.get("frontmatter") {
        None => None,
        Some(Value::Object(m)) => Some(m.clone()),
        Some(_) => return Err(invalid()),
    };
    let base_sha = opt_sha(&b, "baseSha256")?;
    let if_sha = opt_sha(&b, "ifSha256")?;
    let create_only = opt_bool(&b, "createOnly")?.unwrap_or(false);
    let area = area_or_reply!(state, principal);
    if let Some(space) = &area.space {
        let input = SaveInput {
            id: id.filter(|v| !v.is_empty()),
            slug: slug.filter(|v| !v.is_empty()),
            title,
            body,
            note_kind,
            tags,
            frontmatter,
            create_only,
            defer_index: true,
            carries: Content::unprotected(),
            ..SaveInput::default()
        };
        return Ok(
            match save_space(&state, space, input, (base_sha, None)).await? {
                SpaceSaved::Note(v) => Reply::ok(v),
                SpaceSaved::Exists { id, slug } => exists(&id, &slug),
                SpaceSaved::Reply(r) => r,
            },
        );
    }
    let s = Scope {
        user: &area.user,
        ws: area.ws.as_deref(),
    };
    let saved = save_with(
        state.db()?,
        s,
        SaveInput {
            id: id.filter(|v| !v.is_empty()),
            slug: slug.filter(|v| !v.is_empty()),
            title,
            body,
            note_kind,
            tags,
            frontmatter,
            create_only,
            if_sha,
            // An editor saves on every pause: embed once the note is quiet.
            defer_index: true,
            carries: Content::unprotected(),
            ..SaveInput::default()
        },
        TaskSync {
            skip: false,
            actor: acting_for(&principal),
            state: Some(&state),
        },
    )
    .await?;
    Ok(match saved {
        Ok(saved) => Reply::ok(saved.into_json()),
        Err(Refused::Exists { id, slug }) => exists(&id, &slug),
        Err(Refused::Stale(sha)) => stale(&sha),
        Err(Refused::NotFound) => not_found(),
        Err(Refused::Duplicate) => Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": "A note with this slug already exists" }),
        ),
        // `refuse_markers` is the agent tool's; the route never asks for it.
        Err(Refused::Markers) => return Err(Failure::internal("to-do markers")),
        // Node rethrows `ToolPolicyRefusalError`: 500 `Internal server error`.
        Err(Refused::Credentials) => return Err(Failure::internal("credential templates")),
    })
}

/// `POST /api/notes/capture` `{ text, date? }`: a timestamped line at the
/// end of the day's daily note.
pub(crate) async fn capture(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(Value::String(line)) = b.get("text") else {
        return Err(invalid());
    };
    let date = opt_str(&b, "date")?;
    let area = area_or_reply!(state, principal);
    let s = Scope {
        user: &area.user,
        ws: area.ws.as_deref(),
    };
    let db = state.db()?;
    let Some(day) = normalize_day(date) else {
        return Ok(invalid_date(date.unwrap_or_default()));
    };
    if let Some(space) = &area.space {
        return capture_space(&state, space, &day, line).await;
    }
    match capture_line(db, s, &day, line, false, Content::unprotected()).await? {
        Captured::Note(note) => Ok(Reply::ok(json!({
            "id": text(&note, "id"),
            "slug": text(&note, "slug"),
        }))),
        Captured::Archived { id, slug } => Ok(archived(&id, &slug)),
        Captured::Refused(_) => Err(Failure::internal(format!(
            "Daily note daily/{day} could not take the capture"
        ))),
    }
}

/// What [`capture_line`] did.
pub(crate) enum Captured {
    /// The daily note with the line.
    Note(Value),
    /// `NoteArchivedError`: the day's note is archived.
    Archived { id: String, slug: String },
    /// The save wrote nothing.
    Refused(Refused),
}

/// How often a capture starts again from the note as another writer left it.
const CAPTURE_TRIES: u32 = 25;

/// `NoteService.capture` in a personal scope for a checked `YYYY-MM-DD`
/// day: `- HH:MM line` at the end of the day's note (made on first use). A
/// line written meanwhile is kept: the capture is made again on top of it.
pub(crate) async fn capture_line(
    db: &PgPool,
    s: Scope<'_>,
    day: &str,
    line: &str,
    refuse_markers: bool,
    carries: Content,
) -> Result<Captured, Failure> {
    let mut tries = 1;
    loop {
        let done = capture_once(db, s, day, line, refuse_markers, carries.clone()).await?;
        if !matches!(done, Captured::Refused(Refused::Stale(_))) {
            return Ok(done);
        }
        if tries == CAPTURE_TRIES {
            return Err(Failure::internal(format!(
                "Daily note daily/{day} changed {CAPTURE_TRIES} times during one capture; the line was not saved"
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(u64::from(5 * tries))).await;
        tries += 1;
    }
}

/// One attempt of [`capture_line`]: `Stale` when the note changed under it.
async fn capture_once(
    db: &PgPool,
    s: Scope<'_>,
    day: &str,
    line: &str,
    refuse_markers: bool,
    carries: Content,
) -> Result<Captured, Failure> {
    let time = chrono::Utc::now().format("%H:%M").to_string();
    let daily = get_or_create_daily(db, s, day).await?;
    let (id, slug) = (text(&daily, "id"), text(&daily, "slug"));
    // An archived day's note stays archived: the line is not hidden in it.
    if !daily["archivedAt"].is_null() {
        return Ok(Captured::Archived {
            id: id.to_owned(),
            slug: slug.to_owned(),
        });
    }
    let body = format!(
        "{}\n- {time} {line}\n",
        text(&daily, "body").trim_end_matches(super::notes::js_ws)
    );
    let saved = save(
        db,
        s,
        SaveInput {
            id: Some(id),
            title: text(&daily, "title"),
            body: Some(&body),
            note_kind: Some("daily"),
            note_date: Some(day),
            if_sha: Some(text(&daily, "bodySha256")),
            refuse_markers,
            carries,
            ..SaveInput::default()
        },
    )
    .await?;
    Ok(match saved {
        Ok(saved) => Captured::Note(saved.note),
        Err(refused) => Captured::Refused(refused),
    })
}

/// `POST /api/notes/daily` `{ date, restore?, fresh? }`: the day's note,
/// made on first use; an archived one is restored, set aside for a fresh
/// one, or answered 409 `archived`.
pub(crate) async fn daily_post(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(Value::String(day)) = b.get("date").filter(|d| d.as_str().is_some_and(day_shape))
    else {
        return Err(invalid());
    };
    let restore = opt_bool(&b, "restore")?.unwrap_or(false);
    let fresh = opt_bool(&b, "fresh")?.unwrap_or(false);
    let area = area_or_reply!(state, principal);
    let s = Scope {
        user: &area.user,
        ws: area.ws.as_deref(),
    };
    let db = state.db()?;
    if !day_exists(day) {
        return Ok(invalid_date(day));
    }
    if let Some(space) = &area.space {
        return daily_post_space(&state, space, day, (restore, fresh)).await;
    }
    let slug = format!("daily/{day}");
    let found = by_slug_in(db, PERSONAL_DAY, (s.user, s.ws), &slug).await?;
    if let Some(note) = found.filter(|n| !n["archivedAt"].is_null()) {
        let id = text(&note, "id");
        if restore {
            unarchive(db, s, id).await?;
            let now = note_by_id(db, s, id).await?.unwrap_or_else(|| note.clone());
            return Ok(Reply::ok(json!({ "note": now, "restored": true })));
        }
        if fresh {
            // The archived note steps aside (no alias: the day's slug is the new note's).
            let aside = format!(
                "{slug}-archived-{}",
                base36(chrono::Utc::now().timestamp_millis())
            );
            let moved = sqlx::query(AssertSqlSafe(format!(
                "UPDATE notes n SET slug = $3, updated_at = date_trunc('milliseconds', clock_timestamp())
                 WHERE n.id = $2::uuid AND {OWNER}"
            )))
            .bind(s.user)
            .bind(id)
            .bind(&aside)
            .execute(db)
            .await?;
            if moved.rows_affected() == 0 {
                return Err(Failure::internal(format!(
                    "Daily note {id} vanished while starting a fresh one"
                )));
            }
            let note = get_or_create_daily(db, s, day).await?;
            return Ok(Reply::ok(json!({ "note": note, "fresh": true })));
        }
        return Ok(Reply::status(
            StatusCode::CONFLICT,
            json!({
                "error": "The day's note is archived: restore it, or start a fresh one",
                "code": "archived",
                "id": id,
            }),
        ));
    }
    let note = get_or_create_daily(db, s, day).await?;
    Ok(Reply::ok(json!({ "note": note })))
}

/// `Number.prototype.toString(36)` of a non-negative integer.
fn base36(mut n: i64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = vec![];
    loop {
        // 0..36 by the modulo.
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        out.push(DIGITS[n.rem_euclid(36) as usize]);
        n /= 36;
        if n <= 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// `PersonalNoteRepo.unarchive`: false when the note is not archived or not reached.
async fn unarchive(db: &PgPool, s: Scope<'_>, id: &str) -> Result<bool, Failure> {
    let done = sqlx::query(AssertSqlSafe(format!(
        "UPDATE notes n SET archived_at = NULL, updated_at = date_trunc('milliseconds', clock_timestamp()),
           frontmatter = CASE WHEN n.note_kind = 'lesson' THEN n.frontmatter - 'archivedBy' - 'mergedInto' ELSE n.frontmatter END
         WHERE n.id = $2::uuid AND {OWNER} AND n.archived_at IS NOT NULL"
    )))
    .bind(s.user)
    .bind(id)
    .execute(db)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// `DELETE /api/notes/{id}?hard`: archive, or (`hard=true`) delete the note
/// with its chunks and edges.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let hard = query_map(raw.as_deref())
        .get("hard")
        .is_some_and(|h| h == "true");
    if super::notes_space::in_space(&principal) {
        return super::notes_space::remove(&state, &principal, &id, hard).await;
    }
    let s = scope_or_reply!(principal);
    let db = state.db()?;
    let ok = if hard {
        match note_by_id(db, s, &id).await? {
            None => false,
            Some(note) => {
                delete_chunks(db, &note).await?;
                delete_edges(db, &id).await?;
                sqlx::query(AssertSqlSafe(format!(
                    "DELETE FROM notes n WHERE n.id = $2::uuid AND {OWNER}"
                )))
                .bind(s.user)
                .bind(&id)
                .execute(db)
                .await?
                .rows_affected()
                    > 0
            }
        }
    } else {
        archive(db, s, &id).await?
    };
    if !ok {
        return Ok(not_found());
    }
    Ok(Reply::ok(json!({ "deleted": true, "hard": hard })))
}

/// `PersonalNoteRepo.archive`: false when the note is archived already or
/// not reached.
pub(crate) async fn archive(db: &PgPool, s: Scope<'_>, id: &str) -> Result<bool, Failure> {
    // Archive time and `updated_at` are one clock reading here (Node: two `new Date()`).
    let done = sqlx::query(AssertSqlSafe(format!(
        "UPDATE notes n SET archived_at = date_trunc('milliseconds', clock_timestamp()),
           updated_at = date_trunc('milliseconds', clock_timestamp()),
           frontmatter = CASE WHEN n.note_kind = 'lesson' THEN n.frontmatter - 'archivedBy' - 'mergedInto' ELSE n.frontmatter END
         WHERE n.id = $3::uuid AND {PERSONAL} AND n.archived_at IS NULL"
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(id)
    .execute(db)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// `POST /api/notes/{id}/restore`: undo an archive (a note that is not
/// archived is left as it is).
pub(crate) async fn restore(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let area = area_or_reply!(state, principal);
    if let Some(space) = &area.space {
        return restore_space(&state, space, &id).await;
    }
    let s = Scope {
        user: &area.user,
        ws: area.ws.as_deref(),
    };
    let db = state.db()?;
    let ok = match note_by_id(db, s, &id).await? {
        None => false,
        Some(note) if note["archivedAt"].is_null() => true,
        Some(_) => unarchive(db, s, &id).await?,
    };
    if !ok {
        return Ok(not_found());
    }
    Ok(Reply::ok(json!({ "restored": true })))
}

/// `POST /api/notes/{id}/move` `{ slug }`: another slug; the old one stays
/// an alias (`frontmatter.movedFrom`).
pub(crate) async fn move_note(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(Value::String(input)) = b.get("slug") else {
        return Err(invalid());
    };
    if !(1..=300).contains(&utf16_len(input)) {
        return Err(invalid());
    }
    let area = area_or_reply!(state, principal);
    if let Some(space) = &area.space {
        return move_space(&state, space, &id, input).await;
    }
    let s = Scope {
        user: &area.user,
        ws: area.ws.as_deref(),
    };
    let db = state.db()?;
    let slug = slugify(input);
    if slug.is_empty() {
        return Ok(invalid_slug(input));
    }
    let Some(note) = note_by_id(db, s, &id).await? else {
        return Ok(not_found());
    };
    let old = text(&note, "slug");
    if old == slug {
        return Ok(Reply::ok(json!({ "note": note })));
    }
    if let Some(taken) = by_slug(db, s.user, s.ws, &slug).await?
        && text(&taken, "id") != id
    {
        return Ok(exists(text(&taken, "id"), &slug));
    }
    let mut moved: Vec<String> = vec![];
    for alias in moved_from(&note).into_iter().chain([old.to_owned()]) {
        if alias != slug && !moved.contains(&alias) {
            moved.push(alias);
        }
    }
    let mut frontmatter = note["frontmatter"].as_object().cloned().unwrap_or_default();
    frontmatter.insert("movedFrom".into(), json!(moved));
    let updated: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE notes n SET slug = $3, frontmatter = $4::jsonb,
           updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE n.id = $2::uuid AND {OWNER} RETURNING {ROW_JSON}"
    )))
    .bind(s.user)
    .bind(&id)
    .bind(&slug)
    .bind(Value::Object(frontmatter).to_string())
    .fetch_optional(db)
    .await;
    let updated = match updated {
        Ok(Some(row)) => row,
        Ok(None) => return Err(Failure::internal(format!("Note {id} vanished during move"))),
        Err(err) if is_unique_violation(&err) => {
            return Ok(Reply::status(
                StatusCode::CONFLICT,
                json!({ "error": "A note with this slug already exists", "code": "exists" }),
            ));
        }
        Err(err) => return Err(err.into()),
    };
    // One note holds a moved slug: the one it left, and the one it took.
    release_moved_from(db, s, old, &id).await?;
    release_moved_from(db, s, &slug, &id).await?;
    let note = rows(&[updated])?.pop().unwrap_or(Value::Null);
    resolve_personal(db, s.user, &slug, &note).await?;
    Ok(Reply::ok(json!({ "note": note })))
}

/// One `knowledge_links` row as the route reads it.
struct Edge {
    id: String,
    link_type: String,
    label: Option<String>,
    origin: String,
    from_type: String,
    from_id: String,
    to_type: Option<String>,
    to_id: Option<String>,
    to_ref: String,
}

type EdgeRow = (
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
);

impl From<EdgeRow> for Edge {
    fn from(r: EdgeRow) -> Self {
        Self {
            id: r.0,
            link_type: r.1,
            label: r.2,
            origin: r.3,
            from_type: r.4,
            from_id: r.5,
            to_type: r.6,
            to_id: r.7,
            to_ref: r.8,
        }
    }
}

const EDGE_COLUMNS: &str =
    "k.id::text AS id, k.link_type, k.label, k.origin, k.from_type, k.from_id::text AS from_id,
    k.to_type, k.to_id::text AS to_id, k.to_ref";

/// `GET /api/notes/{id}`: the note with its backlinks, outgoing links (tags
/// aside) and the to-dos linked to it.
// The route's own shape, kept in Node's order.
#[allow(clippy::too_many_lines)]
pub(crate) async fn one(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let area = area_or_reply!(state, principal);
    let s = Scope {
        user: &area.user,
        ws: area.ws.as_deref(),
    };
    let db = state.db()?;
    let rule = area.rule();
    // Ticks the note's lines are owed by their to-dos are made first, by a
    // reader who may write.
    match &area.space {
        None => note_lines::heal(db, s, &id).await,
        Some(space) if space.may_write() => {
            if let Some(lines) = notes_space::lines_of(&state, space).await {
                note_lines::heal_space(db, &lines, &id).await;
            }
        }
        Some(_) => {}
    }
    let Some(mut note) = note_in(db, &rule, (s.user, s.ws), &id).await? else {
        return Ok(not_found());
    };
    // A space note open in an editor reads as its live text (§7.3).
    if area.space.is_some() {
        notes_space::with_live(&state, &mut note).await;
    }
    let nid = text(&note, "id");
    let link_rule = area.space.as_ref().map_or_else(
        || format!("{K_PERSONAL} AND (k.workspace_id = $2::uuid OR k.workspace_id IS NULL)"),
        Space::link_rule,
    );
    // An edge whose other end belongs to another workspace is left out; an
    // outgoing link to such a note stays, as one not resolved yet.
    let near = area
        .space
        .is_none()
        .then(|| octipus_rag::link_rule("k", "$1", "$2"));
    let near = near.as_deref().unwrap_or("TRUE");
    let edges = |side: &str| {
        AssertSqlSafe(format!(
            "SELECT {EDGE_COLUMNS} FROM knowledge_links k WHERE {link_rule} AND {side}"
        ))
    };
    let backlinks: Vec<EdgeRow> = sqlx::query_as(edges(&format!(
        "k.to_type = 'note' AND k.to_id = $3::uuid AND {near} ORDER BY k.updated_at, k.created_at, k.id"
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(nid)
    .fetch_all(db)
    .await?;
    let backlinks: Vec<Edge> = backlinks.into_iter().map(Edge::from).collect();
    let outgoing: Vec<EdgeRow> =
        sqlx::query_as(edges(&format!(
            "k.from_type = 'note' AND k.from_id = $3::uuid AND (k.to_id IS NULL OR k.to_type = 'note' OR ({near}))"
        )))
            .bind(s.user)
            .bind(s.ws)
            .bind(nid)
            .fetch_all(db)
            .await?;
    // `tagged` edges show as the tag list, not as outgoing links.
    let outgoing: Vec<Edge> = outgoing
        .into_iter()
        .map(Edge::from)
        .filter(|e| e.link_type != "tagged")
        .collect();
    let mut ids: Vec<String> = vec![];
    for e in &backlinks {
        if e.from_type == "note" && !ids.contains(&e.from_id) {
            ids.push(e.from_id.clone());
        }
    }
    for e in &outgoing {
        if let Some(to) = e
            .to_id
            .as_ref()
            .filter(|_| e.to_type.as_deref() == Some("note"))
            && !ids.contains(to)
        {
            ids.push(to.clone());
        }
    }
    let titles: HashMap<String, (Value, Value)> = notes_in(db, &rule, (s.user, s.ws), &ids)
        .await?
        .into_iter()
        .map(|n| {
            (
                text(&n, "id").to_owned(),
                (n["title"].clone(), n["slug"].clone()),
            )
        })
        .collect();
    let endpoint = |kind: &str, id: &str| {
        let mut e = Map::new();
        e.insert("type".into(), kind.into());
        e.insert("id".into(), id.into());
        let known = titles.get(id);
        e.insert(
            "resolved".into(),
            (kind == "note" && known.is_some()).into(),
        );
        if let Some((title, slug)) = known {
            e.insert("title".into(), title.clone());
            e.insert("slug".into(), slug.clone());
        }
        Value::Object(e)
    };
    let view = |e: &Edge, endpoint: Value| json!({ "id": e.id, "linkType": e.link_type, "label": e.label, "origin": e.origin, "endpoint": endpoint });
    let backlinks: Vec<Value> = backlinks
        .iter()
        .map(|e| view(e, endpoint(&e.from_type, &e.from_id)))
        .collect();
    let outgoing: Vec<Value> = outgoing
        .iter()
        .map(|e| {
            let kind = e.to_type.as_deref().unwrap_or("note");
            match &e.to_id {
                Some(to) if kind != "note" || area.space.is_some() || titles.contains_key(to) => {
                    view(e, endpoint(kind, to))
                }
                // A ghost edge: the target note does not exist yet, or not here.
                _ => view(
                    e,
                    json!({ "type": kind, "ref": e.to_ref, "resolved": false }),
                ),
            }
        })
        .collect();
    let admin = principal.user.as_ref().is_some_and(|u| u.is_admin);
    let linked = if area.space.is_some() {
        let rows = super::tasks::space::space_task_rule(&state, &principal).await?;
        linked_tasks_in(db, &rows, s, nid, false).await?
    } else {
        linked_tasks(db, admin, s, nid).await?
    };
    let Value::Object(mut out) = note else {
        return Err(Failure::internal("note row is not an object"));
    };
    out.insert("backlinks".into(), Value::Array(backlinks));
    out.insert("outgoing".into(), Value::Array(outgoing));
    out.insert("linkedTasks".into(), Value::Array(linked));
    Ok(Reply::ok(Value::Object(out)))
}

/// `linkedTasksOf`: the to-dos of the note the reader reaches, oldest link
/// first (ties in the order the links were read, as `Array.sort`).
pub(crate) async fn linked_tasks(
    db: &PgPool,
    admin: bool,
    s: Scope<'_>,
    note: &str,
) -> Result<Vec<Value>, Failure> {
    let personal = "($4 OR t.user_id = $1::uuid)
           AND ($2::uuid IS NULL OR t.workspace_id = $2::uuid OR t.workspace_id IS NULL)
           AND (t.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = t.workspace_id AND pw.kind = 'personal'))";
    linked_tasks_in(db, personal, s, note, admin).await
}

/// [`linked_tasks`] reaching the to-dos `rule` (over `t`, `$1` user, `$2`
/// workspace, `$4` admin) reaches: a space's `TaskRepo.findByIds`.
async fn linked_tasks_in(
    db: &PgPool,
    rule: &str,
    s: Scope<'_>,
    note: &str,
    admin: bool,
) -> Result<Vec<Value>, Failure> {
    let mut links: Vec<(String, Option<String>, i64)> = sqlx::query_as(
        "SELECT task_id::text, anchor, (extract(epoch FROM date_trunc('milliseconds', created_at)) * 1000)::bigint
         FROM task_note_links WHERE note_id = $1::uuid",
    )
    .bind(note)
    .fetch_all(db)
    .await?;
    if links.is_empty() {
        return Ok(vec![]);
    }
    links.sort_by_key(|l| l.2);
    let ids: Vec<&str> = links.iter().map(|l| l.0.as_str()).collect();
    let tasks: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT t.id::text, json_build_object('id', t.id, 'title', t.title, 'status', t.status,
           'dueAt', to_char(t.due_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
           'completedAt', to_char(t.completed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
           'repeating', t.repeat IS NOT NULL AND t.repeat <> 'null'::jsonb)::text
         FROM tasks t WHERE t.id = ANY($3::uuid[]) AND {rule}"
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(&ids)
    .bind(admin)
    .fetch_all(db)
    .await?;
    let tasks: HashMap<String, String> = tasks.into_iter().collect();
    let mut out = vec![];
    for (task, anchor, _) in &links {
        let Some(row) = tasks.get(task) else { continue };
        let Value::Object(mut row) =
            serde_json::from_str::<Value>(row).map_err(|e| Failure::internal(e.to_string()))?
        else {
            continue;
        };
        row.insert("anchor".into(), json!(anchor));
        out.push(Value::Object(row));
    }
    Ok(out)
}

/// `GET /api/notes/{id}/suggestions`: link suggestions are semantic; none
/// without an embedding model.
pub(crate) async fn suggestions(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let area = area_or_reply!(state, principal);
    let s = Scope {
        user: &area.user,
        ws: area.ws.as_deref(),
    };
    let db = state.db()?;
    let Some(note) = note_in(db, &area.rule(), (s.user, s.ws), &id).await? else {
        return Ok(not_found());
    };
    let suggestions = if !embedding_on(db).await? {
        vec![]
    } else if let Some(space) = &area.space {
        suggest_space(db, space, &note, 5).await?
    } else {
        crate::note_embed::suggest(db, s, &note, 5, Content::unprotected()).await?
    };
    Ok(Reply::ok(json!({ "suggestions": suggestions })))
}

// ── the space side ───────────────────────────────────────────────────────

/// What [`save_space`] did.
pub(crate) enum SpaceSaved {
    /// `SaveNoteResult` as the route answers it (`note` the saved note).
    Note(Value),
    /// `NoteExistsError` (create-only).
    Exists { id: String, slug: String },
    /// A refusal the route answers as it is (`SpaceError`, `liveWriteError`, 404, 409).
    Reply(Reply),
}

/// The member's own write (`origin: { kind: 'external', userId }`).
fn member_origin(s: &Space) -> Origin {
    Origin {
        user_id: s.user.clone(),
        kind: RevisionKind::External,
        on_behalf_of_user_id: None,
        restored_from: None,
    }
}

fn at(s: &Space) -> (&str, Option<&str>) {
    (s.user.as_str(), Some(s.ws.as_str()))
}

/// `NoteService.save` in a space: the role checked, the body's line
/// endings normalized and its size bounded, a body write to an existing note
/// merged through the hub from the writer's base (`baseSha256`, or the
/// `baseBody` it read), a new note created with its first revision; then
/// the edges in the space's link scope and a deferred re-index.
// One pipeline, kept in Node's order.
#[allow(clippy::too_many_lines)]
pub(crate) async fn save_space(
    state: &AppState,
    s: &Space,
    input: SaveInput<'_>,
    (base_sha, base_body): (Option<&str>, Option<&str>),
) -> Result<SpaceSaved, Failure> {
    let db = state.db()?;
    let hit = |t: &str| carries_template(&Value::String(t.to_owned()));
    if hit(input.title)
        || input.body.is_some_and(hit)
        || input.tags.iter().any(|t| hit(t))
        || input
            .frontmatter
            .as_ref()
            .is_some_and(|m| m.iter().any(|(k, v)| hit(k) || carries_template(v)))
    {
        return Err(Failure::internal("credential templates"));
    }
    let frontmatter = input.frontmatter.map(|mut m| {
        m.remove("movedFrom");
        m
    });
    if let Some(refused) = s.refused("write") {
        return Ok(SpaceSaved::Reply(refused));
    }
    let max = notes_space::note_max_bytes(state).await?;
    let mut body = input
        .body
        .unwrap_or_default()
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    if body.len() > max {
        return Ok(SpaceSaved::Reply(notes_space::too_large(body.len(), max)));
    }
    let desired = match (input.slug, input.id) {
        (Some(slug), _) => Some(slugify(slug)),
        (None, Some(_)) => None,
        (None, None) => Some(slugify(input.title)),
    };
    let rule = s.rule();
    let existing = if let Some(id) = input.id {
        match note_in(db, &rule, at(s), id).await? {
            Some(note) => Some(note),
            None => return Ok(SpaceSaved::Reply(not_found())),
        }
    } else if let Some(slug) = desired.as_deref().filter(|d| !d.is_empty()) {
        by_slug_in(db, &rule, at(s), slug).await?
    } else {
        None
    };
    if let Some(e) = existing.as_ref().filter(|_| input.create_only) {
        return Ok(SpaceSaved::Exists {
            id: text(e, "id").to_owned(),
            slug: text(e, "slug").to_owned(),
        });
    }
    if input.body.is_some() && body.contains(MARKER) {
        let known = match &existing {
            Some(e) => note_lines::anchors_of(db, text(e, "id")).await?,
            None => HashSet::new(),
        };
        body = note_lines::normalize_markers(&body, &known);
    }
    let (origins, origin_level) = crate::protection_policy::origins_of(&input.carries);
    let (mut merged, mut changed) = (false, false);
    if let Some(e) = &existing {
        if input.body.is_none() {
            // A metadata-only save: the stored text stays.
            body = text(e, "body").to_owned();
        } else {
            // No base: the text cannot be told apart from a revert of what
            // others wrote since its read.
            let Some(base) = base_sha
                .map(str::to_owned)
                .or_else(|| base_body.map(sha256_hex))
            else {
                return Ok(SpaceSaved::Reply(notes_space::base_required(text(
                    e,
                    "bodySha256",
                ))));
            };
            let id = text(e, "id");
            // Before the text is there: the hub indexes on its own.
            sqlx::query(concat!(
                "UPDATE notes n SET ",
                add_origins!("$2", "$3"),
                " WHERE n.id = $1::uuid"
            ))
            .bind(id)
            .bind(&origins)
            .bind(origin_level)
            .execute(db)
            .await?;
            let origin = member_origin(s);
            match notes_space::write_text(state, s, id, (&base, base_body), &body, &origin).await? {
                Ok(w) => (merged, changed) = (w.merged, w.changed),
                Err(reply) => return Ok(SpaceSaved::Reply(reply)),
            }
            // `write.note.body`: the text as written (the live one when open).
            let mut now = note_in(db, &rule, at(s), id)
                .await?
                .ok_or_else(|| Failure::internal(format!("Note {id} vanished during update")))?;
            notes_space::with_live(state, &mut now).await;
            body = text(&now, "body").to_owned();
        }
    }
    let p = patterns()?;
    let (links, parsed_tags) = parse_links(p, strip_frontmatter(p, &body));
    let mut tags: Vec<String> = vec![];
    for tag in input.tags.into_iter().chain(parsed_tags) {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    let (note, created) = if let Some(e) = existing {
        let id = text(&e, "id");
        let kind = input.note_kind.unwrap_or(text(&e, "noteKind"));
        let frontmatter = frontmatter.map(|mut m| {
            let moved = moved_from(&e);
            if !moved.is_empty() {
                m.insert("movedFrom".into(), json!(moved));
            }
            Value::Object(m).to_string()
        });
        // The body was written above, under the note's lock.
        let updated: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "UPDATE notes n SET title = $3, frontmatter = coalesce($4::jsonb, n.frontmatter),
               tags = $5::text[], note_kind = $6, note_date = coalesce($7::date, n.note_date),
               updated_at = date_trunc('milliseconds', clock_timestamp())
             WHERE n.id = $8::uuid AND {rule} RETURNING {ROW_JSON}"
        )))
        .bind(&s.user)
        .bind(&s.ws)
        .bind(input.title)
        .bind(frontmatter)
        .bind(&tags)
        .bind(kind)
        .bind(input.note_date)
        .bind(id)
        .fetch_optional(db)
        .await?;
        let Some(updated) = updated else {
            return Err(Failure::internal(format!(
                "Note {id} vanished during update"
            )));
        };
        let mut note = rows(&[updated])?.pop().unwrap_or(Value::Null);
        if !changed && purpose(text(&e, "noteKind")) == purpose(text(&note, "noteKind")) {
            let indexed = js_trim(&body).is_empty() || {
                let n: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM embeddings e WHERE e.purpose = $1 AND e.source_id = $2
                       AND e.workspace_id = $3::uuid",
                )
                .bind(purpose(text(&note, "noteKind")))
                .bind(format!("note:{id}"))
                .bind(&s.ws)
                .fetch_one(db)
                .await?;
                n > 0
            };
            notes_space::with_live(state, &mut note).await;
            return Ok(SpaceSaved::Note(json!({
                "note": note,
                "created": false,
                "indexed": indexed,
                "links": { "added": 0, "removed": 0 },
                "merged": merged,
            })));
        }
        (note, false)
    } else {
        let sha = sha256_hex(&body);
        let inserted: Result<String, sqlx::Error> = sqlx::query_scalar(AssertSqlSafe(format!(
            "INSERT INTO notes AS n (user_id, workspace_id, slug, title, body, body_sha256, frontmatter,
               tags, note_kind, note_date, created_by_agent_id, written_in, written_level)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7::jsonb, $8::text[], $9, $10::date, $11,
               ARRAY(SELECT unnest($12::uuid[]) UNION SELECT session_id FROM agents WHERE id = $11), $13::smallint)
             RETURNING {ROW_JSON}"
        )))
        .bind(&s.user)
        .bind(&s.ws)
        .bind(desired.unwrap_or_else(|| slugify(input.title)))
        .bind(input.title)
        .bind(&body)
        .bind(&sha)
        .bind(Value::Object(frontmatter.unwrap_or_default()).to_string())
        .bind(&tags)
        .bind(input.note_kind.unwrap_or("note"))
        .bind(input.note_date)
        .bind(input.created_by_agent_id)
        .bind(&origins)
        .bind(origin_level)
        .fetch_one(db)
        .await;
        let note = match inserted {
            Ok(row) => rows(&[row])?.pop().unwrap_or(Value::Null),
            Err(err) if is_unique_violation(&err) => {
                return Ok(SpaceSaved::Reply(Reply::status(
                    StatusCode::CONFLICT,
                    json!({ "error": "A note with this slug already exists" }),
                )));
            }
            Err(err) => return Err(err.into()),
        };
        sqlx::query(
            "INSERT INTO note_revisions (note_id, workspace_id, body, body_sha256, authors, origin)
             VALUES ($1::uuid, $2::uuid, $3, $4, ARRAY[$5::uuid], 'external')",
        )
        .bind(text(&note, "id"))
        .bind(&s.ws)
        .bind(&body)
        .bind(&sha)
        .bind(&s.user)
        .execute(db)
        .await?;
        (note, true)
    };
    // `relink` in the space's link scope.
    let counts = sync_wikilinks(db, &note, &links, &tags, input.created_by_agent_id).await?;
    let (id, slug) = (text(&note, "id").to_owned(), text(&note, "slug").to_owned());
    resolve_to(db, &s.ws, &slug, &id).await?;
    let mut refs: Vec<&str> = vec![];
    for link in &links {
        if !refs.contains(&link.r#ref.as_str()) && link.r#ref != slug {
            refs.push(&link.r#ref);
        }
    }
    for r in refs {
        if let Some(target) = resolve_slug_in(db, &rule, at(s), r).await? {
            resolve_to(db, &s.ws, r, text(&target, "id")).await?;
        }
    }
    schedule_reindex(db, &note);
    let mut note = note;
    notes_space::with_live(state, &mut note).await;
    Ok(SpaceSaved::Note(json!({
        "note": note,
        "created": created,
        "indexed": false,
        "indexQueued": true,
        "links": { "added": counts.0, "removed": counts.1 },
        "merged": merged,
    })))
}

fn id_slug(note: &Value) -> Reply {
    Reply::ok(json!({ "id": text(note, "id"), "slug": text(note, "slug") }))
}

/// `getOrCreateDaily` in a space: the day's note, else one made from the
/// template (create-only: a note written meanwhile is kept).
async fn daily_in_space(
    state: &AppState,
    s: &Space,
    day: &str,
) -> Result<Result<Value, Reply>, Failure> {
    let db = state.db()?;
    let slug = format!("daily/{day}");
    if let Some(note) = by_slug_in(db, &s.rule(), at(s), &slug).await? {
        return Ok(Ok(note));
    }
    let template = daily_template(day);
    let input = SaveInput {
        slug: Some(&slug),
        title: day,
        body: Some(&template),
        note_kind: Some("daily"),
        note_date: Some(day),
        create_only: true,
        carries: Content::unprotected(),
        ..SaveInput::default()
    };
    match save_space(state, s, input, (None, None)).await? {
        SpaceSaved::Note(v) => Ok(Ok(v["note"].clone())),
        SpaceSaved::Exists { id, .. } => note_in(db, &s.rule(), at(s), &id)
            .await?
            .map(Ok)
            .ok_or_else(|| {
                Failure::internal(format!("Daily note {slug} vanished while opening it"))
            }),
        SpaceSaved::Reply(r) => Ok(Err(r)),
    }
}

/// `NoteService.capture` in a space: a day without a note gets one with the
/// line in it; an open daily note takes the line at the end of its live
/// text; a closed one is saved from the text just read.
async fn capture_space(
    state: &AppState,
    s: &Space,
    day: &str,
    line: &str,
) -> Result<Reply, Failure> {
    if let Some(refused) = s.refused("write") {
        return Ok(refused);
    }
    let db = state.db()?;
    let rule = s.rule();
    let time = chrono::Utc::now().format("%H:%M").to_string();
    let slug = format!("daily/{day}");
    let mut found = by_slug_in(db, &rule, at(s), &slug).await?;
    if let Some(f) = found.as_ref().filter(|f| !f["archivedAt"].is_null()) {
        return Ok(archived(text(f, "id"), &slug));
    }
    if found.is_none() {
        let template = daily_template(day);
        let body = format!(
            "{}\n- {time} {line}\n",
            template.trim_end_matches(super::notes::js_ws)
        );
        let input = SaveInput {
            slug: Some(&slug),
            title: day,
            body: Some(&body),
            note_kind: Some("daily"),
            note_date: Some(day),
            create_only: true,
            carries: Content::unprotected(),
            ..SaveInput::default()
        };
        match save_space(state, s, input, (None, None)).await? {
            SpaceSaved::Note(v) => return Ok(id_slug(&v["note"])),
            SpaceSaved::Reply(r) => return Ok(r),
            // Someone created the day's note meanwhile: the line goes into it.
            SpaceSaved::Exists { id, .. } => {
                found = note_in(db, &rule, at(s), &id).await?;
                if found.is_none() {
                    return Err(Failure::internal(format!(
                        "Daily note {slug} vanished while capturing"
                    )));
                }
            }
        }
    }
    let Some(mut daily) = found else {
        return Err(Failure::internal(format!(
            "Daily note {slug} vanished while capturing"
        )));
    };
    let id = text(&daily, "id").to_owned();
    // An open daily note: appended at the end of the live text.
    match notes_space::append_open(state, &id, &format!("- {time} {line}\n"), &member_origin(s))
        .await?
    {
        Err(reply) => return Ok(reply),
        Ok(Some(_)) => return Ok(id_slug(&daily)),
        Ok(None) => {}
    }
    notes_space::with_live(state, &mut daily).await;
    if !daily["archivedAt"].is_null() {
        return Ok(archived(&id, text(&daily, "slug")));
    }
    let read = text(&daily, "body").to_owned();
    let body = format!(
        "{}\n- {time} {line}\n",
        read.trim_end_matches(super::notes::js_ws)
    );
    let input = SaveInput {
        id: Some(&id),
        title: text(&daily, "title"),
        body: Some(&body),
        note_kind: Some("daily"),
        note_date: Some(day),
        carries: Content::unprotected(),
        ..SaveInput::default()
    };
    let base = text(&daily, "bodySha256").to_owned();
    match save_space(state, s, input, (Some(&base), Some(&read))).await? {
        SpaceSaved::Note(v) => Ok(id_slug(&v["note"])),
        SpaceSaved::Reply(r) => Ok(r),
        SpaceSaved::Exists { .. } => Err(Failure::internal("capture saved as create-only")),
    }
}

/// `POST /api/notes/daily` in a space.
async fn daily_post_space(
    state: &AppState,
    s: &Space,
    day: &str,
    (restore, fresh): (bool, bool),
) -> Result<Reply, Failure> {
    let db = state.db()?;
    let rule = s.rule();
    let slug = format!("daily/{day}");
    if let Some(note) = by_slug_in(db, &rule, at(s), &slug)
        .await?
        .filter(|n| !n["archivedAt"].is_null())
    {
        let id = text(&note, "id");
        if restore {
            if let Some(refused) = s.refused("write") {
                return Ok(refused);
            }
            unarchive_in(db, &rule, at(s), id).await?;
            let mut now = note_in(db, &rule, at(s), id)
                .await?
                .unwrap_or_else(|| note.clone());
            notes_space::with_live(state, &mut now).await;
            return Ok(Reply::ok(json!({ "note": now, "restored": true })));
        }
        if fresh {
            if let Some(refused) = s.refused("write") {
                return Ok(refused);
            }
            let aside = format!(
                "{slug}-archived-{}",
                base36(chrono::Utc::now().timestamp_millis())
            );
            let moved = sqlx::query(AssertSqlSafe(format!(
                "UPDATE notes n SET slug = $4, updated_at = date_trunc('milliseconds', clock_timestamp())
                 WHERE n.id = $3::uuid AND {rule}"
            )))
            .bind(&s.user)
            .bind(&s.ws)
            .bind(id)
            .bind(&aside)
            .execute(db)
            .await?;
            if moved.rows_affected() == 0 {
                return Err(Failure::internal(format!(
                    "Daily note {id} vanished while starting a fresh one"
                )));
            }
            return Ok(match daily_in_space(state, s, day).await? {
                Ok(note) => Reply::ok(json!({ "note": note, "fresh": true })),
                Err(reply) => reply,
            });
        }
        return Ok(Reply::status(
            StatusCode::CONFLICT,
            json!({
                "error": "The day's note is archived: restore it, or start a fresh one",
                "code": "archived",
                "id": id,
            }),
        ));
    }
    Ok(match daily_in_space(state, s, day).await? {
        Ok(note) => Reply::ok(json!({ "note": note })),
        Err(reply) => reply,
    })
}

/// `SpaceNoteRepo.unarchive` under `rule`.
async fn unarchive_in(
    db: &PgPool,
    rule: &str,
    (user, ws): (&str, Option<&str>),
    id: &str,
) -> Result<bool, Failure> {
    let done = sqlx::query(AssertSqlSafe(format!(
        "UPDATE notes n SET archived_at = NULL, updated_at = date_trunc('milliseconds', clock_timestamp()),
           frontmatter = CASE WHEN n.note_kind = 'lesson' THEN n.frontmatter - 'archivedBy' - 'mergedInto' ELSE n.frontmatter END
         WHERE n.id = $3::uuid AND {rule} AND n.archived_at IS NOT NULL"
    )))
    .bind(user)
    .bind(ws)
    .bind(id)
    .execute(db)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// `NoteService.restore` in a space.
async fn restore_space(state: &AppState, s: &Space, id: &str) -> Result<Reply, Failure> {
    if let Some(refused) = s.refused("write") {
        return Ok(refused);
    }
    let db = state.db()?;
    let rule = s.rule();
    let ok = match note_in(db, &rule, at(s), id).await? {
        None => false,
        Some(note) if note["archivedAt"].is_null() => true,
        Some(_) => unarchive_in(db, &rule, at(s), id).await?,
    };
    if !ok {
        return Ok(not_found());
    }
    Ok(Reply::ok(json!({ "restored": true })))
}

/// `NoteService.move` in a space.
async fn move_space(state: &AppState, s: &Space, id: &str, input: &str) -> Result<Reply, Failure> {
    if let Some(refused) = s.refused("write") {
        return Ok(refused);
    }
    let db = state.db()?;
    let rule = s.rule();
    let slug = slugify(input);
    if slug.is_empty() {
        return Ok(invalid_slug(input));
    }
    let Some(mut note) = note_in(db, &rule, at(s), id).await? else {
        return Ok(not_found());
    };
    let old = text(&note, "slug").to_owned();
    if old == slug {
        notes_space::with_live(state, &mut note).await;
        return Ok(Reply::ok(json!({ "note": note })));
    }
    if let Some(taken) = by_slug_in(db, &rule, at(s), &slug).await?
        && text(&taken, "id") != id
    {
        return Ok(exists(text(&taken, "id"), &slug));
    }
    let mut moved: Vec<String> = vec![];
    for alias in moved_from(&note).into_iter().chain([old.clone()]) {
        if alias != slug && !moved.contains(&alias) {
            moved.push(alias);
        }
    }
    let mut frontmatter = note["frontmatter"].as_object().cloned().unwrap_or_default();
    frontmatter.insert("movedFrom".into(), json!(moved));
    let updated: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE notes n SET slug = $4, frontmatter = $5::jsonb,
           updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE n.id = $3::uuid AND {rule} RETURNING {ROW_JSON}"
    )))
    .bind(&s.user)
    .bind(&s.ws)
    .bind(id)
    .bind(&slug)
    .bind(Value::Object(frontmatter).to_string())
    .fetch_optional(db)
    .await;
    let updated = match updated {
        Ok(Some(row)) => row,
        Ok(None) => return Err(Failure::internal(format!("Note {id} vanished during move"))),
        Err(err) if is_unique_violation(&err) => {
            return Ok(Reply::status(
                StatusCode::CONFLICT,
                json!({ "error": "A note with this slug already exists", "code": "exists" }),
            ));
        }
        Err(err) => return Err(err.into()),
    };
    release_moved_from_in(db, &rule, at(s), &old, id).await?;
    release_moved_from_in(db, &rule, at(s), &slug, id).await?;
    resolve_to(db, &s.ws, &slug, id).await?;
    let mut note = rows(&[updated])?.pop().unwrap_or(Value::Null);
    notes_space::with_live(state, &mut note).await;
    Ok(Reply::ok(json!({ "note": note })))
}

fn invalid_slug(input: &str) -> Reply {
    Reply::status(
        StatusCode::BAD_REQUEST,
        json!({
            "error": format!("Not a usable note slug: {}", Value::String(input.to_owned())),
            "code": "invalid_slug",
        }),
    )
}

/// `suggestForNote` in a space: the space's knowledge (a guest's folders).
async fn suggest_space(
    db: &PgPool,
    s: &Space,
    note: &Value,
    limit: usize,
) -> Result<Vec<Value>, Failure> {
    let id = text(note, "id");
    let linked: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT k.to_id::text FROM knowledge_links k WHERE {}
           AND k.from_type = 'note' AND k.from_id = $3::uuid AND k.to_id IS NOT NULL",
        s.link_rule()
    )))
    .bind(&s.user)
    .bind(&s.ws)
    .bind(id)
    .fetch_all(db)
    .await?;
    let mut excluded: HashSet<String> = linked.into_iter().collect();
    excluded.insert(id.to_owned());
    let units: Vec<u16> = format!("{}\n{}", text(note, "title"), text(note, "body"))
        .encode_utf16()
        .take(2000)
        .collect();
    let query = String::from_utf16_lossy(&units);
    // ponytail: a guest's file chunks match no files root here (notes only,
    // which their folders bound below); pass the space's files root if a
    // guest's suggestions should name files.
    let knowledge = octipus_rag::KnowledgeScope::Space {
        workspace_id: s.ws.clone(),
        guest: s
            .folders
            .clone()
            .map(|folders| octipus_rag::GuestKnowledge {
                folders,
                files_root: String::new(),
            }),
    };
    let limit_i = i64::try_from(limit.saturating_mul(4)).unwrap_or(i64::MAX);
    let carries = crate::note_embed::note_content(db, note).await;
    let hits = crate::note_embed::hybrid(db, &knowledge, &query, limit_i, 0.3, true, carries);
    let hits = match hits.await {
        Ok(hits) => hits,
        Err(err) => {
            tracing::warn!(%err, note_id = id, "Link suggestions unavailable (no embedding model?)");
            return Ok(vec![]);
        }
    };
    let note_of = |source: &str| {
        source
            .strip_prefix("note:")
            .filter(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
            .map(str::to_owned)
    };
    let ids: Vec<String> = hits.iter().filter_map(|h| note_of(&h.source_id)).collect();
    let visible: HashSet<String> = notes_in(db, &s.rule(), at(s), &ids)
        .await?
        .iter()
        .map(|n| text(n, "id").to_owned())
        .collect();
    let mut out = vec![];
    for hit in &hits {
        let Some(nid) = note_of(&hit.source_id) else {
            continue;
        };
        if !visible.contains(&nid) || !excluded.insert(nid.clone()) {
            continue;
        }
        let mut item = json!({ "type": "note", "id": nid });
        if let Some(title) = hit.metadata.get("title").filter(|t| !t.is_null()) {
            item["title"] = title.clone();
        }
        item["similarity"] = json!(crate::note_embed::round3(hit.similarity));
        out.push(item);
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_day_follows_node() {
        assert_eq!(
            super::normalize_day(Some("2028-02-29")).as_deref(),
            Some("2028-02-29")
        );
        assert_eq!(super::normalize_day(Some("2026-02-29")), None);
        assert_eq!(
            super::normalize_day(Some("2026-03-04T23:30:00-05:00")).as_deref(),
            Some("2026-03-05")
        );
        assert_eq!(
            super::normalize_day(Some("2026-03-04T10:00")).as_deref(),
            Some("2026-03-04")
        );
        for bad in ["", "nope"] {
            assert_eq!(super::normalize_day(Some(bad)), None, "{bad}");
        }
        assert_eq!(super::normalize_day(None), Some(super::today()));
    }

    #[test]
    fn deferred_turns_release_cancelled_slots_and_runtime_shutdown() {
        use std::{future::Future, pin::pin, task::Context};

        #[derive(Default)]
        struct WakeCount(std::sync::atomic::AtomicUsize);
        impl std::task::Wake for WakeCount {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let notifications = std::sync::Arc::new(WakeCount::default());
        let waker = std::task::Waker::from(notifications.clone());
        let mut cx = Context::from_waker(&waker);
        let started = std::time::Instant::now();
        for _ in 0..1_000 {
            let first = Turn::take();
            let cancelled = Turn::take();
            let last = Turn::take();
            assert!(first.0 < cancelled.0 && cancelled.0 < last.0);
            let mut waiting = pin!(last.wait());
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            // Removing a middle slot cannot let the last save pass the first.
            let before = notifications.0.load(Ordering::SeqCst);
            drop(cancelled);
            assert!(notifications.0.load(Ordering::SeqCst) > before);
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            let before = notifications.0.load(Ordering::SeqCst);
            drop(first);
            assert!(notifications.0.load(Ordering::SeqCst) > before);
            assert!(waiting.as_mut().poll(&mut cx).is_ready());
        }
        // Observational only: machine load must not decide correctness.
        eprintln!(
            "1,000 deferred-turn cancellation chains: {:?}",
            started.elapsed()
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (ready, received) = tokio::sync::oneshot::channel();
        runtime.spawn(async move {
            let turn = Turn::take();
            ready.send(turn.0).unwrap();
            // Shutdown must drop a turn even before its debounce completes.
            std::future::pending::<()>().await;
            drop(turn);
        });
        let earlier = runtime.block_on(received).unwrap();
        let successor = Turn::take();
        assert!(earlier < successor.0);
        let mut waiting = pin!(successor.wait());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        let before = notifications.0.load(Ordering::SeqCst);
        drop(runtime);
        assert!(notifications.0.load(Ordering::SeqCst) > before);
        assert!(waiting.as_mut().poll(&mut cx).is_ready());
    }

    fn parse(md: &str) -> (Vec<(String, Option<String>)>, Vec<String>) {
        let p = patterns().unwrap();
        let (links, tags) = parse_links(p, strip_frontmatter(p, md));
        (
            links.into_iter().map(|l| (l.r#ref, l.alias)).collect(),
            tags,
        )
    }

    #[test]
    fn wikilinks_and_tags_like_node() {
        // Cases from src/core/knowledge/wikilink.test.ts and the scenario.
        let (links, tags) = parse(
            "# Alpha plan\n\nSee [[Beta notes]] and [[user-level]]. #Project #alpha\n\n- [ ] write\n",
        );
        assert_eq!(
            links,
            [("beta-notes".into(), None), ("user-level".into(), None)]
        );
        assert_eq!(tags, ["project", "alpha"]);
        let (links, _) = parse("[[A|x]] [[A|x]] [[A#H|y]] [[A|y]] [[  ]]");
        assert_eq!(
            links,
            [
                ("a".into(), Some("x".into())),
                ("a".into(), Some("y".into())),
                ("a".into(), Some("y".into()))
            ]
        );
        let (links, tags) = parse(
            "```\n[[in fence]] #infence\n```\nout `[[inline]] #x` #ok #123 a#b #a//b/ x\n~~~\n#t\n~~~",
        );
        assert!(links.is_empty());
        assert_eq!(tags, ["ok", "a/b"]);
        let (links, tags) = parse("---\ntags: [[fm]] #fm\n---\nbody [[real]]");
        assert_eq!(links, [("real".into(), None)]);
        assert!(tags.is_empty());
    }

    #[test]
    fn credential_template_detection_handles_nested_keys_and_js_whitespace() {
        for value in [
            json!({"frontmatter": [{"nested": [null, {"{{\u{feff}SeCrEt\u{00a0}:key": false}]}]}),
            json!({"body": "prefix ${\u{00a0}VaUlT\u{feff}.entry} suffix"}),
        ] {
            assert!(carries_template(&value), "{value}");
        }
        for value in [
            json!({"body": "{{secrets:key}} ${vaults.entry}"}),
            json!({"body": "{secret:key} $vault.entry"}),
            json!({"frontmatter": [null, false, 0, {}, []]}),
        ] {
            assert!(!carries_template(&value), "{value}");
        }
    }

    #[tokio::test]
    async fn save_checks_credentials_before_database_access_or_frontmatter_filtering() {
        // A closed pool deterministically fails any attempted database access.
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://localhost/unused")
            .unwrap();
        db.close().await;
        for value in [
            json!({"title": "{{secret:title}}"}),
            json!({"body": "${vault.body}"}),
            json!({"tags": ["{{secret:tag}}"]}),
            json!({"frontmatter": {"nested": [{"value": "${vault.entry}"}]}}),
            json!({"frontmatter": {"{{secret:key}}": false}}),
            json!({"frontmatter": {"movedFrom": ["{{secret:old}}"]}}),
        ] {
            let result = save(
                &db,
                Scope {
                    user: "not-a-uuid",
                    ws: None,
                },
                SaveInput {
                    title: value["title"].as_str().unwrap_or("Clean"),
                    body: value["body"].as_str(),
                    tags: value["tags"].as_array().map_or_else(Vec::new, |tags| {
                        tags.iter()
                            .map(|t| t.as_str().unwrap().to_owned())
                            .collect()
                    }),
                    frontmatter: value["frontmatter"].as_object().cloned(),
                    ..SaveInput::default()
                },
            )
            .await;
            assert!(matches!(result, Ok(Err(Refused::Credentials))), "{value}");
        }
        // Near-miss syntax is allowed through validation and reaches the closed pool.
        assert!(
            save(
                &db,
                Scope {
                    user: "not-a-uuid",
                    ws: None
                },
                SaveInput {
                    title: "{{secrets:key}} ${vaults.entry}",
                    ..SaveInput::default()
                },
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn credential_templates_and_base36() {
        assert!(carries_template(&json!({ "body": "x {{ Secret :a}}" })));
        assert!(carries_template(
            &json!({ "frontmatter": { "${ vault.k": 1 } })
        ));
        assert!(carries_template(&json!({ "tags": ["${vault.x}"] })));
        assert!(!carries_template(&json!({ "body": "{{secret}} $vault.x" })));
        assert_eq!(base36(0), "0");
        assert_eq!(base36(1_764_633_600_000), "minta800");
    }
}
