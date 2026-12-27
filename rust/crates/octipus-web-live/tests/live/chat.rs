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
