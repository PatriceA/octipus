//! A long chat (docs/plans/heavy-testing.md, step 1, flow 2): more messages
//! than one page of history holds, all still there, once and in order.

use crate::browser::{COMPOSER, Tab, env, sign_in};
use std::time::Duration;

/// Two messages each; a page of history holds 100.
const TURNS: usize = 60;

/// The numbers of the entries on the page, from top to bottom.
async fn entries(tab: &Tab) -> Vec<usize> {
    let script = "() => [...document.querySelectorAll('[data-message-id]')]
        .map((m) => m.innerText.match(/Log entry number (\\d+)/)?.[1]).filter(Boolean).map(Number)";
    let found = tab.page.evaluate_function(script).await.unwrap();
    found.into_value().unwrap()
}

/// Open the chat again, then load the messages before its last page.
async fn read_all(tab: &Tab, last: usize) {
    tab.reload().await;
    tab.wait("p", &format!("Log entry number {last}.")).await;
    let shown = entries(tab).await;
    assert!(shown.len() < last && shown.is_sorted(), "{shown:?}");
    // They load once the button comes into view. The page still follows the end
    // of the chat while it is drawn, so one move of the view can be undone.
    let button = ("button", "Load older messages");
    tab.show_until(button, ("p", "Log entry number 1.")).await;
    assert_eq!(entries(tab).await, (1..=last).collect::<Vec<_>>());
    tab.gone("button", "Load older messages").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_long_chat_keeps_every_message_in_order() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    let send = async |n: usize| {
        tab.fill(COMPOSER, &format!("Log entry number {n}.")).await;
        tab.click("button[title='Send message']", "").await;
        tab.answers(n).await;
        // The server takes 30 messages a minute.
        tokio::time::sleep(Duration::from_millis(1700)).await;
    };
    for n in 1..=TURNS {
        send(n).await;
    }
    assert_eq!(entries(&tab).await, (1..=TURNS).collect::<Vec<_>>());
    read_all(&tab, TURNS).await;
    // It goes on where it was.
    send(TURNS + 1).await;
    read_all(&tab, TURNS + 1).await;
    tab.assert_no_errors();
}
