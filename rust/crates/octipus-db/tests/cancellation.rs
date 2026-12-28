//! Cleanup when a test run is cancelled instead of finishing.
//!
//! `killed_run_leaves_no_container` runs a second copy of this binary that
//! starts a test database container, kills that copy's whole process group
//! with SIGKILL (what nextest's `terminate-after` or a cancelled Octipus run
//! does; `Drop` never runs) and checks that the container and its volume are
//! gone, while an active container of this run and every `octipus-arena-*`
//! container are untouched. It does so for a killed `Pg::start` and for a
//! kill right after `docker run`, before the startup inspection of a sleeper
//! container. Needs Docker.
//!
//! `detached_gate_survives_caller` checks `rust/scripts/gate-run.sh`: a gate
//! started through it keeps running after its caller is killed, and its
//! output and real exit status can be collected afterwards.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Pg, Reaper, docker};

const CHILD_ENV: &str = "OCTIPUS_CANCELLATION_CHILD";
const MARK: &str = "CONTAINER=";

/// Runs only as the child of `killed_run_leaves_no_container`: holds a
/// container until it is killed. `pg` holds a started database; `sleeper`
/// blocks inside `start_sleeper` right after `docker run` (see there).
#[test]
#[ignore = "helper process of killed_run_leaves_no_container"]
fn child_holds_container() {
    match std::env::var(CHILD_ENV).as_deref() {
        Ok("sleeper") => {
            start_sleeper(&format!(
                "octipus-rust-db-test-rmkill-{}",
                std::process::id()
            ));
        }
        Ok(_) => {
            let pg = Pg::start();
            println!("{MARK}{}", pg.name);
        }
        Err(_) => return,
    }
    std::thread::sleep(Duration::from_mins(10));
}

fn arena_containers() -> String {
    docker(&[
        "ps",
        "-a",
        "--no-trunc",
        "--filter",
        "name=octipus-arena-",
        "--format",
        "{{.ID}} {{.State}}",
    ])
}

fn exists(kind: &str, name: &str) -> bool {
    Command::new("docker")
        .args([kind, "inspect", name])
        .output()
        .unwrap()
        .status
        .success()
}

fn kill_group(child: &mut Child) {
    let group = format!("-{}", child.id());
    Command::new("kill")
        .args(["-KILL", "--", &group])
        .status()
        .unwrap();
    child.wait().unwrap();
}

/// Normal teardown and panic unwinding must remove anonymous volumes too.
/// Each iteration owns a fresh database; no shared Docker resources change.
#[test]
fn normal_and_panicking_runs_remove_container_and_volume() {
    for panic_after_start in [false, true] {
        let mut owned = None;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let pg = Pg::start();
            let mounts = docker(&[
                "inspect",
                "-f",
                "{{range .Mounts}}{{.Name}} {{end}}",
                &pg.name,
            ]);
            let volumes: Vec<String> = mounts.split_whitespace().map(str::to_owned).collect();
            assert!(!volumes.is_empty(), "database has no volume to check");
            owned = Some((pg.name.clone(), volumes));
            assert!(!panic_after_start, "intentional teardown probe");
        }));
        assert_eq!(outcome.is_err(), panic_after_start);
        let (name, volumes) = owned.expect("database must have started");
        assert!(!exists("container", &name), "container {name} left behind");
        for volume in volumes {
            assert!(!exists("volume", &volume), "volume {volume} left behind");
        }
    }
}

/// Disarming waits for the helper to exit without deleting a live resource.
/// Repeated independent helpers must obey the same boundary.
#[test]
fn disarming_reapers_preserves_active_container() {
    let active = Pg::start();
    for _ in 0..3 {
        Reaper::arm(&active.name).disarm();
        assert_eq!(
            docker(&["inspect", "-f", "{{.State.Running}}", &active.name]).trim(),
            "true",
            "disarmed reaper removed an active container"
        );
    }
}

/// `sleep 600` in the test image, labelled like every test container, with
/// its reaper armed before `docker run`, so a kill at any later point leaves
/// nothing behind; returns its volumes so the caller can check they go with
/// it. As the `sleeper` child it announces the container and blocks right
/// after `docker run`, the earliest point a kill can leave one behind.
fn start_sleeper(name: &str) -> (Reaper, Vec<String>) {
    let reaper = Reaper::arm(name);
    docker(&[
        "run",
        "-d",
        "--name",
        name,
        "--label",
        "octipus-rust-test=1",
        common::IMAGE,
        "sleep",
        "600",
    ]);
    if std::env::var(CHILD_ENV).as_deref() == Ok("sleeper") {
        println!("{MARK}{name}");
        std::thread::sleep(Duration::from_mins(10));
    }
    let volumes = docker(&["inspect", "-f", "{{range .Mounts}}{{.Name}} {{end}}", name]);
    let volumes: Vec<String> = volumes.split_whitespace().map(str::to_owned).collect();
    assert!(!volumes.is_empty(), "{name} has no volume to check");
    (reaper, volumes)
}

/// A failed `docker rm` in teardown must not disarm the reaper: removal is
/// injected to fail (`false`), and the reaper still deletes the container
/// and its volume before `remove_with` returns, also with several owners
/// failing at once (concurrent gate runs, a loaded daemon). Another owner's
/// container next to them is untouched.
#[test]
fn failed_removal_falls_back_to_reaper() {
    let pid = std::process::id();
    let other = format!("octipus-rust-db-test-rmkeep-{pid}");
    let (other_reaper, other_volumes) = start_sleeper(&other);

    let owners: Vec<_> = (0..3)
        .map(|i| {
            std::thread::spawn(move || {
                let name = format!("octipus-rust-db-test-rmfail-{pid}-{i}");
                let (reaper, volumes) = start_sleeper(&name);
                assert!(!reaper.remove_with(&mut Command::new("false")));
                assert!(!exists("container", &name), "{name} left behind");
                for v in volumes {
                    assert!(!exists("volume", &v), "volume {v} of {name} left behind");
                }
            })
        })
        .collect();
    let results: Vec<_> = owners
        .into_iter()
        .map(std::thread::JoinHandle::join)
        .collect();

    let other_running = docker(&["inspect", "-f", "{{.State.Running}}", &other]);
    assert!(other_reaper.remove(), "removing {other} failed");
    for v in &other_volumes {
        assert!(!exists("volume", v), "volume {v} of {other} left behind");
    }
    assert_eq!(
        other_running.trim(),
        "true",
        "another owner's container was touched"
    );
    for r in results {
        if let Err(panic) = r {
            std::panic::resume_unwind(panic);
        }
    }
}

/// A fired reaper exits 0 only after its container is gone, and 0 for a
/// container that never existed (the kill-before-`docker run` race).
#[test]
fn fired_reaper_reports_removal() {
    let name = format!("octipus-rust-db-test-rmfire-{}", std::process::id());
    let (reaper, volumes) = start_sleeper(&name);
    let status = reaper.fire().expect("reaper did not exit");
    assert!(status.success(), "reaper for {name} exited {status}");
    assert!(!exists("container", &name), "{name} left behind");
    for v in volumes {
        assert!(!exists("volume", &v), "volume {v} of {name} left behind");
    }
    let status = Reaper::arm(&name).fire().expect("reaper did not exit");
    assert!(
        status.success(),
        "reaper for missing {name} exited {status}"
    );
}

/// A command that cannot start must take the same fallback path as exit 1.
#[test]
fn unspawnable_removal_falls_back_to_reaper() {
    let name = format!("octipus-rust-db-test-rmspawn-{}", std::process::id());
    let (reaper, volumes) = start_sleeper(&name);
    let scratch = tempfile::tempdir().unwrap();
    assert!(!reaper.remove_with(&mut Command::new(scratch.path().join("missing-command"))));
    assert!(!exists("container", &name), "{name} left behind");
    for volume in volumes {
        assert!(!exists("volume", &volume), "volume {volume} left behind");
    }
}

/// Isolate PATH in a child, so parallel real-Docker tests never see the fakes.
/// Exercise first success, transient failure, last allowed success, exhaustion,
/// and disarming. Fake sleep records backoff without a wall-clock dependency.
#[test]
fn reaper_retry_budget_and_exit_status() {
    for failures in [0, 1, 59, 60, -1] {
        let scratch = tempfile::tempdir().unwrap();
        for (name, script) in [
            (
                "docker",
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.calls"
i=0
while IFS= read -r line; do i=$((i + 1)); done < "$0.calls"
[ "$i" -gt "$OCTIPUS_REAPER_PROBE_FAILURES" ]
"#,
            ),
            (
                "sleep",
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.calls\"\n",
            ),
        ] {
            let path = scratch.path().join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut paths = vec![scratch.path().to_path_buf()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cancellation::reaper_retry_probe",
                "--ignored",
                "--nocapture",
            ])
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("OCTIPUS_REAPER_PROBE_FAILURES", failures.to_string())
            .env("OCTIPUS_REAPER_PROBE_DIR", scratch.path())
            .output()
            .unwrap();
        eprintln!("retry probe failures={failures}: {}", output.status);
        assert!(
            output.status.success(),
            "probe failures={failures}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
#[ignore = "isolated child of reaper_retry_budget_and_exit_status"]
fn reaper_retry_probe() {
    let Ok(failures) = std::env::var("OCTIPUS_REAPER_PROBE_FAILURES") else {
        return;
    };
    let failures: i32 = failures.parse().unwrap();
    let scratch = std::path::PathBuf::from(std::env::var_os("OCTIPUS_REAPER_PROBE_DIR").unwrap());
    let name = format!("octipus-reaper-probe-{}", std::process::id());
    let reaper = Reaper::arm(&name);
    if failures < 0 {
        reaper.disarm();
        assert!(!scratch.join("docker.calls").exists());
        assert!(!scratch.join("sleep.calls").exists());
        return;
    }
    let status = reaper.fire().expect("reaper did not exit");
    assert_eq!(status.code(), Some(i32::from(failures >= 60)));
    let calls = std::fs::read_to_string(scratch.join("docker.calls")).unwrap();
    let calls: Vec<_> = calls.lines().collect();
    assert_eq!(
        calls.len(),
        usize::try_from((failures + 1).min(60)).unwrap()
    );
    for call in calls {
        assert_eq!(call, format!("rm -f -v {name}"));
    }
    let sleeps = scratch.join("sleep.calls");
    if failures == 0 {
        assert!(!sleeps.exists());
    } else {
        let sleeps = std::fs::read_to_string(sleeps).unwrap();
        assert_eq!(
            sleeps.lines().count(),
            usize::try_from(failures.min(59)).unwrap()
        );
        assert!(sleeps.lines().all(|seconds| seconds == "2"));
    }
}

#[test]
fn killed_run_leaves_no_container() {
    let arena_before = arena_containers();
    let active = Pg::start();
    for kind in ["pg", "sleeper"] {
        kill_child_holding(kind);
    }
    assert_eq!(
        docker(&["inspect", "-f", "{{.State.Running}}", &active.name]).trim(),
        "true",
        "the other run's container was touched"
    );
    assert_eq!(arena_containers(), arena_before, "arena containers changed");
}

/// Starts `child_holds_container` of `kind`, SIGKILLs its process group once
/// its container exists and checks the container and its volumes go.
fn kill_child_holding(kind: &str) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cancellation::child_holds_container",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD_ENV, kind)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let name = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find_map(|l| l.strip_prefix(MARK).map(str::to_owned));
    let Some(name) = name else {
        kill_group(&mut child);
        panic!("{kind} child exited before starting its container");
    };
    let volumes = docker(&["inspect", "-f", "{{range .Mounts}}{{.Name}} {{end}}", &name]);
    let volumes: Vec<&str> = volumes.split_whitespace().collect();
    assert!(!volumes.is_empty(), "{name} has no volume to check");

    kill_group(&mut child);
    eprintln!("{kind} child killed; waiting for its reaper to remove {name}");

    wait_for_removal(&name, &volumes);
}

fn wait_for_removal(name: &str, volumes: &[&str]) {
    // Above the reaper's retry budget (60 tries, 2 s apart): concurrent gate
    // runs stall the daemon well past 30 s.
    let deadline = Instant::now() + Duration::from_mins(4);
    // Container removal can become visible before its volume removal finishes.
    // Wait for both within the same deadline; neither resource may leak.
    while exists("container", name) || volumes.iter().any(|v| exists("volume", v)) {
        assert!(
            Instant::now() < deadline,
            "{name} or its volumes still exist 4 min after its run was killed"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Docker can stop listing a container before its anonymous volume disappears.
/// Isolate a fake Docker in a child so real-Docker tests keep their own PATH.
#[test]
fn container_disappearance_does_not_skip_volume_cleanup() {
    let scratch = tempfile::tempdir().unwrap();
    let docker = scratch.path().join("docker");
    std::fs::write(
        &docker,
        r#"#!/bin/sh
case "$1:$2:$3" in
  container:inspect:fixture-container) exit 1 ;;
  volume:inspect:fixture-volume)
    [ -e "$0.seen" ] && exit 1
    : > "$0.seen"
    exit 0 ;;
  *) exit 42 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut paths = vec![scratch.path().to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cancellation::delayed_volume_cleanup_probe",
            "--ignored",
            "--nocapture",
        ])
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("OCTIPUS_DELAYED_VOLUME_PROBE", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(docker.with_file_name("docker.seen").exists());
}

#[test]
#[ignore = "isolated child of container_disappearance_does_not_skip_volume_cleanup"]
fn delayed_volume_cleanup_probe() {
    match std::env::var("OCTIPUS_DELAYED_VOLUME_PROBE").as_deref() {
        Ok("1") => wait_for_removal("fixture-container", &["fixture-volume"]),
        Ok("container-only") => wait_for_removal("fixture-container", &[]),
        Ok("multiple-volumes") => {
            wait_for_removal("fixture-container", &["already-gone", "late-volume"]);
        }
        _ => {}
    }
}

/// A missing first volume must not hide a later live volume. Containers with
/// no anonymous volumes must still be awaited. Fake Docker advances on probes,
/// so neither case depends on daemon timing or shared process environment.
#[test]
fn cleanup_waits_for_container_and_every_anonymous_volume() {
    for mode in ["container-only", "multiple-volumes"] {
        let scratch = tempfile::tempdir().unwrap();
        let docker = scratch.path().join("docker");
        std::fs::write(
            &docker,
            r#"#!/bin/sh
case "$1:$2:$3" in
  container:inspect:fixture-container)
    [ "$OCTIPUS_DELAYED_VOLUME_PROBE" = container-only ] || exit 1 ;;
  volume:inspect:already-gone) exit 1 ;;
  volume:inspect:late-volume) ;;
  *) exit 42 ;;
esac
[ -e "$0.seen" ] && exit 1
: > "$0.seen"
exit 0
"#,
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut paths = vec![scratch.path().to_path_buf()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cancellation::delayed_volume_cleanup_probe",
                "--ignored",
                "--nocapture",
            ])
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("OCTIPUS_DELAYED_VOLUME_PROBE", mode)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{mode}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(docker.with_file_name("docker.seen").exists(), "{mode}");
    }
}

#[test]
fn detached_gate_survives_caller() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/gate-run.sh");
    let runs = tempfile::tempdir().unwrap();
    // The caller: starts the gate, then "waits" until the orchestration
    // timeout kills its process group.
    let mut caller = Command::new("sh")
        .arg("-c")
        .arg(r#""$0" start -- sh -c 'sleep 2; echo gate-out; exit 7' && sleep 600"#)
        .arg(&script)
        .env("OCTIPUS_GATE_RUNS_DIR", runs.path())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut id = String::new();
    BufReader::new(caller.stdout.take().unwrap())
        .read_line(&mut id)
        .unwrap();
    let dir = runs.path().join(id.trim());
    assert!(dir.is_dir(), "no run directory for id {id:?}");
    kill_group(&mut caller);
    assert!(!dir.join("exit").exists(), "gate finished before the kill");

    // The run's docker cleanup alone took 10-17 s at load average ~80.
    let deadline = Instant::now() + Duration::from_mins(2);
    while !dir.join("exit").exists() {
        assert!(Instant::now() < deadline, "no exit status after 120 s");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("exit")).unwrap().trim(),
        "7"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("log")).unwrap().trim(),
        "gate-out"
    );
}

const FIXTURES_ENV: &str = "OCTIPUS_CANCELLATION_FIXTURES";

/// Runs only as the child of `killed_run_leaves_no_network_or_process_group`:
/// a `PublicNet`-style network and a Node-style process group with its work
/// directory, each with its reaper armed, held until the child is killed.
#[test]
#[ignore = "helper process of killed_run_leaves_no_network_or_process_group"]
fn child_holds_fixtures() {
    if std::env::var(FIXTURES_ENV).is_err() {
        return;
    }
    let net = format!("octipus-rust-db-test-net-{}", std::process::id());
    let net_reaper = Reaper::arm_network(&net);
    let mut create = vec!["network", "create", "--label", "octipus-rust-test=1"];
    let lane = std::env::var("OCTIPUS_LANE_ID").map(|l| format!("octipus.lane={l}"));
    if let Ok(lane) = &lane {
        create.extend(["--label", lane]);
    }
    create.push(&net);
    docker(&create);
    let work = tempfile::tempdir().unwrap().keep();
    let mut peer = Command::new("sleep")
        .arg("600")
        .current_dir(&work)
        .process_group(0)
        .spawn()
        .unwrap();
    let peer_reaper = Reaper::arm_process_group(peer.id(), &work);
    println!("{MARK}{net} {} {}", peer.id(), work.display());
    std::thread::sleep(Duration::from_mins(10));
    let _ = peer.kill();
    let _ = peer.wait();
    drop((net_reaper, peer_reaper));
}

/// KI #63: a test killed while it holds a Node peer (own process group) and a
/// `PublicNet` network leaves neither behind, nor the peer's work directory.
#[test]
fn killed_run_leaves_no_network_or_process_group() {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cancellation::child_holds_fixtures",
            "--ignored",
            "--nocapture",
        ])
        .env(FIXTURES_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let mark = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find_map(|l| l.strip_prefix(MARK).map(str::to_owned));
    let Some(mark) = mark else {
        kill_group(&mut child);
        panic!("fixtures child exited before announcing its fixtures");
    };
    let [net, pid, work] = mark.splitn(3, ' ').collect::<Vec<_>>()[..] else {
        panic!("bad mark {mark}");
    };
    // A zombie has exited; it only waits for whoever inherited it to reap it
    // (on CI runners a subreaper that may not, so /proc/<pid> lingers).
    let alive = || {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            s.rsplit_once(") ")
                .is_some_and(|(_, rest)| !rest.starts_with('Z'))
        })
    };
    assert!(exists("network", net) && alive() && Path::new(work).exists());

    kill_group(&mut child);
    let deadline = Instant::now() + Duration::from_mins(4);
    while exists("network", net) || alive() || Path::new(work).exists() {
        assert!(
            Instant::now() < deadline,
            "4 min after the kill: network {net} {}, peer {pid} {}, work dir {}",
            exists("network", net),
            alive(),
            Path::new(work).exists()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}
