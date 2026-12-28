//! A plugin from install to uninstall (docs/plans/heavy-testing.md, step 1,
//! flow 5). It is installed from a folder: a server refuses to read a store at
//! a private address, and that stays so for tests. Stores have Rust tests.

use crate::browser::{COMPOSER, Tab, env, sign_in};

const PLUGIN: &str = "[data-testid=admin-plugin-packages] ul > li";
const DIALOG: &str = "[data-testid=plugin-consent]";

/// Name the folder in the install form and agree to what the plugin asks for.
async fn install(tab: &Tab, version: u8) {
    let folder = format!("{}/greeter-{version}", env("OCTIPUS_LIVE_PLUGINS"));
    tab.open("/admin/plugins").await;
    let form = "form[aria-label='Install a plugin package']";
    tab.fill(&format!("{form} input"), &folder).await;
    tab.click(&format!("{form} button"), "Install").await;
    tab.wait(&format!("{DIALOG} #field-tone"), "").await;
    // The setting is asked for once; an upgrade keeps it.
    if version == 1 {
        tab.fill(&format!("{DIALOG} #field-tone"), "friendly").await;
    }
    agree(tab, version == 2).await;
    tab.wait(
        &format!("{form} [role=status]"),
        &format!("Installed greeter {version}.0.0 (enabled)"),
    )
    .await;
}

async fn agree(tab: &Tab, upgrade: bool) {
    // What is typed is kept while the plugin is not installed yet.
    tab.wait(
        &format!("{DIALOG} [data-testid=consent-progress]"),
        "Configuration saved",
    )
    .await;
    tab.click(&format!("{DIALOG} button"), "Continue to review")
        .await;
    if upgrade {
        tab.wait(&format!("{DIALOG} [data-testid=consent-diff]"), "")
            .await;
    }
    tab.click(
        &format!("{DIALOG} label"),
        "Approve all required access described below",
    )
    .await;
    tab.click(&format!("{DIALOG} button.bg-primary"), "").await;
    tab.click(&format!("{DIALOG} button"), "Done").await;
    tab.gone(DIALOG, "").await;
}

/// Ask in a new chat; the scripted model uses the plugin when it is offered.
async fn chat(tab: &Tab, answer: &str) {
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    tab.fill(COMPOSER, "Greet Ada with the plugin").await;
    tab.click("button[title='Send message']", "").await;
    tab.wait("p", answer).await;
    tab.reload().await;
    tab.wait("p", answer).await;
}

/// The plugin's row shows `text`, also when the page is loaded again.
async fn row(tab: &Tab, text: &str) {
    for _ in 0..2 {
        tab.open("/admin/plugins").await;
        tab.wait(PLUGIN, text).await;
    }
}

/// An agreed plugin starts a moment later; until then a chat does not have it.
async fn running(tab: &Tab) {
    tab.wait(&format!("{PLUGIN} span"), "running").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_plugin_is_installed_used_upgraded_and_removed() {
    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    chat(&tab, "There is no greeter.").await;

    install(&tab, 1).await;
    row(&tab, "tools: hello (read)").await;
    running(&tab).await;
    chat(&tab, "The plugin answered as version one.").await;

    // The new version asks again and brings its second tool.
    install(&tab, 2).await;
    row(&tab, "goodbye (read)").await;
    running(&tab).await;
    chat(&tab, "The plugin answered as version two.").await;

    row(&tab, "greeter").await;
    tab.click("button[aria-label='Disable greeter']", "").await;
    tab.wait("button[aria-label='Enable greeter']", "").await;
    tab.reload().await;
    tab.wait("button[aria-label='Enable greeter']", "").await;
    chat(&tab, "There is no greeter.").await;

    row(&tab, "greeter").await;
    tab.click("button[aria-label='Enable greeter']", "").await;
    agree(&tab, false).await;
    running(&tab).await;
    chat(&tab, "The plugin answered as version two.").await;

    row(&tab, "greeter").await;
    tab.click("button[aria-label='Uninstall greeter']", "")
        .await;
    tab.gone("button[aria-label='Uninstall greeter']", "").await;
    assert!(
        tab.asked()
            .iter()
            .any(|q| q.starts_with("Uninstall greeter?"))
    );
    tab.reload().await;
    tab.wait("form[aria-label='Install a plugin package']", "")
        .await;
    tab.wait(
        "[data-testid=admin-plugin-packages]",
        "no plugin packages installed",
    )
    .await;
    chat(&tab, "There is no greeter.").await;
    tab.assert_no_errors();
}
