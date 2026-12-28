//! Notes (docs/plans/heavy-testing.md, step 1, flow 4): written, changed,
//! archived and brought back, each checked again in a page loaded afresh.

use crate::browser::{Tab, env, sign_in};

const TEXT: &str = ".cm-content";
const ROW: &str = ".notes-nav button";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_note_is_written_changed_and_archived() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.open("/notes").await;
    tab.click("button[title='New note']", "").await;
    tab.click(TEXT, "").await;
    tab.keys("Boat trip").await;
    tab.press("Enter").await;
    tab.keys("Bring rope").await;
    tab.wait(".notes-editor", "Saved").await;
    tab.reload().await;
    tab.wait(TEXT, "Bring rope").await;

    tab.click(TEXT, "").await;
    tab.press("End").await;
    tab.keys(" and a lamp").await;
    tab.wait(".notes-editor", "Saved").await;
    tab.open("/notes").await;
    tab.click(ROW, "Boat trip").await;
    tab.wait(TEXT, " and a lamp").await;

    tab.click("button[aria-label='Archive note']", "").await;
    tab.gone(ROW, "Boat trip").await;
    tab.open("/notes").await;
    tab.wait("button[title='New note']", "").await;
    tab.gone(ROW, "Boat trip").await;
    tab.click("button", "Archive").await;
    tab.click("button[aria-label^='Restore Boat trip']", "")
        .await;
    // The row leaves the archive once the server restored it; opening a page
    // before that can cancel the request.
    tab.gone("button[aria-label^='Restore Boat trip']", "")
        .await;
    tab.open("/notes").await;
    tab.click(ROW, "Boat trip").await;
    tab.wait(TEXT, "Bring rope").await;
    tab.assert_no_errors();
}

/// Typing goes on while a new note saves itself, and leaving at once after
/// the last word loses nothing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn typing_goes_on_while_a_new_note_is_saved() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.open("/notes").await;
    tab.click("button[title='New note']", "").await;
    tab.click(TEXT, "").await;
    tab.keys("Shopping list").await;
    tab.press("Enter").await;
    tab.keys("Bread").await;
    tab.wait(".notes-editor", "Saved").await;
    tab.keys(" and butter").await;
    tab.reload().await;
    tab.wait(TEXT, "Bread and butter").await;

    // The Today page makes the day's note at its first save.
    tab.open("/today").await;
    tab.click(TEXT, "").await;
    tab.keys("Fed the cat").await;
    tab.wait(".notes-editor", "Saved").await;
    tab.keys(" and the dog").await;
    tab.reload().await;
    tab.wait(TEXT, "Fed the cat and the dog").await;
    tab.assert_no_errors();
}
