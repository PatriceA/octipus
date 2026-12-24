//! Parallel plan-item lanes (`docs/plans/parallel-pipeline-requirements.md`):
//! the per-item lane data (R1), the deterministic scheduler rules (R2) and a
//! minimal git worktree / merge helper an effect hands the walker (R3, R4).
//!
//! The lane data lives in the `plan_items` columns `depends_on`, `touches`
//! and `parallel` (Node migration `0213_parallel_plan_items`); the plan tools
//! validate it with [`normalize_touches`], [`normalize_parallel`] and
//! [`check_dependencies`], the Rust forms of `src/shared/pipeline-lanes.ts`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `ALWAYS_SERIAL_TOUCHES`: named resources and paths that never run beside
/// anything else, whatever an item declares (schema migrations, recorded
/// baselines, the plan document). Matched with [`touches_overlap`].
pub const ALWAYS_SERIAL_TOUCHES: &[&str] = &[
    "db-schema",
    "schema-migrations",
    "recorded-baseline",
    "conformance-baseline",
    "plan-document",
    "src/db/migrations/**",
    "rust/crates/octipus-db/migrations/**",
    "src/db/schema/**",
    "eval/results/**",
    "*baseline*.json",
    "scripts/*baseline*.json",
    "docs/plans/**",
];

/// `parallel`: the user's override.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Parallel {
    #[default]
    Auto,
    Serial,
}

/// One item's lane data. `touches: None` means "touches everything".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LaneSpec {
    pub depends_on: Vec<String>,
    pub touches: Option<Vec<String>>,
    pub parallel: Parallel,
}

impl LaneSpec {
    /// `laneExclusive`: pinned serial (or requeued serially, folded into
    /// `parallel` by the loader), or a footprint that is unknown or
    /// always-serial. An entry that does not normalize counts as everything.
    #[must_use]
    pub fn exclusive(&self) -> bool {
        self.parallel == Parallel::Serial
            || self
                .touches
                .as_ref()
                .is_none_or(|t| normalized(t).is_none_or(|n| touches_always_serial(Some(&n))))
    }
}

/// The entries in their stored form; `None` when one does not normalize
/// (treated as "touches everything", as Node's write path would refuse it).
fn normalized(touches: &[String]) -> Option<Vec<String>> {
    touches.iter().map(|t| normalize_touch(t).ok()).collect()
}

/// `normalizeTouch`: one `touches` entry as a repo-relative POSIX path or
/// glob (`./a//b/` → `a/b`, `a/../b` → `b`, `.` → `**`). Backslashes are
/// separators; a bare name is a named resource.
///
/// # Errors
/// Node's message for an empty, absolute (`/x`, `~/x`, `C:/x`) or escaping
/// (`../x`) entry.
pub fn normalize_touch(raw: &str) -> Result<String, String> {
    let value = octipus_models::js::trim(raw).replace('\\', "/");
    if value.is_empty() {
        return Err("touches entry is empty".into());
    }
    let b = value.as_bytes();
    if value.starts_with('/')
        || value.starts_with('~')
        || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/')
    {
        return Err(format!("touches entry must be repository-relative: {raw}"));
    }
    let mut out: Vec<&str> = Vec::new();
    for segment in value.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if out.pop().is_none() {
                    return Err(format!("touches entry escapes the repository: {raw}"));
                }
            }
            s => out.push(s),
        }
    }
    Ok(if out.is_empty() {
        "**".into()
    } else {
        out.join("/")
    })
}

/// `normalizeTouches`: absent or `null` stays `None` (= everything);
/// entries normalized and de-duplicated in first-seen order.
///
/// # Errors
/// Node's message for a non-array, more than 200 entries, a non-string entry
/// or an entry [`normalize_touch`] refuses.
pub fn normalize_touches(raw: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    let list = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(a)) => a,
        Some(_) => return Err("touches must be an array of paths, globs or resource names".into()),
    };
    if list.len() > 200 {
        return Err("touches has more than 200 entries".into());
    }
    let mut out: Vec<String> = Vec::new();
    for entry in list {
        let entry = entry.as_str().ok_or("touches entries must be strings")?;
        let t = normalize_touch(entry)?;
        if !out.contains(&t) {
            out.push(t);
        }
    }
    Ok(Some(out))
}

/// `normalizeParallel`: absent, `null` or `auto` is [`Parallel::Auto`].
///
/// # Errors
/// Any other value than `serial`, quoted as `JSON.stringify` does.
pub fn normalize_parallel(raw: Option<&Value>) -> Result<Parallel, String> {
    match raw {
        None | Some(Value::Null) => Ok(Parallel::Auto),
        Some(Value::String(s)) if s == "auto" => Ok(Parallel::Auto),
        Some(Value::String(s)) if s == "serial" => Ok(Parallel::Serial),
        Some(v) => Err(format!(
            "parallel must be 'auto' or 'serial', not {}",
            octipus_models::js::stringify(v)
        )),
    }
}

/// One plan item as [`check_dependencies`] sees it: id, title, `dependsOn`.
pub type DependencyNode<'a> = (&'a str, &'a str, &'a [String]);

/// `checkDependencies`: every id names an item of the plan, no item depends
/// on itself, and there is no cycle. Items are checked in the given order.
///
/// # Errors
/// Node's message naming the offending item, id or cycle path.
pub fn check_dependencies(items: &[DependencyNode<'_>]) -> Result<(), String> {
    let ids: HashSet<&str> = items.iter().map(|(id, ..)| *id).collect();
    for (id, title, deps) in items {
        for dep in *deps {
            if dep == id {
                return Err(format!("Plan item \"{title}\" cannot depend on itself"));
            }
            if !ids.contains(dep.as_str()) {
                return Err(format!(
                    "Unknown dependsOn id {dep} on plan item \"{title}\""
                ));
            }
        }
    }
    // `new Map(...)`: a later duplicate id wins.
    let by_id: HashMap<&str, &[String]> = items.iter().map(|(id, _, d)| (*id, *d)).collect();
    let mut state: HashMap<&str, bool> = HashMap::new();
    let mut path: Vec<&str> = Vec::new();
    for (id, ..) in items {
        visit(id, &by_id, &mut state, &mut path)?;
    }
    Ok(())
}

/// Depth-first search for a cycle (`false` = visiting, `true` = done).
fn visit<'a>(
    id: &'a str,
    by_id: &HashMap<&'a str, &'a [String]>,
    state: &mut HashMap<&'a str, bool>,
    path: &mut Vec<&'a str>,
) -> Result<(), String> {
    match state.get(id) {
        Some(true) => return Ok(()),
        Some(false) => {
            let mut cycle = path.clone();
            cycle.push(id);
            return Err(format!("dependsOn cycle: {}", cycle.join(" → ")));
        }
        None => {}
    }
    state.insert(id, false);
    path.push(id);
    for dep in by_id.get(id).copied().unwrap_or_default() {
        visit(dep, by_id, state, path)?;
    }
    path.pop();
    state.insert(id, true);
    Ok(())
}

fn is_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// `globToRegExp`: `*` and `?` match within one path segment, `**` any
/// number of whole segments (zero included), `[...]` is a character class.
/// `None` where JavaScript's `RegExp` constructor would throw (an unclosed
/// `[`); callers read that as an overlap.
// ponytail: compiled per call; cache if lane scheduling ever shows in a profile.
// Rust `regex` is Unicode-scalar based where a JS RegExp without `u` counts
// UTF-16 code units: `?` against an astral character differs (never seen in
// repository paths).
#[must_use]
pub fn glob_to_regex(pattern: &str) -> Option<regex::Regex> {
    let segments: Vec<&str> = pattern.split('/').collect();
    let mut source = String::from("^");
    for (i, segment) in segments.iter().enumerate() {
        let last = i + 1 == segments.len();
        if *segment == "**" {
            source.push_str(if last { ".*" } else { "(?:[^/]+/)*" });
            continue;
        }
        for c in segment.chars() {
            match c {
                '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '\\' => {
                    source.push('\\');
                    source.push(c);
                }
                '*' => source.push_str("[^/]*"),
                '?' => source.push_str("[^/]"),
                c => source.push(c),
            }
        }
        if !last {
            source.push('/');
        }
    }
    source.push('$');
    regex::Regex::new(&source).ok()
}

fn glob_test(pattern: &str, text: &str) -> bool {
    glob_to_regex(pattern).is_none_or(|re| re.is_match(text))
}

/// Known issue #41 (deviation from Node, which treats any two glob segments
/// as overlapping): two valid glob segments are disjoint when their literal
/// prefixes (before the first wildcard) or literal suffixes (after the last
/// wildcard or class) cannot both match one name, e.g. `shell_*` / `tasks*`.
fn literal_ends_disjoint(x: &str, y: &str) -> bool {
    if glob_to_regex(x).is_none() || glob_to_regex(y).is_none() {
        return false;
    }
    let prefix = |s: &str| s.find(['*', '?', '[']).unwrap_or(s.len());
    let suffix = |s: &str| s.rfind(['*', '?', ']']).map_or(0, |i| i + 1);
    let (px, py) = (&x[..prefix(x)], &y[..prefix(y)]);
    let (sx, sy) = (&x[suffix(x)..], &y[suffix(y)..]);
    !(px.starts_with(py) || py.starts_with(px)) || !(sx.ends_with(sy) || sy.ends_with(sx))
}

fn ancestor_or_self(ancestor: &[&str], path: &[&str]) -> bool {
    ancestor.len() <= path.len() && ancestor.iter().zip(path).all(|(a, b)| a == b)
}

/// `covers`: the glob matches the path or one of its ancestors.
fn covers(pattern: &str, path: &str) -> bool {
    let Some(re) = glob_to_regex(pattern) else {
        return true;
    };
    let segments: Vec<&str> = path.split('/').collect();
    (1..=segments.len())
        .rev()
        .any(|n| re.is_match(&segments[..n].join("/")))
}

/// `mayMatchUnder`: the glob may match the path or something below it.
fn may_match_under(pattern: &str, path: &str) -> bool {
    let glob: Vec<&str> = pattern.split('/').collect();
    for (i, segment) in path.split('/').enumerate() {
        match glob.get(i) {
            None => return false,
            Some(&"**") => return true,
            Some(g) if !glob_test(g, segment) => return false,
            Some(_) => {}
        }
    }
    true
}

/// `touchesOverlap`: whether two normalized `touches` entries may name the
/// same thing. Literal vs literal: one is the other or an ancestor of it.
/// Glob vs literal: the glob covers the literal or may match below it.
/// Glob vs glob: segment by segment over the shorter one; `**` on either
/// side overlaps, two different literals do not, a glob segment must match a
/// literal one, two glob segments are assumed to intersect. Conservative by
/// design (`src/*.ts` and `src/*.md` overlap).
#[must_use]
pub fn touches_overlap(a: &str, b: &str) -> bool {
    let (glob_a, glob_b) = (is_glob(a), is_glob(b));
    let (sa, sb): (Vec<&str>, Vec<&str>) = (a.split('/').collect(), b.split('/').collect());
    if !glob_a && !glob_b {
        return ancestor_or_self(&sa, &sb) || ancestor_or_self(&sb, &sa);
    }
    if glob_a && glob_b {
        for (x, y) in sa.iter().zip(&sb) {
            if *x == "**" || *y == "**" {
                return true;
            }
            let (gx, gy) = (is_glob(x), is_glob(y));
            if !gx && !gy && x != y {
                return false;
            }
            if gx != gy && !(if gx { glob_test(x, y) } else { glob_test(y, x) }) {
                return false;
            }
            if gx && gy && literal_ends_disjoint(x, y) {
                return false;
            }
        }
        return true;
    }
    let (glob, literal) = if glob_a { (a, b) } else { (b, a) };
    covers(glob, literal) || may_match_under(glob, literal)
}

/// `touchesAlwaysSerial`: the footprint includes an always-serial resource.
/// `None` (= everything) does.
#[must_use]
pub fn touches_always_serial(touches: Option<&[String]>) -> bool {
    touches.is_none_or(|t| {
        t.iter()
            .any(|e| e == "**" || ALWAYS_SERIAL_TOUCHES.iter().any(|s| touches_overlap(e, s)))
    })
}

/// `footprintsOverlap`, on normalized entries.
fn overlaps(a: &LaneSpec, b: &LaneSpec) -> bool {
    match (
        a.touches.as_deref().and_then(normalized),
        b.touches.as_deref().and_then(normalized),
    ) {
        (Some(x), Some(y)) => x.iter().any(|p| y.iter().any(|q| touches_overlap(p, q))),
        _ => true,
    }
}

/// Why `spec` may not start now, or `None` when it may (R2). `settled` holds
/// the ids of merged (or skipped) items; `running` the items in a lane.
#[must_use]
#[allow(clippy::implicit_hasher)]
pub fn wait_reason(
    spec: &LaneSpec,
    running: &[(&str, &LaneSpec)],
    settled: &HashSet<String>,
) -> Option<String> {
    if let Some(d) = spec.depends_on.iter().find(|d| !settled.contains(*d)) {
        return Some(format!("waiting for dependency {d} to merge"));
    }
    if let Some((id, _)) = running.first().filter(|_| spec.exclusive()) {
        return Some(format!("waiting to run alone (serial); {id} is running"));
    }
    if let Some((id, _)) = running.iter().find(|(_, r)| r.exclusive()) {
        return Some(format!("waiting for serial item {id}"));
    }
    running
        .iter()
        .find(|(_, r)| overlaps(spec, r))
        .map(|(id, _)| format!("waiting for {id}: touches overlap"))
}

/// Git worktrees for plan-item lanes: one branch and worktree per running
/// item, created from the run branch checked out in `repo`, merged back into
/// it one at a time. Blocking; the walker calls it on a blocking thread.
#[derive(Debug, Clone)]
pub struct GitLanes {
    /// The run's checkout (run branch checked out).
    pub repo: PathBuf,
    /// Where lane worktrees are created.
    pub root: PathBuf,
}

fn short(item: &str) -> &str {
    item.get(..8).unwrap_or(item)
}

/// Serializes every lane git command. Concurrent `git worktree add` and
/// `git worktree remove` on one repository race: `add` scans
/// `.git/worktrees/*/commondir` while `remove` deletes it and fails with
/// "error reading .git/worktrees/<id>/commondir".
// ponytail: one process-wide lock; per-repository locks if lane git calls ever bottleneck.
static GIT: Mutex<()> = Mutex::new(());

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let _serial = GIT.lock().unwrap_or_else(PoisonError::into_inner);
    // Lanes write this repository, so nothing it configures may run here.
    let identity = [
        "-c",
        "user.name=octipus",
        "-c",
        "user.email=octipus@localhost",
    ];
    let out = crate::repo_git::command(dir, &[&identity, args].concat())
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("git {} failed: {}", args.join(" "), text.trim()))
    }
}

impl GitLanes {
    #[must_use]
    pub fn branch(item: &str) -> String {
        format!("octipus-lane/{}", short(item))
    }

    #[must_use]
    pub fn path(&self, item: &str) -> PathBuf {
        self.root.join(short(item))
    }

    /// The run branch's current commit.
    ///
    /// # Errors
    /// git failures.
    pub fn head(&self) -> Result<String, String> {
        git(&self.repo, &["rev-parse", "HEAD"]).map(|h| h.trim().to_owned())
    }

    /// A fresh branch and worktree for `item` from `base` (the last green
    /// run-branch commit, never a merge whose gates are still running).
    ///
    /// # Errors
    /// git failures.
    pub fn add(&self, item: &str, base: &str) -> Result<PathBuf, String> {
        let path = self.path(item);
        // A leftover from an interrupted lane is replaced, not reused.
        self.remove(item);
        let p = path.to_string_lossy().into_owned();
        git(
            &self.repo,
            &[
                "worktree",
                "add",
                "--no-checkout",
                "-B",
                &Self::branch(item),
                &p,
                base,
            ],
        )?;
        // The files, by the settings that were judged.
        git(&path, &crate::swarm::worktree::CHECKOUT_WORKTREE)
            .inspect_err(|_| self.remove(item))?;
        Ok(path)
    }

    /// Commit what the lane left uncommitted, except shared links created by
    /// setup, then merge its branch into the run branch. A conflict aborts the
    /// merge and leaves the tip as it was.
    ///
    /// # Errors
    /// The conflict or git failure, as evidence for the requeued item.
    pub fn merge(&self, item: &str, title: &str, shared_links: &[String]) -> Result<(), String> {
        let wt = self.path(item);
        if !git(&wt, &["status", "--porcelain"])?.trim().is_empty() {
            let excluded: Vec<String> = shared_links
                .iter()
                .filter(|rel| {
                    wt.join(rel)
                        .read_link()
                        .is_ok_and(|target| target == self.repo.join(rel))
                })
                .map(|rel| format!(":(exclude,literal){rel}"))
                .collect();
            let mut add = vec!["add", "-A", "--", "."];
            add.extend(excluded.iter().map(String::as_str));
            git(&wt, &add)?;
            if !git(&wt, &["diff", "--cached", "--name-only"])?.is_empty() {
                git(&wt, &["commit", "-q", "-m", title])?;
            }
        }
        let branch = Self::branch(item);
        let candidate = if shared_links.is_empty() {
            branch
        } else {
            // A stage may have committed the link itself. Git can replace an
            // ignored directory with a symlink even with --no-overwrite-ignore.
            let commit = git(&wt, &["rev-parse", "--verify", &branch])?
                .trim()
                .to_owned();
            let mut list = vec![
                "--literal-pathspecs",
                "ls-tree",
                "--name-only",
                "-z",
                &commit,
                "--",
            ];
            list.extend(shared_links.iter().map(String::as_str));
            if let Some(path) = git(&wt, &list)?.split_terminator('\0').next() {
                return Err(format!(
                    "The lane committed shared setup path {path:?}. Remove it from the lane commit before merging."
                ));
            }
            commit
        };
        git(
            &self.repo,
            &["merge", "--no-ff", "--no-edit", "-m", title, &candidate],
        )
        .inspect_err(|_| {
            let _ = git(&self.repo, &["merge", "--abort"]);
        })?;
        Ok(())
    }

    /// Put the run branch back on `green` (a red or interrupted post-merge
    /// gate).
    ///
    /// # Errors
    /// git failures.
    pub fn revert(&self, green: &str) -> Result<(), String> {
        git(&self.repo, &["reset", "-q", "--hard", green]).map(drop)
    }

    /// #45: whether `item`'s lane branch still merges into the run branch
    /// without a conflict; `None` when it has no branch.
    #[must_use]
    pub fn merges_cleanly(&self, item: &str) -> Option<bool> {
        let branch = Self::branch(item);
        git(&self.repo, &["rev-parse", "--verify", "-q", &branch]).ok()?;
        Some(git(&self.repo, &["merge-tree", "--write-tree", "HEAD", &branch]).is_ok())
    }

    /// Remove `item`'s worktree but keep its branch (a requeued lane's
    /// branch stays for the merge recheck).
    pub fn remove_worktree(&self, item: &str) {
        let p = self.path(item).to_string_lossy().into_owned();
        let _ = git(&self.repo, &["worktree", "remove", "--force", &p]);
        let _ = git(&self.repo, &["worktree", "prune"]);
    }

    /// Remove `item`'s worktree and branch; missing ones are fine.
    pub fn remove(&self, item: &str) {
        let p = self.path(item).to_string_lossy().into_owned();
        let _ = git(&self.repo, &["worktree", "remove", "--force", &p]);
        let _ = git(&self.repo, &["branch", "-D", &Self::branch(item)]);
        let _ = git(&self.repo, &["worktree", "prune"]);
    }

    /// The orphan sweep: remove lane worktrees under `root` whose item is
    /// not in `active`.
    pub fn reap(&self, active: &[String]) {
        let keep: HashSet<&str> = active.iter().map(|a| short(a)).collect();
        let Ok(list) = git(&self.repo, &["worktree", "list", "--porcelain"]) else {
            return;
        };
        for path in list.lines().filter_map(|l| l.strip_prefix("worktree ")) {
            let path = Path::new(path);
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if path.parent() == Some(self.root.as_path()) && !keep.contains(name) {
                self.remove(name);
            }
        }
        let _ = git(&self.repo, &["worktree", "prune"]);
    }
}

// ── the run's repository (#32) ──────────────────────────────────────────

/// The refusal prefix of every repository check: why lanes need one.
pub const NEEDS_REPOSITORY: &str =
    "Parallel plan items run each item in its own git worktree, so the run needs a repository root";

/// The repository a run works in: `metadata.repoPath` set on the run, else
/// the `repoPath` of its approved permission profile. `None` when neither
/// is set; the session's project folder is never used (#32).
///
/// # Errors
/// Database failures.
pub async fn run_repository(
    db: &sqlx::PgPool,
    pipeline_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let repo: Option<Option<String>> = sqlx::query_scalar(
        "SELECT coalesce(nullif(metadata->>'repoPath', ''),
                         nullif(metadata#>>'{permissionProfile,repoPath}', ''))
           FROM pipelines WHERE id = $1::uuid",
    )
    .bind(pipeline_id)
    .fetch_optional(db)
    .await?;
    Ok(repo.flatten())
}

/// `path` as a usable run repository: an existing absolute directory that is
/// the root of a git work tree. Returns the canonical path.
///
/// # Errors
/// What is wrong, prefixed with [`NEEDS_REPOSITORY`].
pub fn validate_repository(path: &str) -> Result<PathBuf, String> {
    let refuse = |why: String| Err(format!("{NEEDS_REPOSITORY}: {why}"));
    if !Path::new(path).is_absolute() {
        return refuse(format!("{path} is not an absolute path."));
    }
    let Ok(canonical) = std::fs::canonicalize(path) else {
        return refuse(format!("{path} does not exist."));
    };
    if !canonical.is_dir() {
        return refuse(format!("{path} is not a directory."));
    }
    let Ok(top) = git(&canonical, &["rev-parse", "--show-toplevel"]) else {
        return refuse(format!("{path} is not a git repository."));
    };
    let top = std::fs::canonicalize(top.trim()).unwrap_or_default();
    if top != canonical {
        return refuse(format!(
            "{path} is inside the repository {}; use its root.",
            top.display()
        ));
    }
    Ok(canonical)
}

/// The lanes of run `pipeline_id` in `repo`: worktrees under
/// `<lanes_home>/lanes-<run id>`, one folder per run so the orphan sweep
/// never touches another run's worktrees.
#[must_use]
pub fn lanes_for(repo: PathBuf, lanes_home: &Path, pipeline_id: &str) -> GitLanes {
    GitLanes {
        repo,
        root: lanes_home.join(format!("lanes-{}", short(pipeline_id))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(touches: &[&str]) -> LaneSpec {
        LaneSpec {
            touches: Some(touches.iter().map(|s| (*s).to_owned()).collect()),
            ..LaneSpec::default()
        }
    }

    /// Spot checks; the full Node vector table is `tests/pipeline_lanes.rs`
    /// `touches_overlap_matches_node_vectors`.
    #[test]
    fn overlap_is_conservative() {
        assert!(touches_overlap("rust/crates/a", "rust/crates/a/src/x.rs"));
        assert!(touches_overlap(
            "rust/crates/a/**",
            "rust/crates/a/src/x.rs"
        ));
        assert!(touches_overlap("CHANGELOG", "CHANGELOG"));
        // #41: disjoint literal suffixes (a deliberate deviation from Node).
        assert!(!touches_overlap("src/*.ts", "src/*.md"));
        assert!(!touches_overlap("rust/crates/a", "rust/crates/ab"));
        assert!(!touches_overlap("a.txt", "b.txt"));
        assert!(!touches_overlap("src/*.ts", "src/a.md"));
        assert!(touches_overlap("src/[", "src/x"), "invalid glob overlaps");
        assert!(spec(&["docs/plans/rust-port-plan.md"]).exclusive());
        assert!(spec(&["src/db/schema/pipelines.ts"]).exclusive());
        assert!(spec(&["my-baseline.json"]).exclusive());
        // Node's `*baseline*.json` is one segment deep: nested baselines are
        // serial only through the `conformance-baseline` resource name.
        assert!(!spec(&["conformance/baseline/01-health-baseline.json"]).exclusive());
        assert!(spec(&["db-schema"]).exclusive());
        assert!(LaneSpec::default().exclusive());
        assert!(!spec(&["src/a.rs"]).exclusive());
    }

    #[test]
    fn path_aliases_overlap_and_escapes_are_refused() {
        let a = spec(&["src/a.rs"]);
        for alias in [
            "./src//a.rs",
            "src/x/../a.rs",
            "src/a.rs/",
            "src\\a.rs",
            " src/./a.rs ",
        ] {
            assert!(overlaps(&spec(&[alias]), &a), "{alias}");
        }
        assert!(overlaps(&spec(&["../x"]), &spec(&["unrelated"])));
        assert!(spec(&["docs//plans/../plans/x.md"]).exclusive());
        assert!(spec(&["."]).exclusive(), "`.` is the whole repository");
        assert!(spec(&["../outside"]).exclusive());
        assert!(!spec(&["src/./a.rs"]).exclusive());
        assert!(normalize_touches(Some(&json!(["../x"]))).is_err());
        assert!(normalize_touches(Some(&json!(["/abs"]))).is_err());
        assert_eq!(
            normalize_touches(Some(&json!(["./src//a.rs/", "src/b*", "src/a.rs"]))),
            Ok(Some(vec!["src/a.rs".to_owned(), "src/b*".to_owned()]))
        );
    }

    #[test]
    fn wait_reasons_follow_r2() {
        let a = spec(&["src/a.rs"]);
        let c = spec(&["src/a.rs"]);
        let b = LaneSpec {
            depends_on: vec!["A".into()],
            ..spec(&["src/b.rs"])
        };
        let mut settled = HashSet::new();
        assert!(wait_reason(&a, &[], &settled).is_none());
        assert!(
            wait_reason(&b, &[("A", &a)], &settled)
                .unwrap()
                .contains("dependency A")
        );
        assert!(
            wait_reason(&c, &[("A", &a)], &settled)
                .unwrap()
                .contains("overlap")
        );
        settled.insert("A".to_owned());
        assert!(wait_reason(&b, &[("C", &c)], &settled).is_none());
        let serial = LaneSpec {
            parallel: Parallel::Serial,
            ..spec(&["src/z.rs"])
        };
        assert!(wait_reason(&serial, &[("C", &c)], &settled).is_some());
        assert!(wait_reason(&b, &[("S", &serial)], &settled).is_some());
    }

    #[test]
    fn lane_fields_validate_like_node() {
        let t = |v: Value| normalize_touches(Some(&v));
        assert_eq!(normalize_touches(None), Ok(None));
        assert_eq!(t(json!(null)), Ok(None));
        assert_eq!(t(json!(["."])), Ok(Some(vec!["**".to_owned()])));
        assert_eq!(
            t(json!("src")).unwrap_err(),
            "touches must be an array of paths, globs or resource names"
        );
        assert_eq!(
            t(json!([1])).unwrap_err(),
            "touches entries must be strings"
        );
        assert_eq!(t(json!([" "])).unwrap_err(), "touches entry is empty");
        assert_eq!(
            t(json!(["~/x"])).unwrap_err(),
            "touches entry must be repository-relative: ~/x"
        );
        assert_eq!(
            t(json!(["C:\\x"])).unwrap_err(),
            "touches entry must be repository-relative: C:\\x"
        );
        assert_eq!(
            t(json!(["a/../../x"])).unwrap_err(),
            "touches entry escapes the repository: a/../../x"
        );
        assert_eq!(
            t(Value::Array(vec![json!("a"); 201])).unwrap_err(),
            "touches has more than 200 entries"
        );
        assert_eq!(
            normalize_parallel(Some(&json!("serial"))),
            Ok(Parallel::Serial)
        );
        assert_eq!(
            normalize_parallel(Some(&json!(1.0))).unwrap_err(),
            "parallel must be 'auto' or 'serial', not 1"
        );
        let (a, b) = (vec!["b".to_owned()], vec!["a".to_owned()]);
        assert_eq!(
            check_dependencies(&[("a", "A", &a), ("b", "B", &b)]).unwrap_err(),
            "dependsOn cycle: a → b → a"
        );
        assert_eq!(
            check_dependencies(&[("a", "A", &b)]).unwrap_err(),
            "Plan item \"A\" cannot depend on itself"
        );
        assert_eq!(
            check_dependencies(&[("a", "A", &["zz".to_owned()])]).unwrap_err(),
            "Unknown dependsOn id zz on plan item \"A\""
        );
        assert!(check_dependencies(&[("a", "A", &[]), ("b", "B", &b)]).is_ok());
    }
}
