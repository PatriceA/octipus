//! The grouping rules that need no database; the rest is in
//! `tests/companion_threads.rs`.
#![allow(clippy::unwrap_used)]

use super::*;

fn run(status: &str, started: i64, ended: Option<i64>) -> Run {
    Run {
        status: status.into(),
        started,
        ended,
    }
}

fn work(live: bool, run: impl Into<Option<Run>>, pipeline: impl Into<Option<Run>>) -> Work {
    Work {
        session_id: "s".into(),
        session: "active".into(),
        live,
        run: run.into(),
        pipeline: pipeline.into(),
        ..Work::default()
    }
    .settle()
}

fn goal(state: &str) -> GoalFacts<'_> {
    GoalFacts {
        kind: "goal",
        state,
        reviewed: 0,
        actions: &[],
        dropped: None,
    }
}

#[test]
fn a_live_worker_outranks_an_old_failure_but_not_a_question() {
    let mut w = work(true, run("failed", 1, Some(2)), None);
    w.current_step = Some("Write the test".into());
    let placed = place(None, std::slice::from_ref(&w));
    assert_eq!(
        (placed.group, placed.text.as_str()),
        (Group::Working, "Write the test")
    );
    w.pending = true;
    assert_eq!(place(None, &[w]).group, Group::NeedsYou);
}

#[test]
fn newer_work_replaces_ended_work_of_the_same_session() {
    let failed = || run("failed", 1, Some(5));
    // A run after the failed pipeline, and one that started before it ended.
    let after = work(false, run("completed", 6, Some(7)), failed());
    assert_eq!(place(None, &[after]).group, Group::Idle);
    let before = work(false, run("completed", 4, Some(7)), failed());
    assert_eq!(place(None, &[before]).group, Group::NeedsYou);
    // The same the other way round.
    let restarted = work(false, failed(), run("running", 6, None));
    assert_eq!(place(None, &[restarted]).group, Group::Working);
}

#[test]
fn a_paused_session_with_a_waiting_turn_is_queued_first() {
    let mut w = work(false, None, None);
    w.session = "paused".into();
    assert_eq!(place(Some(&goal("active")), &[w]).group, Group::Paused);
    let mut w = work(false, None, None);
    (w.session, w.waiting) = ("paused".into(), true);
    let placed = place(Some(&goal("active")), &[w]);
    assert_eq!((placed.group, placed.queued), (Group::Working, true));
}
