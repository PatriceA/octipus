//! Cancellation and isolation guarantees shared by root turns and compaction.
use std::future::{pending, ready};

use futures_util::poll;
use octipus_agent::session_compaction::with_session_conversation;
use uuid::Uuid;

#[tokio::test]
async fn same_session_waits_and_cancelling_the_holder_releases_it() {
    let session = Uuid::new_v4().to_string();
    let mut holder = Box::pin(with_session_conversation(&session, pending::<()>()));
    assert!(poll!(holder.as_mut()).is_pending());

    let entered = std::cell::Cell::new(false);
    let mut waiter = std::pin::pin!(with_session_conversation(&session, async {
        entered.set(true);
        42
    }));
    assert!(poll!(waiter.as_mut()).is_pending());
    assert!(!entered.get(), "a queued turn must not read the session");

    drop(holder);
    assert_eq!(poll!(waiter.as_mut()), std::task::Poll::Ready(42));
    assert!(entered.get());
    assert_eq!(with_session_conversation(&session, ready(43)).await, 43);
}

#[tokio::test]
async fn a_held_session_does_not_block_another_session() {
    let held = Uuid::new_v4().to_string();
    let independent = Uuid::new_v4().to_string();
    let mut holder = Box::pin(with_session_conversation(&held, pending::<()>()));
    assert!(poll!(holder.as_mut()).is_pending());

    let mut other = std::pin::pin!(with_session_conversation(
        &independent,
        ready("independent"),
    ));
    assert_eq!(poll!(other.as_mut()), std::task::Poll::Ready("independent"));
    assert!(poll!(holder.as_mut()).is_pending());
    drop(holder);
    with_session_conversation(&held, ready(())).await;
}

#[tokio::test]
async fn cancelling_a_queued_turn_and_returning_an_error_preserve_progress() {
    let session = Uuid::new_v4().to_string();
    let (release, result) = tokio::sync::oneshot::channel::<Result<(), &str>>();
    let mut holder = Box::pin(with_session_conversation(&session, async {
        result.await.unwrap()
    }));
    assert!(poll!(holder.as_mut()).is_pending());

    let mut cancelled = Box::pin(with_session_conversation(&session, async {
        panic!("cancelled queued turn must never execute");
    }));
    assert!(poll!(cancelled.as_mut()).is_pending());
    drop(cancelled);

    let mut survivor = std::pin::pin!(with_session_conversation(&session, ready("survived")));
    assert!(poll!(survivor.as_mut()).is_pending());
    release.send(Err("summary provider failed")).unwrap();
    assert_eq!(holder.await, Err("summary provider failed"));
    assert_eq!(poll!(survivor.as_mut()), std::task::Poll::Ready("survived"));
    with_session_conversation(&session, ready(())).await;
}
