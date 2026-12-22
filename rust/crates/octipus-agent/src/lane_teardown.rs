//! Lane teardown (known issue #44, Node `src/core/agent/lane-teardown.ts`):
//! nothing a pipeline lane started for testing outlives it.
//!
//! Every process a lane stage spawns carries `OCTIPUS_LANE_ID` (the plan
//! item id) and `OCTIPUS_LANE_WORKTREE` ([`lane_env`]); tests label their
//! containers and networks `octipus.lane=$OCTIPUS_LANE_ID`. At every lane
//! stage end and lane exit [`teardown_lane`] kills the lane's processes (cwd
//! or argv inside the worktree, or the lane id in their environment) and
//! removes its labelled containers and networks. [`reap_lane_leftovers`]
//! does the same for lanes whose item is no longer active. The server and
//! its ancestors are never touched, nor anything without the lane's marks.

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Serialize;

/// The container/network label of a lane's test resources.
pub const LANE_LABEL: &str = "octipus.lane";

fn safe_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_uuid(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok() && id.len() == 36
}

/// `laneEnv`: the env every process of a lane stage gets; empty for an
/// unsafe id.
#[must_use]
pub fn lane_env(item_id: &str, worktree: &str) -> Vec<(String, String)> {
    if !safe_id(item_id) || worktree.is_empty() {
        return Vec::new();
    }
    vec![
        ("OCTIPUS_LANE_ID".to_owned(), item_id.to_owned()),
        ("OCTIPUS_LANE_WORKTREE".to_owned(), worktree.to_owned()),
    ]
}

/// What a teardown removed: the lane log records it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct TeardownResult {
    pub killed: Vec<u32>,
    pub containers: Vec<String>,
    pub networks: Vec<String>,
}

impl TeardownResult {
    #[must_use]
    pub fn removed_anything(&self) -> bool {
        !(self.killed.is_empty() && self.containers.is_empty() && self.networks.is_empty())
    }
}

/// `refersTo`: `text` names `dir` itself or something inside it as a whole
/// path, not a sibling (`dir-other`) or the same tail elsewhere.
fn refers_to(text: &str, dir: &str, shell: bool) -> bool {
    if dir.is_empty() {
        return false;
    }
    let before = |c: char| matches!(c, '"' | '\'' | '=' | ':') || (shell && c.is_whitespace());
    let after = |c: char| matches!(c, '/' | ':' | ';' | ',' | ')') || (shell && c.is_whitespace());
    text.match_indices(dir).any(|(at, _)| {
        let prev = text[..at].chars().next_back();
        let next = text[at + dir.len()..].chars().next();
        if prev.is_some_and(|p| !before(p)) {
            return false;
        }
        match prev {
            Some(q @ ('"' | '\'')) => next == Some(q) || next == Some('/'),
            _ => next.is_none_or(after),
        }
    })
}

fn argv_refers_to(argv: &[String], dir: &str) -> bool {
    let name = argv
        .first()
        .and_then(|a| Path::new(a).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let shell = matches!(name, "sh" | "bash" | "dash" | "zsh" | "ksh" | "ash");
    argv.iter().enumerate().any(|(i, arg)| {
        let script = shell
            && i > 1
            && argv[i - 1].starts_with('-')
            && argv[i - 1].ends_with('c')
            && argv[i - 1][1..].bytes().all(|b| b.is_ascii_alphabetic());
        refers_to(arg, dir, script)
    })
}

fn cwd_in(cwd: &str, dir: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    cwd == dir || cwd.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

struct Proc {
    pid: u32,
    cwd: String,
    argv: Vec<String>,
    lane: Option<String>,
}

fn read_proc(pid: u32) -> Option<Proc> {
    let base = format!("/proc/{pid}");
    let argv = std::fs::read(format!("{base}/cmdline")).ok()?;
    let argv = argv
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let cwd = std::fs::read_link(format!("{base}/cwd"))
        .map(|p| {
            p.to_string_lossy()
                .trim_end_matches(" (deleted)")
                .to_owned()
        })
        .unwrap_or_default();
    let lane = std::fs::read(format!("{base}/environ")).ok().and_then(|e| {
        e.split(|b| *b == 0)
            .find_map(|v| v.strip_prefix(b"OCTIPUS_LANE_ID="))
            .map(|v| String::from_utf8_lossy(v).into_owned())
    });
    Some(Proc {
        pid,
        cwd,
        argv,
        lane,
    })
}

// ponytail: Linux /proc only; elsewhere processes are not reaped (containers
// still are). Add a `ps` reader when another platform runs lanes.
fn processes() -> Vec<Proc> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter_map(read_proc)
        .collect()
}

fn stat_field(pid: u32, n: usize) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    rest.split(' ').nth(n).map(str::to_owned)
}

/// The server and every process above it.
fn protected() -> HashSet<u32> {
    let mut keep = HashSet::from([std::process::id()]);
    let mut pid = stat_field(std::process::id(), 1).and_then(|p| p.parse().ok());
    while let Some(p) = pid.filter(|p: &u32| *p > 1 && !keep.contains(p)) {
        keep.insert(p);
        pid = stat_field(p, 1).and_then(|p| p.parse().ok());
    }
    keep
}

fn alive(pid: u32) -> bool {
    stat_field(pid, 0).is_some_and(|state| state != "Z" && state != "X")
}

fn signal(pid: u32, sig: &str) -> bool {
    Command::new("kill")
        .args([sig, &pid.to_string()])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// SIGTERM, then SIGKILL after the grace period; never the server.
fn kill_all(pids: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let keep = protected();
    let mut targets: Vec<u32> = pids.into_iter().filter(|p| !keep.contains(p)).collect();
    targets.sort_unstable();
    targets.dedup();
    let signalled: Vec<u32> = targets
        .into_iter()
        .filter(|p| signal(*p, "-TERM"))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(2);
    while signalled.iter().any(|p| alive(*p)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    for pid in signalled.iter().filter(|p| alive(**p)) {
        signal(*pid, "-KILL");
    }
    signalled
}

/// `docker <args>` stdout; `None` when docker is missing or failed.
fn docker(args: &[&str]) -> Option<String> {
    let out = Command::new("docker").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn lines(out: Option<String>) -> Vec<String> {
    out.unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

fn remove(containers: Vec<String>, networks: Vec<String>, r: &mut TeardownResult) {
    // Containers first: a network in use cannot be removed.
    if !containers.is_empty() {
        let mut args = vec!["rm", "-f", "-v"];
        args.extend(containers.iter().map(String::as_str));
        if docker(&args).is_some() {
            r.containers = containers;
        }
    }
    if !networks.is_empty() {
        let mut args = vec!["network", "rm"];
        args.extend(networks.iter().map(String::as_str));
        if docker(&args).is_some() {
            r.networks = networks;
        }
    }
}

/// `teardownLane`: kill the lane's processes and remove its labelled
/// containers and networks. Never fails; what is left the reaper retries.
/// Blocking (process scan, docker CLI).
#[must_use]
pub fn teardown_lane(item_id: &str, worktree: Option<&Path>) -> TeardownResult {
    let mut r = TeardownResult::default();
    if !safe_id(item_id) {
        return r;
    }
    let dir = worktree.map(|w| std::path::absolute(w).unwrap_or_else(|_| w.to_path_buf()));
    let dir = dir.as_ref().map(|d| d.to_string_lossy().into_owned());
    let pids = processes().into_iter().filter(|p| {
        p.lane.as_deref() == Some(item_id)
            || dir
                .as_deref()
                .is_some_and(|d| cwd_in(&p.cwd, d) || argv_refers_to(&p.argv, d))
    });
    r.killed = kill_all(pids.map(|p| p.pid));
    let filter = format!("label={LANE_LABEL}={item_id}");
    let containers = lines(docker(&["ps", "-aq", "--filter", &filter]));
    let networks = lines(docker(&["network", "ls", "-q", "--filter", &filter]));
    remove(containers, networks, &mut r);
    if r.removed_anything() {
        tracing::info!(item_id, result = ?r, "Lane teardown removed leftovers");
    }
    r
}

/// The lane ids (plan item UUIDs) that own processes, containers or
/// networks right now, with the resources that carry each.
fn labelled(kind: &[&str]) -> Vec<(String, String)> {
    let fmt = format!("{{{{.ID}}}}\t{{{{.Label \"{LANE_LABEL}\"}}}}");
    let filter = format!("label={LANE_LABEL}");
    let mut args = kind.to_vec();
    args.extend(["--filter", &filter, "--format", &fmt]);
    lines(docker(&args))
        .into_iter()
        .filter_map(|l| {
            let (id, lane) = l.split_once('\t')?;
            is_uuid(lane).then(|| (id.to_owned(), lane.to_owned()))
        })
        .collect()
}

/// Every lane id (plan item UUID) holding a process, container or network.
#[must_use]
pub fn lane_ids_in_use() -> Vec<String> {
    let mut ids: HashSet<String> = processes()
        .into_iter()
        .filter_map(|p| p.lane.filter(|l| is_uuid(l)))
        .collect();
    for (_, lane) in labelled(&["ps", "-a"])
        .into_iter()
        .chain(labelled(&["network", "ls"]))
    {
        ids.insert(lane);
    }
    ids.into_iter().collect()
}

/// `reapLaneLeftovers`: processes and labelled containers/networks of the
/// lane ids in `finished` (plan items this database knows and that are no
/// longer active). Deviation from Node: a lane id this database does not
/// know is left alone, so a second install or a test database on the same
/// host never reaps another's live lanes.
#[must_use]
pub fn reap_lane_leftovers<S: std::hash::BuildHasher>(
    finished: &HashSet<String, S>,
) -> TeardownResult {
    let gone = |id: &str| is_uuid(id) && finished.contains(id);
    let mut r = TeardownResult {
        killed: kill_all(
            processes()
                .into_iter()
                .filter(|p| p.lane.as_deref().is_some_and(gone))
                .map(|p| p.pid),
        ),
        ..TeardownResult::default()
    };
    let doomed = |kind: &[&str]| -> Vec<String> {
        labelled(kind)
            .into_iter()
            .filter(|(_, lane)| gone(lane))
            .map(|(id, _)| id)
            .collect()
    };
    let (containers, networks) = (doomed(&["ps", "-a"]), doomed(&["network", "ls"]));
    remove(containers, networks, &mut r);
    if r.removed_anything() {
        tracing::info!(result = ?r, "Lane leftover reaper removed processes and containers of finished lanes");
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refers_to_whole_paths_only() {
        let d = "/w/lane-a";
        assert!(refers_to("/w/lane-a", d, false));
        assert!(refers_to("/w/lane-a/x.js", d, false));
        assert!(refers_to("--root=/w/lane-a", d, false));
        assert!(refers_to("\"/w/lane-a\"", d, false));
        assert!(!refers_to("/w/lane-ab", d, false));
        assert!(!refers_to("/backup/w/lane-a", d, false));
        assert!(!refers_to("cd /w/lane-a && x", d, false));
        assert!(refers_to("cd /w/lane-a && x", d, true));
        assert!(cwd_in("/w/lane-a/sub", d) && !cwd_in("/w/lane-ab", d));
        let argv = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(argv_refers_to(
            &argv(&["bash", "-lc", "cd /w/lane-a && sleep 1"]),
            d
        ));
        assert!(!argv_refers_to(&argv(&["node", "-c", "cd /w/lane-a"]), d));
        assert_eq!(lane_env("bad id", "/w").len(), 0);
        assert_eq!(
            lane_env("a1", "/w")[0],
            ("OCTIPUS_LANE_ID".into(), "a1".into())
        );
    }
}
