//! The guide of docs/PROJECT-CONNECTIONS.md with the practice server: connect
//! it to a space, release tools, and let the agent read and propose with it.

use crate::browser::{COMPOSER, Tab, env, sign_in};

const PICKER: &str = "button[aria-keyshortcuts*='Shift+O']";
const HERE: &str = "section[aria-label=Connections]";

/// Where the practice server keeps its entries: a path that the Docker image
/// of CI has too. Removed at the end if the server runs on this machine.
struct Entries(String);

impl Entries {
    fn new(space: &str) -> Self {
        let id = std::process::id();
        Self(format!("/tmp/octipus-live-{space}-{id}.json"))
    }
}

impl Drop for Entries {
    fn drop(&mut self) {
        for file in [self.0.clone(), format!("{}.log", self.0)] {
            let _ = std::fs::remove_file(file);
        }
    }
}

fn here(css: &str) -> String {
    format!("{HERE} {css}")
}

/// Opens a new chat, asks and waits for the answer.
async fn ask(tab: &Tab, question: &str, answer: &str) {
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    say(tab, question, answer).await;
}

async fn say(tab: &Tab, question: &str, answer: &str) {
    tab.fill(COMPOSER, question).await;
    tab.click("button[title='Send message']", "").await;
    tab.wait("p", answer).await;
}

/// Creates the space `name` and connects the practice server with the entries
/// in `data` to it, as "Plants": the address of the space's settings.
async fn connect(tab: &Tab, name: &str, data: &Entries) -> String {
    tab.click(PICKER, "").await;
    tab.click("button", "new shared space").await;
    tab.fill("#new-space-name", name).await;
    tab.click("button", "create space").await;
    tab.wait(PICKER, name).await;
    tab.click(PICKER, "").await;
    tab.click(&format!("button[aria-label='Settings for {name}']"), "")
        .await;
    tab.wait(HERE, "Nothing is connected yet.").await;
    tab.click(&here("button"), "Add connection").await;
    tab.fill(&here("[name=name]"), "Plants").await;
    tab.pick(&here("[name=protectionLevel]"), "1").await;
    tab.fill(&here("[name=command]"), "octipus-mcp").await;
    let args = format!("practice-server\n--data\n{}", data.0);
    tab.fill(&here("[name=args]"), &args).await;
    tab.click(&here("form button[type=submit]"), "Add").await;
    tab.wait(&here("h3"), "Plants").await;
    tab.value("location").await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn the_agent_reads_with_a_released_tool_of_a_connection() {
    const PLANTS: &str = "Which plants do we have?";
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    let data = Entries::new("greenhouse");
    let settings = connect(&tab, "Greenhouse", &data).await;

    // Nothing is released yet.
    ask(&tab, PLANTS, "I cannot see any plants.").await;

    tab.open(&settings).await;
    tab.click(&here("button"), "Tools of Plants").await;
    tab.click(&here("button"), "Release for reading: list_entries")
        .await;
    tab.wait(HERE, "Agents read with: list_entries").await;
    ask(&tab, PLANTS, "The basil is on the list.").await;

    tab.open(&settings).await;
    tab.click(&here("button"), "Remove Plants").await;
    tab.wait(HERE, "Nothing is connected yet.").await;
    ask(&tab, PLANTS, "I cannot see any plants.").await;
    tab.assert_no_errors();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_change_runs_once_a_second_account_has_approved_it() {
    const SPACE: &str = "Nursery";
    let url = env("OCTIPUS_LIVE_URL");
    let owner = Tab::launch(&url).await;
    sign_in(&owner).await;
    let data = Entries::new("nursery");
    let settings = connect(&owner, SPACE, &data).await;

    owner.click(&here("button"), "Tools of Plants").await;
    owner
        .click(&here("button"), "Release for reading: get_entry")
        .await;
    owner.wait(HERE, "Agents read with: get_entry").await;
    owner
        .click(&here("button"), "Release for proposing: update_entry")
        .await;
    let form = here("form[aria-label='Release update_entry for proposing changes']");
    owner
        .click(&format!("{form} button[type=submit]"), "")
        .await;
    owner
        .wait(HERE, "They propose changes with: update_entry")
        .await;
    owner.wait(HERE, "Checked with get_entry").await;

    // The second account joins as an editor.
    owner.click("button", "create invite link").await;
    let link = "input[aria-label='Invite link']";
    owner.wait(link, "").await;
    let link = owner.value(link).await;
    let member = Tab::launch(&url).await;
    member.open(&link[link.find("/join/").unwrap()..]).await;
    member.wait("[data-testid=invite-preview]", SPACE).await;
    member.click("a", "register").await;
    member.fill("#login-username", "nora").await;
    member.fill("#login-email", "nora@example.com").await;
    member.fill("#login-password", "Correct-horse-8").await;
    member
        .fill("#login-confirmPassword", "Correct-horse-8")
        .await;
    member.click("form button[type=submit]", "").await;
    member.wait(PICKER, SPACE).await;

    // The agent proposes; nothing is changed yet.
    let proposed = "I proposed it as change #1.";
    ask(&owner, "The basil was watered today, note that.", proposed).await;
    let chat = owner.address().await;
    member.open("/notifications").await;
    member.wait("p", "Change #1 waits for approval").await;
    member.click("a", "open change").await;
    member.wait("h2", "#1 in Plants: waits for approval").await;
    member.wait("pre", "Watered today").await;
    member.wait("pre", "Needs water every day").await;

    member.click("button", "Approve and run").await;
    member.wait("h2", "#1 in Plants: done").await;

    // The conversation it came from knows.
    owner.open(&chat).await;
    owner.wait("p", proposed).await;
    say(&owner, "Is it noted now?", "Yes, change #1 is done.").await;

    // The entry is changed: the next proposal has read it.
    ask(
        &owner,
        "The basil was watered today, note that.",
        "I proposed it as change #2.",
    )
    .await;
    let changes = settings.replace("/settings", "/changes");
    member.open(&changes).await;
    member.click("a", "#2 in Plants").await;
    member
        .wait("p", "The same call was sent before, in #1.")
        .await;
    member
        .wait("pre[aria-label^='Entry before']", "Watered today")
        .await;
    member.click("button", "Reject").await;
    member.wait("h2", "#2 in Plants: rejected").await;

    owner.open(&settings).await;
    owner.click(&here("button"), "Remove Plants").await;
    owner.wait(HERE, "Nothing is connected yet.").await;
    owner.assert_no_errors();
    member.assert_no_errors();
}
