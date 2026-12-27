//! Two users (docs/plans/heavy-testing.md, step 1, flow 6): one shares a space,
//! the other joins it with the link, and once removed reaches nothing in it,
//! neither in the page left open nor by asking the server for it.

use crate::browser::{Tab, env, sign_in};
use serde_json::Value;

const SPACE: &str = "Harbour crew";
const PICKER: &str = "button[aria-keyshortcuts*='Shift+O']";
const ADD: &str = "[data-testid=task-quick-add] input";
const ROW: &str = "[data-testid=task-row]";
const NOTE: &str = ".notes-nav button";
const TEXT: &str = ".cm-content";

async fn add_to_do(tab: &Tab, title: &str) {
    tab.open("/tasks?list=all").await;
    tab.fill(ADD, title).await;
    tab.press("Enter").await;
    tab.wait(ROW, title).await;
}

/// The first `id` in the list `name` the server answers.
async fn first_id(tab: &Tab, path: &str, space: &str, name: &str) -> String {
    let (status, body) = tab.ask(path, space).await;
    assert_eq!(status, 200, "{path}: {body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    let id = body[name][0]["id"].as_str();
    id.unwrap_or_else(|| panic!("{path}: {body}")).to_owned()
}

/// A new space with a to-do, a note and a document in it.
async fn fill_a_space(owner: &Tab) {
    owner.click(PICKER, "").await;
    owner.click("button", "new shared space").await;
    owner.fill("#new-space-name", SPACE).await;
    owner.click("button", "create space").await;
    owner.wait(PICKER, SPACE).await;
    add_to_do(owner, "Check the ropes").await;
    owner.open("/notes").await;
    owner.click("button[title='New note']", "").await;
    owner.click(TEXT, "").await;
    owner.keys("Night watch").await;
    owner.press("Enter").await;
    owner.keys("Gate code 4711").await;
    owner.click(".notes-editor button", "Save").await;
    owner.wait(NOTE, "Night watch").await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("rota.txt");
    std::fs::write(&file, "Mira on Monday").unwrap();
    owner.open("/documents").await;
    owner.click("button", "Upload").await;
    owner.choose("input[type=file]", &[&file]).await;
    owner.click("button", "Upload (1)").await;
    owner.wait("h3", "rota.txt").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_removed_member_reaches_nothing_in_the_space() {
    let url = env("OCTIPUS_LIVE_URL");
    let owner = Tab::launch(&url).await;
    sign_in(&owner).await;
    add_to_do(&owner, "Buy a present for Mira").await;

    fill_a_space(&owner).await;
    owner.click(PICKER, "").await;
    owner
        .click(&format!("button[aria-label='Settings for {SPACE}']"), "")
        .await;
    owner.click("button", "create invite link").await;
    let link = "input[aria-label='Invite link']";
    owner.wait(link, "").await;
    let link = owner.value(link).await;
    let invite = &link[link.find("/join/").unwrap()..];
    let settings = owner.value("location").await;
    let space = settings.split('/').nth(2).unwrap();

    // Someone new registers from the link and is in the space.
    let member = Tab::launch(&url).await;
    member.open(invite).await;
    member.wait("[data-testid=invite-preview]", SPACE).await;
    member.click("a", "register").await;
    member.fill("#login-username", "mira").await;
    member.fill("#login-email", "mira@example.com").await;
    member.fill("#login-password", "Correct-horse-8").await;
    member
        .fill("#login-confirmPassword", "Correct-horse-8")
        .await;
    member.click("form button[type=submit]", "").await;
    member.wait(PICKER, SPACE).await;
    member.open("/tasks?list=all").await;
    member.wait(ROW, "Check the ropes").await;
    member.gone(ROW, "Buy a present for Mira").await;
    member.open("/documents").await;
    member.wait("h3", "rota.txt").await;
    member.open("/notes").await;
    member.click(NOTE, "Night watch").await;
    member.wait(TEXT, "Gate code 4711").await;

    // Both write in the same note, each in their own browser.
    owner.open("/notes").await;
    owner.click(NOTE, "Night watch").await;
    owner.wait(TEXT, "Gate code 4711").await;
    member.click(TEXT, "").await;
    member.press("End").await;
    member.keys(" from noon").await;
    owner.wait(TEXT, "Gate code 4711 from noon").await;

    let document = first_id(&member, "/api/documents", space, "documents").await;
    let note = first_id(&member, "/api/notes", space, "notes").await;
    let task = first_id(&member, "/api/tasks", space, "tasks").await;
    let addresses = [
        format!("/api/spaces/{space}"),
        format!("/api/spaces/{space}/members"),
        "/api/tasks".into(),
        "/api/notes".into(),
        "/api/documents".into(),
        format!("/api/tasks/{task}"),
        format!("/api/notes/{note}"),
        format!("/api/documents/{document}"),
        format!("/api/documents/{document}/raw"),
    ];
    for address in &addresses {
        let (status, body) = member.ask(address, space).await;
        assert_eq!(status, 200, "before the removal, {address}: {body}");
    }

    owner.open(&settings).await;
    owner.click("button[aria-label='Remove mira']", "").await;
    owner.gone("button[aria-label='Remove mira']", "").await;
    assert_eq!(owner.asked(), [format!("Remove mira from {SPACE}?")]);

    // The page left open says so by itself and shows the note no more.
    member
        .wait(
            "[data-testid=workspace-notice]",
            &format!("You no longer have access to {SPACE}"),
        )
        .await;
    member.gone(TEXT, "Gate code").await;
    for address in &addresses {
        let (status, body) = member.ask(address, space).await;
        assert_eq!(status, 404, "after the removal, {address}: {body}");
    }
    // Nor from the workspace the member still has.
    let own = first_id(&member, "/api/me/workspaces", "", "workspaces").await;
    for address in &addresses[5..] {
        let (status, body) = member.ask(address, &own).await;
        assert_eq!(status, 404, "from their own workspace, {address}: {body}");
    }
    member.open("/tasks?list=all").await;
    member.wait(ADD, "").await;
    member.gone(PICKER, SPACE).await;
    member.gone(ROW, "").await;
    member.click(PICKER, "").await;
    member.wait("[data-workspace-option]", "").await;
    member.gone("[data-workspace-option]", SPACE).await;
    // The link was good for one person, once.
    member.open(invite).await;
    member.wait("[data-testid=invite-invalid]", "").await;

    owner.open("/tasks?list=all").await;
    owner.wait(ROW, "Check the ropes").await;
    owner.assert_no_errors();
    member.assert_no_errors();
}
