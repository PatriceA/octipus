//! Chats: which one a message goes to.
use crate::browser::{COMPOSER, Tab, env, sign_in};

/// A slow connection: the list of chats arrives while the new one is made.
const SLOW: &str = "{
    const real = window.fetch;
    window.fetch = async (input, init) => {
        const path = new URL(input.url ?? input, location.href).pathname;
        const wait = !path.endsWith('/sessions') ? 0 : init?.method === 'POST' ? 4000 : 2000;
        if (wait) await new Promise((done) => setTimeout(done, wait));
        return real(input, init);
    };
}";

const QUEUE: &str = "document.activeElement.dispatchEvent(
    new KeyboardEvent('keydown', { key: 'Enter', ctrlKey: true, bubbles: true, cancelable: true }))";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_new_chat_opens_although_the_list_of_chats_comes_late() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    let ask = async |text: &str| {
        tab.open("/chat?new=1").await;
        tab.click("button", "Create Session").await;
        tab.fill(COMPOSER, text).await;
        tab.click("button[title='Send message']", "").await;
        tab.wait("p", "Hello from the scripted model.").await;
    };
    ask("Greet me first").await;
    tab.before_every_page(SLOW).await;
    ask("Greet me second").await;
    tab.wait("p", "Greet me second").await;
    // The message went to the new chat, not to the one before it.
    tab.gone("p", "Greet me first").await;
    tab.assert_no_errors();
}

/// Two tabs on one chat: a message is taken out in one while its text is being
/// changed in the other.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn an_edit_is_kept_when_its_message_stops_waiting() {
    let url = env("OCTIPUS_LIVE_URL");
    let tab = Tab::launch(&url).await;
    sign_in(&tab).await;
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    tab.fill(COMPOSER, "Think for a long time").await;
    tab.click("button[title='Send message']", "").await;
    tab.wait("button", "Stop").await;
    tab.keys("Greet me next").await;
    // Ctrl+Enter: it waits for its own turn.
    tab.page.evaluate(QUEUE).await.unwrap();
    tab.wait("li", "Greet me next").await;
    let other = Tab::launch(&url).await;
    sign_in(&other).await;
    other.open(&tab.address().await).await;
    other.wait("li", "Greet me next").await;
    tab.click("button", "Edit queued message").await;
    tab.replace("li textarea", "Greet me in the harbour").await;
    other.click("button", "Delete queued message").await;
    tab.gone("li", "Edit queued message").await;
    tab.wait("p", "The edited text is back in the composer")
        .await;
    assert!(tab.value(COMPOSER).await.contains("in the harbour"));
    tab.replace(COMPOSER, "Greet me after this").await;
    tab.page.evaluate(QUEUE).await.unwrap();
    tab.click("li button", "Edit queued message").await;
    tab.replace("li textarea", "Greet me at sea").await;
    tab.click("button", "Stop").await;
    // Only the changed text comes back.
    tab.wait("p", "back in the composer:").await;
    tab.gone("li", "Edit queued message").await;
    assert_eq!(tab.value(COMPOSER).await.trim(), "Greet me at sea");
    tab.assert_no_errors();
}

/// The image holds the program and the manual, and no source code.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn the_image_knows_its_version_and_has_the_manual() {
    let source = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../package.json");
    let source = std::fs::read_to_string(source).unwrap();
    let source: serde_json::Value = serde_json::from_str(&source).unwrap();
    let version = format!("Octipus: {} ", source["version"].as_str().unwrap());
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    tab.fill(COMPOSER, "/docs Telegram").await;
    tab.click("button[title='Send message']", "").await;
    tab.wait("li", "docs/").await;
    tab.click("button[aria-label='admin']", "").await;
    tab.click("button", "report a problem").await;
    tab.wait("label", "Details").await;
    let details = tab.value("[role=dialog] textarea[rows='8']").await;
    assert!(details.starts_with(&version), "{details}");
}
