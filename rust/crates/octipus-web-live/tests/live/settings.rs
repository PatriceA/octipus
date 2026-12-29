//! Small things of the web app that only a real browser shows: settings that
//! hold lists, one-time schedules in the browser's time zone, and the live
//! connections of pages that were left.

use chromiumoxide::cdp::browser_protocol::emulation::SetTimezoneOverrideParams;
use serde_json::{Value, json};

use crate::browser::{Tab, env, sign_in};

async fn eval(tab: &Tab, script: &str) -> Value {
    let answer = tab.page.evaluate(script).await.unwrap();
    answer.value().cloned().unwrap_or_default()
}

async fn setting(tab: &Tab, key: &str) -> Value {
    let (status, body) = tab.ask("/api/settings", "").await;
    assert_eq!(status, 200, "{body}");
    let all: Value = serde_json::from_str(&body).unwrap();
    let groups = all["settings"].as_object().unwrap();
    let mut items = groups.values().flat_map(|g| g.as_array().unwrap());
    items.find(|s| s["key"] == key).unwrap()["value"].clone()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_setting_that_holds_a_list_is_edited_as_json() {
    const KEY: &str = "agent.evidenceHooks";
    let field = &format!("[id='setting-{KEY}']");
    let row = &format!("div:has(> div > {field})");
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.open("/settings?tab=configuration").await;
    tab.wait(field, "").await;
    let shown = "[...document.querySelectorAll('input, textarea')].filter((e) => e.value.includes('[object')).map((e) => e.id)";
    assert_eq!(eval(&tab, shown).await, json!([]));

    tab.replace(field, "[{\"name\":").await;
    tab.wait("p", "Not valid JSON").await;
    tab.wait(&format!("{row} button[title=Save]:disabled"), "")
        .await;
    // JSON, but not a list of checks: the server refuses it, and the page says so.
    tab.replace(field, "[{\"name\":1}]").await;
    tab.click(&format!("{row} button[title=Save]"), "").await;
    tab.wait("p", &format!("Failed to save {KEY}")).await;
    assert_eq!(setting(&tab, KEY).await, json!([]));
    assert_eq!(tab.value(field).await, "[{\"name\":1}]", "kept to correct");

    let hooks =
        json!([{"name": "tide", "command": "true", "root": "/no/such/harbour", "timeoutMs": 1000}]);
    tab.replace(field, &hooks.to_string()).await;
    tab.gone("p", "Not valid JSON").await;
    tab.click(&format!("{row} button[title=Save]"), "").await;
    tab.until("the setting to be saved", async || {
        setting(&tab, KEY).await == hooks
    })
    .await;
    tab.reload().await;
    tab.wait(field, "").await;
    let kept: Value = serde_json::from_str(&tab.value(field).await).unwrap();
    assert_eq!(kept, hooks);

    tab.click(&format!("{row} button[title='Reset to default']"), "")
        .await;
    tab.until("the setting to be reset", async || {
        setting(&tab, KEY).await == json!([])
    })
    .await;
    tab.assert_no_errors();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_one_time_schedule_is_in_the_time_of_the_browser() {
    const NAME: &str = "Harbour lamp";
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    // Where it is another day than in UTC now: 14 hours ahead, or 11 behind.
    let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
    let hour = now.as_secs() / 3600 % 24;
    let zone = if hour >= 10 {
        "Pacific/Kiritimati"
    } else {
        "Pacific/Pago_Pago"
    };
    let zone = SetTimezoneOverrideParams::new(zone);
    tab.page.execute(zone).await.unwrap();
    sign_in(&tab).await;
    tab.open("/hooks").await;
    tab.click("button", "New Automation").await;
    tab.fill("input[placeholder='e.g., GitHub PR Review']", NAME)
        .await;
    tab.pick("select:has(option[value=schedule])", "schedule")
        .await;
    let prompt = "textarea[placeholder^='Review the changes in this PR']";
    tab.fill(prompt, "Light the lamp").await;
    tab.click("button", "Date & Time").await;
    let today = eval(&tab, "new Date().toLocaleDateString('sv')").await;
    let first = eval(&tab, "document.querySelector('input[type=date]').min").await;
    assert_eq!(first, today);

    let set = "(type, value) => {
        const field = document.querySelector(`input[type=${type}]`);
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(field, value);
        field.dispatchEvent(new Event('input', { bubbles: true }));
    }";
    for (kind, value) in [("date", "2031-05-17"), ("time", "21:30")] {
        eval(&tab, &format!("({set})('{kind}', '{value}')")).await;
    }
    tab.click("button", "Create Task").await;
    tab.wait("tr", NAME).await;

    // Opened again it is the same time, and another day keeps the time.
    let row = &format!("tr:has(button[aria-label='Delete {NAME}'])");
    let edit = &format!("{row} button[title=Edit]");
    tab.click(edit, "").await;
    tab.wait("input[type=time]", "").await;
    assert_eq!(tab.value("input[type=date]").await, "2031-05-17");
    assert_eq!(tab.value("input[type=time]").await, "21:30");
    eval(&tab, &format!("({set})('date', '2031-05-18')")).await;
    tab.click("button", "Save Changes").await;
    tab.gone("button", "Save Changes").await;
    let (_, hooks) = tab.ask("/api/hooks", "").await;
    let at = eval(&tab, "new Date('2031-05-18T21:30').toISOString()").await;
    assert!(hooks.contains(at.as_str().unwrap()), "{at} in {hooks}");
    tab.click("tr button", &format!("Delete {NAME}")).await;
    tab.gone("tr", NAME).await;
    tab.assert_no_errors();
}

/// The answers of the server to the live connections this page opened.
async fn live(tab: &Tab) -> Vec<String> {
    // A page that is just being replaced answers with an error.
    let answer = tab.page.evaluate("window.liveAnswers").await.ok();
    answer.and_then(|a| a.into_value().ok()).unwrap_or_default()
}

/// A person has 20 live connections at most, and a browser keeps the last few
/// pages of each tab for its Back button.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_page_that_was_left_holds_no_live_connection() {
    let mut tabs = vec![];
    for _ in 0..4 {
        let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
        tab.before_every_page(
            "window.liveAnswers = [];
            window.addEventListener('pageshow', (e) => { window.kept = e.persisted; });
            window.WebSocket = class extends WebSocket {
                constructor(...args) {
                    super(...args);
                    this.addEventListener('message', (m) => {
                        const answer = JSON.parse(m.data).type;
                        if (answer.startsWith('auth_')) window.liveAnswers.push(answer);
                    });
                }
            };",
        )
        .await;
        sign_in(&tab).await;
        tabs.push(tab);
    }
    for path in ["/tasks", "/hooks", "/notes", "/tasks", "/hooks", "/notes"] {
        for (n, tab) in tabs.iter().enumerate() {
            tab.open(path).await;
            tab.until("an answer to the live connection", async || {
                !live(tab).await.is_empty()
            })
            .await;
            assert_eq!(live(tab).await, ["auth_ok"], "tab {n}");
        }
    }

    // Back to a page the browser kept: it connects again.
    let tab = &tabs[0];
    eval(tab, "history.back()").await;
    tab.until("the page before to be live again", async || {
        live(tab).await == ["auth_ok", "auth_ok"]
    })
    .await;
    assert_eq!(eval(tab, "window.kept").await, true);
    assert_eq!(tab.address().await, "/hooks");
    for tab in &tabs {
        tab.assert_no_errors();
    }
}
