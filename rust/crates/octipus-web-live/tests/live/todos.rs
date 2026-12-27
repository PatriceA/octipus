//! To-dos and the calendar (docs/plans/heavy-testing.md, step 1, flow 4),
//! each step checked again in a page loaded afresh. Events need a Google or
//! Microsoft account, so what the calendar does with them has Rust tests only;
//! here it shows the to-dos that are due.

use crate::browser::{Tab, env, sign_in};

const ADD: &str = "[data-testid=task-quick-add] input";
const ROW: &str = "[data-testid=task-row]";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_to_do_is_added_changed_shown_in_the_calendar_done_and_deleted() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    let list = "/tasks?list=all";
    tab.open(list).await;
    for title in ["Paint the boat", "Sell the anchor"] {
        tab.fill(ADD, title).await;
        tab.press("Enter").await;
        tab.wait(ROW, title).await;
    }
    tab.reload().await;
    tab.wait(ROW, "Sell the anchor").await;

    tab.click(ROW, "Paint the boat").await;
    let title = "aside textarea[aria-label=Title]";
    tab.replace(title, "Paint the blue boat").await;
    tab.press("Enter").await;
    tab.click("aside [data-testid=todo-due] button", "Add due date")
        .await;
    tab.click("aside button", "Today").await;
    tab.wait("aside [data-testid=todo-due] button", "Due Today")
        .await;
    tab.open(list).await;
    tab.wait(ROW, "Paint the blue boat").await;

    let due = "[data-testid=calendar-due-todo]";
    tab.open("/settings?tab=modules").await;
    tab.click("[data-testid=module-inbox] input", "off").await;
    tab.wait("[data-testid=module-inbox] input", ": on").await;
    tab.open("/calendar").await;
    tab.wait("p", "No calendar connected").await;
    tab.wait(due, "Paint the blue boat").await;
    tab.click(&format!("{due} [role=checkbox]"), "").await;
    tab.gone(due, "").await;
    tab.reload().await;
    tab.wait("p", "No calendar connected").await;
    tab.gone(due, "").await;
    tab.open("/tasks?list=completed").await;
    tab.wait(ROW, "Paint the blue boat").await;

    // Deleted, and the page left at once, while it still offers to undo it.
    tab.open(list).await;
    tab.click(ROW, "Sell the anchor").await;
    tab.click("aside button[aria-label='Delete task']", "")
        .await;
    tab.gone(ROW, "Sell the anchor").await;
    tab.reload().await;
    // The list has loaded once it counts the to-do that is done.
    tab.wait("button.todo-section", "1").await;
    tab.gone(ROW, "Sell the anchor").await;
    tab.assert_no_errors();
}
