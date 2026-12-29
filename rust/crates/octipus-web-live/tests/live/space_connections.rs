//! The guide of docs/PROJECT-CONNECTIONS.md with the practice server: connect
//! it to a space, release a tool, and let the agent read with it.

use crate::browser::{COMPOSER, Tab, env, sign_in};

const PICKER: &str = "button[aria-keyshortcuts*='Shift+O']";
const SPACE: &str = "Greenhouse";
const HERE: &str = "section[aria-label=Connections]";

/// Where the practice server keeps its entries: a folder that Octipus also has
/// when it runs in the image, whose files go with its container. Without an
/// image the file is on this machine and goes with the test.
struct Entries(String);

impl Entries {
    fn new() -> Self {
        let id = std::process::id();
        Self(format!("/tmp/octipus-live-plants-{id}.json"))
    }
}

impl Drop for Entries {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn ask(tab: &Tab, answer: &str) {
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    tab.fill(COMPOSER, "Which plants do we have?").await;
    tab.click("button[title='Send message']", "").await;
    tab.wait("p", answer).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn the_agent_reads_with_a_released_tool_of_a_connection() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.click(PICKER, "").await;
    tab.click("button", "new shared space").await;
    tab.fill("#new-space-name", SPACE).await;
    tab.click("button", "create space").await;
    tab.wait(PICKER, SPACE).await;
    tab.click(PICKER, "").await;
    tab.click(&format!("button[aria-label='Settings for {SPACE}']"), "")
        .await;

    let here = |css: &str| format!("{HERE} {css}");
    tab.wait(HERE, "Nothing is connected yet.").await;
    tab.click(&here("button"), "Add connection").await;
    tab.fill(&here("[name=name]"), "Plants").await;
    tab.pick(&here("[name=protectionLevel]"), "1").await;
    tab.fill(&here("[name=command]"), "octipus-mcp").await;
    let data = Entries::new();
    tab.fill(
        &here("[name=args]"),
        &format!("practice-server\n--data\n{}", data.0),
    )
    .await;
    tab.click(&here("form button[type=submit]"), "Add").await;
    tab.wait(&here("h3"), "Plants").await;
    let settings = tab.value("location").await;

    // Nothing is released yet.
    ask(&tab, "I cannot see any plants.").await;

    tab.open(&settings).await;
    tab.click(&here("button"), "Tools of Plants").await;
    tab.click(&here("button"), "Release for reading: list_entries")
        .await;
    tab.wait(HERE, "Agents read with: list_entries").await;
    ask(&tab, "The basil is on the list.").await;

    tab.open(&settings).await;
    tab.click(&here("button"), "Remove Plants").await;
    tab.wait(HERE, "Nothing is connected yet.").await;
    ask(&tab, "I cannot see any plants.").await;
    tab.assert_no_errors();
}
