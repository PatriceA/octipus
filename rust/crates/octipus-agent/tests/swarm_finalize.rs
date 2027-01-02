//! An agent that answers while children it started are pending: its run waits
//! for them, gives their results to the model and stops what is left over.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::fake_provider;
use fake_provider::FakeProvider;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octipus_agent::agent_manager::{AgentHandle, AgentManager, SpawnOptions};
use octipus_agent::swarm::{
    ChildKind, ChildResult, ChildStatus, DetachedChildren, LevelDefaults, PendingInfo, SwarmNode,
};
use octipus_agent::{Agent, AgentError, LoopConfig, RunEnd, Tool};
use octipus_models::{Message, Provider, ToolSpec};
use serde_json::{Value, json};

const FINDINGS: &str = "Lighthouse Norderney opens Tuesday, admission seventeen euros, stairs closed during storms, telephone bookings required";
const MERGE: &str = "^\\[SYSTEM\\] 1 detached subagent";

struct Setup {
    fake: FakeProvider,
    agent: Agent<Provider>,
    handle: Arc<AgentHandle>,
    children: Arc<DetachedChildren>,
    _manager: AgentManager,
}

async fn setup(rules: Value, max_iterations: usize) -> Setup {
    let fake = FakeProvider::start(json!({ "rules": rules })).await;
    let manager = AgentManager::new(4);
    let handle = manager.spawn(SpawnOptions::default()).unwrap();
    let node = SwarmNode::root(handle.id(), "general", &LevelDefaults::default());
    let children = Arc::new(DetachedChildren::new(node));
    let (own, id) = (Arc::clone(&children), handle.id());
    assert!(manager.set_children(Arc::new(move |of| (of == id).then(|| Arc::clone(&own)))));
    let config = LoopConfig {
        model: "fake-model".into(),
        max_iterations,
        context_window: 100_000,
        max_token_budget: 0,
        tool_output_soft_cap: 10,
        retry_backoff: Duration::from_millis(1),
    };
    // `spawn` starts a child of `working`.
    let own = Arc::clone(&children);
    let spec = ToolSpec {
        name: "spawn".into(),
        description: "start a helper".into(),
        parameters: json!({ "type": "object", "properties": {} }),
        strict: false,
    };
    let spawn = Tool::new(spec, move |_| {
        working(&own);
        async { Ok("started".to_owned()) }
    });
    let agent =
        Agent::new(fake.provider(), config, "sys", vec![spawn]).with_handle(Arc::clone(&handle));
    handle.start();
    Setup {
        fake,
        agent,
        handle,
        children,
        _manager: manager,
    }
}

fn result(status: ChildStatus, output: Option<&str>) -> ChildResult {
    let (kind, output) = (ChildKind::Agent, output.map(str::to_owned));
    ChildResult::new("c1".into(), kind, status, output, 10, None)
}

/// A child that reports `FINDINGS` after a while.
fn working(children: &DetachedChildren) {
    let run = async {
        tokio::time::sleep(Duration::from_millis(80)).await;
        result(ChildStatus::Ok, Some(FINDINGS))
    };
    children
        .detach("c1", PendingInfo::default(), 6, run)
        .unwrap();
}

/// A child that never ends by itself; the flag tells when it is gone.
fn endless(children: &DetachedChildren) -> Arc<AtomicBool> {
    struct Gone(Arc<AtomicBool>);
    impl Drop for Gone {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let gone = Arc::new(AtomicBool::new(false));
    let guard = Gone(Arc::clone(&gone));
    let run = async move {
        let _guard = guard;
        std::future::pending().await
    };
    children
        .detach("c1", PendingInfo::default(), 6, run)
        .unwrap();
    gone
}

#[tokio::test]
async fn an_answer_waits_for_pending_children_and_merges_them() {
    let merged = format!("Summary: {FINDINGS}.");
    let rules = json!([
        { "match": { "lastUser": MERGE }, "reply": { "text": merged } },
        { "match": { "lastUser": "^go$" }, "reply": { "text": "I started a helper." } },
    ]);
    let mut s = setup(rules, 5).await;
    working(&s.children);
    let out = s.agent.run("go").await.unwrap();
    assert_eq!(
        (out.text, out.end, out.iterations),
        (merged, RunEnd::Answered, 2)
    );
    assert_eq!(s.children.count(), 0);
    let told = s
        .agent
        .messages()
        .iter()
        .any(|m| m.content.contains(FINDINGS));
    assert!(told, "the model got the child's result");
    // The run is over: a late message starts a turn of its own.
    assert!(s.agent.steering().steer(Message::user("late")).is_none());
    assert_eq!(s.fake.finish().len(), 2);
}

#[tokio::test]
async fn results_survive_an_answer_without_them_and_a_failed_merge() {
    // The model only says that it has them.
    let rules = json!([
        { "match": { "lastUser": MERGE }, "reply": { "text": "All done!" } },
        { "match": { "lastUser": "^go$" }, "reply": { "text": "Wait." } },
    ]);
    let mut s = setup(rules, 5).await;
    working(&s.children);
    let out = s.agent.run("go").await.unwrap();
    assert!(out.text.starts_with("All done!"), "{}", out.text);
    assert!(out.text.ends_with(FINDINGS), "{}", out.text);

    // The model cannot be reached for the merge. A long answer from before
    // the results does not stand in for them.
    let plan = "Wait. ".repeat(150);
    let rules = json!([
        { "match": { "lastUser": MERGE }, "reply": { "status": 400, "error": "no" } },
        { "match": { "lastUser": "^go$" }, "reply": { "text": plan } },
    ]);
    let mut s = setup(rules, 5).await;
    working(&s.children);
    let out = s.agent.run("go").await.unwrap();
    assert!(out.text.starts_with("Wait."), "{}", out.text);
    assert!(out.text.ends_with(FINDINGS), "{}", out.text);

    // The iterations are spent before the merge.
    let rules = json!([
        { "match": { "lastUser": "^\\[SYSTEM\\] You have reached" }, "reply": { "text": FINDINGS } },
        { "match": { "lastUser": "^go$" }, "reply": { "text": "Wait." } },
    ]);
    let mut s = setup(rules, 1).await;
    working(&s.children);
    let out = s.agent.run("go").await.unwrap();
    assert_eq!((&*out.text, out.end), (FINDINGS, RunEnd::IterationLimit));
}

#[tokio::test]
async fn children_that_the_merging_answer_starts_are_collected_too() {
    let second = "Second pass: every booking hotline confirmed the seventeen euros";
    let rules = json!([
        { "match": { "lastUser": "^\\[SYSTEM\\] You have reached" }, "reply": { "text": "Enough." } },
        { "match": { "lastUser": MERGE, "afterTool": true }, "reply": { "text": "Wait again." } },
        { "match": { "lastUser": MERGE }, "reply": { "toolCalls": [{ "name": "spawn", "arguments": {} }] } },
        { "match": { "lastUser": "^go$" }, "reply": { "text": "Wait." } },
    ]);
    let mut s = setup(rules, 3).await;
    let run = async move { result(ChildStatus::Ok, Some(second)) };
    s.children
        .detach("c0", PendingInfo::default(), 6, run)
        .unwrap();
    let out = s.agent.run("go").await.unwrap();
    assert!(out.text.contains(second), "{}", out.text);
    assert!(out.text.contains(FINDINGS), "{}", out.text);
    assert_eq!(s.children.count(), 0);
}

#[tokio::test]
async fn guidance_during_the_wait_is_read_and_the_child_still_collected() {
    let rules = json!([
        { "match": { "lastUser": MERGE }, "reply": { "text": FINDINGS } },
        { "match": { "lastUser": "^hurry$" }, "reply": { "text": "Still waiting." } },
        { "match": { "lastUser": "^go$" }, "reply": { "text": "Wait." } },
    ]);
    let mut s = setup(rules, 5).await;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let run = async move {
        rx.await.unwrap();
        result(ChildStatus::Ok, Some(FINDINGS))
    };
    s.children
        .detach("c1", PendingInfo::default(), 6, run)
        .unwrap();
    let (steering, handle) = (s.agent.steering(), Arc::clone(&s.handle));
    let said = Arc::new(Mutex::new(Vec::new()));
    let keep = Arc::clone(&said);
    s.agent = s.agent.with_prose_sink(Arc::new(move |_, text| {
        keep.lock().unwrap().push(text);
        Box::pin(async {})
    }));
    let owner = async {
        while handle.activity().blocked_since.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(steering.steer(Message::user("hurry")).is_some());
        // The message was read while the child still works.
        while handle.iteration() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tx.send(()).unwrap();
    };
    let (out, ()) = tokio::join!(s.agent.run("go"), owner);
    assert_eq!(out.unwrap().text, FINDINGS);
    // The answer that the message overtook is handed on; the merged one covers
    // the reply to the message.
    assert_eq!(*said.lock().unwrap(), ["Wait."]);
    assert_eq!(s.children.count(), 0);
}

/// A message that arrives while the model answers: the model answers again, and
/// what it had written is handed on instead of lost.
#[tokio::test]
async fn an_answer_overtaken_by_a_message_is_handed_on() {
    let rules = json!([
        { "match": { "lastUser": "^also Paris$" }, "reply": { "text": "Both." } },
        { "match": { "lastUser": "^go$" }, "reply": { "text": "Berlin." } },
    ]);
    let s = setup(rules, 5).await;
    let (steering, said) = (s.agent.steering(), Arc::new(Mutex::new(Vec::new())));
    let keep = Arc::clone(&said);
    // Awaited between a reply and the look for new messages.
    let late =
        move |call: octipus_agent::ModelCall| -> futures_util::future::BoxFuture<'static, ()> {
            if call.iteration == 1 {
                assert!(steering.steer(Message::user("also Paris")).is_some());
            }
            Box::pin(async {})
        };
    let mut agent = s
        .agent
        .with_usage_sink(Arc::new(late))
        .with_prose_sink(Arc::new(move |_, text| {
            keep.lock().unwrap().push(text);
            Box::pin(async {})
        }));
    assert_eq!(agent.run("go").await.unwrap().text, "Both.");
    assert_eq!(*said.lock().unwrap(), ["Berlin."]);
}

#[tokio::test(start_paused = true)]
async fn children_stop_with_their_parent() {
    // Stopped while it waits for its child.
    let rules = json!([{ "match": {}, "reply": { "text": "Wait." } }]);
    let mut s = setup(rules, 5).await;
    let gone = endless(&s.children);
    let handle = Arc::clone(&s.handle);
    let stop = async {
        while handle.activity().blocked_since.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.stop("user_stop");
    };
    let (out, ()) = tokio::join!(s.agent.run("go"), stop);
    assert!(matches!(out, Err(AgentError::Stopped)), "{out:?}");
    assert_eq!(s.children.count(), 0);
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert!(gone.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_child_ends_itself_and_later_ones_can_start() {
    use octipus_agent::swarm::{ChildError, SpawnRequest, spawn_child};
    let levels = LevelDefaults::default();
    let root = SwarmNode::root("p", "general", &levels);
    let request = |id: &str| SpawnRequest {
        id: id.into(),
        role: "research".into(),
        task_brief: format!("look at {id}"),
    };
    let children = DetachedChildren::new(Arc::clone(&root));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (node, brief) = (Arc::clone(&root), request("one"));
    children
        .detach("one", PendingInfo::default(), 6, async move {
            let run = |_node| async { std::future::pending::<Result<String, ChildError>>().await };
            let r = spawn_child(&node, brief, &levels, run).await;
            tx.send(r.status).unwrap();
            r
        })
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    children.cancel_all("test");
    assert_eq!(rx.await.unwrap(), ChildStatus::Cancelled);
    assert!(!root.is_cancelled());
    let run = |_node| async { Ok("done".to_owned()) };
    let later = spawn_child(&root, request("two"), &levels, run).await;
    assert_eq!(later.status, ChildStatus::Ok);
}
