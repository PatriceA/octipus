//! Schedules and restarts (docs/plans/heavy-testing.md, step 1, flow 8): one
//! that repeats goes on after a restart, one that was due while the server was
//! down runs once, and the settings, the sign-in and the chats are still there.

use crate::browser::{COMPOSER, Tab, env, sign_in};
use crate::pipelines::{TIER, prompt_tier};
use serde_json::Value;
use std::process::Command;
use std::time::{Duration, Instant};

/// `stop` or `start` the server under test.
async fn server(what: &str) {
    println!("server {what}");
    let script = env("OCTIPUS_LIVE_SERVER");
    let done = Command::new("bash").args([&script, what]).status();
    assert!(done.unwrap().success(), "server {what}");
    if what == "start" {
        let url = env("OCTIPUS_LIVE_URL");
        let port = url.rsplit(':').next().unwrap().to_owned();
        let end = Instant::now() + Duration::from_secs(120);
        while !healthy(&port) {
            assert!(Instant::now() < end, "the server did not come back");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

fn healthy(port: &str) -> bool {
    let url = format!("http://127.0.0.1:{port}/health");
    let ask = Command::new("curl")
        .args(["-fsS", "-m", "2", "-o", "/dev/null", &url])
        .output();
    ask.is_ok_and(|a| a.status.success())
}

/// Fill in a new schedule up to its times.
async fn new_schedule(tab: &Tab, name: &str, prompt: &str) {
    tab.open("/hooks").await;
    tab.click("button", "New Automation").await;
    tab.fill("input[placeholder='e.g., GitHub PR Review']", name)
        .await;
    tab.pick("select:has(option[value=schedule])", "schedule")
        .await;
    tab.fill(
        "textarea[placeholder^='Review the changes in this PR']",
        prompt,
    )
    .await;
}

/// Choose the whole minute after the next one in the form.
async fn in_two_minutes(tab: &Tab) -> Instant {
    let set = "(type, at) => {
        const p = (n) => String(n).padStart(2, '0');
        const d = new Date(at);
        const field = document.querySelector(`input[type=${type}]`);
        const value = type === 'date' ? `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}` : `${p(d.getHours())}:${p(d.getMinutes())}`;
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(field, value);
        field.dispatchEvent(new Event('input', { bubbles: true }));
        return value;
    }";
    let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
    let due = Duration::from_secs((now.as_secs() / 60 + 2) * 60);
    for kind in ["date", "time"] {
        let call = format!("({set})('{kind}', {})", due.as_millis());
        tab.page.evaluate(call).await.unwrap();
    }
    Instant::now() + due.saturating_sub(now)
}

/// How often the schedule ran, and whether every run went well.
async fn runs(tab: &Tab, name: &str) -> (usize, bool) {
    let (status, body) = tab.ask("/api/hooks/executions/all?limit=100", "").await;
    assert_eq!(status, 200, "{body}");
    let all: Value = serde_json::from_str(&body).unwrap();
    let all = all["executions"].as_array().unwrap().clone();
    let own: Vec<_> = all.iter().filter(|e| e["hookName"] == name).collect();
    (own.len(), own.iter().all(|e| e["status"] == "success"))
}

/// Wait up to two and a half minutes for more than `before` runs.
async fn runs_again(tab: &Tab, name: &str, before: usize) -> usize {
    let end = Instant::now() + Duration::from_secs(150);
    loop {
        let (count, well) = runs(tab, name).await;
        if count > before && well {
            return count;
        }
        if Instant::now() > end {
            let (_, hooks) = tab.ask("/api/hooks", "").await;
            panic!(
                "{name}: {count} runs, all well: {well}
{hooks}"
            );
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

const WATCH: &str = "Harbour watch";
const BELL: &str = "Harbour bell";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn schedules_and_settings_survive_a_restart() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    tab.fill(COMPOSER, "Look at the harbour first").await;
    tab.click("button[title='Send message']", "").await;
    tab.wait("p", "All ships are in.").await;
    let chat = tab.address().await;
    prompt_tier(&tab, "full").await;

    new_schedule(&tab, WATCH, "Look at the harbour").await;
    tab.click("button", "Cron").await;
    let cron = "input[placeholder='* * * * *']";
    tab.fill(cron, "* * * * *").await;
    tab.wait("span", "Every hour at :00").await;
    tab.replace(cron, "*/1 * * * *").await;
    tab.wait("span", "Every 1 minutes").await;
    tab.click("button", "Create Task").await;
    tab.wait("tr", WATCH).await;
    let before = runs_again(&tab, WATCH, 0).await;

    new_schedule(&tab, BELL, "Ring the harbour bell").await;
    tab.click("button", "Date & Time").await;
    let due = in_two_minutes(&tab).await;
    tab.click("button", "Create Task").await;
    tab.wait("tr", BELL).await;
    assert_eq!(runs(&tab, BELL).await.0, 0);

    // Down while the bell is due.
    server("stop").await;
    tokio::time::sleep(due.saturating_duration_since(Instant::now())).await;
    server("start").await;
    assert_eq!(runs_again(&tab, BELL, 0).await, 1);
    let now = runs_again(&tab, WATCH, before).await;

    // A second restart, and the bell stays silent.
    server("stop").await;
    server("start").await;
    runs_again(&tab, WATCH, now).await;
    assert_eq!(runs(&tab, BELL).await, (1, true));

    // Without signing in again.
    tab.open(&chat).await;
    tab.wait("p", "Look at the harbour first").await;
    tab.open("/settings?tab=configuration").await;
    tab.wait(TIER, "").await;
    assert_eq!(tab.value(TIER).await, "full");
    prompt_tier(&tab, "auto").await;

    // Paused, it no longer runs; deleted, it is gone.
    tab.open("/hooks").await;
    tab.click("button", "Scheduled Tasks").await;
    tab.click("tr button", &format!("Pause {WATCH}")).await;
    tab.wait("tr button", &format!("Resume {WATCH}")).await;
    // One that was just starting is let through.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (paused, _) = runs(&tab, WATCH).await;
    tokio::time::sleep(Duration::from_secs(75)).await;
    assert_eq!(runs(&tab, WATCH).await.0, paused, "it ran although paused");
    for name in [WATCH, BELL] {
        tab.click("tr button", &format!("Delete {name}")).await;
        tab.gone("tr", name).await;
    }
    tab.reload().await;
    tab.wait("tr", "Daily Briefing").await;
    tab.gone("tr", "Harbour").await;
    tab.assert_no_errors();
}
