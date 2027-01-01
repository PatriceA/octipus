//! The filesystem half of Node's skill registry (src/skills/registry.ts):
//! the snapshot of mounted skills (`external`, `aliases`; `canonicalId`,
//! `sourceIds`) taken by the loader of src/skills/external-loader.ts, which
//! reads each SKILL.md with the parser of src/skills/markdown.ts
//! (`parseSkillMd`), and the debounced usage counter of
//! src/skills/usage-tracker.ts.
//!
//! Like Node, the snapshot is taken once (here on first use, Node at boot)
//! and taken again only when `POST /api/skills/reload-mounted` succeeds. That
//! route stays with Node, which reloads its own snapshot; the front reloads
//! its copy after Node's 200 (`Native::after_write`), so both processes
//! serve the same files. Behind the dark switch (`skills`) the front answers
//! the route itself and only its own snapshot is taken again.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use octipus_models::js::number_to_string;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use yaml_rust2::parser::{Event, MarkedEventReceiver, Parser, Tag};
use yaml_rust2::scanner::{Marker, TScalarStyle};
use yaml_rust2::yaml::Yaml;

use super::notes::js_ws;
use crate::pipeline::{Native, js_trim};

/// `SKIP_DIRS`: directory names never worth descending into.
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".cache",
    ".venv",
    "venv",
    "__pycache__",
    "node_modules",
];
const ID_PREFIX: &str = "external:";
const MAX_BYTES: u64 = 256 * 1024;
const MAX_DEPTH: usize = 8;
/// `bundleFingerprint` limits.
const BUNDLE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const BUNDLE_MAX_FILES: usize = 1000;

/// `isExternalSkillId`.
pub(crate) fn is_external(id: &str) -> bool {
    id.starts_with(ID_PREFIX)
}

/// One place a mounted skill was found (`ExternalSkill.sources`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Source {
    pub id: String,
    pub location: String,
    pub path: String,
}

/// A mounted skill: what `toSkill` reads from its SKILL.md.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExternalSkill {
    pub id: String,
    pub name: String,
    pub category: String,
    pub description: String,
    pub content: String,
    pub principles: Vec<String>,
    pub best_practices: Vec<String>,
    pub anti_patterns: Vec<String>,
    pub frameworks: Vec<String>,
    /// `example-prompt` of the frontmatter.
    pub example_prompt: Option<String>,
    pub sources: Vec<Source>,
}

/// The registry's `external` map (in load order) and `aliases`.
#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    pub skills: Vec<ExternalSkill>,
    aliases: HashMap<String, String>,
    /// `createdAt`/`updatedAt` of every skill: the load time.
    loaded_at: String,
}

impl Snapshot {
    fn new(skills: Vec<ExternalSkill>) -> Self {
        let aliases = skills
            .iter()
            .flat_map(|s| s.sources.iter().map(|src| (src.id.clone(), s.id.clone())))
            .collect();
        Self {
            skills,
            aliases,
            loaded_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        }
    }

    /// `canonicalId`.
    pub(crate) fn canonical_id<'a>(&'a self, id: &'a str) -> &'a str {
        self.aliases.get(id).map_or(id, String::as_str)
    }

    /// `sourceIds`.
    pub(crate) fn source_ids(&self, id: &str) -> Vec<String> {
        let canonical = self.canonical_id(id);
        match self.get(canonical) {
            Some(skill) => skill.sources.iter().map(|s| s.id.clone()).collect(),
            None => vec![id.to_owned()],
        }
    }

    /// Whoever switched one of these on is told again when it goes the next
    /// time, also when none of their agents ran meanwhile.
    async fn say_back(&self, native: &Native) {
        let ids: Vec<String> = self.aliases.keys().cloned().collect();
        if let Err(err) = crate::selected_skills::back(&native.db, &ids, None).await {
            // The next agent that finds the skill notes it as well.
            tracing::warn!(%err, "[skills] could not note which selected skills are back");
        }
    }

    /// `external.get(id)`.
    pub(crate) fn get(&self, id: &str) -> Option<&ExternalSkill> {
        self.skills.iter().find(|s| s.id == id)
    }

    /// The skill as Node serializes it (the `Skill` row shape of `toSkill`
    /// plus `sources`).
    pub(crate) fn json(&self, s: &ExternalSkill) -> Value {
        let sources: Vec<Value> = s
            .sources
            .iter()
            .map(|src| json!({ "id": src.id, "location": src.location, "path": src.path }))
            .collect();
        let mut out = json!({
            "id": s.id, "name": s.name, "category": s.category, "description": s.description,
            "content": s.content, "principles": s.principles, "bestPractices": s.best_practices,
            "antiPatterns": s.anti_patterns, "frameworks": s.frameworks, "isSystem": true,
            "userId": null, "orgId": null, "triggers": [], "descriptionEmbedding": null,
            "descriptionHash": null, "alwaysInject": false, "lastUsedAt": null, "usageCount": 0,
            "archivedAt": null, "curationNotes": null, "ownerEditedAt": null,
            "createdAt": self.loaded_at, "updatedAt": self.loaded_at, "sources": sources,
        });
        if let Some(example) = &s.example_prompt {
            out["examplePrompt"] = json!(example);
        }
        out
    }
}

/// `LoadExternalSkillsOptions`, resolved.
#[derive(Clone, Debug)]
pub(crate) struct Options {
    pub cwd: String,
    pub home: String,
    pub dirs: Vec<String>,
    pub enabled: bool,
}

/// The process's snapshot and usage ticks (Node's registry singleton and
/// usage-tracker module state).
#[derive(Default)]
pub(crate) struct Registry {
    snapshot: tokio::sync::RwLock<Option<Arc<Snapshot>>>,
    usage: Usage,
}

impl Registry {
    /// The snapshot, taken on first use (`ensureLoaded`).
    pub(crate) async fn snapshot(&self, native: &Native) -> Arc<Snapshot> {
        if let Some(s) = self.snapshot.read().await.as_ref() {
            return Arc::clone(s);
        }
        let mut slot = self.snapshot.write().await;
        if let Some(s) = slot.as_ref() {
            return Arc::clone(s);
        }
        // `loadExternal` (not strict): a failed discovery is an empty snapshot.
        let s = Arc::new(load_off_thread(native).await.unwrap_or_default());
        s.say_back(native).await;
        *slot = Some(Arc::clone(&s));
        s
    }

    /// `reloadExternal`: a failed rescan keeps the last snapshot (false).
    pub(crate) async fn reload(&self, native: &Native) -> bool {
        let Some(s) = load_off_thread(native).await else {
            return false;
        };
        let s = Arc::new(s);
        *self.snapshot.write().await = Some(Arc::clone(&s));
        s.say_back(native).await;
        true
    }

    /// `recordSkillUsage`.
    pub(crate) fn record_usage(&self, db: &PgPool, ids: &[String]) {
        self.usage.record(db, ids);
    }
}

async fn load_off_thread(native: &Native) -> Option<Snapshot> {
    let opts = options(native).await;
    match tokio::task::spawn_blocking(move || load(&opts)).await {
        Ok(s) => Some(s),
        Err(err) => {
            tracing::warn!(%err, "[skills] external skill discovery failed");
            None
        }
    }
}

/// `skills.externalEnabled` / `skills.externalDirectories` (row > variable >
/// default), `HOME` as `homedir()` and the process directory as `cwd`.
async fn options(native: &Native) -> Options {
    let env = native.settings().env();
    let settings = native.settings().current().await;
    let setting = |key: &str| settings.as_ref().and_then(|s| s.service.get(key).cloned());
    let enabled = setting("skills.externalEnabled") != Some(Value::Bool(false));
    let dirs = match setting("skills.externalDirectories") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => vec![],
    };
    let cwd =
        std::env::current_dir().map_or_else(|_| "/".into(), |p| p.to_string_lossy().into_owned());
    Options {
        cwd,
        home: env.get("HOME").cloned().unwrap_or_default(),
        dirs,
        enabled,
    }
}

// ── usage tracker ─────────────────────────────────────────────────────

/// `FLUSH_INTERVAL_MS` and `FLUSH_THRESHOLD` of src/skills/usage-tracker.ts.
const FLUSH_AFTER: Duration = Duration::from_secs(5);
const FLUSH_THRESHOLD: usize = 32;

/// Pending ids, written in one `UPDATE` 5 s after the first or at 32 ids.
#[derive(Default)]
struct Usage {
    pending: Arc<Mutex<HashSet<String>>>,
    armed: Arc<AtomicBool>,
}

impl Usage {
    fn record(&self, db: &PgPool, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let full = {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            pending.extend(ids.iter().cloned());
            pending.len() >= FLUSH_THRESHOLD
        };
        let (pending, armed, db) = (
            Arc::clone(&self.pending),
            Arc::clone(&self.armed),
            db.clone(),
        );
        if full {
            tokio::spawn(flush(pending, armed, db));
        } else if !self.armed.swap(true, Ordering::SeqCst) {
            tokio::spawn(async move {
                tokio::time::sleep(FLUSH_AFTER).await;
                flush(pending, armed, db).await;
            });
        }
    }
}

/// `flushSkillUsage`: losing a tick is acceptable, so a failure is logged.
// ponytail: no in-flight latch and no flush on shutdown; a tick recorded
// during a flush waits for the next one, a tick pending at exit is lost.
async fn flush(pending: Arc<Mutex<HashSet<String>>>, armed: Arc<AtomicBool>, db: PgPool) {
    let batch: Vec<String> = {
        let mut p = pending.lock().unwrap_or_else(PoisonError::into_inner);
        armed.store(false, Ordering::SeqCst);
        p.drain().collect()
    };
    if batch.is_empty() {
        return;
    }
    let res = sqlx::query(
        "UPDATE skills SET usage_count = usage_count + 1,
                last_used_at = date_trunc('milliseconds', clock_timestamp())
          WHERE id = ANY($1)",
    )
    .bind(&batch)
    .execute(&db)
    .await;
    if let Err(err) = res {
        tracing::warn!(%err, ids = batch.len(), "[skill-usage-tracker] flush failed");
    }
}

// ── loader (src/skills/external-loader.ts) ────────────────────────────

struct Location {
    key: String,
    path: String,
    flat_root_md: bool,
}

/// `path.posix.normalize`.
fn normalize(p: &str) -> String {
    let absolute = p.starts_with('/');
    let mut parts: Vec<&str> = vec![];
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".into(),
        (false, false) => joined,
    }
}

/// `path.join`.
fn join(parts: &[&str]) -> String {
    normalize(&parts.join("/"))
}

/// `path.resolve(p)` against `cwd`.
fn resolve(cwd: &str, p: &str) -> String {
    if p.starts_with('/') {
        normalize(p)
    } else {
        normalize(&format!("{cwd}/{p}"))
    }
}

fn default_locations(cwd: &str, home: &str) -> Vec<Location> {
    let loc = |key: &str, path: String, flat_root_md: bool| Location {
        key: key.into(),
        path,
        flat_root_md,
    };
    vec![
        loc(
            "octipus-user",
            join(&[home, ".octipus", "agent", "skills"]),
            true,
        ),
        loc("octipus-project", join(&[cwd, ".octipus", "skills"]), true),
        loc("agents-user", join(&[home, ".agents", "skills"]), false),
        loc("agents-project", join(&[cwd, ".agents", "skills"]), false),
        loc("pi-user", join(&[home, ".pi", "agent", "skills"]), true),
        loc("pi-project", join(&[cwd, ".pi", "skills"]), true),
        loc("claude-user", join(&[home, ".claude", "skills"]), true),
        loc("codex-user", join(&[home, ".codex", "skills"]), true),
        loc("codex-project", join(&[cwd, ".codex", "skills"]), true),
        loc("openclaw-user", join(&[home, ".openclaw", "skills"]), false),
        loc(
            "openclaw-workspace",
            join(&[home, ".openclaw", "workspace", "skills"]),
            false,
        ),
    ]
}

/// `configuredLocations`: `cfg-<i>` counts the non-empty entries.
fn configured_locations(dirs: &[String], home: &str, cwd: &str) -> Vec<Location> {
    dirs.iter()
        .filter(|d| !d.is_empty())
        .enumerate()
        .map(|(i, d)| {
            // `expandHome`, then `~` before a backslash.
            let expanded = if d == "~" || d.starts_with("~/") {
                join(&[home, &d[1..]])
            } else if d.starts_with("~\\") {
                format!("{home}{}", &d[1..])
            } else {
                d.clone()
            };
            Location {
                key: format!("cfg-{i}"),
                path: resolve(cwd, &expanded),
                flat_root_md: true,
            }
        })
        .collect()
}

/// `safeReadFile`: a regular file up to 256 KiB, UTF-8 decoded.
fn safe_read(path: &str) -> Option<String> {
    let st = fs::metadata(path).ok()?;
    if !st.is_file() {
        return None;
    }
    if st.len() > MAX_BYTES {
        tracing::warn!(
            "[skills/external] skipping oversize skill {path} ({} > {MAX_BYTES})",
            st.len()
        );
        return None;
    }
    fs::read(path)
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

// Node's exact set: `.md` and `.MD`, not `.Md`.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn is_md(name: &str) -> bool {
    name.ends_with(".md") || name.ends_with(".MD")
}

struct Found {
    file: String,
    rel: String,
    flat: bool,
}

/// `readdirSync`: libuv's scandir sorts the names bytewise.
fn names(dir: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    Some(out)
}

/// `walk`: SKILL.md directories at any depth, root `*.md` files where the
/// location takes flat skills.
fn walk(root: &str, flat_root_md: bool) -> Vec<Found> {
    fn recurse(
        root: &str,
        dir: &str,
        depth: usize,
        at_root: bool,
        flat: bool,
        out: &mut Vec<Found>,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let Some(entries) = names(dir) else { return };
        let rel = |file: &str| file.get(root.len() + 1..).unwrap_or_default().to_owned();
        for name in entries {
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let full = format!("{dir}/{name}");
            let Ok(st) = fs::metadata(&full) else {
                continue;
            };
            if st.is_dir() {
                let skill_file = ["SKILL.md", "Skill.md", "skill.md"]
                    .iter()
                    .map(|f| format!("{full}/{f}"))
                    .find(|p| Path::new(p).exists());
                match skill_file {
                    // A skill directory: not descended into.
                    Some(file) => out.push(Found {
                        rel: rel(&file),
                        file,
                        flat: false,
                    }),
                    None => recurse(root, &full, depth + 1, false, flat, out),
                }
            } else if st.is_file() && at_root && flat && is_md(&name) {
                out.push(Found {
                    rel: rel(&full),
                    file: full,
                    flat: true,
                });
            }
        }
    }
    let mut out = vec![];
    if Path::new(root).exists() {
        recurse(root, root, 0, true, flat_root_md, &mut out);
    }
    out
}

/// `toSkill`, without sources.
fn to_skill(loc: &Location, found: &Found) -> Option<ExternalSkill> {
    let md = safe_read(&found.file).filter(|m| !m.is_empty())?;
    let Some(p) = parse_skill_md(&md) else {
        tracing::warn!(
            "[skills/external] {}: missing name/description in frontmatter, skipping",
            found.file
        );
        return None;
    };
    let rel = found
        .rel
        .strip_suffix(".md")
        .or_else(|| found.rel.strip_suffix(".MD"))
        .unwrap_or(&found.rel);
    let slug = rel.replace(['/', '\\'], ":");
    Some(ExternalSkill {
        id: format!("{ID_PREFIX}{}:{slug}", loc.key),
        name: p.name,
        category: p.category,
        description: p.description,
        content: p.content.unwrap_or_default(),
        principles: p.principles.unwrap_or_default(),
        best_practices: p.best_practices.unwrap_or_default(),
        anti_patterns: p.anti_patterns.unwrap_or_default(),
        frameworks: p.frameworks.unwrap_or_default(),
        example_prompt: p.example_prompt,
        sources: vec![],
    })
}

fn sha_hex(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

/// `bundleFingerprint`: the whole bundle (scripts and assets too); `None`
/// (keep separate) on links, oversized bundles or unreadable entries.
fn bundle_fingerprint(file: &str, flat: bool) -> Option<String> {
    struct Walk {
        hash: Sha256,
        bytes: u64,
        files: usize,
    }
    fn visit(w: &mut Walk, path: &str, key: &str, depth: usize) -> Option<()> {
        let st = fs::symlink_metadata(path).ok()?;
        if st.file_type().is_symlink() || depth > MAX_DEPTH {
            return None;
        }
        if st.is_dir() {
            for name in names(path)? {
                if !SKIP_DIRS.contains(&name.as_str()) {
                    visit(
                        w,
                        &format!("{path}/{name}"),
                        &format!("{key}/{name}"),
                        depth + 1,
                    )?;
                }
            }
        } else if st.is_file() {
            w.bytes += st.len();
            w.files += 1;
            if w.bytes > BUNDLE_MAX_BYTES || w.files > BUNDLE_MAX_FILES {
                return None;
            }
            let raw = fs::read(path).ok()?;
            let lower = key.to_ascii_lowercase();
            let text = [
                ".md", ".txt", ".py", ".js", ".ts", ".json", ".yaml", ".yml", ".sh",
            ]
            .iter()
            .any(|ext| lower.ends_with(ext));
            let data = if text {
                String::from_utf8_lossy(&raw)
                    .replace("\r\n", "\n")
                    .into_bytes()
            } else {
                raw
            };
            w.hash.update(format!("{key}\0{}\0", data.len()).as_bytes());
            w.hash.update(&data);
        } else {
            return None;
        }
        Some(())
    }
    let mut w = Walk {
        hash: Sha256::new(),
        bytes: 0,
        files: 0,
    };
    if flat {
        visit(&mut w, file, "/SKILL.md", 0)?;
    } else {
        let dir = Path::new(file).parent()?.to_string_lossy().into_owned();
        visit(&mut w, &dir, "", 0)?;
    }
    Some(format!("bundle:{:x}", w.hash.finalize()))
}

/// `loadExternalSkills`: every location in order; one skill per physical
/// file, and one per identical bundle (its other places become sources).
pub(crate) fn load(opts: &Options) -> Snapshot {
    struct Candidate {
        path: String,
        flat: bool,
        idx: usize,
    }
    if !opts.enabled {
        return Snapshot::new(vec![]);
    }
    let mut locations = default_locations(&opts.cwd, &opts.home);
    locations.extend(configured_locations(&opts.dirs, &opts.home, &opts.cwd));
    let mut out: Vec<ExternalSkill> = vec![];
    let mut seen: HashMap<std::path::PathBuf, usize> = HashMap::new();
    let mut documents: HashMap<String, Vec<Candidate>> = HashMap::new();
    let mut prints: HashMap<String, Option<String>> = HashMap::new();
    let mut fingerprint = |path: &str, flat: bool| {
        prints
            .entry(path.to_owned())
            .or_insert_with(|| bundle_fingerprint(path, flat))
            .clone()
    };

    for loc in &locations {
        for f in walk(&loc.path, loc.flat_root_md) {
            let Some(skill) = to_skill(loc, &f) else {
                continue;
            };
            let Ok(physical) = fs::canonicalize(&f.file) else {
                continue;
            };
            let source = Source {
                id: skill.id.clone(),
                location: loc.key.clone(),
                path: resolve(&opts.cwd, &f.file),
            };
            let mut existing = seen.get(&physical).copied();
            let mut document_key = String::new();
            if existing.is_none() {
                // The source may have disappeared since discovery.
                let Ok(raw) = fs::read(&f.file) else { continue };
                document_key = sha_hex(
                    String::from_utf8_lossy(&raw)
                        .replace("\r\n", "\n")
                        .as_bytes(),
                );
            }
            if existing.is_none()
                && let Some(candidates) = documents.get(&document_key)
                && let Some(key) = fingerprint(&f.file, f.flat)
            {
                existing = candidates
                    .iter()
                    .find(|c| fingerprint(&c.path, c.flat).as_deref() == Some(key.as_str()))
                    .map(|c| c.idx);
            }
            if let Some(i) = existing {
                if !out[i].sources.iter().any(|s| s.id == source.id) {
                    out[i].sources.push(source);
                }
                seen.insert(physical, i);
            } else {
                let idx = out.len();
                out.push(ExternalSkill {
                    sources: vec![source],
                    ..skill
                });
                seen.insert(physical, idx);
                documents.entry(document_key).or_default().push(Candidate {
                    path: f.file,
                    flat: f.flat,
                    idx,
                });
            }
        }
    }
    Snapshot::new(out)
}

// ── SKILL.md parser (src/skills/markdown.ts) ──────────────────────────

/// `PortableSkill` as `parseSkillMarkdown` builds it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Parsed {
    pub name: String,
    pub category: String,
    pub description: String,
    pub content: Option<String>,
    pub principles: Option<Vec<String>>,
    pub best_practices: Option<Vec<String>>,
    pub anti_patterns: Option<Vec<String>>,
    pub frameworks: Option<Vec<String>>,
    /// The frontmatter's `example-prompt`, what a "Try skill" button writes.
    pub example_prompt: Option<String>,
}

/// `parseSkillMd`: `None` without a non-blank `name` and `description`.
pub(crate) fn parse_skill_md(md: &str) -> Option<Parsed> {
    parse_skill_md_keys(md).map(|(p, _)| p)
}

/// `parseSkillMd` with its `frontmatterKeys` (every top-level key, in
/// `Object.entries` order).
pub(crate) fn parse_skill_md_keys(md: &str) -> Option<(Parsed, Vec<String>)> {
    let (meta, keys, body) = frontmatter(md);
    let given = |k: &str| meta.get(k).is_some_and(|v| !js_trim(v).is_empty());
    if !given("name") || !given("description") {
        return None;
    }
    Some((build_skill(&meta, body), keys))
}

/// One top-level value of the frontmatter, as an import reads it.
pub(crate) fn frontmatter_value(md: &str, key: &str) -> Option<String> {
    frontmatter(md).0.remove(key)
}

/// `parseFrontmatter`: the top-level scalars of the YAML block and the body.
#[cfg(test)]
fn parse_frontmatter(md: &str) -> (HashMap<String, String>, &str) {
    let (meta, _, body) = frontmatter(md);
    (meta, body)
}

/// `parseFrontmatter` with `keys`.
fn frontmatter(md: &str) -> (HashMap<String, String>, Vec<String>, &str) {
    let trimmed = js_trim(md);
    let end = trimmed
        .strip_prefix("---")
        .and_then(|rest| rest.find("---"))
        .map(|i| i + 3);
    let Some(end) = end else {
        return (HashMap::new(), vec![], trimmed);
    };
    let front = js_trim(&trimmed[3..end]);
    let body = js_trim(&trimmed[end + 3..]);
    let (meta, keys) = top_scalars(front).unwrap_or_else(|| {
        tracing::warn!("skill frontmatter YAML parse failed — ignoring meta");
        (HashMap::new(), vec![])
    });
    (meta, keys, body)
}

/// A node as far as the top level needs it.
#[derive(Clone)]
enum Node {
    Scalar(Yaml),
    Nested,
}

/// What a mapping waits for next.
enum Slot {
    Key,
    /// The value of this key (`None`: a collection key, never a string).
    Value(Option<String>),
}

enum Frame {
    Map { keys: HashSet<String>, slot: Slot },
    Seq,
}

/// Builds only the top-level scalars and never copies an alias of a
/// collection: js-yaml keeps aliases as shared references, and nested values
/// are only named, so anchor bombs cost nothing here either.
#[derive(Default)]
struct TopScalars {
    stack: Vec<Frame>,
    anchors: HashMap<usize, Node>,
    docs: usize,
    root_is_map: bool,
    meta: HashMap<String, String>,
    /// Top-level keys in document order.
    keys: Vec<String>,
    error: bool,
}

/// `String(key)` for a scalar key; `None` for a collection.
fn key_string(n: &Node) -> Option<String> {
    match n {
        Node::Scalar(Yaml::Null) => Some("null".into()),
        Node::Scalar(y) => scalar_string(y),
        Node::Nested => None,
    }
}

/// js-yaml's prefix for the core schema tags (`!!str` and friends).
const CORE_TAG: &str = "tag:yaml.org,2002:";

/// The resolved tag name; `None` without one or for the non-specific `!`.
fn tag_name(tag: Option<&Tag>) -> Option<String> {
    tag.map(|t| format!("{}{}", t.handle, t.suffix))
        .filter(|n| n != "!")
}

/// A scalar the way the loader resolves it: js-yaml's core schema, where an
/// explicit tag applies to quoted scalars too, the non-specific `!` makes any
/// scalar a string and any tag outside the schema (`!custom`, `!!binary`,
/// `!!timestamp`, ...) fails the whole document.
fn resolve_scalar(v: String, style: TScalarStyle, tag: Option<&Tag>) -> Yaml {
    let Some(name) = tag.map(|t| format!("{}{}", t.handle, t.suffix)) else {
        if style != TScalarStyle::Plain {
            return Yaml::String(v);
        }
        return core_null(&v)
            .or_else(|| core_bool(&v))
            .or_else(|| core_int(&v, false).map(js_number))
            .or_else(|| core_float(&v).map(js_number))
            .unwrap_or(Yaml::String(v));
    };
    if name == "!" {
        return Yaml::String(v);
    }
    let resolved = match name.strip_prefix(CORE_TAG) {
        Some("str") => return Yaml::String(v),
        Some("null") => core_null(&v),
        Some("bool") => core_bool(&v),
        Some("int") => core_int(&v, true).map(js_number),
        Some("float") => core_float(&v).map(js_number),
        _ => None,
    };
    resolved.unwrap_or(Yaml::BadValue)
}

fn core_null(v: &str) -> Option<Yaml> {
    matches!(v, "" | "~" | "null" | "Null" | "NULL").then_some(Yaml::Null)
}

fn core_bool(v: &str) -> Option<Yaml> {
    match v {
        "true" | "True" | "TRUE" => Some(Yaml::Boolean(true)),
        "false" | "False" | "FALSE" => Some(Yaml::Boolean(false)),
        _ => None,
    }
}

/// A JS number kept as a `Real` that `str::parse::<f64>` reads back.
fn js_number(f: f64) -> Yaml {
    Yaml::Real(format!("{f:?}"))
}

/// js-yaml's core int: `0o`/`0x`/signed decimal; explicit `!!int` also
/// takes `0b` and signs on every radix. `None` when it does not match or
/// the value is not finite.
fn core_int(v: &str, explicit: bool) -> Option<f64> {
    let rest = v.strip_prefix(['-', '+']).unwrap_or(v);
    let signed = rest.len() != v.len();
    let (radix, digits) = [("0b", 2), ("0o", 8), ("0x", 16)]
        .into_iter()
        .find_map(|(p, r)| rest.strip_prefix(p).map(|d| (r, d)))
        .unwrap_or((10, rest));
    if digits.is_empty()
        || !digits.chars().all(|c| c.is_digit(radix))
        || (!explicit && (radix == 2 || (signed && radix != 10)))
    {
        return None;
    }
    let n = if radix == 10 {
        digits.parse::<f64>().ok()?
    } else {
        pow2_radix_f64(digits, radix)
    };
    let n = if v.starts_with('-') { -n } else { n };
    n.is_finite().then_some(n)
}

/// Digits of radix 2, 8 or 16 as the nearest f64, ties to even, like JS
/// `parseInt`. The top 128 significant bits go through the exact `u128`
/// cast with the rest folded into a sticky bit, then scale by a power of two.
fn pow2_radix_f64(digits: &str, radix: u32) -> f64 {
    let width = radix.trailing_zeros() as usize;
    let mut bits = String::with_capacity(digits.len() * width);
    for c in digits.chars() {
        let _ = write!(bits, "{:0width$b}", c.to_digit(radix).unwrap_or(0));
    }
    let bits = bits.trim_start_matches('0');
    let (head, tail) = bits.split_at(bits.len().min(128));
    let sticky = u128::from(tail.contains('1'));
    let m = u128::from_str_radix(head, 2).unwrap_or(0) | sticky;
    #[allow(clippy::cast_precision_loss)] // u128 -> f64 rounds to nearest even
    let m = m as f64;
    m * 2f64.powi(i32::try_from(tail.len()).unwrap_or(i32::MAX))
}

/// js-yaml's core float pattern, implicit and explicit alike.
fn core_float(v: &str) -> Option<f64> {
    if matches!(v, ".nan" | ".NaN" | ".NAN") {
        return Some(f64::NAN);
    }
    let rest = v.strip_prefix(['-', '+']).unwrap_or(v);
    if matches!(rest, ".inf" | ".Inf" | ".INF") {
        return Some(if v.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (mant, exp) = rest
        .split_once(['e', 'E'])
        .map_or((rest, None), |(m, e)| (m, Some(e)));
    let mant_ok = match mant.split_once('.') {
        None => digits(mant),
        Some(("", frac)) => digits(frac),
        Some((int, frac)) => digits(int) && (frac.is_empty() || digits(frac)),
    };
    let exp_ok = exp.is_none_or(|e| digits(e.strip_prefix(['-', '+']).unwrap_or(e)));
    if !mant_ok || !exp_ok {
        return None;
    }
    let f = v.parse::<f64>().ok()?;
    f.is_finite().then_some(f)
}

/// js-yaml's core schema knows `!!map` and `!!seq` for collections only.
fn collection_tag_ok(tag: Option<&Tag>, mapping: bool) -> bool {
    tag_name(tag).is_none_or(|n| n == format!("{CORE_TAG}{}", if mapping { "map" } else { "seq" }))
}

impl TopScalars {
    fn node(&mut self, n: &Node) {
        if matches!(n, Node::Scalar(Yaml::BadValue)) {
            self.error = true;
        }
        let depth = self.stack.len();
        match self.stack.last_mut() {
            None => self.root_is_map = false,
            Some(Frame::Seq) => {}
            Some(Frame::Map { keys, slot }) => match std::mem::replace(slot, Slot::Key) {
                Slot::Key => *slot = Slot::Value(key_string(n)),
                Slot::Value(None) => {}
                Slot::Value(Some(k)) => {
                    // js-yaml refuses a duplicated key at any depth.
                    if !keys.insert(k.clone()) {
                        self.error = true;
                    } else if depth == 1 {
                        self.keys.push(k.clone());
                        if let Node::Scalar(y) = n
                            && let Some(v) = scalar_string(y)
                        {
                            self.meta.insert(k, v);
                        }
                    }
                }
            },
        }
    }
}

/// `String(value)` for strings, numbers and booleans; `None` for null.
fn scalar_string(y: &Yaml) -> Option<String> {
    match y {
        Yaml::String(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        Yaml::Real(r) => r.parse::<f64>().ok().map(|f| match f {
            f if f.is_nan() => "NaN".into(),
            f if f.is_infinite() => if f > 0.0 { "Infinity" } else { "-Infinity" }.into(),
            f => number_to_string(f),
        }),
        Yaml::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

impl MarkedEventReceiver for TopScalars {
    fn on_event(&mut self, ev: Event, _mark: Marker) {
        match ev {
            Event::DocumentStart => self.docs += 1,
            Event::Scalar(v, style, anchor, tag) => {
                let n = Node::Scalar(resolve_scalar(v, style, tag.as_ref()));
                if anchor > 0 {
                    self.anchors.insert(anchor, n.clone());
                }
                self.node(&n);
            }
            Event::Alias(id) => {
                let n = self.anchors.get(&id).cloned().unwrap_or(Node::Nested);
                self.node(&n);
            }
            Event::MappingStart(anchor, ref tag) | Event::SequenceStart(anchor, ref tag) => {
                if !collection_tag_ok(tag.as_ref(), matches!(ev, Event::MappingStart(..))) {
                    self.error = true;
                }
                if anchor > 0 {
                    self.anchors.insert(anchor, Node::Nested);
                }
                if self.stack.is_empty() {
                    self.root_is_map = matches!(ev, Event::MappingStart(..));
                }
                self.stack.push(if matches!(ev, Event::MappingStart(..)) {
                    Frame::Map {
                        keys: HashSet::new(),
                        slot: Slot::Key,
                    }
                } else {
                    Frame::Seq
                });
            }
            Event::MappingEnd | Event::SequenceEnd => {
                self.stack.pop();
                if !self.stack.is_empty() {
                    self.node(&Node::Nested);
                }
            }
            _ => {}
        }
    }
}

/// The top-level scalars of one YAML document as strings; `None` when the
/// document does not parse or is too deep (or there are several, which js-yaml refuses).
// ponytail: plain timestamps stay text (js-yaml makes a `Date` and prints
// `String(date)`), and `<<` merge keys are not applied; a SKILL.md name,
// category or description in either form reads differently from Node.
fn top_scalars(src: &str) -> Option<(HashMap<String, String>, Vec<String>)> {
    if !octipus_tools::yaml::fits(src) {
        return None;
    }
    let mut r = TopScalars::default();
    Parser::new_from_str(src).load(&mut r, true).ok()?;
    if r.error || r.docs > 1 {
        return None;
    }
    if !r.root_is_map {
        return Some((HashMap::new(), vec![]));
    }
    // `Object.entries`: array-index keys first, ascending.
    let index = |k: &String| {
        k.parse::<u32>()
            .ok()
            .filter(|n| *n < u32::MAX && n.to_string() == *k)
    };
    let mut keys = r.keys;
    keys.sort_by_key(|k| index(k).map_or((1, 0), |n| (0, n)));
    Some((r.meta, keys))
}

/// `parseBullets`.
fn parse_bullets(text: &str) -> Vec<String> {
    text.split('\n')
        .map(js_trim)
        .filter(|l| l.starts_with("- ") || l.starts_with("* "))
        .map(|l| l[1..].trim_start_matches(js_ws).to_owned())
        .collect()
}

/// `parseSections`: `## ` headings (JavaScript `^`/`$` lines, UTF-16 offsets,
/// the next heading's trimmed name length quirk included), lower-cased; a
/// later heading of the same name wins.
fn parse_sections(body: &str) -> HashMap<String, String> {
    let u: Vec<u16> = body.encode_utf16().collect();
    let term = |c: u16| matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029);
    // (trimmed name, its UTF-16 length, offset after the heading line)
    let mut headings: Vec<(String, usize, usize)> = vec![];
    let mut i = 0;
    while i <= u.len() {
        let j = u[i..]
            .iter()
            .position(|&c| term(c))
            .map_or(u.len(), |p| i + p);
        if j > i + 3 && u[i..i + 3] == [0x23, 0x23, 0x20] {
            let name = String::from_utf16_lossy(&u[i + 3..j]);
            let name = js_trim(&name).to_owned();
            let len = name.encode_utf16().count();
            headings.push((name, len, j));
        }
        i = j + 1;
    }
    let mut sections = HashMap::new();
    for (k, (name, _, start)) in headings.iter().enumerate() {
        let end = headings
            .get(k + 1)
            .map_or(u.len(), |(_, len, next)| next.saturating_sub(len + 3));
        let text = if end > *start {
            String::from_utf16_lossy(&u[*start..end])
        } else {
            String::new()
        };
        sections.insert(name.to_lowercase(), js_trim(&text).to_owned());
    }
    sections
}

/// `buildSkill`.
fn build_skill(meta: &HashMap<String, String>, body: &str) -> Parsed {
    let mut skill = Parsed {
        name: meta
            .get("name")
            .cloned()
            .unwrap_or_else(|| "Untitled Skill".into()),
        category: meta
            .get("category")
            .cloned()
            .unwrap_or_else(|| "general".into()),
        description: meta.get("description").cloned().unwrap_or_default(),
        example_prompt: meta
            .get("example-prompt")
            .map(|v| js_trim(v).to_owned())
            .filter(|v| !v.is_empty()),
        ..Parsed::default()
    };
    if body.is_empty() {
        return skill;
    }
    let sections = parse_sections(body);
    let known = [
        "principles",
        "best practices",
        "anti-patterns",
        "frameworks",
    ];
    if !known.iter().any(|k| sections.contains_key(*k)) {
        skill.content = Some(body.to_owned());
        return skill;
    }
    let text = |k: &str| sections.get(k).filter(|t| !t.is_empty());
    skill.principles = text("principles").map(|t| parse_bullets(t));
    skill.best_practices = text("best practices").map(|t| parse_bullets(t));
    skill.anti_patterns = text("anti-patterns").map(|t| parse_bullets(t));
    skill.frameworks = text("frameworks").map(|t| {
        let bullets = parse_bullets(t);
        if bullets.is_empty() {
            t.split(',')
                .map(js_trim)
                .filter(|f| !f.is_empty())
                .map(str::to_owned)
                .collect()
        } else {
            bullets
        }
    });
    skill
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_takes_top_level_scalars_only() {
        let (meta, body) = parse_frontmatter(
            "\u{feff}---\nname: X\ndescription: 'd'\nn: 1.50\nb: true\nz: ~\nl: [1]\nm: {a: 1}\n---\n\n# Body\n",
        );
        assert_eq!(body, "# Body");
        assert_eq!(meta.get("name").map(String::as_str), Some("X"));
        assert_eq!(meta.get("n").map(String::as_str), Some("1.5"));
        assert_eq!(meta.get("b").map(String::as_str), Some("true"));
        assert!(!meta.contains_key("z") && !meta.contains_key("l") && !meta.contains_key("m"));
    }

    #[test]
    fn broken_or_duplicated_yaml_is_an_empty_meta() {
        for fm in [
            "name: a\nname: b",
            "name: [",
            "a: {x: 1, x: 2}\nname: n",
            "- a\n- b",
        ] {
            let (meta, _) = parse_frontmatter(&format!("---\n{fm}\n---\nbody"));
            assert!(meta.is_empty(), "{fm}");
        }
        assert!(parse_skill_md("no frontmatter").is_none());
        assert!(parse_skill_md("---\nname: x\ndescription: '  '\n---\n").is_none());
    }

    #[test]
    fn tags_follow_the_js_yaml_core_schema() {
        // js-yaml fails the document on tags outside the core schema, and
        // on core tags whose value does not resolve, quoted or not.
        for fm in [
            "x: !custom v",
            "x: !custom 'v'",
            "x: !!binary aGk=",
            "x: !!timestamp 2020-01-01",
            "x: !!int x",
            "x: !!int \"x\"",
            "x: !!bool yes",
            "x: !!set {a: null}",
            "x: !!omap [{a: 1}]",
            "x: !custom {a: 1}",
            "x: !!str [1]",
            "x: !!seq {a: 1}",
            "!custom\nx: v",
        ] {
            let (meta, _) =
                parse_frontmatter(&format!("---\nname: n\ndescription: d\n{fm}\n---\n"));
            assert!(meta.is_empty(), "{fm}");
        }
        let (meta, _) = parse_frontmatter(
            "---\nname: !!str 1\ndescription: ! d\nn: !!int \"7\"\nc: !!null ''\nm: !!map {a: 1}\ns: !!seq [1]\nt: !<tag:yaml.org,2002:str> v\n---\n",
        );
        assert_eq!(meta.get("name").map(String::as_str), Some("1"));
        assert_eq!(meta.get("description").map(String::as_str), Some("d"));
        assert_eq!(meta.get("n").map(String::as_str), Some("7"));
        assert_eq!(meta.get("t").map(String::as_str), Some("v"));
        assert!(!meta.contains_key("c"));
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one oracle table
    fn scalars_resolve_like_js_yaml() {
        // Expected values from js-yaml 5.5 `yaml.load("x: <case>")` and the
        // loader's String(value): Some(Some(s)) = meta "x" is s, Some(None) =
        // null (no entry), None = the document fails (empty meta).
        let cases: &[(&str, Option<Option<&str>>)] = &[
            ("! 123", Some(Some("123"))),
            ("! true", Some(Some("true"))),
            ("! null", Some(Some("null"))),
            ("! ~", Some(Some("~"))),
            ("! 0x1F", Some(Some("0x1F"))),
            ("! 'q'", Some(Some("q"))),
            ("!!int 0x1F", Some(Some("31"))),
            ("!!int 0o17", Some(Some("15"))),
            ("!!int 0b101", Some(Some("5"))),
            ("!!int -0b101", Some(Some("-5"))),
            ("!!int -0x1F", Some(Some("-31"))),
            ("!!int +7", Some(Some("7"))),
            ("!!int -0", Some(Some("0"))),
            ("!!int 017", Some(Some("17"))),
            (
                "!!int 99999999999999999999",
                Some(Some("100000000000000000000")),
            ),
            ("!!int 9007199254740993", Some(Some("9007199254740992"))),
            // Past u128: radix kept, rounded to nearest even like parseInt.
            (
                "!!int 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
                Some(Some("1.461501637330903e+48")),
            ),
            (
                "!!int 0o77777777777777777777777777777777777777777777777777",
                Some(Some("1.42724769270596e+45")),
            ),
            (
                "!!int -0x100000000000000000000000000000000000",
                Some(Some("-1.393796574908164e+42")),
            ),
            (
                "!!int 0x20000000000001000000000000000000008",
                Some(Some("1.7422457186352053e+41")),
            ),
            (
                "!!int 0b10000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000000000000000000000",
                Some(Some("1.0889035741470031e+40")),
            ),
            (
                "!!int 0b100000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000000000000000000000001",
                Some(Some("2.1778071482940066e+40")),
            ),
            (
                "0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
                Some(Some("1.461501637330903e+48")),
            ),
            (
                "0o77777777777777777777777777777777777777777777777777",
                Some(Some("1.42724769270596e+45")),
            ),
            (
                "0x1000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
                Some(Some(
                    "0x1000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
                )),
            ),
            ("!!int 1_000", None),
            ("!!int 1.0", None),
            ("!!int 0X1F", None),
            ("!!int .inf", None),
            ("!!float 1", Some(Some("1"))),
            ("!!float .inf", Some(Some("Infinity"))),
            ("!!float -.Inf", Some(Some("-Infinity"))),
            ("!!float .nan", Some(Some("NaN"))),
            ("!!float 1e3", Some(Some("1000"))),
            ("!!float 1.", Some(Some("1"))),
            ("!!float +.5", Some(Some("0.5"))),
            ("!!float -1.5e-3", Some(Some("-0.0015"))),
            ("!!float 1E+3", Some(Some("1000"))),
            ("!!float 1_0.5", None),
            ("!!float 1e", None),
            ("!!float 0x10", None),
            ("!!float 1e400", None),
            ("!!bool True", Some(Some("true"))),
            ("!!bool TRUE", Some(Some("true"))),
            ("!!bool tRue", None),
            ("!!null NULL", Some(None)),
            ("!!null x", None),
            ("!!str ~", Some(Some("~"))),
            ("0x1F", Some(Some("31"))),
            ("0x1f", Some(Some("31"))),
            ("0X1F", Some(Some("0X1F"))),
            ("0o17", Some(Some("15"))),
            ("+0o17", Some(Some("+0o17"))),
            ("-0x1F", Some(Some("-0x1F"))),
            ("0b101", Some(Some("0b101"))),
            ("1_000", Some(Some("1_000"))),
            ("017", Some(Some("17"))),
            ("-0.0", Some(Some("0"))),
            ("1.0", Some(Some("1"))),
            ("12e03", Some(Some("12000"))),
            (".5", Some(Some("0.5"))),
            ("99999999999999999999", Some(Some("100000000000000000000"))),
            ("0.1e-7", Some(Some("1e-8"))),
            ("1e400", Some(Some("1e400"))),
            ("inf", Some(Some("inf"))),
            ("nan", Some(Some("nan"))),
            ("infinity", Some(Some("infinity"))),
            ("-.inf", Some(Some("-Infinity"))),
            (".NaN", Some(Some("NaN"))),
            ("True", Some(Some("true"))),
            ("NULL", Some(None)),
        ];
        for (case, want) in cases {
            let (meta, _) =
                parse_frontmatter(&format!("---\nname: n\ndescription: d\nx: {case}\n---\n"));
            let got = (!meta.is_empty()).then(|| meta.get("x").map(String::as_str));
            assert_eq!(got, *want, "{case}");
        }
        // Keys resolve the same way before String(key).
        let (meta, _) = parse_frontmatter("---\nname: n\n0x1F: a\n1.0: b\n.inf: c\n~: d\n---\n");
        for k in ["31", "1", "Infinity", "null"] {
            assert!(meta.contains_key(k), "{k}");
        }
    }

    #[test]
    fn scalar_number_boundaries_match_js_yaml_stringification() {
        // Captured from this checkout's js-yaml, followed by String(value).
        // Cover JS's fixed/exponential cutovers, signed underflow, integer
        // rounding, and explicit-tag rejection of a non-finite numeric token.
        for (input, expected) in [
            ("1e21", "1e+21"),
            ("1e20", "100000000000000000000"),
            ("1e-6", "0.000001"),
            ("1e-7", "1e-7"),
            ("-1e-400", "0"),
            (
                "0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
                "3.402823669209385e+38",
            ),
            (
                "!!int 340282366920938463463374607431768211456",
                "3.402823669209385e+38",
            ),
        ] {
            let (meta, _) = parse_frontmatter(&format!(
                "---\nname: Boundary\ndescription: d\ncategory: {input}\n---\nBody"
            ));
            assert_eq!(
                meta.get("category").map(String::as_str),
                Some(expected),
                "{input}"
            );
        }
        assert!(
            parse_skill_md(
                "---\nname: Rejected\ndescription: d\ncategory: !!float 1e309\n---\nBody"
            )
            .is_none()
        );
    }

    #[test]
    fn duplicate_keys_are_rejected_after_scalar_resolution_at_every_depth() {
        // js-yaml reports "duplicated mapping key" for each pair, even
        // when spelling, type, tag or sign differs before String(key).
        for keys in [
            "0x1F: a\n31: b",
            "!!str 31: a\n31: b",
            "! null: a\n~: b",
            "-0: a\n0.0: b",
        ] {
            for nested in [false, true] {
                let keys = if nested {
                    format!("nested:\n  {}", keys.replace('\n', "\n  "))
                } else {
                    keys.to_owned()
                };
                assert!(
                    parse_skill_md(&format!(
                        "---\nname: Rejected\ndescription: d\n{keys}\n---\nBody"
                    ))
                    .is_none(),
                    "{keys}"
                );
            }
        }
    }

    #[test]
    fn anchors_resolve_scalars_and_never_expand_collections() {
        let bomb = "a: &a [x, x, x, x, x, x, x, x, x]\nb: &b [*a, *a, *a, *a, *a, *a, *a, *a, *a]\n\
                    c: &c [*b, *b, *b, *b, *b, *b, *b, *b, *b]\nd: [*c, *c, *c, *c, *c, *c, *c, *c, *c]\n\
                    s: &s named\nname: *s\ndescription: d";
        let (meta, _) = parse_frontmatter(&format!("---\n{bomb}\n---\n"));
        assert_eq!(meta.get("name").map(String::as_str), Some("named"));
    }

    #[test]
    fn structured_sections_and_raw_content() {
        let p = parse_skill_md(
            "---\nname: N\ndescription: D\ncategory: ops\n---\n## Principles\n- one\n*   two\nx\n## Frameworks\na, b ,\n## Other\n",
        )
        .unwrap();
        assert_eq!(p.category, "ops");
        assert_eq!(p.principles, Some(vec!["one".into(), "two".into()]));
        assert_eq!(p.frameworks, Some(vec!["a".into(), "b".into()]));
        assert_eq!(p.content, None);
        let p =
            parse_skill_md("---\nname: N\ndescription: D\n---\n# Title\n\n## Usage\nText").unwrap();
        assert_eq!(p.content.as_deref(), Some("# Title\n\n## Usage\nText"));
        assert_eq!(p.category, "general");
    }

    #[test]
    fn section_end_uses_the_next_trimmed_heading_length() {
        // "## B   " ends 4 units before its line end: B's name is 1 unit long.
        let s = parse_sections("## A\n- a\n## B   \n- b");
        assert_eq!(s.get("a").map(String::as_str), Some("- a\n##"));
        assert_eq!(s.get("b").map(String::as_str), Some("- b"));
    }

    #[test]
    fn paths_follow_node_path_module() {
        assert_eq!(normalize("/a//b/./c/../d/"), "/a/b/d");
        assert_eq!(resolve("/cwd", "x/../y"), "/cwd/y");
        assert_eq!(resolve("/cwd", "/abs"), "/abs");
        let locs = configured_locations(
            &[String::new(), "~/s".into(), "rel".into(), "~".into()],
            "/h",
            "/c",
        );
        let got: Vec<(&str, &str)> = locs
            .iter()
            .map(|l| (l.key.as_str(), l.path.as_str()))
            .collect();
        assert_eq!(
            got,
            [("cfg-0", "/h/s"), ("cfg-1", "/c/rel"), ("cfg-2", "/h")]
        );
    }

    #[test]
    fn snapshot_aliases_map_every_source_to_the_canonical_id() {
        let src = |id: &str| Source {
            id: id.into(),
            location: "l".into(),
            path: "/p".into(),
        };
        let skill = ExternalSkill {
            id: "external:a:x:SKILL".into(),
            name: "n".into(),
            category: "general".into(),
            description: "d".into(),
            content: String::new(),
            principles: vec![],
            best_practices: vec![],
            anti_patterns: vec![],
            frameworks: vec![],
            example_prompt: None,
            sources: vec![src("external:a:x:SKILL"), src("external:b:x:SKILL")],
        };
        let s = Snapshot::new(vec![skill]);
        assert_eq!(s.canonical_id("external:b:x:SKILL"), "external:a:x:SKILL");
        assert_eq!(s.source_ids("external:b:x:SKILL").len(), 2);
        assert_eq!(s.source_ids("db-id"), ["db-id"]);
    }

    /// The fixture tree of [`node_loader_parity`]: every rule of the loader.
    fn fixture(root: &Path) -> (String, String) {
        let home = root.join("home");
        let cwd = root.join("project");
        let put = |rel: &str, text: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        };
        let skill = |name: &str, extra: &str| {
            format!(
                "---\nname: {name}\ndescription: About {name}\n{extra}---\n\n# {name}\n\nBody.\n"
            )
        };
        // Flat root files where the location takes them, `.MD` too; not below the root.
        put(
            "home/.claude/skills/flat.md",
            &skill("Flat", "category: ops\n"),
        );
        put("home/.claude/skills/upper.MD", &skill("Upper", ""));
        put("home/.claude/skills/notes.txt", "not a skill");
        put("home/.claude/skills/sub/loose.md", &skill("Loose", ""));
        // A directory skill, and the same bundle again (Codex's `.system` dir):
        // one skill, two sources. The same SKILL.md with another script: two skills.
        let shared = skill("Shared", "");
        put("home/.agents/skills/shared/SKILL.md", &shared);
        put(
            "home/.codex/skills/.system/shared/SKILL.md",
            &shared.replace('\n', "\r\n"),
        );
        put("home/.agents/skills/scripted/SKILL.md", &shared);
        put("home/.agents/skills/scripted/scripts/run.sh", "echo hi\n");
        // Root md files of a recursive-only location are ignored.
        put("home/.agents/skills/root.md", &skill("Root", ""));
        // Lenient file names, structured sections, BOM and CRLF.
        put(
            "home/.agents/skills/group/nested/Skill.md",
            "\u{feff}---\r\nname: Nested\r\ndescription: Structured\r\n---\r\n## Principles\r\n- one\r\n## Frameworks\r\na, b\r\n",
        );
        // Tags: core ones resolve; unknown or unresolvable ones fail the
        // frontmatter, so js-yaml leaves the skill without a name.
        put(
            "home/.agents/skills/tag-core/SKILL.md",
            &skill("Tagged", "category: !!str 1\nm: !!map {a: 1}\n"),
        );
        for (dir, extra) in [
            ("tag-custom", "x: !custom v\n"),
            ("tag-quoted", "x: !!int \"x\"\n"),
            ("tag-binary", "x: !!binary aGk=\n"),
            ("tag-set", "x: !!set {a: null}\n"),
        ] {
            put(
                &format!("home/.agents/skills/{dir}/SKILL.md"),
                &skill(dir, extra),
            );
        }
        // Skipped: noise directories, missing description, too deep.
        put(
            "home/.agents/skills/node_modules/dep/SKILL.md",
            &skill("Dep", ""),
        );
        put("home/.agents/skills/.git/x/SKILL.md", &skill("Git", ""));
        put(
            "home/.agents/skills/nodesc/SKILL.md",
            "---\nname: No description\n---\nBody",
        );
        put(
            "home/.agents/skills/1/2/3/4/5/6/7/8/9/deep/SKILL.md",
            &skill("Too deep", ""),
        );
        put(
            "home/.agents/skills/1/2/3/4/5/6/7/8/ok/SKILL.md",
            &skill("Deep enough", ""),
        );
        // Project locations and a configured directory (`~`-relative).
        put("project/.octipus/skills/proj.md", &skill("Project", ""));
        put(
            "project/.agents/skills/a/SKILL.md",
            &skill("Project agents", ""),
        );
        put("home/cfg/c/SKILL.md", &skill("Configured", ""));
        // A symlinked skill directory: the same physical file, one more source.
        fs::create_dir_all(home.join(".pi/agent/skills")).unwrap();
        std::os::unix::fs::symlink(
            home.join(".agents/skills/shared"),
            home.join(".pi/agent/skills/linked"),
        )
        .unwrap();
        (
            cwd.to_string_lossy().into_owned(),
            home.to_string_lossy().into_owned(),
        )
    }

    fn rust_json(snap: &Snapshot) -> Value {
        Value::Array(
            snap.skills
                .iter()
                .map(|s| {
                    let mut v = snap.json(s);
                    let m = v.as_object_mut().unwrap();
                    let keep = [
                        "id",
                        "name",
                        "category",
                        "description",
                        "content",
                        "principles",
                        "bestPractices",
                        "antiPatterns",
                        "frameworks",
                        "sources",
                    ];
                    m.retain(|k, _| keep.contains(&k.as_str()));
                    v
                })
                .collect(),
        )
    }

    /// Acceptance: the Rust snapshot equals the one saved from Node's
    /// `loadExternalSkills` for this tree (ids, sources, contents), and every source id resolves
    /// to its skill.
    #[test]
    fn node_loader_parity() {
        let dir = tempfile::tempdir().unwrap();
        let (cwd, home) = fixture(dir.path());
        let dirs = vec!["~/cfg".to_owned(), String::new(), "~/missing".to_owned()];
        let snap = load(&Options {
            cwd: cwd.clone(),
            home: home.clone(),
            dirs: dirs.clone(),
            enabled: true,
        });
        let node: Value = crate::saved::saved("skills", "mounted folders");
        assert_eq!(
            crate::saved::stable(&rust_json(&snap), &dir.path().to_string_lossy()),
            node
        );

        let ids: Vec<&str> = snap.skills.iter().map(|s| s.id.as_str()).collect();
        assert!(
            ids.contains(&"external:agents-user:shared:SKILL"),
            "{ids:?}"
        );
        assert!(
            ids.contains(&"external:agents-user:scripted:SKILL"),
            "{ids:?}"
        );
        let shared = snap.get("external:agents-user:shared:SKILL").unwrap();
        let sources: Vec<&str> = shared.sources.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            sources,
            [
                "external:agents-user:shared:SKILL",
                "external:pi-user:linked:SKILL",
                "external:codex-user:.system:shared:SKILL",
            ]
        );
        for s in &snap.skills {
            for src in &s.sources {
                assert_eq!(snap.canonical_id(&src.id), s.id);
            }
        }
        assert!(
            !ids.iter()
                .any(|id| id.contains("deep:SKILL") && id.contains(":9:"))
        );
        assert!(ids.contains(&"external:agents-user:1:2:3:4:5:6:7:8:ok:SKILL"));
        assert!(ids.contains(&"external:agents-user:tag-core:SKILL"));
        assert!(
            !ids.iter()
                .any(|id| id.contains(":tag-") && !id.contains("tag-core"))
        );
    }
    #[test]
    fn loader_enforces_byte_limit_and_disabled_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let root = home.join(".agents/skills");
        let max_bytes = usize::try_from(MAX_BYTES).unwrap();
        let header = "---\nname: Boundary\ndescription: Exact byte limit\n---\n";
        // Multibyte content makes a character-count implementation fail.
        let mut exact = format!("{header}{}", "é".repeat((max_bytes - header.len()) / 2));
        if exact.len() < max_bytes {
            exact.push('x');
        }
        assert_eq!(exact.len(), max_bytes);
        for (name, suffix) in [("exact", ""), ("over", "x")] {
            let path = root.join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("SKILL.md"), format!("{exact}{suffix}")).unwrap();
        }
        let mut opts = Options {
            cwd: cwd.to_string_lossy().into_owned(),
            home: home.to_string_lossy().into_owned(),
            dirs: vec!["~/missing".into()],
            enabled: true,
        };
        let snap = load(&opts);
        assert_eq!(snap.skills.len(), 1);
        assert_eq!(snap.skills[0].id, "external:agents-user:exact:SKILL");
        assert_eq!(
            safe_read(root.join("exact/SKILL.md").to_str().unwrap()).unwrap(),
            exact
        );
        assert!(safe_read(root.join("over/SKILL.md").to_str().unwrap()).is_none());
        assert!(safe_read(root.join("missing/SKILL.md").to_str().unwrap()).is_none());
        opts.enabled = false;
        let disabled = load(&opts);
        assert!(disabled.skills.is_empty());
        assert_eq!(
            disabled.source_ids("external:agents-user:exact:SKILL"),
            ["external:agents-user:exact:SKILL"]
        );
    }

    #[test]
    fn rescanning_does_not_mutate_existing_snapshot_or_retain_removed_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let (cwd, home) = fixture(dir.path());
        let opts = Options {
            cwd,
            home: home.clone(),
            dirs: vec![],
            enabled: true,
        };
        let old = load(&opts);
        let canonical = "external:agents-user:shared:SKILL";
        let alias = "external:codex-user:.system:shared:SKILL";
        assert_eq!(old.canonical_id(alias), canonical);
        fs::write(
            Path::new(&home).join(".agents/skills/shared/SKILL.md"),
            "---\nname: Changed\ndescription: Changed file\n---\nNew body\n",
        )
        .unwrap();
        let changed = load(&opts);
        assert_eq!(old.get(canonical).unwrap().name, "Shared");
        assert_eq!(old.canonical_id(alias), canonical);
        assert_eq!(changed.get(canonical).unwrap().name, "Changed");
        assert_eq!(changed.canonical_id(alias), alias);
        assert_eq!(changed.source_ids(alias), [alias]);
        assert_eq!(changed.get(alias).unwrap().name, "Shared");
    }

    #[test]
    fn linked_assets_prevent_bundle_deduplication_and_cycles_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let root = home.join(".agents/skills");
        for name in ["a", "b"] {
            let bundle = root.join(name);
            fs::create_dir_all(&bundle).unwrap();
            fs::write(
                bundle.join("SKILL.md"),
                "---\nname: Linked\ndescription: Same markdown, unsafe bundle\n---\n",
            )
            .unwrap();
            fs::write(bundle.join("asset.txt"), "asset").unwrap();
            std::os::unix::fs::symlink("asset.txt", bundle.join("link.txt")).unwrap();
            assert!(bundle_fingerprint(bundle.join("SKILL.md").to_str().unwrap(), false).is_none());
        }
        fs::create_dir_all(root.join("cycle")).unwrap();
        std::os::unix::fs::symlink(".", root.join("cycle/again")).unwrap();
        let snap = load(&Options {
            cwd: dir.path().to_string_lossy().into_owned(),
            home: home.to_string_lossy().into_owned(),
            dirs: vec![],
            enabled: true,
        });
        assert_eq!(snap.skills.len(), 2);
        assert_eq!(snap.skills[0].id, "external:agents-user:a:SKILL");
        assert_eq!(snap.skills[1].id, "external:agents-user:b:SKILL");
        assert!(snap.skills.iter().all(|s| s.sources.len() == 1));
    }
    #[test]
    fn invalid_primary_on_rescan_promotes_valid_alias_without_mutating_old_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (cwd, home) = fixture(dir.path());
        let opts = Options {
            cwd,
            home: home.clone(),
            dirs: vec![],
            enabled: true,
        };
        let old = load(&opts);
        let canonical = "external:agents-user:shared:SKILL";
        let alias = "external:codex-user:.system:shared:SKILL";
        assert_eq!(old.canonical_id(alias), canonical);
        fs::write(
            Path::new(&home).join(".agents/skills/shared/SKILL.md"),
            "---\nname: Invalid\ndescription: Invalid tag\nx: !custom v\n---\nBody\n",
        )
        .unwrap();
        let fresh = load(&opts);
        assert!(fresh.get(canonical).is_none());
        assert_eq!(fresh.canonical_id(canonical), canonical);
        assert_eq!(fresh.source_ids(canonical), [canonical]);
        assert_eq!(fresh.canonical_id(alias), alias);
        assert_eq!(fresh.source_ids(alias), [alias]);
        assert_eq!(fresh.get(alias).unwrap().name, "Shared");
        assert_eq!(old.canonical_id(alias), canonical);
        assert_eq!(old.get(canonical).unwrap().sources.len(), 3);
    }
}
