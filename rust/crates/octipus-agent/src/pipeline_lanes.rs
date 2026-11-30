//! Parallel plan-item lanes (`docs/plans/parallel-pipeline-requirements.md`):
//! the per-item lane data (R1), the deterministic scheduler rules (R2) and a
//! minimal git worktree / merge helper an effect hands the walker (R3, R4).
//!
//! The lane data lives in `pipelines.metadata.itemLanes[<item id>]`
//! (`dependsOn`, `touches`, `parallel`): `plan_items` has no column for it
//! and its schema is owned by the Node migrations.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// Read `dependsOn` / `touches` / `parallel` from a tool argument object.
/// `Ok(None)` when none of them is present. `touches` entries are stored
/// normalized (see [`normalize`]).
///
/// # Errors
/// A field of the wrong type, an unknown `parallel` value, or a `touches`
/// path that is absolute or escapes the repository.
pub fn parse_lane_spec(raw: &Value) -> Result<Option<LaneSpec>, String> {
    let field = |k: &str| raw.get(k).filter(|v| !v.is_null());
    if ["dependsOn", "touches", "parallel"]
        .iter()
        .all(|k| field(k).is_none())
    {
        return Ok(None);
    }
    let strings = |k: &str| -> Result<Option<Vec<String>>, String> {
        field(k)
            .map(|v| {
                v.as_array()
                    .and_then(|a| {
                        a.iter()
                            .map(|s| {
                                s.as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                            })
                            .collect::<Option<Vec<_>>>()
                    })
                    .ok_or_else(|| format!("`{k}` must be a list of non-empty strings."))
            })
            .transpose()
    };
    let parallel = match field("parallel").map(|v| v.as_str()) {
        None | Some(Some("auto")) => Parallel::Auto,
        Some(Some("serial")) => Parallel::Serial,
        Some(_) => return Err("`parallel` must be \"auto\" or \"serial\".".into()),
    };
    let touches = strings("touches")?
        .map(|t| {
            t.iter()
                .map(|p| {
                    normalize(p).ok_or_else(|| {
                        format!("`touches` entry \"{p}\" is absolute or escapes the repository.")
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    Ok(Some(LaneSpec {
        depends_on: strings("dependsOn")?.unwrap_or_default(),
        touches,
        parallel,
    }))
}

/// Every `dependsOn` id names a known item, no item depends on itself, and
/// the dependencies have no cycle.
///
/// # Errors
/// The first unknown id, self-dependency or cycle found.
#[allow(clippy::implicit_hasher)]
pub fn validate_depends(
    specs: &HashMap<String, LaneSpec>,
    known: &HashSet<String>,
) -> Result<(), String> {
    for (id, s) in specs {
        for d in &s.depends_on {
            if d == id {
                return Err(format!("Plan item {id} cannot depend on itself."));
            }
            if !known.contains(d) {
                return Err(format!("Unknown dependsOn item id: {d}"));
            }
        }
    }
    let mut state = HashMap::new();
    for id in specs.keys() {
        if let Some(c) = cycle_through(id, specs, &mut state) {
            return Err(format!("dependsOn has a cycle through item {c}."));
        }
    }
    Ok(())
}

/// Depth-first search for a dependency cycle (grey = `false`, black = `true`).
fn cycle_through<'a>(
    id: &'a str,
    specs: &'a HashMap<String, LaneSpec>,
    state: &mut HashMap<&'a str, bool>,
) -> Option<String> {
    match state.get(id) {
        Some(true) => return None,
        Some(false) => return Some(id.to_owned()),
        None => {}
    }
    state.insert(id, false);
    for d in specs
        .get(id)
        .map(|s| s.depends_on.as_slice())
        .unwrap_or_default()
    {
        if let Some(c) = cycle_through(d, specs, state) {
            return Some(c);
        }
    }
    state.insert(id, true);
    None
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

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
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
        assert!(parse_lane_spec(&json!({ "touches": ["../x"] })).is_err());
        assert!(parse_lane_spec(&json!({ "touches": ["/abs"] })).is_err());
        let s = parse_lane_spec(&json!({ "touches": ["./src//a.rs/", "src/b*"] }))
            .unwrap()
            .unwrap();
        assert_eq!(s.touches.unwrap(), ["src/a.rs", "src/b*"]);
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
    fn lane_spec_parses_and_validates() {
        assert_eq!(parse_lane_spec(&json!({ "title": "x" })), Ok(None));
        let s = parse_lane_spec(
            &json!({ "dependsOn": ["a"], "touches": ["src/"], "parallel": "serial" }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(s.depends_on, ["a"]);
        assert_eq!(s.parallel, Parallel::Serial);
        assert!(parse_lane_spec(&json!({ "touches": "src" })).is_err());
        assert!(parse_lane_spec(&json!({ "parallel": "yes" })).is_err());
        let known: HashSet<String> = ["a", "b"].iter().map(|s| (*s).to_owned()).collect();
        let dep = |d: &str| LaneSpec {
            depends_on: vec![d.to_owned()],
            ..LaneSpec::default()
        };
        let mut specs = HashMap::from([("b".to_owned(), dep("zz"))]);
        assert!(
            validate_depends(&specs, &known)
                .unwrap_err()
                .contains("Unknown dependsOn")
        );
        specs = HashMap::from([("a".to_owned(), dep("b")), ("b".to_owned(), dep("a"))]);
        assert!(
            validate_depends(&specs, &known)
                .unwrap_err()
                .contains("cycle")
        );
        specs = HashMap::from([("b".to_owned(), dep("a"))]);
        assert!(validate_depends(&specs, &known).is_ok());
    }
}
