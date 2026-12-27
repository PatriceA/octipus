//! A pipeline from start to finish (docs/plans/heavy-testing.md, step 1,
//! flow 7): made in the editor, started from the chat, and waiting for a
//! person before its last step, which runs once approved and never when stopped.

use crate::browser::{COMPOSER, Tab, env, sign_in};
use serde_json::Value;

/// The banner's question, on every page.
const BANNER: (&str, &str) = ("p", "Pipeline \"Report of the day\"");

/// Add a step in the editor, where the new one opens.
async fn add_step(tab: &Tab, name: &str, prompt: &str) {
    tab.click("button", "Add Step").await;
    tab.fill("input[placeholder='e.g. Analyze Code']", name)
        .await;
    tab.fill("textarea[placeholder^='Use {{description}}']", prompt)
        .await;
}

/// The setting for the size of prompt and tool set.
pub const TIER: &str = "[id='setting-agent.promptTier']";

/// Small models get no pipelines, and the scripted one names no size:
/// `full` offers them to any model.
pub async fn prompt_tier(tab: &Tab, tier: &str) {
    tab.open("/settings?tab=configuration").await;
    tab.pick(TIER, tier).await;
    tab.press("Enter").await;
    // A tick in place of the disk: the server has it.
    tab.wait(
        "div:has(> [id='setting-agent.promptTier']) + div .text-tertiary",
        "",
    )
    .await;
}

/// Ask something in a new chat, then open what the chat can become.
async fn turn_into(tab: &Tab) {
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    tab.fill(COMPOSER, "Arrivals on Monday, please").await;
    tab.click("button[title='Send message']", "").await;
    tab.wait("p", "I can report on them.").await;
    tab.click("button[aria-label='Session tools']", "").await;
    tab.click("dialog button", "Turn into…").await;
    tab.wait("dialog label", "Goal").await;
}

/// Turn a new chat into a run of the pipeline and wait until it asks.
async fn start(tab: &Tab) {
    turn_into(tab).await;
    tab.click("dialog label", "Pipeline").await;
    tab.pick("dialog select", "Harbour report").await;
    tab.click("dialog button", "Start in this chat").await;
    tab.wait("p", "The report is under way.").await;
    tab.wait(BANNER.0, BANNER.1).await;
}

/// The page of the newest run, by way of Mission control, which tells
/// what `needs` the user.
async fn open_run(tab: &Tab, needs: &str) {
    tab.open("/agents").await;
    tab.wait("main", needs).await;
    // The newest is the first in the list.
    let run = "a[href^='/pipelines?pipeline=']";
    let newest = format!("li:not(li:has({run}) ~ li) {run}");
    tab.click(&newest, "Pipeline run").await;
    tab.wait("h1", "Report of the day").await;
}

/// The run's status and, for each step, its status and what it answered.
async fn run(tab: &Tab) -> (String, Vec<(String, String)>) {
    let script = "() => new URLSearchParams(location.search).get('pipeline')";
    let id = tab.page.evaluate_function(script).await.unwrap();
    let id: String = id.into_value().unwrap();
    let (status, body) = tab.ask(&format!("/api/pipelines/{id}"), "").await;
    assert_eq!(status, 200, "{body}");
    let run: Value = serde_json::from_str(&body).unwrap();
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let steps = run["nodes"].as_array().unwrap().iter();
    (
        text(&run["pipeline"]["status"]),
        steps
            .map(|n| (text(&n["status"]), text(&n["output"])))
            .collect(),
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_pipeline_waits_for_approval_before_its_last_step() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.open("/pipelines").await;
    tab.click("button", "New Template").await;
    tab.fill(
        "input[placeholder='e.g. Code Review Pipeline']",
        "Harbour report",
    )
    .await;
    add_step(&tab, "Count", "Count the ships for: {{description}}").await;
    add_step(&tab, "Publish", "Publish this: {{previousOutput}}").await;
    tab.click("label", "Require approval before running").await;
    tab.click("button", "Create").await;
    tab.wait("h3", "Harbour report").await;
    tab.reload().await;
    tab.wait("h3", "Harbour report").await;

    // The model counts as small: its chats cannot become a pipeline.
    turn_into(&tab).await;
    tab.gone("dialog label", "Pipeline").await;
    prompt_tier(&tab, "full").await;
    let done = |text: &str| ("completed".to_owned(), text.to_owned());
    let waiting = "awaiting_approval";
    start(&tab).await;
    open_run(&tab, "Approvals waiting in chat").await;
    for _ in 0..2 {
        tab.wait("main", "awaiting approval").await;
        let (status, steps) = run(&tab).await;
        assert_eq!(status, waiting);
        assert_eq!(steps[0], done("Three ships arrived."));
        assert_eq!(steps[1].1, "", "the last step ran without approval");
        tab.reload().await;
    }
    tab.click("button", "Approve").await;
    tab.gone(BANNER.0, BANNER.1).await;
    for _ in 0..2 {
        tab.wait("main", "completed").await;
        let (status, steps) = run(&tab).await;
        assert_eq!(status, "completed");
        assert_eq!(steps[0], done("Three ships arrived."));
        assert_eq!(steps[1], done("Published for the harbour master."));
        tab.reload().await;
    }

    // Stopped instead: the last step never runs, and the run can be resumed.
    start(&tab).await;
    tab.click("button", "Stop Pipeline").await;
    tab.gone(BANNER.0, BANNER.1).await;
    open_run(&tab, "No approvals waiting").await;
    for _ in 0..2 {
        tab.wait("main", "Stopped by user at stage: Publish").await;
        let (status, steps) = run(&tab).await;
        assert_eq!(status, "paused");
        assert_eq!(steps[1].1, "", "the last step ran although stopped");
        tab.reload().await;
    }
    // The tests after this one share the server.
    prompt_tier(&tab, "auto").await;
    tab.assert_no_errors();
}
