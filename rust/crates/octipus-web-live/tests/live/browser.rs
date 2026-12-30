//! One headless Chromium tab. Elements are named by a CSS selector and the
//! text they show (or their `aria-label`); every step waits for its element,
//! and clicks and keys go through the browser as a person's do.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chromiumoxide::cdp::browser_protocol::browser::{
    SetDownloadBehaviorBehavior, SetDownloadBehaviorParams,
};
use chromiumoxide::cdp::browser_protocol::dom::SetFileInputFilesParams;
use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
use chromiumoxide::cdp::browser_protocol::page::{
    EventJavascriptDialogOpening, HandleJavaScriptDialogParams,
};
use chromiumoxide::cdp::js_protocol::runtime::EventExceptionThrown;
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const WAIT: Duration = Duration::from_secs(30);

pub struct Tab {
    pub page: Page,
    url: String,
    /// Uncaught errors of the page's own code.
    errors: Arc<Mutex<Vec<String>>>,
    /// What the page asked in `confirm()`; every question is answered yes.
    asked: Arc<Mutex<Vec<String>>>,
    // Dropped last: the process is killed with it, its profile goes after.
    _browser: Browser,
    _profile: tempfile::TempDir,
    downloads: tempfile::TempDir,
}

/// `OCTIPUS_TEST_CHROMIUM`, else the newest one in the Playwright cache.
fn chromium() -> PathBuf {
    if let Some(path) = std::env::var_os("OCTIPUS_TEST_CHROMIUM") {
        return path.into();
    }
    let cache = std::env::home_dir().unwrap().join(".cache/ms-playwright");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&cache)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("chromium-"))
        .map(|e| e.path().join("chrome-linux64/chrome"))
        .filter(|p| p.is_file())
        .collect();
    found.sort();
    found
        .pop()
        .unwrap_or_else(|| panic!("set OCTIPUS_TEST_CHROMIUM: none in {}", cache.display()))
}

impl Tab {
    pub async fn launch(url: &str) -> Self {
        let profile = tempfile::tempdir().unwrap();
        let config = BrowserConfig::builder()
            .chrome_executable(chromium())
            .new_headless_mode()
            .no_sandbox()
            .user_data_dir(profile.path())
            .window_size(1400, 1000)
            .viewport(None)
            .build()
            .unwrap();
        let (browser, mut handler) = Browser::launch(config).await.unwrap();
        tokio::spawn(async move { while handler.next().await.is_some() {} });
        let downloads = tempfile::tempdir().unwrap();
        let allow = SetDownloadBehaviorParams::builder()
            .behavior(SetDownloadBehaviorBehavior::Allow)
            .download_path(downloads.path().to_string_lossy())
            .build()
            .unwrap();
        browser.execute(allow).await.unwrap();
        let page = browser.new_page("about:blank").await.unwrap();
        let errors = Arc::<Mutex<Vec<String>>>::default();
        let asked = Arc::<Mutex<Vec<String>>>::default();
        let mut thrown = page.event_listener::<EventExceptionThrown>().await.unwrap();
        let list = Arc::clone(&errors);
        tokio::spawn(async move {
            while let Some(e) = thrown.next().await {
                let d = &e.exception_details;
                let text = d.exception.as_ref().and_then(|x| x.description.clone());
                list.lock().unwrap().push(text.unwrap_or(d.text.clone()));
            }
        });
        let mut dialogs = page
            .event_listener::<EventJavascriptDialogOpening>()
            .await
            .unwrap();
        let (list, tab) = (Arc::clone(&asked), page.clone());
        tokio::spawn(async move {
            while let Some(e) = dialogs.next().await {
                list.lock().unwrap().push(e.message.clone());
                let _ = tab.execute(HandleJavaScriptDialogParams::new(true)).await;
            }
        });
        Self {
            page,
            url: url.to_owned(),
            errors,
            asked,
            _browser: browser,
            _profile: profile,
            downloads,
        }
    }

    pub async fn open(&self, path: &str) {
        println!("open {path}");
        self.page.goto(format!("{}{path}", self.url)).await.unwrap();
    }

    pub async fn reload(&self) {
        self.page.reload().await.unwrap();
    }

    /// How many visible elements match; the last one is marked `data-found`.
    async fn found(&self, css: &str, text: &str) -> u64 {
        let script = format!(
            "(() => {{
                const [css, text] = {};
                document.querySelectorAll('[data-found]').forEach((e) => e.removeAttribute('data-found'));
                const all = [...document.querySelectorAll(css)].filter((e) => e.checkVisibility()
                    && ((e.getAttribute('aria-label') ?? '').includes(text) || e.innerText.includes(text) || !text));
                all.at(-1)?.setAttribute('data-found', all.at(-1).disabled ? 'disabled' : 'ready');
                return all.length;
            }})()",
            json!([css, text])
        );
        // A page that is just being replaced answers with an error.
        let answer = self.page.evaluate(script).await.ok();
        answer
            .and_then(|a| a.value().and_then(Value::as_u64))
            .unwrap_or(0)
    }

    pub(super) async fn until(&self, what: &str, mut done: impl AsyncFnMut() -> bool) {
        let end = Instant::now() + WAIT;
        while !done().await {
            if Instant::now() > end {
                let body = self
                    .page
                    .evaluate("location.href + '\\nfocus: ' + document.activeElement?.outerHTML.slice(0, 200) + '\\nfields: ' + JSON.stringify([...document.querySelectorAll('input, textarea')].map((e) => e.type === 'password' ? '' : e.value)) + '\\n' + document.body.innerText")
                    .await;
                let body = body.map(|b| b.into_value::<String>().unwrap_or_default());
                panic!(
                    "waited too long for {what}\nerrors: {:?}\npage: {}",
                    self.errors.lock().unwrap(),
                    body.unwrap_or_default()
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn wait(&self, css: &str, text: &str) {
        self.until(&format!("{css} with {text:?}"), async || {
            self.found(css, text).await > 0
        })
        .await;
    }

    pub async fn gone(&self, css: &str, text: &str) {
        self.until(&format!("no {css} with {text:?}"), async || {
            self.found(css, text).await == 0
        })
        .await;
    }

    /// Wait for one of two; `true` for the first.
    pub async fn either(&self, a: (&str, &str), b: (&str, &str)) -> bool {
        let mut first = false;
        self.until(&format!("{a:?} or {b:?}"), async || {
            first = self.found(a.0, a.1).await > 0;
            first || self.found(b.0, b.1).await > 0
        })
        .await;
        first
    }

    /// Scroll to `at` until `wanted` is there, as a reader does.
    pub async fn show_until(&self, at: (&str, &str), wanted: (&str, &str)) {
        self.until(&format!("{wanted:?} at {at:?}"), async || {
            if self.found(wanted.0, wanted.1).await > 0 {
                return true;
            }
            if self.found(at.0, at.1).await > 0 {
                let scroll = "document.querySelector('[data-found]')?.scrollIntoView()";
                let _ = self.page.evaluate(scroll).await;
            }
            false
        })
        .await;
    }

    /// Click once the element is ready, holds still and nothing lies over it.
    pub async fn click(&self, css: &str, text: &str) {
        println!("click {css} {text}");
        let mut before = String::new();
        self.until(&format!("{css} with {text:?} to click"), async || {
            let place = self.found(css, text).await > 0 && {
                let now = self.place().await;
                let still = !now.is_empty() && now == before;
                before = now;
                still
            };
            place
                && match self.page.find_element("[data-found=ready]").await {
                    Ok(e) => e.click().await.is_ok(),
                    Err(_) => false,
                }
        })
        .await;
    }

    /// Where the found element is; empty while something covers its middle.
    async fn place(&self) -> String {
        let script = "(() => {
            const e = document.querySelector('[data-found=ready]');
            e?.scrollIntoView({ block: 'center', behavior: 'instant' });
            const r = e?.getBoundingClientRect();
            const top = r && document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
            return top && (e.contains(top) || top.contains(e)) ? JSON.stringify(r) : '';
        })()";
        let place = self.page.evaluate(script).await.ok();
        place
            .and_then(|p| p.into_value::<String>().ok())
            .unwrap_or_default()
    }

    /// Type into an empty field, and see that the page kept the text.
    pub async fn fill(&self, css: &str, value: &str) {
        self.click(css, "").await;
        let field = self.page.find_element(css).await.unwrap();
        if value.contains('\n') {
            // No key types a line break.
            let text = InsertTextParams::new(value);
            self.page.execute(text).await.unwrap();
        } else {
            field.type_str(value).await.unwrap();
        }
        let script = format!(
            "document.querySelector({}) === document.activeElement && document.activeElement.value === {}",
            json!(css),
            json!(value)
        );
        self.until(&format!("{css} to hold {value:?}"), async || {
            self.page
                .evaluate(script.as_str())
                .await
                .is_ok_and(|kept| kept.value() == Some(&Value::Bool(true)))
        })
        .await;
    }

    /// Type `text` wherever the cursor is; without one the page gets the keys.
    pub async fn keys(&self, text: &str) {
        let body = self.page.find_element("body").await.unwrap();
        body.type_str(text).await.unwrap();
    }

    pub async fn press(&self, key: &str) {
        let body = self.page.find_element("body").await.unwrap();
        body.press_key(key).await.unwrap();
    }

    /// Put `value` in place of what the field holds.
    pub async fn replace(&self, css: &str, value: &str) {
        self.click(css, "").await;
        self.page
            .evaluate("document.activeElement.select()")
            .await
            .unwrap();
        self.keys(value).await;
    }

    /// Choose files in a file input, which the page keeps hidden.
    pub async fn choose(&self, css: &str, files: &[&Path]) {
        println!("choose {files:?}");
        let input = self.page.find_element(css).await.unwrap();
        let mut choice = SetFileInputFilesParams::new(
            files
                .iter()
                .map(|f| f.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
        );
        choice.backend_node_id = Some(input.backend_node_id);
        self.page.execute(choice).await.unwrap();
    }

    /// The downloaded file `name`, once it is whole; removed from the folder.
    pub async fn downloaded(&self, name: &str) -> Vec<u8> {
        let file = self.downloads.path().join(name);
        self.until(&format!("the download {name}"), async || file.exists())
            .await;
        let bytes = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        bytes
    }

    /// Run `script` in every page opened from here on, before the page's own.
    pub async fn before_every_page(&self, script: &str) {
        self.page.evaluate_on_new_document(script).await.unwrap();
    }

    /// Fill the field whose label contains `label`, in place of what it holds.
    pub async fn fill_labelled(&self, label: &str, value: &str) {
        let script = format!(
            "(() => {{
                const l = [...document.querySelectorAll('label')].find((e) => e.innerText.startsWith({}));
                const f = l?.control ?? l?.querySelector('input');
                f?.setAttribute('data-field', 'labelled'); f?.select(); return !!f;
            }})()",
            json!(label)
        );
        self.until(&format!("the field {label:?}"), async || {
            self.page
                .evaluate(script.as_str())
                .await
                .is_ok_and(|f| f.value() == Some(&Value::Bool(true)))
        })
        .await;
        let field = self.page.find_element("[data-field=labelled]").await;
        field.unwrap().type_str(value).await.unwrap();
        let clear =
            "document.querySelector('[data-field=labelled]')?.removeAttribute('data-field')";
        self.page.evaluate(clear).await.unwrap();
    }

    /// Choose `option` (its value) in the list `css`.
    pub async fn pick(&self, css: &str, option: &str) {
        println!("pick {option} in {css}");
        let script = format!(
            "(() => {{
                const [css, option] = {};
                const list = document.querySelector(css);
                if (![...list?.options ?? []].some((o) => o.value === option)) return false;
                list.focus();
                list.value = option;
                list.dispatchEvent(new Event('change', {{ bubbles: true }}));
                return true;
            }})()",
            json!([css, option])
        );
        self.until(&format!("{option:?} in {css}"), async || {
            let picked = self.page.evaluate(script.as_str()).await;
            picked.is_ok_and(|p| p.value() == Some(&Value::Bool(true)))
        })
        .await;
    }

    /// The path and query of the page.
    pub async fn address(&self) -> String {
        let script = "location.pathname + location.search";
        let address = self.page.evaluate(script).await.unwrap();
        address.into_value().unwrap()
    }

    /// Wait until the chat shows `count` answers "Entry noted.".
    pub async fn answers(&self, count: usize) {
        let count = count as u64;
        self.until(&format!("{count} answers"), async || {
            self.found("[data-message-id] p", "Entry noted.").await == count
        })
        .await;
    }

    /// What the field holds, or the address of the page for `location`.
    pub async fn value(&self, css: &str) -> String {
        let script = format!(
            "{0} === 'location' ? location.pathname : document.querySelector({0}).value",
            json!(css)
        );
        let value = self.page.evaluate(script).await.unwrap();
        value.into_value().unwrap()
    }

    /// Ask the server as this browser's user, in the workspace `space`: the
    /// status and the text of the answer. An empty `space` names none.
    /// Past the browser's cache, which may keep a file seen before for a minute.
    pub async fn ask(&self, path: &str, space: &str) -> (u16, String) {
        let script = format!(
            "async () => {{
                const [path, space] = {};
                const r = await fetch(path, {{ cache: 'no-store', credentials: 'include', headers: space ? {{ 'X-Octipus-Workspace': space }} : {{}} }});
                return [r.status, await r.text()];
            }}",
            json!([path, space])
        );
        let answer = self.page.evaluate_function(script).await.unwrap();
        answer.into_value().unwrap()
    }

    /// The questions of the page since the last call.
    pub fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }

    pub fn assert_no_errors(&self) {
        let errors = self.errors.lock().unwrap();
        assert!(errors.is_empty(), "uncaught errors in the page: {errors:?}");
    }
}

const ADMIN: (&str, &str, &str) = ("admin", "admin@example.com", "Correct-horse-9");
const HOME: &str = "button[aria-label*=admin], header button";
pub const COMPOSER: &str = "textarea[placeholder^='Send a message']";

pub fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set: run scripts/web-live.sh"))
}

/// The code in the server's log that the first account needs when the browser
/// counts as another machine, as with the Docker image.
fn setup_code() -> String {
    let log = std::process::Command::new("bash")
        .args([&env("OCTIPUS_LIVE_SERVER"), "log"])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&log.stdout);
    let (_, code) = log
        .rsplit_once("setup_code")
        .expect("the server logged a setup code");
    code.trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .chars()
        .take(11)
        .collect()
}

/// Sign in as the admin of the other live tests. On an empty install create
/// the account and set up the model first, so this test also runs alone.
pub async fn sign_in(tab: &Tab) {
    tab.open("/login").await;
    tab.fill("#login-username", ADMIN.0).await;
    tab.fill("#login-password", ADMIN.2).await;
    tab.click("form button[type=submit]", "").await;
    if !tab.either(("form", "! "), (HOME, "admin")).await {
        return;
    }
    tab.open("/login").await;
    tab.click("[data-testid=register-tab]", "").await;
    tab.fill("#login-username", ADMIN.0).await;
    tab.fill("#login-email", ADMIN.1).await;
    tab.fill("#login-password", ADMIN.2).await;
    tab.fill("#login-confirmPassword", ADMIN.2).await;
    if env("OCTIPUS_LIVE_REMOTE") == "1" {
        tab.fill("#login-setupCode", &setup_code()).await;
    }
    tab.click("form button[type=submit]", "").await;

    let guide = |css: &str| format!("[data-testid=onboarding] {css}");
    let button = guide("button");
    tab.click(&button, "Start with the basics").await;
    tab.click(&guide("[role=radio], label"), "Local models with Ollama")
        .await;
    let model = env("OCTIPUS_LIVE_MODEL_URL");
    tab.fill_labelled("Where Ollama runs", model.trim_end_matches("/v1"))
        .await;
    tab.fill_labelled("Ollama model", "fake-model").await;
    tab.click(&button, "See my plan").await;
    tab.click(&button, "Go, set it up").await;
    tab.wait(&guide("[aria-label='Setup results']"), "").await;
    tab.wait(&guide("a"), "").await;
}
