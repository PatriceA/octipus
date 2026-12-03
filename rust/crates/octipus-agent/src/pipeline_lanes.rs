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
use std::process::Command;
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Resources that never run next to another item: schema migrations,
/// recorded baselines and the plan document (names and path prefixes).
pub const ALWAYS_SERIAL: &[&str] = &[
    "db-schema",
    "schema-migrations",
    "conformance-baseline",
    "recorded-baseline",
    "plan-document",
    "src/db/migrations",
    "conformance/baseline",
    "docs/plans",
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
    /// Runs alone: pinned serial, no footprint, or an always-serial resource.
    #[must_use]
    pub fn exclusive(&self) -> bool {
        self.parallel == Parallel::Serial
            || self.touches.as_ref().is_none_or(|t| {
                t.iter().any(|p| {
                    normalize(p).is_none() || ALWAYS_SERIAL.iter().any(|r| patterns_overlap(p, r))
                })
            })
    }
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

/// A `touches` entry in canonical form: repository-relative, `/`-separated
/// (`\\` counts as `/`), without `.` components, duplicate or trailing
/// slashes, and with `..` folded. `None` for an absolute path (`/x`,
/// `C:x`) or one that escapes the repository. A named resource (`db-schema`)
/// is its own canonical form.
///
/// Glob syntax: `*`, `?` and `[` are wildcards; a glob stands for everything
/// under its literal prefix (the part before the first wildcard).
#[must_use]
pub fn normalize(p: &str) -> Option<String> {
    let p = p.trim().replace('\\', "/");
    let b = p.as_bytes();
    if p.starts_with('/') || (b.len() > 1 && b[1] == b':' && b[0].is_ascii_alphabetic()) {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Two footprint entries may touch the same thing. Conservative: a glob is
/// read as everything under its literal prefix; an entry that does not
/// normalize overlaps everything.
// ponytail: prefix test, not a glob engine; over-reports overlap (safe), a
// real matcher only if lanes serialise too often.
#[must_use]
pub fn patterns_overlap(a: &str, b: &str) -> bool {
    let (Some(a), Some(b)) = (normalize(a), normalize(b)) else {
        return true;
    };
    let literal = |p: &str| p.find(['*', '?', '[']).map_or(p.len(), |i| i);
    let (la, lb) = (&a[..literal(&a)], &b[..literal(&b)]);
    let wild = la.len() != a.len() || lb.len() != b.len();
    let under = |x: &str, y: &str| {
        x == y
            || (x.starts_with(y) && (y.ends_with('/') || x.as_bytes().get(y.len()) == Some(&b'/')))
    };
    under(la, lb) || under(lb, la) || (wild && (la.starts_with(lb) || lb.starts_with(la)))
}

fn overlaps(a: &LaneSpec, b: &LaneSpec) -> bool {
    match (&a.touches, &b.touches) {
        (Some(x), Some(y)) => x.iter().any(|p| y.iter().any(|q| patterns_overlap(p, q))),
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
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=octipus",
            "-c",
            "user.email=octipus@localhost",
        ])
        .args(args)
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
            &["worktree", "add", "-B", &Self::branch(item), &p, base],
        )?;
        Ok(path)
    }

    /// Commit what the lane left uncommitted, then merge its branch into
    /// the run branch. A conflict aborts the merge and leaves the tip as it was.
    ///
    /// # Errors
    /// The conflict or git failure, as evidence for the requeued item.
    pub fn merge(&self, item: &str, title: &str) -> Result<(), String> {
        let wt = self.path(item);
        if !git(&wt, &["status", "--porcelain"])?.trim().is_empty() {
            git(&wt, &["add", "-A"])?;
            git(&wt, &["commit", "-q", "-m", title])?;
        }
        let branch = Self::branch(item);
        git(
            &self.repo,
            &["merge", "--no-ff", "--no-edit", "-m", title, &branch],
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

    #[test]
    fn overlap_is_conservative() {
        assert!(patterns_overlap("rust/crates/a", "rust/crates/a/src/x.rs"));
        assert!(patterns_overlap(
            "rust/crates/a/**",
            "rust/crates/a/src/x.rs"
        ));
        assert!(patterns_overlap("CHANGELOG", "CHANGELOG"));
        assert!(!patterns_overlap("rust/crates/a", "rust/crates/ab"));
        assert!(!patterns_overlap("a.txt", "b.txt"));
        assert!(spec(&["docs/plans/rust-port-plan.md"]).exclusive());
        assert!(spec(&["db-schema"]).exclusive());
        assert!(LaneSpec::default().exclusive());
        assert!(!spec(&["src/a.rs"]).exclusive());
    }

    #[test]
    fn path_aliases_overlap_and_escapes_are_refused() {
        for alias in [
            "./src//a.rs",
            "src/x/../a.rs",
            "src/a.rs/",
            "src\\a.rs",
            " src/./a.rs ",
        ] {
            assert!(patterns_overlap(alias, "src/a.rs"), "{alias}");
        }
        assert_eq!(normalize("./src//x/../a.rs/").as_deref(), Some("src/a.rs"));
        for bad in ["/etc/passwd", "../x", "src/../../x", "C:/x", ".", ""] {
            assert_eq!(normalize(bad), None, "{bad}");
        }
        assert!(patterns_overlap("../x", "unrelated"));
        assert!(spec(&["docs//plans/../plans/x.md"]).exclusive());
        assert!(spec(&["./conformance/baseline/"]).exclusive());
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
