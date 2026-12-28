//! An agent asks for a key: the user enters it on a card, and it goes to the
//! vault without passing through the chat.

use crate::browser::{COMPOSER, Tab, env, sign_in};
use crate::pipelines::prompt_tier;

const KEY: &str = "tk-4711-harbour";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_key_an_agent_asks_for_goes_to_the_vault() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    // A small model is not offered the tool.
    prompt_tier(&tab, "full").await;
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    tab.fill(COMPOSER, "Fetch the tide table").await;
    tab.click("button[title='Send message']", "").await;
    tab.wait("form", "https://tides.example.com/v1").await;
    // The message runs, so it does not wait.
    tab.wait("p", "Fetch the tide table").await;
    tab.gone("h2", "message waits for this turn").await;
    tab.fill("form input[type=password]", KEY).await;
    tab.click("form button", "Save and allow this API").await;
    tab.wait("p", "The key is there.").await;
    tab.gone("form", "An agent asks for a secret").await;
    let (status, vault) = tab.ask("/api/vault", "").await;
    assert!(status == 200 && vault.contains("tide-key"), "{vault}");
    let session = tab.address().await;
    let session = session.split("session=").nth(1).unwrap();
    let session = session.split('&').next().unwrap();
    let path = format!("/api/sessions/{session}/messages");
    // The streamed reply can render before the transcript has been saved.
    tab.until("the reply to be saved in the transcript", async || {
        let (status, messages) = tab.ask(&path, "").await;
        assert!(!messages.contains(KEY));
        status == 200 && messages.contains("The key is there.")
    })
    .await;
    assert!(!vault.contains(KEY));
    prompt_tier(&tab, "auto").await;
    tab.open("/secrets").await;
    tab.wait("main", "tide-key").await;
    tab.assert_no_errors();
}
