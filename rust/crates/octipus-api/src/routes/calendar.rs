//! `/api/calendar` (src/api/routes/calendar.ts) over the user's connected
//! Google and Microsoft calendars: src/core/calendar/calendars.ts (the list,
//! its two-minute cache and the page's preferences), events.ts (reading a
//! window), manage.ts (writes, series, details, free/busy, answers) and
//! recurrence.ts (repeat rules, reminders, zones).
//!
//! Zone arithmetic (Node: `Intl`) is Postgres's `AT TIME ZONE`, as the task
//! ranking and reminders do; both read the IANA database.

// Each provider call follows manage.ts / events.ts step by step.
#![allow(clippy::too_many_lines)]

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::oauth::OAuthManager;
use crate::pipeline::{Failure, Native, Principal, Reply, Workspace};
use crate::routes::oauth_rest::{account_role, normalize_account};

type Obj = Map<String, Value>;

const PROVIDERS: [&str; 2] = ["google", "microsoft"];
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const CACHE_TTL: Duration = Duration::from_mins(2);
const MAX_EVENTS_PER_CALENDAR: usize = 2500;
const MAX_VISIBLE: usize = 200;
const MAX_ATTENDEES: usize = 100;
const MAX_FREEBUSY: usize = 20;
const GRAPH_SELECT: &str = "id,subject,bodyPreview,start,end,location,organizer,attendees,isAllDay,isCancelled,type,seriesMasterId,showAs,webLink,originalStartTimeZone,onlineMeeting,onlineMeetingUrl,responseStatus";
const WEEKDAYS: [&str; 7] = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"];
const GRAPH_DAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

// ── provider roots ───────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) static TEST_ROOTS: Mutex<Option<(String, String)>> = Mutex::new(None);

/// `(google, graph)` API roots.
fn roots() -> (String, String) {
    #[cfg(test)]
    if let Some(r) = TEST_ROOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        return r;
    }
    (
        "https://www.googleapis.com".into(),
        "https://graph.microsoft.com".into(),
    )
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
        .replace("%7E", "~")
        .replace("%21", "!")
        .replace("%27", "'")
        .replace("%28", "(")
        .replace("%29", ")")
        .replace("%2A", "*")
}

// ── the list cache (`calendarCache`, `accountChanges`) ───────────────────

struct Kept {
    at: Instant,
    listed: Listed,
}

static CACHE: LazyLock<Mutex<HashMap<String, Kept>>> = LazyLock::new(Mutex::default);
static CHANGES: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Mutex::default);

/// `onAccountsChanged` listener: the user's kept list goes, and a list read
/// meanwhile is not kept.
pub(crate) fn forget(user: &str, _provider: &str) {
    lock(&CACHE).remove(user);
    let mut changes = lock(&CHANGES);
    *changes.entry(user.to_owned()).or_default() += 1;
    if changes.len() > 5000 {
        changes.clear();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ── errors ───────────────────────────────────────────────────────────────

/// `CalendarInputError` (400) or any other thrown error (502).
enum CalErr {
    Input(String),
    Other(String),
}

impl From<Failure> for CalErr {
    fn from(f: Failure) -> Self {
        Self::Other(f.to_string())
    }
}

impl From<sqlx::Error> for CalErr {
    fn from(e: sqlx::Error) -> Self {
        Self::Other(e.to_string())
    }
}

fn input(m: impl Into<String>) -> CalErr {
    CalErr::Input(m.into())
}

fn failure_reply(e: CalErr) -> Reply {
    match e {
        CalErr::Input(m) => err(StatusCode::BAD_REQUEST, &m),
        CalErr::Other(m) => err(StatusCode::BAD_GATEWAY, &m),
    }
}

fn err(status: StatusCode, m: &str) -> Reply {
    Reply::status(status, json!({ "error": m }))
}

// ── schema checks (Elysia's 422) ─────────────────────────────────────────

fn invalid() -> Failure {
    Failure::Validation("request".into())
}

fn body(bytes: &Bytes) -> Result<Obj, Failure> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(invalid()),
    }
}

fn opt_str<'a>(b: &'a Obj, k: &str, min: usize, max: usize) -> Result<Option<&'a str>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::String(s)) if (min..=max).contains(&js::utf16_len(s)) => Ok(Some(s)),
        _ => Err(invalid()),
    }
}

fn req_str<'a>(b: &'a Obj, k: &str, min: usize, max: usize) -> Result<&'a str, Failure> {
    opt_str(b, k, min, max)?.ok_or_else(invalid)
}

fn opt_bool(b: &Obj, k: &str) -> Result<Option<bool>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        _ => Err(invalid()),
    }
}

fn opt_literal<'a>(b: &'a Obj, k: &str, allowed: &[&str]) -> Result<Option<&'a str>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(Some(s)),
        _ => Err(invalid()),
    }
}

fn str_list(v: Option<&Value>, max_items: usize) -> Result<Option<Vec<String>>, Failure> {
    match v {
        None => Ok(None),
        Some(Value::Array(a)) if a.len() <= max_items => a
            .iter()
            .map(|x| match x {
                Value::String(s) if (3..=320).contains(&js::utf16_len(s)) => Ok(s.clone()),
                _ => Err(invalid()),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => Err(invalid()),
    }
}

fn query(raw: Option<&str>, keys: &[&str]) -> Result<HashMap<String, String>, Failure> {
    let mut out = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        if keys.contains(&k.as_ref()) && out.insert(k.into_owned(), v.into_owned()).is_some() {
            return Err(invalid());
        }
    }
    Ok(out)
}

/// The common target members: `provider`, `account?`, `calendarId?`.
struct Target {
    provider: String,
    account: Option<String>,
    calendar_id: Option<String>,
}

fn target_of(b: &Obj) -> Result<Target, Failure> {
    Ok(Target {
        provider: opt_literal(b, "provider", &PROVIDERS)?
            .ok_or_else(invalid)?
            .to_owned(),
        account: opt_str(b, "account", 3, 320)?.map(str::to_owned),
        calendar_id: opt_str(b, "calendarId", 1, 1024)?.map(str::to_owned),
    })
}

fn event_id(id: &str) -> Result<(), Failure> {
    if (1..=2048).contains(&js::utf16_len(id)) {
        Ok(())
    } else {
        Err(invalid())
    }
}

// ── access ───────────────────────────────────────────────────────────────

/// `allowed`: signed in, in the personal workspace.
fn allowed(p: &Principal) -> Result<&str, Reply> {
    let Some(u) = p.user.as_ref() else {
        return Err(err(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    if matches!(p.workspace, Some(Workspace::Shared { .. })) {
        return Err(err(
            StatusCode::FORBIDDEN,
            "Switch to your personal workspace to access your connected calendars.",
        ));
    }
    Ok(&u.id)
}

/// The per-request calendar client.
struct Cal<'a> {
    native: &'a Native,
    user: &'a str,
    manager: OAuthManager,
    http: reqwest::Client,
}

impl<'a> Cal<'a> {
    async fn new(native: &'a Native, user: &'a str) -> Result<Self, Failure> {
        Ok(Self {
            native,
            user,
            manager: OAuthManager::new(native.db.clone(), native.vault_keys().await?),
            http: reqwest::Client::new(),
        })
    }

    fn db(&self) -> &PgPool {
        &self.native.db
    }

    async fn token(&self, provider: &str, account: Option<&str>) -> Option<String> {
        self.manager
            .valid_token_for(self.user, provider, account)
            .await
            .ok()
            .flatten()
    }

    /// `defaultFetchJson`.
    async fn fetch_json(&self, url: &str, token: &str, graph: bool) -> Result<Value, String> {
        let mut req = self.http.get(url).bearer_auth(token).timeout(LIST_TIMEOUT);
        if graph {
            req = req.header("Prefer", "outlook.timezone=\"UTC\"");
        }
        let res = req.send().await.map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("calendar API {}", res.status().as_u16()));
        }
        res.json().await.map_err(|e| e.to_string())
    }

    /// `providerCall` with the operation's account.
    async fn call(
        &self,
        provider: &str,
        account: Option<&str>,
        method: reqwest::Method,
        url: &str,
        what: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response, CalErr> {
        let Some(token) = self.token(provider, account).await else {
            return Err(input(
                "This calendar is not connected. Connect it in Settings → Integrations.",
            ));
        };
        let mut req = self
            .http
            .request(method, url)
            .bearer_auth(token)
            .timeout(WRITE_TIMEOUT);
        if let Some(b) = body {
            req = req.json(b);
        }
        if provider == "microsoft" && url.contains("getSchedule") {
            req = req.header("Prefer", "outlook.timezone=\"UTC\"");
        }
        let res = req.send().await.map_err(|e| CalErr::Other(e.to_string()))?;
        if !res.status().is_success() {
            return Err(CalErr::Other(format!(
                "The calendar provider {what} (HTTP {}).",
                res.status().as_u16()
            )));
        }
        Ok(res)
    }

    async fn read(
        &self,
        provider: &str,
        account: Option<&str>,
        url: &str,
        what: &str,
        utc: bool,
    ) -> Result<Value, CalErr> {
        let Some(token) = self.token(provider, account).await else {
            return Err(input(
                "This calendar is not connected. Connect it in Settings → Integrations.",
            ));
        };
        let mut req = self.http.get(url).bearer_auth(token).timeout(WRITE_TIMEOUT);
        if utc {
            req = req.header("Prefer", "outlook.timezone=\"UTC\"");
        }
        let res = req.send().await.map_err(|e| CalErr::Other(e.to_string()))?;
        if !res.status().is_success() {
            return Err(CalErr::Other(format!(
                "The calendar provider {what} (HTTP {}).",
                res.status().as_u16()
            )));
        }
        res.json().await.map_err(|e| CalErr::Other(e.to_string()))
    }

    /// `otherAccounts`: the further accounts' addresses.
    async fn other_accounts(&self, provider: &str) -> Vec<String> {
        crate::routes::oauth_rest::other_accounts(self.db(), self.user, provider)
            .await
            .unwrap_or_default()
    }
}

// ── the calendar list ────────────────────────────────────────────────────

#[derive(Clone)]
struct Listed {
    calendars: Vec<Obj>,
    providers: Vec<&'static str>,
    partial: bool,
}

fn hex_color(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    (s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| s.to_lowercase())
}

fn trimmed(v: Option<&Value>) -> Option<String> {
    let t = js::trim(v?.as_str()?);
    (!t.is_empty()).then(|| t.to_owned())
}

/// `parseGoogleCalendars`.
fn parse_google_calendars(r: &Value) -> Vec<Obj> {
    let Some(items) = r.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if js_truthy(item.get("deleted")) {
            continue;
        }
        let primary = item.get("primary") == Some(&Value::Bool(true));
        let role = item.get("accessRole").and_then(Value::as_str);
        let shared = !primary && role != Some("owner");
        let name = item
            .get("summaryOverride")
            .filter(|v| !v.is_null())
            .or_else(|| item.get("summary"))
            .and_then(|v| trimmed(Some(v)))
            .unwrap_or_else(|| id.to_owned());
        let mut c = Obj::new();
        c.insert("provider".into(), "google".into());
        c.insert("id".into(), id.into());
        c.insert("name".into(), name.into());
        if let Some(col) = hex_color(item.get("backgroundColor")) {
            c.insert("color".into(), col.into());
        }
        c.insert("primary".into(), primary.into());
        c.insert(
            "readOnly".into(),
            matches!(role, Some("reader" | "freeBusyReader")).into(),
        );
        c.insert("shared".into(), shared.into());
        if shared && is_plain_address(id) && !id.ends_with(".calendar.google.com") {
            c.insert("owner".into(), id.into());
        }
        let visible = primary
            || (item.get("selected") == Some(&Value::Bool(true))
                && item.get("hidden") != Some(&Value::Bool(true)));
        c.insert("defaultVisible".into(), visible.into());
        out.push(c);
    }
    out
}

/// `^[^@\s]+@[^@\s]+$`.
fn is_plain_address(s: &str) -> bool {
    let ok = |p: &str| !p.is_empty() && !p.contains(|c: char| c == '@' || c.is_whitespace());
    s.split_once('@').is_some_and(|(a, b)| ok(a) && ok(b))
}

fn js_truthy(v: Option<&Value>) -> bool {
    octipus_tools::truthy(v)
}

/// `parseGraphCalendars`.
fn parse_graph_calendars(r: &Value) -> Vec<Obj> {
    const OUTLOOK: [(&str, &str); 9] = [
        ("lightBlue", "#4a90d9"),
        ("lightGreen", "#4f9d69"),
        ("lightOrange", "#d98236"),
        ("lightGray", "#7f8b94"),
        ("lightYellow", "#b8951f"),
        ("lightTeal", "#2f9c95"),
        ("lightPink", "#d0669a"),
        ("lightBrown", "#9a7355"),
        ("lightRed", "#d0554f"),
    ];
    let Some(items) = r.get("value").and_then(Value::as_array) else {
        return Vec::new();
    };
    let owner_of = |c: &Value| {
        c.pointer("/owner/address")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
    };
    let me = items
        .iter()
        .find(|c| js_truthy(c.get("isDefaultCalendar")))
        .and_then(owner_of);
    let mut out = Vec::new();
    for item in items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let owner = owner_of(item).filter(|o| !o.is_empty());
        let default = js_truthy(item.get("isDefaultCalendar"));
        let shared = !default
            && me.as_ref().is_some_and(|m| !m.is_empty())
            && owner.is_some()
            && owner != me;
        let color = hex_color(item.get("hexColor")).or_else(|| {
            let named = item.get("color").and_then(Value::as_str).unwrap_or("");
            OUTLOOK
                .iter()
                .find(|(k, _)| *k == named)
                .map(|(_, v)| (*v).to_owned())
        });
        let mut c = Obj::new();
        c.insert("provider".into(), "microsoft".into());
        c.insert("id".into(), id.into());
        c.insert(
            "name".into(),
            trimmed(item.get("name"))
                .unwrap_or_else(|| "Calendar".into())
                .into(),
        );
        if let Some(col) = color {
            c.insert("color".into(), col.into());
        }
        c.insert(
            "primary".into(),
            (item.get("isDefaultCalendar") == Some(&Value::Bool(true))).into(),
        );
        c.insert(
            "readOnly".into(),
            (item.get("canEdit") == Some(&Value::Bool(false))).into(),
        );
        c.insert("shared".into(), shared.into());
        if shared {
            let o = trimmed(item.pointer("/owner/name")).or(owner);
            if let Some(o) = o {
                c.insert("owner".into(), o.into());
            }
        }
        c.insert("defaultVisible".into(), (!shared).into());
        out.push(c);
    }
    out
}

fn b(c: &Obj, k: &str) -> bool {
    c.get(k) == Some(&Value::Bool(true))
}

fn s<'v>(c: &'v Obj, k: &str) -> &'v str {
    c.get(k).and_then(Value::as_str).unwrap_or("")
}

/// `listCalendars`.
async fn list_calendars(cal: &Cal<'_>) -> Listed {
    let (google, graph) = roots();
    let sources = [
        (
            "google",
            format!("{google}/calendar/v3/users/me/calendarList?maxResults=250"),
        ),
        (
            "microsoft",
            format!(
                "{graph}/v1.0/me/calendars?$select=id,name,color,hexColor,isDefaultCalendar,canEdit,owner&$top=100"
            ),
        ),
    ];
    let results =
        futures_util::future::join_all(sources.iter().map(|(provider, url)| async move {
            let token = cal.token(provider, None).await?;
            let others = cal.other_accounts(provider).await;
            let read = |account: Option<String>| {
                let token = token.clone();
                async move {
                    let own = match &account {
                        Some(a) => cal.token(provider, Some(a)).await,
                        None => Some(token),
                    };
                    let got = match own {
                        None => Err("account not connected".to_owned()),
                        Some(t) => cal.fetch_json(url, &t, false).await,
                    };
                    match got {
                        Ok(r) => {
                            let mut list = if *provider == "google" {
                                parse_google_calendars(&r)
                            } else {
                                parse_graph_calendars(&r)
                            };
                            if let Some(a) = &account {
                                for c in &mut list {
                                    c.insert("account".into(), a.clone().into());
                                }
                            }
                            list.sort_by(|x, y| {
                                b(y, "primary")
                                    .cmp(&b(x, "primary"))
                                    .then(b(x, "shared").cmp(&b(y, "shared")))
                                    .then_with(|| locale_cmp(s(x, "name"), s(y, "name")))
                            });
                            (false, list)
                        }
                        Err(e) => {
                            tracing::warn!(
                                err = e,
                                user = cal.user,
                                provider,
                                "calendar: could not list calendars for an account"
                            );
                            (true, Vec::new())
                        }
                    }
                }
            };
            let mut all = vec![read(None).await];
            all.extend(
                futures_util::future::join_all(others.into_iter().map(|a| read(Some(a)))).await,
            );
            Some((
                *provider,
                all.iter().any(|a| a.0),
                all[0].0,
                all.into_iter().flat_map(|a| a.1).collect::<Vec<_>>(),
            ))
        }))
        .await;
    let connected: Vec<_> = results.into_iter().flatten().collect();
    Listed {
        partial: connected.iter().any(|r| r.1),
        providers: connected.iter().filter(|r| !r.2).map(|r| r.0).collect(),
        calendars: connected.into_iter().flat_map(|r| r.3).collect(),
    }
}

/// `localeCompare` for calendar names: case-insensitive first, then as is.
// ponytail: ICU collation is not ported; ASCII-case folding covers the
// names a calendar list shows. Use an ICU collator if ordering complaints come.
fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| b.cmp(a))
}

/// `calendarKey`.
fn calendar_key(c: &Obj) -> String {
    match c.get("account").and_then(Value::as_str) {
        Some(a) => format!("{}:{a}:{}", s(c, "provider"), s(c, "id")),
        None => format!("{}:{}", s(c, "provider"), s(c, "id")),
    }
}

/// `validateCalendarPreferences`.
fn validate_preferences(input: &Value) -> Result<Obj, &'static str> {
    let Value::Object(raw) = input else {
        return Err("preferences must be an object");
    };
    let mut out = Obj::new();
    if let Some(v) = raw.get("visible") {
        let Some(list) = v.as_array().filter(|l| l.len() <= MAX_VISIBLE) else {
            return Err("visible is a list of at most 200 calendars");
        };
        let mut seen: Vec<Value> = Vec::new();
        for key in list {
            let ok = key.as_str().is_some_and(|k| {
                js::utf16_len(k) <= 600
                    && (k
                        .strip_prefix("google:")
                        .or_else(|| k.strip_prefix("microsoft:")))
                    .is_some_and(|rest| {
                        rest.chars()
                            .any(|c| c != '\n' && c != '\r' && c != '\u{2028}' && c != '\u{2029}')
                    })
            });
            if !ok {
                return Err("each visible calendar is \"google:<id>\" or \"microsoft:<id>\"");
            }
            if !seen.contains(key) {
                seen.push(key.clone());
            }
        }
        out.insert("visible".into(), Value::Array(seen));
    }
    if let Some(v) = raw.get("hideDeclined") {
        let Value::Bool(h) = v else {
            return Err("hideDeclined is true or false");
        };
        out.insert("hideDeclined".into(), (*h).into());
    }
    Ok(out)
}

/// `getCalendarPreferences`.
async fn preferences(db: &PgPool, user: &str) -> Result<Obj, Failure> {
    let stored: Option<Option<String>> = sqlx::query_scalar(
        "SELECT (preferences -> 'calendar')::text FROM users WHERE id = $1::uuid",
    )
    .bind(user)
    .fetch_optional(db)
    .await?;
    let Some(v) = stored
        .flatten()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return Ok(Obj::new());
    };
    if !js_truthy(Some(&v)) {
        return Ok(Obj::new());
    }
    Ok(validate_preferences(&v).unwrap_or_default())
}

struct View {
    calendars: Vec<Obj>,
    providers: Vec<&'static str>,
    partial: bool,
    preferences: Obj,
}

/// `calendarView`.
async fn calendar_view(cal: &Cal<'_>, fresh: bool) -> Result<View, Failure> {
    let kept = (!fresh)
        .then(|| {
            lock(&CACHE)
                .get(cal.user)
                .filter(|k| k.at.elapsed() < CACHE_TTL)
                .map(|k| k.listed.clone())
        })
        .flatten();
    let listed = if let Some(l) = kept {
        l
    } else {
        let changes = lock(&CHANGES).get(cal.user).copied();
        let l = list_calendars(cal).await;
        if !l.partial && lock(&CHANGES).get(cal.user).copied() == changes {
            let mut c = lock(&CACHE);
            c.insert(
                cal.user.to_owned(),
                Kept {
                    at: Instant::now(),
                    listed: l.clone(),
                },
            );
            if c.len() > 5000 {
                c.clear();
            }
        }
        l
    };
    let prefs = preferences(cal.db(), cal.user).await?;
    let chosen: Option<Vec<&str>> = prefs
        .get("visible")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect());
    let calendars = listed
        .calendars
        .into_iter()
        .map(|mut c| {
            let default = c.remove("defaultVisible") == Some(Value::Bool(true));
            let visible = chosen
                .as_ref()
                .map_or(default, |set| set.contains(&calendar_key(&c).as_str()));
            c.insert("visible".into(), visible.into());
            c
        })
        .collect();
    Ok(View {
        calendars,
        providers: listed.providers,
        partial: listed.partial,
        preferences: prefs,
    })
}

/// `microsoftSharedAccess`.
async fn microsoft_shared_access(cal: &Cal<'_>) -> Value {
    let Ok(status) = cal.manager.connection_status(cal.user, "microsoft").await else {
        return Value::Null;
    };
    if status.get("connected") != Some(&Value::Bool(true)) {
        return Value::Null;
    }
    let scopes = status.get("scopes").and_then(Value::as_array);
    Value::Bool(scopes.is_some_and(|l| {
        l.iter().filter_map(Value::as_str).any(|sc| {
            let tail = sc.rsplit('/').next().unwrap_or(sc).to_lowercase();
            tail == "calendars.read.shared" || tail == "calendars.readwrite.shared"
        })
    }))
}

// ── events ───────────────────────────────────────────────────────────────

fn https_url(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    url::Url::parse(s)
        .ok()
        .filter(|u| u.scheme() == "https")
        .map(|_| s.to_owned())
}

fn attendee(name: Option<&Value>, email: Option<&Value>, response: Option<&str>) -> Option<Value> {
    let n = name
        .and_then(Value::as_str)
        .map(js::trim)
        .filter(|s| !s.is_empty());
    let e = email
        .and_then(Value::as_str)
        .map(js::trim)
        .filter(|s| !s.is_empty());
    if n.is_none() && e.is_none() {
        return None;
    }
    let mut o = Obj::new();
    if let Some(n) = n {
        o.insert("name".into(), n.into());
    }
    if let Some(e) = e {
        o.insert("email".into(), e.into());
    }
    if let Some(r) = response {
        o.insert("response".into(), r.into());
    }
    Some(Value::Object(o))
}

fn google_response(v: Option<&Value>) -> Option<&'static str> {
    match v.and_then(Value::as_str)? {
        "accepted" => Some("accepted"),
        "declined" => Some("declined"),
        "tentative" => Some("tentative"),
        "needsAction" => Some("needsAction"),
        _ => None,
    }
}

fn graph_response(v: Option<&Value>) -> Option<&'static str> {
    match v.and_then(Value::as_str)? {
        "accepted" => Some("accepted"),
        "declined" => Some("declined"),
        "tentativelyAccepted" => Some("tentative"),
        "notResponded" => Some("needsAction"),
        _ => None,
    }
}

fn iso_of(raw: &str) -> Option<String> {
    js::date::iso_string(js::date::parse(raw)?)
}

/// Title, `untitled`, start, allDay, attendees, provider — in Node's key order.
fn head(
    id: &str,
    title: Option<&Value>,
    start: String,
    all_day: bool,
    attendees: Vec<Value>,
    provider: &str,
) -> Obj {
    let t = trimmed(title);
    let mut e = Obj::new();
    e.insert("id".into(), id.into());
    e.insert(
        "title".into(),
        t.clone().unwrap_or_else(|| "(no title)".into()).into(),
    );
    if t.is_none() {
        e.insert("untitled".into(), true.into());
    }
    e.insert("start".into(), start.into());
    e.insert("allDay".into(), all_day.into());
    e.insert("attendees".into(), Value::Array(attendees));
    e.insert("provider".into(), provider.into());
    e
}

/// `parseGoogleEvents`.
fn parse_google_events(r: &Value) -> Vec<Obj> {
    let Some(items) = r.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if item.get("status").and_then(Value::as_str) == Some("cancelled") {
            continue;
        }
        let pick = |o: &str, k: &str| {
            item.pointer(&format!("/{o}/{k}"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let start_dt = pick("start", "dateTime");
        let Some(start_raw) = start_dt.or_else(|| pick("start", "date")) else {
            continue;
        };
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let all_day = start_dt.is_none();
        let at = |raw: &str| {
            if all_day {
                Some(format!("{raw}T00:00:00.000Z"))
            } else {
                iso_of(raw)
            }
        };
        // `new Date(bad).toISOString()` throws: Node's read of that page fails.
        let Some(start) = at(start_raw) else { continue };
        let attendees = item
            .get("attendees")
            .and_then(Value::as_array)
            .map(|l| {
                l.iter()
                    .filter(|a| !js_truthy(a.get("resource")))
                    .filter_map(|a| {
                        attendee(
                            a.get("displayName"),
                            a.get("email"),
                            google_response(a.get("responseStatus")),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut e = head(id, item.get("summary"), start, all_day, attendees, "google");
        if let Some(end) = pick("end", "dateTime")
            .or_else(|| pick("end", "date"))
            .and_then(at)
        {
            e.insert("end".into(), end.into());
        }
        if let Some(d) = trimmed(item.get("description")) {
            e.insert("description".into(), d.into());
        }
        if let Some(l) = trimmed(item.get("location")) {
            e.insert("location".into(), l.into());
        }
        if let Some(o) = attendee(
            item.pointer("/organizer/displayName"),
            item.pointer("/organizer/email"),
            None,
        ) {
            e.insert("organizer".into(), o);
        }
        let mine = item
            .get("attendees")
            .and_then(Value::as_array)
            .and_then(|l| l.iter().find(|a| js_truthy(a.get("self"))))
            .and_then(|a| google_response(a.get("responseStatus")));
        if let Some(m) = mine {
            e.insert("responseStatus".into(), m.into());
        }
        let video = item
            .pointer("/conferenceData/entryPoints")
            .and_then(Value::as_array)
            .and_then(|l| {
                l.iter()
                    .find(|p| p.get("entryPointType").and_then(Value::as_str) == Some("video"))
            })
            .and_then(|p| p.get("uri"));
        if let Some(m) = https_url(item.get("hangoutLink")).or_else(|| https_url(video)) {
            e.insert("meetingUrl".into(), m.into());
        }
        if let Some(series) = item.get("recurringEventId").filter(|v| js_truthy(Some(v))) {
            e.insert("recurring".into(), true.into());
            e.insert("seriesId".into(), series.clone());
        }
        if item.get("transparency").and_then(Value::as_str) == Some("transparent") {
            e.insert("showAs".into(), "free".into());
        }
        if let Some(w) = https_url(item.get("htmlLink")) {
            e.insert("webUrl".into(), w.into());
        }
        out.push(e);
    }
    out
}

/// `graphAllDayDate`.
fn graph_all_day_date(utc: &str, zone: Option<&str>) -> String {
    const FAR_EAST: [&str; 27] = [
        "new zealand",
        "auckland",
        "chatham",
        "fiji",
        "tonga",
        "samoa",
        "apia",
        "kamchatka",
        "magadan",
        "line islands",
        "kiritimati",
        "tarawa",
        "majuro",
        "kwajalein",
        "funafuti",
        "wake",
        "wallis",
        "nauru",
        "fakaofo",
        "enderbury",
        "kanton",
        "anadyr",
        "utc+12",
        "utc+13",
        "utc+14",
        "",
        "",
    ];
    let Some(ms) = js::date::parse(utc) else {
        return utc.chars().take(10).collect();
    };
    #[allow(clippy::cast_possible_truncation)]
    let at = chrono::DateTime::from_timestamp_millis(ms as i64).unwrap_or_default();
    let minutes = chrono::Timelike::hour(&at) * 60 + chrono::Timelike::minute(&at);
    let z = zone.unwrap_or("").to_lowercase();
    let far = FAR_EAST.iter().any(|f| !f.is_empty() && z.contains(f));
    let ahead = minutes > 12 * 60 || (minutes >= 10 * 60 && far);
    let day = at.date_naive();
    let day = if ahead {
        day.succ_opt().unwrap_or(day)
    } else {
        day
    };
    day.format("%Y-%m-%d").to_string()
}

fn utc_suffix(raw: &str) -> String {
    if raw.ends_with('Z') {
        raw.to_owned()
    } else {
        format!("{raw}Z")
    }
}

/// `parseGraphEvents`.
fn parse_graph_events(r: &Value) -> Vec<Obj> {
    let Some(items) = r.get("value").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if js_truthy(item.get("isCancelled")) {
            continue;
        }
        let (Some(id), Some(start_dt)) = (
            item.get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            item.pointer("/start/dateTime")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        ) else {
            continue;
        };
        let all_day = item.get("isAllDay") == Some(&Value::Bool(true));
        let start_raw = utc_suffix(start_dt);
        if js::date::parse(&start_raw).is_none() {
            continue;
        }
        let zone = item.get("originalStartTimeZone").and_then(Value::as_str);
        let at = |raw: &str| {
            if all_day {
                Some(format!("{}T00:00:00.000Z", graph_all_day_date(raw, zone)))
            } else {
                iso_of(raw)
            }
        };
        let Some(start) = at(&start_raw) else {
            continue;
        };
        let attendees = item
            .get("attendees")
            .and_then(Value::as_array)
            .map(|l| {
                l.iter()
                    .filter(|a| a.get("type").and_then(Value::as_str) != Some("resource"))
                    .filter_map(|a| {
                        attendee(
                            a.pointer("/emailAddress/name"),
                            a.pointer("/emailAddress/address"),
                            graph_response(a.pointer("/status/response")),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut e = head(
            id,
            item.get("subject"),
            start,
            all_day,
            attendees,
            "microsoft",
        );
        if let Some(end_dt) = item
            .pointer("/end/dateTime")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let end_raw = utc_suffix(end_dt);
            if js::date::parse(&end_raw).is_some()
                && let Some(end) = at(&end_raw)
            {
                e.insert("end".into(), end.into());
            }
        }
        if let Some(d) = trimmed(item.get("bodyPreview")) {
            e.insert("description".into(), d.into());
        }
        if let Some(l) = trimmed(item.pointer("/location/displayName")) {
            e.insert("location".into(), l.into());
        }
        if let Some(o) = attendee(
            item.pointer("/organizer/emailAddress/name"),
            item.pointer("/organizer/emailAddress/address"),
            None,
        ) {
            e.insert("organizer".into(), o);
        }
        if let Some(m) = graph_response(item.pointer("/responseStatus/response")) {
            e.insert("responseStatus".into(), m.into());
        }
        if let Some(m) = https_url(item.pointer("/onlineMeeting/joinUrl"))
            .or_else(|| https_url(item.get("onlineMeetingUrl")))
        {
            e.insert("meetingUrl".into(), m.into());
        }
        let kind = item.get("type").and_then(Value::as_str);
        let series = item.get("seriesMasterId").filter(|v| js_truthy(Some(v)));
        if series.is_some() || matches!(kind, Some("occurrence" | "exception")) {
            e.insert("recurring".into(), true.into());
        }
        if let Some(sid) = series {
            e.insert("seriesId".into(), sid.clone());
        }
        let show = match item.get("showAs").and_then(Value::as_str) {
            Some("free" | "workingElsewhere") => Some("free"),
            Some("tentative") => Some("tentative"),
            Some("oof") => Some("away"),
            _ => None,
        };
        if let Some(sh) = show {
            e.insert("showAs".into(), sh.into());
        }
        if let Some(w) = https_url(item.get("webLink")) {
            e.insert("webUrl".into(), w.into());
        }
        out.push(e);
    }
    out
}

/// `googleNextPage`.
fn google_next(r: &Value, first: &str) -> Option<String> {
    let t = r.get("nextPageToken")?.as_str()?;
    (!t.is_empty() && js::utf16_len(t) <= 2048).then(|| format!("{first}&pageToken={}", enc(t)))
}

/// `graphNextPage`: only on Graph's own host and the caller's own API.
fn graph_next(r: &Value) -> Option<String> {
    let link = r.get("@odata.nextLink")?.as_str()?;
    let u = url::Url::parse(link).ok()?;
    let (_, graph) = roots();
    let root = url::Url::parse(&graph).ok()?;
    let ok = u.scheme() == root.scheme()
        && u.host_str() == root.host_str()
        && u.port() == root.port()
        && u.username().is_empty()
        && u.path().starts_with("/v1.0/me/");
    ok.then(|| u.to_string())
}

/// `listCalendarEvents(…, { limit: 250, allPages: true, calendars })`.
#[allow(clippy::too_many_lines)] // one provider loop, as events.ts
async fn list_events(cal: &Cal<'_>, from: &str, to: &str, calendars: &[Obj]) -> Value {
    let (google, graph) = roots();
    let limit = 250;
    let failed_names: Mutex<Vec<String>> = Mutex::default();
    let per_provider = PROVIDERS.map(|provider| {
        let (google, graph, failed_names) = (&google, &graph, &failed_names);
        async move {
            let Some(token) = cal.token(provider, None).await else {
                return (Vec::new(), None, false, false);
            };
            let read = |c: &Obj| {
                let token = token.clone();
                let c = c.clone();
                async move {
                    let account = c.get("account").and_then(Value::as_str).map(str::to_owned);
                    let own = match &account {
                        Some(a) => cal.token(provider, Some(a)).await,
                        None => Some(token),
                    }
                    .ok_or("account not connected")?;
                    let id = s(&c, "id");
                    let first = if provider == "google" {
                        format!(
                            "{google}/calendar/v3/calendars/{}/events?timeMin={}&timeMax={}&singleEvents=true&orderBy=startTime&maxResults={limit}",
                            enc(id), enc(from), enc(to)
                        )
                    } else {
                        format!(
                            "{graph}/v1.0/me/calendars/{}/calendarView?startDateTime={}&endDateTime={}&$select={GRAPH_SELECT}&$orderby=start/dateTime&$top={limit}",
                            enc(id), enc(from), enc(to)
                        )
                    };
                    let mut parsed = Vec::new();
                    let mut url = Some(first.clone());
                    let mut truncated = false;
                    while let Some(u) = url {
                        let r = cal.fetch_json(&u, &own, provider == "microsoft").await?;
                        parsed.extend(if provider == "google" { parse_google_events(&r) } else { parse_graph_events(&r) });
                        let next = if provider == "google" { google_next(&r, &first) } else { graph_next(&r) };
                        let raw_more = js_truthy(r.get("nextPageToken")) || js_truthy(r.get("@odata.nextLink"));
                        match next {
                            None => {
                                truncated = raw_more;
                                url = None;
                            }
                            Some(_) if parsed.len() >= MAX_EVENTS_PER_CALENDAR => {
                                truncated = true;
                                url = None;
                            }
                            n => url = n,
                        }
                    }
                    let events: Vec<Obj> = parsed
                        .into_iter()
                        .map(|mut e| {
                            if let Some(a) = &account {
                                e.insert("account".into(), a.clone().into());
                            }
                            e.insert("calendarId".into(), id.into());
                            e.insert("calendarName".into(), c.get("name").cloned().unwrap_or_default());
                            if let Some(col) = c.get("color") {
                                e.insert("color".into(), col.clone());
                            }
                            if b(&c, "readOnly") {
                                e.insert("readOnly".into(), true.into());
                            }
                            e
                        })
                        .collect();
                    Ok::<_, String>((truncated, events))
                }
            };
            let mine: Vec<&Obj> = calendars.iter().filter(|c| s(c, "provider") == provider).collect();
            let mut pages = Vec::new();
            // `mapLimit(…, 4)`, results in calendar order.
            for chunk in mine.chunks(4) {
                for (c, r) in chunk.iter().zip(futures_util::future::join_all(chunk.iter().map(|c| read(c))).await) {
                    pages.push(r.map_err(|e| {
                        tracing::warn!(err = e, user = cal.user, provider, "calendar: could not list events for one calendar");
                        lock(failed_names).push(s(c, "name").to_owned());
                    }));
                }
            }
            let failed = pages.iter().any(Result::is_err);
            let truncated = pages.iter().any(|p| p.as_ref().is_ok_and(|p| p.0));
            let events = pages.into_iter().filter_map(Result::ok).flat_map(|p| p.1).collect();
            (events, Some(provider), failed, truncated)
        }
    });
    let results = futures_util::future::join_all(per_provider).await;
    let mut events: Vec<Obj> = results.iter().flat_map(|r| r.0.clone()).collect();
    events.sort_by(|a, b| utf16_cmp(s(a, "start"), s(b, "start")));
    let mut out = json!({
        "events": events,
        "providers": results.iter().filter_map(|r| r.1).collect::<Vec<_>>(),
        "partial": results.iter().any(|r| r.2),
    });
    if results.iter().any(|r| r.3) {
        out["truncated"] = true.into();
    }
    let names = failed_names.into_inner().unwrap_or_default();
    if !names.is_empty() {
        out["failedCalendars"] = names.into();
    }
    out
}

/// `localeCompare` on ISO timestamps is their code-unit order.
fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn range(from: &str, to: &str, max_days: f64) -> Option<(String, String)> {
    let (f, t) = (js::date::parse(from)?, js::date::parse(to)?);
    (t > f && t - f <= max_days * 86_400_000.0)
        .then(|| Some((js::date::iso_string(f)?, js::date::iso_string(t)?)))
        .flatten()
}

// ── zones (recurrence.ts) ────────────────────────────────────────────────

/// `validTimeZone`.
async fn valid_time_zone(db: &PgPool, zone: &str) -> bool {
    let shape = js::utf16_len(zone) <= 64 && {
        let mut parts = zone.split('/');
        parts.next().is_some_and(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_')
        }) && parts.all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
        })
    };
    shape
        && octipus_memory::timezone::is_valid_timezone(db, zone)
            .await
            .unwrap_or(false)
}

/// `zoned(iso, zone)`: `(date, time, weekday)` on the zone's wall clock.
async fn zoned(db: &PgPool, iso: &str, zone: &str) -> Result<(String, String, String), CalErr> {
    let ms = js::date::parse(iso).ok_or_else(|| CalErr::Other("Invalid time value".into()))?;
    let row: (String, String, i32) = sqlx::query_as(
        "SELECT to_char(w, 'YYYY-MM-DD'), to_char(w, 'HH24:MI:SS'), extract(dow FROM w)::int
         FROM (SELECT to_timestamp($1 / 1000.0) AT TIME ZONE $2 AS w) z",
    )
    .bind(ms)
    .bind(zone)
    .fetch_one(db)
    .await?;
    let day = usize::try_from(row.2).unwrap_or(0) % 7;
    Ok((row.0, row.1, WEEKDAYS[day].to_owned()))
}

/// `wallTime`.
async fn wall_time(db: &PgPool, iso: &str, zone: &str) -> Result<String, CalErr> {
    let (d, t, _) = zoned(db, iso, zone).await?;
    Ok(format!("{d}T{t}"))
}

/// `instantInZone(date, '23:59:59', zone)` as an RRULE UNTIL stamp.
async fn until_stamp(db: &PgPool, date: &str, zone: &str) -> Result<String, CalErr> {
    let s: String = sqlx::query_scalar(
        "SELECT to_char(($1 || ' 23:59:59')::timestamp AT TIME ZONE $2 AT TIME ZONE 'UTC', 'YYYYMMDD\"T\"HH24MISS\"Z\"')",
    )
    .bind(date)
    .bind(zone)
    .fetch_one(db)
    .await?;
    Ok(s)
}

fn weekday_of(date: &str) -> &'static str {
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").map_or("SU", |d| {
        WEEKDAYS[chrono::Datelike::weekday(&d).num_days_from_sunday() as usize]
    })
}

/// `validateRecurrence`.
#[allow(clippy::cast_possible_truncation)] // whole numbers checked to 1..=730
fn validate_recurrence(input: &Value) -> Result<Obj, String> {
    let Value::Object(raw) = input else {
        return Err("recurrence must be an object".into());
    };
    let freq = raw
        .get("frequency")
        .and_then(Value::as_str)
        .filter(|f| ["daily", "weekly", "monthly", "yearly"].contains(f));
    let Some(freq) = freq else {
        return Err("recurrence.frequency is daily, weekly, monthly or yearly".into());
    };
    let int = |v: &Value| v.as_f64().filter(|f| f.fract() == 0.0);
    let mut out = Obj::new();
    out.insert("frequency".into(), freq.into());
    if let Some(i) = raw.get("interval") {
        let Some(n) = int(i).filter(|n| (1.0..=99.0).contains(n)) else {
            return Err("recurrence.interval is a whole number from 1 to 99".into());
        };
        if (n - 1.0).abs() > f64::EPSILON {
            out.insert("interval".into(), json!(n as i64));
        }
    }
    if let Some(d) = raw.get("byDay") {
        if freq != "weekly" {
            return Err("recurrence.byDay is only for weekly repeats".into());
        }
        let Some(list) = d.as_array().filter(|l| {
            !l.is_empty()
                && l.iter()
                    .all(|x| x.as_str().is_some_and(|x| WEEKDAYS.contains(&x)))
        }) else {
            return Err("recurrence.byDay lists weekdays: SU, MO, TU, WE, TH, FR, SA".into());
        };
        let days: Vec<Value> = WEEKDAYS
            .iter()
            .filter(|w| list.iter().any(|x| x.as_str() == Some(w)))
            .map(|w| Value::from(*w))
            .collect();
        out.insert("byDay".into(), days.into());
    }
    if raw.contains_key("until") && raw.contains_key("count") {
        return Err("a repeat ends on a date or after a number of times, not both".into());
    }
    if let Some(u) = raw.get("until") {
        let ok = u
            .as_str()
            .filter(|u| u.len() == 10 && chrono::NaiveDate::parse_from_str(u, "%Y-%m-%d").is_ok());
        let Some(u) = ok else {
            return Err("recurrence.until is a date (YYYY-MM-DD)".into());
        };
        out.insert("until".into(), u.into());
    }
    if let Some(c) = raw.get("count") {
        let Some(n) = int(c).filter(|n| (1.0..=730.0).contains(n)) else {
            return Err("recurrence.count is a whole number from 1 to 730".into());
        };
        out.insert("count".into(), json!(n as i64));
    }
    Ok(out)
}

/// `googleRecurrence`.
async fn google_recurrence(
    db: &PgPool,
    rule: &Obj,
    all_day: bool,
    zone: &str,
) -> Result<Value, CalErr> {
    let mut parts = vec![format!("FREQ={}", s(rule, "frequency").to_uppercase())];
    if let Some(i) = rule
        .get("interval")
        .and_then(Value::as_i64)
        .filter(|i| *i > 1)
    {
        parts.push(format!("INTERVAL={i}"));
    }
    if s(rule, "frequency") == "weekly"
        && let Some(days) = rule
            .get("byDay")
            .and_then(Value::as_array)
            .filter(|d| !d.is_empty())
    {
        parts.push(format!(
            "BYDAY={}",
            days.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if let Some(u) = rule.get("until").and_then(Value::as_str) {
        if all_day {
            parts.push(format!("UNTIL={}", u.replace('-', "")));
        } else {
            parts.push(format!("UNTIL={}", until_stamp(db, u, zone).await?));
        }
    }
    if let Some(c) = rule.get("count").and_then(Value::as_i64) {
        parts.push(format!("COUNT={c}"));
    }
    Ok(json!([format!("RRULE:{}", parts.join(";"))]))
}

/// `graphRecurrence`.
fn graph_recurrence(rule: &Obj, start_date: &str, zone: &str) -> Value {
    let mut it = start_date
        .split('-')
        .skip(1)
        .map(|p| p.parse::<i64>().unwrap_or(0));
    let (month, day) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    let interval = rule.get("interval").and_then(Value::as_i64).unwrap_or(1);
    let pattern = match s(rule, "frequency") {
        "daily" => json!({ "type": "daily", "interval": interval }),
        "weekly" => {
            let days: Vec<&str> = rule
                .get("byDay")
                .and_then(Value::as_array)
                .filter(|d| !d.is_empty())
                .map_or_else(
                    || vec![weekday_of(start_date)],
                    |d| d.iter().filter_map(Value::as_str).collect(),
                );
            let graph: Vec<&str> = days
                .iter()
                .filter_map(|d| WEEKDAYS.iter().position(|w| w == d).map(|i| GRAPH_DAYS[i]))
                .collect();
            json!({ "type": "weekly", "interval": interval, "daysOfWeek": graph, "firstDayOfWeek": "monday" })
        }
        "monthly" => json!({ "type": "absoluteMonthly", "interval": interval, "dayOfMonth": day }),
        _ => {
            json!({ "type": "absoluteYearly", "interval": interval, "dayOfMonth": day, "month": month })
        }
    };
    let range = if let Some(u) = rule.get("until") {
        json!({ "type": "endDate", "startDate": start_date, "endDate": u, "recurrenceTimeZone": zone })
    } else if let Some(c) = rule.get("count") {
        json!({ "type": "numbered", "startDate": start_date, "numberOfOccurrences": c, "recurrenceTimeZone": zone })
    } else {
        json!({ "type": "noEnd", "startDate": start_date, "recurrenceTimeZone": zone })
    };
    json!({ "pattern": pattern, "range": range })
}

/// `parseGoogleRecurrence`.
async fn parse_google_recurrence(
    db: &PgPool,
    lines: Option<&Value>,
    zone: Option<&str>,
) -> Option<Value> {
    let lines = lines?.as_array().filter(|l| !l.is_empty())?;
    let custom = Some(Value::from("custom"));
    let Some(line) = lines
        .first()
        .and_then(Value::as_str)
        .filter(|l| lines.len() == 1 && l.starts_with("RRULE:"))
    else {
        return custom;
    };
    let mut fields = Obj::new();
    for p in line[6..].split(';') {
        let mut kv = p.splitn(3, '=');
        let k = kv.next().unwrap_or("");
        fields.insert(k.into(), kv.next().map_or(Value::Null, Value::from));
    }
    if fields
        .keys()
        .any(|k| !["FREQ", "INTERVAL", "BYDAY", "UNTIL", "COUNT", "WKST"].contains(&k.as_str()))
    {
        return custom;
    }
    let f = |k: &str| {
        fields
            .get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    };
    let freq = f("FREQ").unwrap_or("").to_lowercase();
    if !["daily", "weekly", "monthly", "yearly"].contains(&freq.as_str()) {
        return custom;
    }
    let mut rule = Obj::new();
    rule.insert("frequency".into(), freq.clone().into());
    let num = |v: &str| js::string_to_number(v).map_or(Value::Null, |n| json!(n));
    if let Some(i) = f("INTERVAL") {
        rule.insert("interval".into(), num(i));
    }
    if let Some(d) = f("BYDAY") {
        let days: Vec<&str> = d.split(',').collect();
        if freq != "weekly" || days.iter().any(|x| !WEEKDAYS.contains(x)) {
            return custom;
        }
        rule.insert("byDay".into(), days.into());
    }
    if let Some(u) = f("UNTIL") {
        let b = u.as_bytes();
        if b.len() < 8 || !b[..8].iter().all(u8::is_ascii_digit) {
            return custom;
        }
        let date = format!("{}-{}-{}", &u[..4], &u[4..6], &u[6..8]);
        let timed = b.len() >= 16
            && b[8] == b'T'
            && b[9..15].iter().all(u8::is_ascii_digit)
            && b[15] == b'Z';
        let until = match zone {
            Some(z) if timed && valid_time_zone(db, z).await => {
                let iso = format!("{date}T{}:{}:{}Z", &u[9..11], &u[11..13], &u[13..15]);
                zoned(db, &iso, z).await.map_or(date.clone(), |w| w.0)
            }
            _ => date,
        };
        rule.insert("until".into(), until.into());
    }
    if let Some(c) = f("COUNT") {
        rule.insert("count".into(), num(c));
    }
    Some(validate_recurrence(&Value::Object(rule)).map_or_else(|_| "custom".into(), Value::Object))
}

/// `parseGraphRecurrence`.
fn parse_graph_recurrence(input: Option<&Value>) -> Option<Value> {
    let o = input.filter(|v| v.is_object())?;
    let custom = Some(Value::from("custom"));
    let (Some(pattern), Some(range)) = (
        o.get("pattern").filter(|v| js_truthy(Some(v))),
        o.get("range").filter(|v| js_truthy(Some(v))),
    ) else {
        return custom;
    };
    let freq = match pattern.get("type").and_then(Value::as_str) {
        Some("daily") => "daily",
        Some("weekly") => "weekly",
        Some("absoluteMonthly") => "monthly",
        Some("absoluteYearly") => "yearly",
        _ => return custom,
    };
    let mut rule = Obj::new();
    rule.insert("frequency".into(), freq.into());
    if let Some(i) = pattern
        .get("interval")
        .and_then(Value::as_f64)
        .filter(|i| *i > 1.0)
    {
        rule.insert("interval".into(), json!(i));
    }
    if freq == "weekly" {
        let days: Vec<Option<&str>> = pattern
            .get("daysOfWeek")
            .and_then(Value::as_array)
            .map(|l| {
                l.iter()
                    .map(|d| {
                        GRAPH_DAYS
                            .iter()
                            .position(|g| Some(*g) == d.as_str())
                            .map(|i| WEEKDAYS[i])
                    })
                    .collect()
            })
            .unwrap_or_default();
        if days.is_empty() || days.iter().any(Option::is_none) {
            return custom;
        }
        let ordered: Vec<&str> = WEEKDAYS
            .iter()
            .copied()
            .filter(|w| days.contains(&Some(w)))
            .collect();
        rule.insert("byDay".into(), ordered.into());
    }
    match (
        range.get("type").and_then(Value::as_str),
        range.get("endDate"),
        range.get("numberOfOccurrences"),
    ) {
        (Some("endDate"), Some(Value::String(e)), _) => {
            rule.insert(
                "until".into(),
                e.chars().take(10).collect::<String>().into(),
            );
        }
        (Some("numbered"), _, Some(n @ Value::Number(_))) => {
            rule.insert("count".into(), n.clone());
        }
        (Some("noEnd"), _, _) => {}
        _ => return custom,
    }
    Some(validate_recurrence(&Value::Object(rule)).map_or_else(|_| "custom".into(), Value::Object))
}

/// `parseGoogleReminder`: `None` follows the default; `Some(Null)` no reminder.
fn parse_google_reminder(r: Option<&Value>) -> Option<Value> {
    let r = r?;
    if r.get("useDefault") != Some(&Value::Bool(false)) {
        return None;
    }
    let min = r
        .get("overrides")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|o| o.get("minutes").and_then(Value::as_f64))
        .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.min(x))));
    Some(min.map_or(Value::Null, |m| json!(m)))
}

/// `shiftWallTime`.
fn shift_wall_time(wall: &str, delta_ms: f64) -> String {
    let trimmed = match wall.find('.') {
        Some(i) => format!(
            "{}{}",
            &wall[..i],
            &wall[i..].chars().take(4).collect::<String>()
        ),
        None => wall.to_owned(),
    };
    let at = js::date::parse(&format!("{trimmed}Z")).map(|m| m + delta_ms);
    match at.and_then(js::date::iso_string) {
        Some(iso) => iso
            .trim_end_matches('Z')
            .trim_end_matches(".000")
            .to_owned()
            .replace(".000", ""),
        None => "Invalid Date".into(),
    }
}

// ── writes (manage.ts) ───────────────────────────────────────────────────

/// `CalendarWrite`, checked at the route boundary.
struct Write {
    title: Option<String>,
    start: String,
    end: String,
    all_day: bool,
    location: Option<String>,
    description: Option<String>,
    attendees: Option<Vec<String>>,
    /// `None` absent; `Some(Null)` no reminder.
    reminder: Option<Value>,
    recurrence: Option<Obj>,
    time_zone: Option<String>,
}

fn is_event_address(a: &str) -> bool {
    let bad = |c: char| c.is_whitespace() || "@<>,;".contains(c);
    let Some((local, domain)) = a.split_once('@') else {
        return false;
    };
    if local.is_empty() || local.contains(bad) || domain.contains(bad) {
        return false;
    }
    // `[^…]+\.[^…]+`: a dot with something on both sides (backtracking: any dot).
    domain
        .char_indices()
        .any(|(i, c)| c == '.' && i > 0 && i + 1 < domain.len())
}

/// `mergeAttendees`.
fn merge_attendees(provider: &str, addresses: &[String], existing: &[Value]) -> Vec<Value> {
    let wanted: Vec<String> = addresses.iter().map(|a| a.to_lowercase()).collect();
    let addr = |a: &Value| {
        if provider == "google" {
            a.get("email")
        } else {
            a.pointer("/emailAddress/address")
        }
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
    };
    let kept: Vec<Value> = existing
        .iter()
        .filter(|a| {
            let resource = if provider == "google" {
                js_truthy(a.get("resource"))
            } else {
                a.get("type").and_then(Value::as_str) == Some("resource")
            };
            addr(a).is_some_and(|x| resource || wanted.contains(&x))
        })
        .map(|a| {
            if provider == "google" {
                a.clone()
            } else {
                json!({ "emailAddress": a.get("emailAddress"), "type": a.get("type").filter(|t| !t.is_null()).cloned().unwrap_or_else(|| "required".into()) })
            }
        })
        .collect();
    let known: Vec<String> = kept.iter().filter_map(addr).collect();
    let mut out = kept;
    for a in addresses
        .iter()
        .filter(|a| !known.contains(&a.to_lowercase()))
    {
        out.push(if provider == "google" {
            json!({ "email": a })
        } else {
            json!({ "emailAddress": { "address": a }, "type": "required" })
        });
    }
    out
}

/// `calendarWriteBody`.
#[allow(clippy::too_many_lines)] // Google then Graph, as manage.ts
async fn write_body(
    db: &PgPool,
    provider: &str,
    w: &Write,
    existing: Option<&[Value]>,
) -> Result<Obj, CalErr> {
    if w.title.as_deref().is_some_and(|t| js::trim(t).is_empty()) {
        return Err(input("An event title is required."));
    }
    let valid = |v: &str| {
        if w.all_day {
            v.len() == 10
                && chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d").is_ok()
                && js::date::parse(v).is_some()
        } else {
            let tail = v.find('T').map(|i| &v[i..]);
            let zoned = tail.is_some_and(|t| {
                t.ends_with('Z') || {
                    let b = t.as_bytes();
                    b.len() >= 6 && {
                        let o = &b[b.len() - 6..];
                        (o[0] == b'+' || o[0] == b'-')
                            && o[1].is_ascii_digit()
                            && o[2].is_ascii_digit()
                            && o[3] == b':'
                            && o[4].is_ascii_digit()
                            && o[5].is_ascii_digit()
                    }
                }
            });
            zoned && js::date::parse(v).is_some()
        }
    };
    let (sp, ep) = (js::date::parse(&w.start), js::date::parse(&w.end));
    if !valid(&w.start) || !valid(&w.end) || ep <= sp {
        return Err(input(
            "Choose a valid start and a later end. All-day end dates are exclusive.",
        ));
    }
    let attendees: Option<Vec<String>> = w.attendees.as_ref().map(|l| {
        l.iter()
            .map(|a| js::trim(a).to_owned())
            .filter(|a| !a.is_empty())
            .collect()
    });
    if let Some(a) = &attendees
        && (a.len() > MAX_ATTENDEES
            || a.iter()
                .any(|x| js::utf16_len(x) > 320 || !is_event_address(x)))
    {
        return Err(input(format!(
            "Attendees are email addresses, at most {MAX_ATTENDEES}."
        )));
    }
    if let Some(z) = &w.time_zone
        && !valid_time_zone(db, z).await
    {
        return Err(input("Unknown time zone."));
    }
    if w.recurrence.is_some() && w.time_zone.is_none() {
        return Err(input("A repeating event needs your time zone."));
    }
    let zone = if w.recurrence.is_some() {
        w.time_zone.clone().unwrap_or_default()
    } else {
        "UTC".into()
    };
    let guests = attendees
        .as_ref()
        .filter(|a| !a.is_empty() || existing.is_some())
        .map(|a| merge_attendees(provider, a, existing.unwrap_or_default()));
    let iso = |v: &str| {
        js::date::parse(v)
            .and_then(js::date::iso_string)
            .unwrap_or_default()
    };
    let mut o = Obj::new();
    if provider == "google" {
        if let Some(t) = &w.title {
            o.insert("summary".into(), js::trim(t).into());
        }
        let time = |v: &str| {
            if w.all_day {
                json!({ "date": v, "dateTime": null, "timeZone": null })
            } else {
                json!({ "date": null, "dateTime": iso(v), "timeZone": zone })
            }
        };
        o.insert("start".into(), time(&w.start));
        o.insert("end".into(), time(&w.end));
        if let Some(l) = &w.location {
            o.insert("location".into(), l.clone().into());
        }
        if let Some(d) = &w.description {
            o.insert("description".into(), d.clone().into());
        }
        if let Some(g) = guests {
            o.insert("attendees".into(), g.into());
        }
        if let Some(r) = &w.reminder {
            let overrides = if r.is_null() {
                json!([])
            } else {
                json!([{ "method": "popup", "minutes": r }])
            };
            o.insert(
                "reminders".into(),
                json!({ "useDefault": false, "overrides": overrides }),
            );
        }
        if let Some(rule) = &w.recurrence {
            o.insert(
                "recurrence".into(),
                google_recurrence(db, rule, w.all_day, &zone).await?,
            );
        }
        return Ok(o);
    }
    let mut time = Vec::new();
    for v in [&w.start, &w.end] {
        time.push(if w.all_day {
            json!({ "dateTime": format!("{v}T00:00:00"), "timeZone": if w.recurrence.is_some() { zone.as_str() } else { "UTC" } })
        } else if w.recurrence.is_some() {
            json!({ "dateTime": wall_time(db, v, &zone).await?, "timeZone": zone })
        } else {
            json!({ "dateTime": iso(v), "timeZone": "UTC" })
        });
    }
    if let Some(t) = &w.title {
        o.insert("subject".into(), js::trim(t).into());
    }
    o.insert("start".into(), time[0].clone());
    o.insert("end".into(), time[1].clone());
    o.insert("isAllDay".into(), w.all_day.into());
    if let Some(l) = &w.location {
        o.insert("location".into(), json!({ "displayName": l }));
    }
    if let Some(d) = &w.description {
        o.insert(
            "body".into(),
            json!({ "contentType": "Text", "content": d }),
        );
    }
    if let Some(g) = guests {
        o.insert("attendees".into(), g.into());
    }
    match &w.reminder {
        Some(Value::Null) => {
            o.insert("isReminderOn".into(), false.into());
        }
        Some(m) => {
            o.insert("isReminderOn".into(), true.into());
            o.insert("reminderMinutesBeforeStart".into(), m.clone());
        }
        None => {}
    }
    if let Some(rule) = &w.recurrence {
        let start_date = if w.all_day {
            w.start.clone()
        } else {
            zoned(db, &w.start, &zone).await?.0
        };
        o.insert(
            "recurrence".into(),
            graph_recurrence(rule, &start_date, &zone),
        );
    }
    Ok(o)
}

fn events_url(provider: &str, calendar_id: Option<&str>) -> String {
    let (google, graph) = roots();
    if provider == "google" {
        format!(
            "{google}/calendar/v3/calendars/{}/events",
            enc(calendar_id.unwrap_or("primary"))
        )
    } else {
        calendar_id.map_or_else(
            || format!("{graph}/v1.0/me/events"),
            |c| format!("{graph}/v1.0/me/calendars/{}/events", enc(c)),
        )
    }
}

fn event_url(provider: &str, id: &str, calendar_id: Option<&str>) -> String {
    format!("{}/{}", events_url(provider, calendar_id), enc(id))
}

fn notify_query(provider: &str, notify: bool) -> &'static str {
    if provider == "google" && notify {
        "?sendUpdates=all"
    } else {
        ""
    }
}

fn addresses_of(provider: &str, raw: &[Value]) -> Vec<String> {
    raw.iter()
        .filter_map(|a| {
            if provider == "google" {
                a.get("email")
            } else {
                a.pointer("/emailAddress/address")
            }
        })
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// `countGuests`.
fn count_guests(provider: &str, attendees: Option<&Value>, organizer: Option<&str>) -> usize {
    let Some(list) = attendees.and_then(Value::as_array) else {
        return 0;
    };
    if provider == "google" {
        return list
            .iter()
            .filter(|a| {
                js_truthy(Some(a))
                    && !js_truthy(a.get("self"))
                    && !js_truthy(a.get("organizer"))
                    && !js_truthy(a.get("resource"))
            })
            .count();
    }
    let own = organizer
        .map(|o| js::trim(o).to_lowercase())
        .filter(|o| !o.is_empty());
    list.iter()
        .filter(|a| {
            js_truthy(Some(a))
                && a.get("type").and_then(Value::as_str) != Some("resource")
                && own.as_ref().is_none_or(|o| {
                    a.pointer("/emailAddress/address")
                        .and_then(Value::as_str)
                        .map(|x| js::trim(x).to_lowercase())
                        .as_ref()
                        != Some(o)
                })
        })
        .count()
}

struct Op<'c, 'a> {
    cal: &'c Cal<'a>,
    provider: &'c str,
    account: Option<&'c str>,
    calendar_id: Option<&'c str>,
}

struct Series {
    id: String,
    start: String,
    end: String,
    all_day: bool,
}

impl Op<'_, '_> {
    async fn read(&self, url: &str, what: &str, utc: bool) -> Result<Value, CalErr> {
        self.cal
            .read(self.provider, self.account, url, what, utc)
            .await
    }

    async fn call(
        &self,
        method: reqwest::Method,
        url: &str,
        what: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response, CalErr> {
        self.cal
            .call(self.provider, self.account, method, url, what, body)
            .await
    }

    fn url(&self, id: &str) -> String {
        event_url(self.provider, id, self.calendar_id)
    }

    /// `calendarEventAttendees`.
    async fn attendee_count(&self, id: &str) -> Result<usize, CalErr> {
        let q = if self.provider == "google" {
            "?fields=attendees"
        } else {
            "?$select=attendees,organizer"
        };
        let e = self
            .read(
                &format!("{}{q}", self.url(id)),
                "could not read the event",
                false,
            )
            .await?;
        Ok(count_guests(
            self.provider,
            e.get("attendees"),
            e.pointer("/organizer/emailAddress/address")
                .and_then(Value::as_str),
        ))
    }

    /// `seriesOf`.
    async fn series_of(&self, id: &str) -> Result<Option<Series>, CalErr> {
        let url = self.url(id);
        if self.provider == "google" {
            let e = self
                .read(
                    &format!("{url}?fields=recurringEventId,start,end"),
                    "could not read the event",
                    false,
                )
                .await?;
            let Some(sid) = e
                .get("recurringEventId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Ok(None);
            };
            let at = |k: &str| {
                e.pointer(&format!("/{k}/dateTime"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        e.pointer(&format!("/{k}/date"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("")
                    .to_owned()
            };
            let all_day = !js_truthy(e.pointer("/start/dateTime"));
            return Ok(Some(Series {
                id: sid.into(),
                start: at("start"),
                end: at("end"),
                all_day,
            }));
        }
        let e = self
            .read(
                &format!(
                    "{url}?$select=seriesMasterId,type,isAllDay,start,end,originalStartTimeZone"
                ),
                "could not read the event",
                true,
            )
            .await?;
        let sid = if e.get("type").and_then(Value::as_str) == Some("seriesMaster") {
            Some(id.to_owned())
        } else {
            e.get("seriesMasterId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let Some(sid) = sid else { return Ok(None) };
        let all_day = e.get("isAllDay") == Some(&Value::Bool(true));
        let zone = e.get("originalStartTimeZone").and_then(Value::as_str);
        let at = |k: &str| match e
            .pointer(&format!("/{k}/dateTime"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            None => String::new(),
            Some(v) if all_day => graph_all_day_date(&utc_suffix(v), zone),
            Some(v) => utc_suffix(v),
        };
        Ok(Some(Series {
            id: sid,
            start: at("start"),
            end: at("end"),
            all_day,
        }))
    }

    /// `writeCalendarEvent`.
    async fn write(
        &self,
        w: &Write,
        id: Option<&str>,
        notify: bool,
        scope: Option<&str>,
    ) -> Result<String, CalErr> {
        if id.is_none() && w.title.as_deref().is_none_or(|t| js::trim(t).is_empty()) {
            return Err(input("An event title is required."));
        }
        write_body(self.cal.db(), self.provider, w, None).await?;
        if let Some(id) = id
            && scope == Some("all")
        {
            return self.write_series(w, id, notify).await;
        }
        if let Some(id) = id
            && w.recurrence.is_some()
            && self.series_of(id).await?.is_some()
        {
            return Err(input(
                "Only a whole series can be given a repeat rule: choose \"All events\".",
            ));
        }
        self.write_one(w, id, notify).await
    }

    async fn write_one(&self, w: &Write, id: Option<&str>, notify: bool) -> Result<String, CalErr> {
        let existing = match (id, &w.attendees) {
            (Some(id), Some(_)) => {
                let q = if self.provider == "google" {
                    "?fields=attendees"
                } else {
                    "?$select=attendees"
                };
                let e = self
                    .read(
                        &format!("{}{q}", self.url(id)),
                        "could not read the event",
                        false,
                    )
                    .await?;
                Some(
                    e.get("attendees")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                )
            }
            _ => None,
        };
        let body = write_body(self.cal.db(), self.provider, w, existing.as_deref()).await?;
        let before = existing
            .as_deref()
            .map(|e| addresses_of(self.provider, e))
            .unwrap_or_default();
        let added = w
            .attendees
            .iter()
            .flatten()
            .any(|a| !before.contains(&js::trim(a).to_lowercase()));
        let base = events_url(self.provider, self.calendar_id);
        let url = format!(
            "{}{}",
            id.map_or_else(|| base.clone(), |i| format!("{base}/{}", enc(i))),
            notify_query(self.provider, notify || added)
        );
        let method = if id.is_some() {
            reqwest::Method::PATCH
        } else {
            reqwest::Method::POST
        };
        let res = self
            .call(
                method,
                &url,
                "rejected the change",
                Some(&Value::Object(body)),
            )
            .await?;
        let answer: Option<Value> = res.json().await.ok();
        Ok(answer
            .as_ref()
            .and_then(|a| a.get("id"))
            .and_then(Value::as_str)
            .map_or_else(|| id.unwrap_or("").to_owned(), str::to_owned))
    }

    #[allow(clippy::too_many_lines)] // writeSeries, one step after another as in Node
    async fn write_series(&self, w: &Write, id: &str, notify: bool) -> Result<String, CalErr> {
        let Some(series) = self.series_of(id).await? else {
            return self.write_one(w, Some(id), notify).await;
        };
        let db = self.cal.db();
        if series.all_day != w.all_day {
            return Err(input(
                "A whole series cannot change between all-day and timed here. Change this event only, or edit the series in the provider's own calendar.",
            ));
        }
        let zone = w.time_zone.clone().unwrap_or_else(|| "UTC".into());
        let day_of = |v: String, all_day: bool| {
            let zone = zone.clone();
            async move {
                if all_day {
                    Ok(v.chars().take(10).collect::<String>())
                } else {
                    zoned(db, &v, &zone).await.map(|z| z.0)
                }
            }
        };
        if day_of(w.start.clone(), w.all_day).await?
            != day_of(series.start.clone(), series.all_day).await?
        {
            return Err(input(
                "Every event of a series cannot be moved to another day here: change its repeat days instead, or move this event only.",
            ));
        }
        let sel = if self.provider == "google" {
            "?fields=start,end,attendees,recurrence"
        } else {
            "?$select=start,end,attendees,recurrence"
        };
        let master = self
            .read(
                &format!("{}{sel}", self.url(&series.id)),
                "could not read the series",
                false,
            )
            .await?;
        let master_attendees = master
            .get("attendees")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let plain = Write {
            recurrence: None,
            ..w.clone_shallow()
        };
        let mut body = write_body(
            db,
            self.provider,
            &plain,
            w.attendees.as_ref().map(|_| master_attendees.as_slice()),
        )
        .await?;
        body.remove("start");
        body.remove("end");
        let p = |v: &str| js::date::parse(v).unwrap_or(f64::NAN);
        let days = if w.all_day {
            ((p(&w.end) - p(&series.end.chars().take(10).collect::<String>())) / 86_400_000.0)
                .round()
        } else {
            0.0
        };
        if !days.is_finite() {
            return Err(CalErr::Other(
                "The calendar provider gave the occurrence no end date.".into(),
            ));
        }
        let m = |k: &str| {
            master
                .pointer(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        if days != 0.0 {
            if self.provider == "google" {
                let (Some(first), Some(last)) = (m("/start/date"), m("/end/date")) else {
                    return Err(CalErr::Other(
                        "The calendar provider gave the all-day series no dates.".into(),
                    ));
                };
                let end = js::date::iso_string(p(&last) + days * 86_400_000.0)
                    .unwrap_or_default()
                    .chars()
                    .take(10)
                    .collect::<String>();
                if end <= first {
                    return Err(input(
                        "Every event of the series would end before it starts: change this event only.",
                    ));
                }
                body.insert(
                    "start".into(),
                    json!({ "date": first, "dateTime": null, "timeZone": null }),
                );
                body.insert(
                    "end".into(),
                    json!({ "date": end, "dateTime": null, "timeZone": null }),
                );
            } else {
                let (Some(first), Some(last)) = (m("/start/dateTime"), m("/end/dateTime")) else {
                    return Err(CalErr::Other(
                        "The calendar provider gave the all-day series no dates.".into(),
                    ));
                };
                if js::date::parse(&format!("{}Z", shift_wall_time(&last, 0.0))).is_none() {
                    return Err(CalErr::Other(
                        "The calendar provider gave the all-day series no dates.".into(),
                    ));
                }
                let end = shift_wall_time(&last, days * 86_400_000.0);
                if end <= shift_wall_time(&first, 0.0) {
                    return Err(input(
                        "Every event of the series would end before it starts: change this event only.",
                    ));
                }
                body.insert("start".into(), json!({ "dateTime": first, "timeZone": m("/start/timeZone").unwrap_or_else(|| "UTC".into()) }));
                body.insert("end".into(), json!({ "dateTime": end, "timeZone": m("/end/timeZone").unwrap_or_else(|| "UTC".into()) }));
            }
        }
        let (sd, ed) = if w.all_day {
            (0.0, 0.0)
        } else {
            (p(&w.start) - p(&series.start), p(&w.end) - p(&series.end))
        };
        if sd != 0.0 || ed != 0.0 {
            if self.provider == "google" {
                let shift = |k: &str, d: f64| {
                    json!({
                        "dateTime": js::date::iso_string(p(&m(&format!("/{k}/dateTime")).unwrap_or_default()) + d),
                        "timeZone": m(&format!("/{k}/timeZone")).unwrap_or_else(|| zone.clone()),
                    })
                };
                body.insert("start".into(), shift("start", sd));
                body.insert("end".into(), shift("end", ed));
            } else {
                for (k, d) in [("start", sd), ("end", ed)] {
                    body.insert(k.into(), json!({
                        "dateTime": shift_wall_time(&m(&format!("/{k}/dateTime")).unwrap_or_default(), d),
                        "timeZone": m(&format!("/{k}/timeZone")).unwrap_or_else(|| "UTC".into()),
                    }));
                }
            }
            let start = body
                .get("start")
                .and_then(|v| v.get("dateTime"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let z = if start.ends_with('Z') {
                start.to_owned()
            } else {
                format!("{start}Z")
            };
            if js::date::parse(&z).is_none() {
                return Err(CalErr::Other(
                    "The calendar provider gave the series no start time.".into(),
                ));
            }
        }
        if let Some(rule) = &w.recurrence {
            if self.provider == "google" {
                let tz = m("/start/timeZone").unwrap_or_else(|| zone.clone());
                body.insert(
                    "recurrence".into(),
                    google_recurrence(db, rule, w.all_day, &tz).await?,
                );
            } else {
                let start_date = m("/recurrence/range/startDate").unwrap_or_else(|| {
                    m("/start/dateTime")
                        .unwrap_or_default()
                        .chars()
                        .take(10)
                        .collect()
                });
                let tz = m("/recurrence/range/recurrenceTimeZone")
                    .or_else(|| m("/start/timeZone"))
                    .unwrap_or_else(|| zone.clone());
                body.insert(
                    "recurrence".into(),
                    graph_recurrence(rule, &start_date, &tz),
                );
            }
        }
        let before = if w.attendees.is_some() {
            addresses_of(self.provider, &master_attendees)
        } else {
            Vec::new()
        };
        let added = w
            .attendees
            .iter()
            .flatten()
            .any(|a| !before.contains(&js::trim(a).to_lowercase()));
        let url = format!(
            "{}{}",
            self.url(&series.id),
            notify_query(self.provider, notify || added)
        );
        self.call(
            reqwest::Method::PATCH,
            &url,
            "rejected the change",
            Some(&Value::Object(body)),
        )
        .await?;
        Ok(series.id)
    }
}

impl Write {
    fn clone_shallow(&self) -> Self {
        Self {
            title: self.title.clone(),
            start: self.start.clone(),
            end: self.end.clone(),
            all_day: self.all_day,
            location: self.location.clone(),
            description: self.description.clone(),
            attendees: self.attendees.clone(),
            reminder: self.reminder.clone(),
            recurrence: self.recurrence.clone(),
            time_zone: self.time_zone.clone(),
        }
    }
}

/// `htmlToText` (src/core/mail/parse.ts).
#[allow(clippy::expect_used)] // constant patterns
pub(crate) fn html_to_text(html: &str) -> String {
    static RES: LazyLock<[regex::Regex; 5]> = LazyLock::new(|| {
        [
            regex::Regex::new(r"(?is)<(script|style)\b[\s\S]*?</(script|style)>")
                .expect("static regex"),
            regex::Regex::new(r"(?i)<br\s*/?>|</(p|div|li|tr|h[1-6])>").expect("static regex"),
            regex::Regex::new(r"<[^>]+>").expect("static regex"),
            regex::Regex::new(r"[ \t]+").expect("static regex"),
            regex::Regex::new(r"\n\s*\n+").expect("static regex"),
        ]
    });
    let [script, breaks, tags, spaces, blank] = &*RES;
    // ponytail: `<(script|style)…</\1>` has a backreference; the pair is
    // matched loosely (a <script> closed by </style>), which only drops more.
    let t = script.replace_all(html, " ");
    let t = breaks.replace_all(&t, "\n");
    let t = tags.replace_all(&t, " ");
    let t = t
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    let t = spaces.replace_all(&t, " ");
    let t = blank.replace_all(&t, "\n\n");
    js::trim(&t).to_owned()
}

#[allow(clippy::expect_used)] // constant pattern
fn has_html(raw: &str) -> bool {
    static HTML: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)</?[a-z][^>]*>").expect("static regex"));
    HTML.is_match(raw)
}

#[allow(clippy::expect_used)] // constant pattern
fn collapse3(t: &str) -> String {
    static N3: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\n{3,}").expect("static regex"));
    js::trim(&N3.replace_all(t, "\n\n")).to_owned()
}

fn plain_text(raw: &str) -> (String, bool) {
    if has_html(raw) {
        (collapse3(&html_to_text(raw)), true)
    } else {
        (raw.to_owned(), false)
    }
}

// ── routes ───────────────────────────────────────────────────────────────

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

macro_rules! caller {
    ($p:expr) => {
        match allowed(&$p) {
            Ok(u) => u,
            Err(r) => return Ok(r),
        }
    };
}

/// `calendarRefusal`: the account named is the caller's; a named calendar is
/// theirs and writable (`writable`). Returns the resolved account.
async fn refusal(
    cal: &Cal<'_>,
    t: &Target,
    writable: bool,
) -> Result<Result<Option<String>, Reply>, Failure> {
    let mut account = None;
    if let Some(a) = &t.account {
        let Some(wanted) = normalize_account(Some(&Value::from(a.as_str()))) else {
            return Ok(Err(err(
                StatusCode::BAD_REQUEST,
                "account must be an email address.",
            )));
        };
        match account_role(cal.db(), cal.user, &t.provider, &wanted).await? {
            None => {
                return Ok(Err(err(
                    StatusCode::NOT_FOUND,
                    &format!("{wanted} is not one of your connected accounts."),
                )));
            }
            Some(true) => {}
            Some(false) => account = Some(wanted),
        }
    }
    let Some(cid) = t.calendar_id.as_deref().filter(|_| writable) else {
        return Ok(Ok(account));
    };
    let find = |v: View| {
        v.calendars.into_iter().find(|c| {
            s(c, "provider") == t.provider
                && s(c, "id") == cid
                && c.get("account").and_then(Value::as_str) == account.as_deref()
        })
    };
    let found = match find(calendar_view(cal, false).await?) {
        Some(c) => Some(c),
        None => find(calendar_view(cal, true).await?),
    };
    let Some(c) = found else {
        return Ok(Err(err(
            StatusCode::NOT_FOUND,
            "This calendar is not one of your connected calendars.",
        )));
    };
    if b(&c, "readOnly") {
        return Ok(Err(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": format!("\"{}\" is read-only: you can see its events but not change them.", s(&c, "name")), "readOnly": true }),
        )));
    }
    Ok(Ok(account))
}

/// `GET /api/calendar/calendars[?fresh]`.
pub(crate) async fn calendars(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query(raw.as_deref(), &["fresh"])?;
    if q.get("fresh").is_some_and(|f| js::utf16_len(f) > 5) {
        return Err(invalid());
    }
    let user = caller!(p);
    let cal = Cal::new(native(&state)?, user).await?;
    let (view, shared) = tokio::join!(
        calendar_view(&cal, q.get("fresh").is_some_and(|f| f == "true")),
        microsoft_shared_access(&cal)
    );
    let view = view?;
    Ok(Reply::ok(json!({
        "calendars": view.calendars, "providers": view.providers, "partial": view.partial,
        "preferences": view.preferences, "microsoftSharedAccess": shared,
    })))
}

/// `PUT /api/calendar/preferences` `{ visible?, hideDeclined? }`.
pub(crate) async fn put_preferences(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    match b.get("visible") {
        None => {}
        Some(Value::Array(l))
            if l.len() <= 200
                && l.iter()
                    .all(|k| k.as_str().is_some_and(|k| js::utf16_len(k) <= 600)) => {}
        _ => return Err(invalid()),
    }
    opt_bool(&b, "hideDeclined")?;
    let user = caller!(p);
    let clean = match validate_preferences(&Value::Object(b)) {
        Ok(c) => c,
        Err(m) => return Ok(err(StatusCode::BAD_REQUEST, m)),
    };
    let db = &native(&state)?.db;
    let mut tx = db.begin().await?;
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT preferences::text FROM users WHERE id = $1::uuid FOR UPDATE")
            .bind(user)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(stored) = stored else {
        return Err(Failure::internal("User not found"));
    };
    let mut prefs = match stored.and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        Some(Value::Object(m)) => m,
        _ => Obj::new(),
    };
    let current = prefs
        .get("calendar")
        .cloned()
        .filter(|v| js_truthy(Some(v)))
        .unwrap_or_else(|| json!({}));
    let mut next = validate_preferences(&current).unwrap_or_default();
    next.extend(clean);
    prefs.insert("calendar".into(), Value::Object(next.clone()));
    sqlx::query("UPDATE users SET preferences = $2::jsonb, updated_at = now() WHERE id = $1::uuid")
        .bind(user)
        .bind(Value::Object(prefs).to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    lock(&CACHE).remove(user);
    Ok(Reply::ok(json!({ "preferences": next })))
}

/// `GET /api/calendar/events?from&to`.
pub(crate) async fn events(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query(raw.as_deref(), &["from", "to"])?;
    let (Some(from), Some(to)) = (q.get("from"), q.get("to")) else {
        return Err(invalid());
    };
    if js::utf16_len(from) > 40 || js::utf16_len(to) > 40 {
        return Err(invalid());
    }
    let user = caller!(p);
    let Some((from, to)) = range(from, to, 93.0) else {
        return Ok(err(
            StatusCode::BAD_REQUEST,
            "Choose a valid calendar range of at most 93 days.",
        ));
    };
    Ok(Reply::ok(shown_events(&state, user, &from, &to).await?))
}

/// The events of the calendars `user` shows (`selectedCalendars`, each
/// account's default when never chosen) between `from` and `to`.
pub(crate) async fn shown_events(
    state: &AppState,
    user: &str,
    from: &str,
    to: &str,
) -> Result<Value, Failure> {
    let cal = Cal::new(native(state)?, user).await?;
    let view = calendar_view(&cal, false).await?;
    let visible: Vec<Obj> = view
        .calendars
        .into_iter()
        .filter(|c| b(c, "visible"))
        .collect();
    let mut listed = list_events(&cal, from, to, &visible).await;
    let partial = listed["partial"] == Value::Bool(true) || view.partial;
    listed["partial"] = partial.into();
    Ok(listed)
}

/// The write body schema (`body` in calendar.ts), as a target and a write.
/// `(target, confirm, notifyAttendees, scope, write)`.
type WriteParts = (Target, bool, Option<bool>, Option<String>, Write);

fn write_of(b: &Obj) -> Result<WriteParts, Failure> {
    let t = target_of(b)?;
    let confirm = opt_bool(b, "confirm")?.ok_or_else(invalid)?;
    let title = opt_str(b, "title", 1, 500)?.map(str::to_owned);
    let start = req_str(b, "start", 0, 40)?.to_owned();
    let end = req_str(b, "end", 0, 40)?.to_owned();
    let all_day = opt_bool(b, "allDay")?.ok_or_else(invalid)?;
    let location = opt_str(b, "location", 0, 2000)?.map(str::to_owned);
    let description = opt_str(b, "description", 0, 20000)?.map(str::to_owned);
    let attendees = str_list(b.get("attendees"), 100)?;
    let reminder = match b.get("reminderMinutes") {
        None => None,
        Some(Value::Null) => Some(Value::Null),
        Some(v @ Value::Number(n))
            if n.as_f64()
                .is_some_and(|f| f.fract() == 0.0 && (0.0..=40320.0).contains(&f)) =>
        {
            Some(v.clone())
        }
        _ => return Err(invalid()),
    };
    let time_zone = opt_str(b, "timeZone", 0, 64)?.map(str::to_owned);
    let scope = opt_literal(b, "scope", &["this", "all"])?.map(str::to_owned);
    let notify = opt_bool(b, "notifyAttendees")?;
    Ok((
        t,
        confirm,
        notify,
        scope,
        Write {
            title,
            start,
            end,
            all_day,
            location,
            description,
            attendees,
            reminder,
            recurrence: None,
            time_zone,
        },
    ))
}

/// `writeOf`: the repeat rule checked here (400 on a bad one).
fn with_rule(b: &Obj, mut w: Write) -> Result<Write, Reply> {
    match b.get("recurrence") {
        None | Some(Value::Null) => Ok(w),
        Some(r) => match validate_recurrence(r) {
            Ok(rule) => {
                w.recurrence = Some(rule);
                Ok(w)
            }
            Err(m) => Err(err(StatusCode::BAD_REQUEST, &m)),
        },
    }
}

/// `POST /api/calendar/events`.
#[allow(clippy::many_single_char_names)]
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let (t, confirm, _, _, w) = write_of(&b)?;
    let user = caller!(p);
    if !confirm {
        return Ok(err(
            StatusCode::CONFLICT,
            "Confirm the event change before saving.",
        ));
    }
    if w.title.as_deref().is_none_or(|t| js::trim(t).is_empty()) {
        return Ok(err(StatusCode::BAD_REQUEST, "An event title is required."));
    }
    let cal = Cal::new(native(&state)?, user).await?;
    let account = match refusal(&cal, &t, true).await {
        Ok(Ok(a)) => a,
        Ok(Err(r)) => return Ok(r),
        Err(f) => return Ok(failure_reply(f.into())),
    };
    let w = match with_rule(&b, w) {
        Ok(w) => w,
        Err(r) => return Ok(r),
    };
    let op = Op {
        cal: &cal,
        provider: &t.provider,
        account: account.as_deref(),
        calendar_id: t.calendar_id.as_deref(),
    };
    Ok(match op.write(&w, None, false, None).await {
        Ok(id) => Reply::ok(json!({ "success": true, "id": id })),
        Err(e) => failure_reply(e),
    })
}

/// `attendeeRefusal`.
async fn attendee_refusal(
    op: &Op<'_, '_>,
    notify: Option<bool>,
    id: &str,
) -> Result<Option<Reply>, CalErr> {
    if notify == Some(true) {
        return Ok(None);
    }
    let n = op.attendee_count(id).await?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(Reply::status(
        StatusCode::CONFLICT,
        json!({
            "error": format!("This event has {n} {}, who will be notified of the change.", if n == 1 { "guest" } else { "guests" }),
            "requiresAttendeeConfirmation": true, "attendees": n,
        }),
    )))
}

/// `PATCH /api/calendar/events/{id}`.
#[allow(clippy::many_single_char_names)]
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    event_id(&id)?;
    let (t, confirm, notify, scope, w) = write_of(&b)?;
    let user = caller!(p);
    if !confirm {
        return Ok(err(
            StatusCode::CONFLICT,
            "Confirm the event change before saving.",
        ));
    }
    let cal = Cal::new(native(&state)?, user).await?;
    let account = match refusal(&cal, &t, true).await {
        Ok(Ok(a)) => a,
        Ok(Err(r)) => return Ok(r),
        Err(f) => return Ok(failure_reply(f.into())),
    };
    let op = Op {
        cal: &cal,
        provider: &t.provider,
        account: account.as_deref(),
        calendar_id: t.calendar_id.as_deref(),
    };
    match attendee_refusal(&op, notify, &id).await {
        Ok(Some(r)) => return Ok(r),
        Ok(None) => {}
        Err(e) => return Ok(failure_reply(e)),
    }
    let w = match with_rule(&b, w) {
        Ok(w) => w,
        Err(r) => return Ok(r),
    };
    Ok(
        match op
            .write(&w, Some(&id), notify == Some(true), scope.as_deref())
            .await
        {
            Ok(id) => Reply::ok(json!({ "success": true, "id": id })),
            Err(e) => failure_reply(e),
        },
    )
}

/// `DELETE /api/calendar/events/{id}`.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    event_id(&id)?;
    let t = target_of(&b)?;
    let confirm = opt_bool(&b, "confirm")?.ok_or_else(invalid)?;
    let notify = opt_bool(&b, "notifyAttendees")?;
    let scope = opt_literal(&b, "scope", &["this", "all"])?;
    let user = caller!(p);
    if !confirm {
        return Ok(err(StatusCode::CONFLICT, "Confirm the deletion first."));
    }
    let cal = Cal::new(native(&state)?, user).await?;
    let account = match refusal(&cal, &t, true).await {
        Ok(Ok(a)) => a,
        Ok(Err(r)) => return Ok(r),
        Err(f) => return Ok(failure_reply(f.into())),
    };
    let op = Op {
        cal: &cal,
        provider: &t.provider,
        account: account.as_deref(),
        calendar_id: t.calendar_id.as_deref(),
    };
    let done = async {
        if let Some(r) = attendee_refusal(&op, notify, &id).await? {
            return Ok(Some(r));
        }
        let series = if scope == Some("all") {
            op.series_of(&id).await?
        } else {
            None
        };
        let url = format!(
            "{}{}",
            op.url(series.as_ref().map_or(id.as_str(), |s| s.id.as_str())),
            notify_query(&t.provider, notify == Some(true))
        );
        op.call(
            reqwest::Method::DELETE,
            &url,
            "did not delete the event",
            None,
        )
        .await?;
        Ok::<_, CalErr>(None)
    }
    .await;
    Ok(match done {
        Ok(Some(r)) => r,
        Ok(None) => Reply::ok(json!({ "success": true })),
        Err(e) => failure_reply(e),
    })
}

/// `GET /api/calendar/events/{id}/details?provider&account&calendarId`.
pub(crate) async fn details(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query(raw.as_deref(), &["provider", "account", "calendarId"])?;
    event_id(&id)?;
    let mut qo = Obj::new();
    for (k, v) in &q {
        qo.insert(k.clone(), v.clone().into());
    }
    let t = target_of(&qo)?;
    let user = caller!(p);
    let cal = Cal::new(native(&state)?, user).await?;
    let account = match refusal(
        &cal,
        &Target {
            calendar_id: None,
            ..t
        },
        false,
    )
    .await
    {
        Ok(Ok(a)) => a,
        Ok(Err(r)) => return Ok(r),
        Err(f) => return Ok(failure_reply(f.into())),
    };
    let provider = qo.get("provider").and_then(Value::as_str).unwrap_or("");
    let calendar_id = qo.get("calendarId").and_then(Value::as_str);
    let op = Op {
        cal: &cal,
        provider,
        account: account.as_deref(),
        calendar_id,
    };
    Ok(match event_details(&op, &id).await {
        Ok(v) => Reply::ok(v),
        Err(e) => failure_reply(e),
    })
}

/// `calendarEventDetails`.
async fn event_details(op: &Op<'_, '_>, id: &str) -> Result<Value, CalErr> {
    let url = op.url(id);
    let db = op.cal.db();
    let mut out = Obj::new();
    if op.provider == "google" {
        let e = op
            .read(
                &format!(
                    "{url}?fields=description,attendees,reminders,recurringEventId,recurrence,start"
                ),
                "could not read the event",
                false,
            )
            .await?;
        let (text, formatted) =
            plain_text(e.get("description").and_then(Value::as_str).unwrap_or(""));
        let zone = e.pointer("/start/timeZone").and_then(Value::as_str);
        let mut recurrence = parse_google_recurrence(db, e.get("recurrence"), zone).await;
        let series = e
            .get("recurringEventId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(sid) = series {
            let m = op
                .read(
                    &format!("{}?fields=recurrence,start", op.url(sid)),
                    "could not read the series",
                    false,
                )
                .await?;
            let mz = m
                .pointer("/start/timeZone")
                .and_then(Value::as_str)
                .or(zone);
            recurrence = Some(
                parse_google_recurrence(db, m.get("recurrence"), mz)
                    .await
                    .unwrap_or_else(|| "custom".into()),
            );
        }
        out.insert("description".into(), text.into());
        out.insert("descriptionHasFormatting".into(), formatted.into());
        let attendees: Vec<Value> = e
            .get("attendees")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|a| !js_truthy(a.get("resource")) && js_truthy(a.get("email")))
            .map(|a| {
                let mut o = Obj::new();
                o.insert("email".into(), a.get("email").cloned().unwrap_or_default());
                if let Some(n) = a.get("displayName").filter(|v| js_truthy(Some(v))) {
                    o.insert("name".into(), n.clone());
                }
                if let Some(r) = google_response(a.get("responseStatus")) {
                    o.insert("response".into(), r.into());
                }
                Value::Object(o)
            })
            .collect();
        out.insert("attendees".into(), attendees.into());
        if let Some(r) = parse_google_reminder(e.get("reminders")) {
            out.insert("reminderMinutes".into(), r);
        }
        if let Some(r) = recurrence {
            out.insert("recurrence".into(), r);
        }
        if let Some(sid) = series {
            out.insert("seriesId".into(), sid.into());
        }
        return Ok(Value::Object(out));
    }
    let e = op
        .read(&format!("{url}?$select=body,attendees,isReminderOn,reminderMinutesBeforeStart,seriesMasterId,type,recurrence"), "could not read the event", false)
        .await?;
    let raw = e
        .pointer("/body/content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (text, formatted) =
        if e.pointer("/body/contentType").and_then(Value::as_str) == Some("html") {
            let t = html_to_text(raw);
            (collapse3(&t), has_html(raw) && !js::trim(&t).is_empty())
        } else {
            plain_text(raw)
        };
    let mut recurrence = parse_graph_recurrence(e.get("recurrence"));
    let series = e
        .get("seriesMasterId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(sid) = series {
        let m = op
            .read(
                &format!("{}?$select=recurrence", op.url(sid)),
                "could not read the series",
                false,
            )
            .await?;
        recurrence =
            Some(parse_graph_recurrence(m.get("recurrence")).unwrap_or_else(|| "custom".into()));
    }
    out.insert("description".into(), text.into());
    out.insert("descriptionHasFormatting".into(), formatted.into());
    let attendees: Vec<Value> = e
        .get("attendees")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|a| {
            a.get("type").and_then(Value::as_str) != Some("resource")
                && js_truthy(a.pointer("/emailAddress/address"))
        })
        .map(|a| {
            let mut o = Obj::new();
            o.insert(
                "email".into(),
                a.pointer("/emailAddress/address")
                    .cloned()
                    .unwrap_or_default(),
            );
            if let Some(n) = a
                .pointer("/emailAddress/name")
                .filter(|v| js_truthy(Some(v)))
            {
                o.insert("name".into(), n.clone());
            }
            if let Some(r) = graph_response(a.pointer("/status/response")) {
                o.insert("response".into(), r.into());
            }
            Value::Object(o)
        })
        .collect();
    out.insert("attendees".into(), attendees.into());
    let reminder = if e.get("isReminderOn") == Some(&Value::Bool(false)) {
        Value::Null
    } else {
        e.get("reminderMinutesBeforeStart")
            .filter(|v| v.is_number())
            .cloned()
            .unwrap_or(Value::Null)
    };
    out.insert("reminderMinutes".into(), reminder);
    if let Some(r) = recurrence {
        out.insert("recurrence".into(), r);
    }
    if let Some(sid) = series {
        out.insert("seriesId".into(), sid.into());
    }
    Ok(Value::Object(out))
}

/// `POST /api/calendar/freebusy`.
pub(crate) async fn freebusy(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let bd = body(&bytes)?;
    let provider = opt_literal(&bd, "provider", &PROVIDERS)?
        .ok_or_else(invalid)?
        .to_owned();
    let account = opt_str(&bd, "account", 3, 320)?.map(str::to_owned);
    let addresses = str_list(bd.get("attendees"), 20)?.ok_or_else(invalid)?;
    let from = req_str(&bd, "from", 0, 40)?;
    let to = req_str(&bd, "to", 0, 40)?;
    let user = caller!(p);
    let Some((from, to)) = range(from, to, 8.0) else {
        return Ok(err(
            StatusCode::BAD_REQUEST,
            "Choose a free/busy range of at most 8 days.",
        ));
    };
    let cal = Cal::new(native(&state)?, user).await?;
    let t = Target {
        provider: provider.clone(),
        account,
        calendar_id: None,
    };
    let account = match refusal(&cal, &t, false).await {
        Ok(Ok(a)) => a,
        Ok(Err(r)) => return Ok(r),
        Err(f) => return Ok(failure_reply(f.into())),
    };
    let view = match calendar_view(&cal, false).await {
        Ok(v) => v,
        Err(f) => return Ok(failure_reply(f.into())),
    };
    let own_cals: Vec<Obj> = view
        .calendars
        .iter()
        .filter(|c| b(c, "visible") && !b(c, "shared"))
        .cloned()
        .collect();
    let op = Op {
        cal: &cal,
        provider: &provider,
        account: account.as_deref(),
        calendar_id: None,
    };
    let (guests, mine) = tokio::join!(
        query_free_busy(&op, &addresses, &from, &to),
        list_events(&cal, &from, &to, &own_cals)
    );
    let mut guests = match guests {
        Ok(g) => g,
        Err(e) => return Ok(failure_reply(e)),
    };
    let own: Vec<Value> = mine["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| {
            e["allDay"] != Value::Bool(true)
                && js_truthy(e.get("end"))
                && e.get("showAs").and_then(Value::as_str) != Some("free")
                && e.get("responseStatus").and_then(Value::as_str) != Some("declined")
        })
        .map(|e| json!({ "start": e["start"], "end": e["end"] }))
        .collect();
    guests.insert("own".into(), own.into());
    guests.insert(
        "ownPartial".into(),
        (mine["partial"] == Value::Bool(true) || view.partial).into(),
    );
    Ok(Reply::ok(Value::Object(guests)))
}

/// `queryFreeBusy`.
async fn query_free_busy(
    op: &Op<'_, '_>,
    addresses: &[String],
    from: &str,
    to: &str,
) -> Result<Obj, CalErr> {
    let mut list: Vec<String> = Vec::new();
    for a in addresses
        .iter()
        .map(|a| js::trim(a).to_owned())
        .filter(|a| !a.is_empty())
    {
        if !list.contains(&a) {
            list.push(a);
        }
    }
    if list.len() > MAX_FREEBUSY
        || list
            .iter()
            .any(|a| js::utf16_len(a) > 320 || !is_event_address(a))
    {
        return Err(input(format!(
            "Free/busy takes up to {MAX_FREEBUSY} email addresses."
        )));
    }
    let mut busy = Obj::new();
    let mut failed = Obj::new();
    if list.is_empty() {
        return Ok([
            ("busy".to_owned(), Value::Object(busy)),
            ("failed".to_owned(), Value::Object(failed)),
        ]
        .into_iter()
        .collect());
    }
    let (google, graph) = roots();
    if op.provider == "google" {
        let items: Vec<Value> = list.iter().map(|id| json!({ "id": id })).collect();
        let res = op
            .call(
                reqwest::Method::POST,
                &format!("{google}/calendar/v3/freeBusy"),
                "could not read free/busy times",
                Some(&json!({ "timeMin": from, "timeMax": to, "items": items })),
            )
            .await?;
        let r: Value = res.json().await.map_err(|e| CalErr::Other(e.to_string()))?;
        let cals = r
            .get("calendars")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for a in &list {
            let entry = cals.get(a).or_else(|| {
                cals.iter()
                    .find(|(k, _)| k.to_lowercase() == a.to_lowercase())
                    .map(|(_, v)| v)
            });
            let Some(entry) = entry else {
                failed.insert(a.clone(), "No answer for this address.".into());
                continue;
            };
            if let Some(errs) = entry
                .get("errors")
                .and_then(Value::as_array)
                .filter(|e| !e.is_empty())
            {
                let why = if errs[0].get("reason").and_then(Value::as_str) == Some("notFound") {
                    "Their calendar is not shared with you."
                } else {
                    "Their calendar could not be read."
                };
                failed.insert(a.clone(), why.into());
                continue;
            }
            let spans: Vec<Value> = entry
                .get("busy")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|x| js_truthy(x.get("start")) && js_truthy(x.get("end")))
                .map(|x| {
                    let iso = |k: &str| x.get(k).and_then(Value::as_str).and_then(iso_of);
                    json!({ "start": iso("start"), "end": iso("end") })
                })
                .collect();
            busy.insert(a.clone(), spans.into());
        }
    } else {
        let plain = |d: &str| d.trim_end_matches('Z').to_owned();
        let res = op
            .call(
                reqwest::Method::POST,
                &format!("{graph}/v1.0/me/calendar/getSchedule"),
                "could not read free/busy times",
                Some(&json!({ "schedules": list, "startTime": { "dateTime": plain(from), "timeZone": "UTC" }, "endTime": { "dateTime": plain(to), "timeZone": "UTC" }, "availabilityViewInterval": 15 })),
            )
            .await?;
        let r: Value = res.json().await.map_err(|e| CalErr::Other(e.to_string()))?;
        let value = r
            .get("value")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for a in &list {
            let entry = value.iter().find(|v| {
                v.get("scheduleId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.to_lowercase() == a.to_lowercase())
            });
            let Some(entry) = entry else {
                failed.insert(a.clone(), "No answer for this address.".into());
                continue;
            };
            if js_truthy(entry.get("error")) {
                failed.insert(a.clone(), "Their calendar could not be read.".into());
                continue;
            }
            let spans: Vec<Value> = entry
                .get("scheduleItems")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|i| {
                    matches!(
                        i.get("status").and_then(Value::as_str),
                        Some("busy" | "tentative" | "oof")
                    ) && js_truthy(i.pointer("/start/dateTime"))
                        && js_truthy(i.pointer("/end/dateTime"))
                })
                .map(|i| {
                    let at = |k: &str| {
                        i.pointer(&format!("/{k}/dateTime"))
                            .and_then(Value::as_str)
                            .and_then(|v| iso_of(&utc_suffix(v)))
                    };
                    json!({ "start": at("start"), "end": at("end") })
                })
                .collect();
            busy.insert(a.clone(), spans.into());
        }
    }
    Ok([
        ("busy".to_owned(), Value::Object(busy)),
        ("failed".to_owned(), Value::Object(failed)),
    ]
    .into_iter()
    .collect())
}

/// `POST /api/calendar/events/{id}/respond`.
pub(crate) async fn respond(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    event_id(&id)?;
    let t = target_of(&b)?;
    let response = opt_literal(&b, "response", &["accepted", "tentative", "declined"])?
        .ok_or_else(invalid)?
        .to_owned();
    let user = caller!(p);
    let cal = Cal::new(native(&state)?, user).await?;
    let account = match refusal(
        &cal,
        &Target {
            calendar_id: None,
            provider: t.provider.clone(),
            account: t.account.clone(),
        },
        false,
    )
    .await
    {
        Ok(Ok(a)) => a,
        Ok(Err(r)) => return Ok(r),
        Err(f) => return Ok(failure_reply(f.into())),
    };
    let op = Op {
        cal: &cal,
        provider: &t.provider,
        account: account.as_deref(),
        calendar_id: t.calendar_id.as_deref(),
    };
    let item = op.url(&id);
    let done = async {
        if t.provider == "microsoft" {
            let verb = match response.as_str() {
                "accepted" => "accept",
                "tentative" => "tentativelyAccept",
                _ => "decline",
            };
            op.call(
                reqwest::Method::POST,
                &format!("{item}/{verb}"),
                "did not record the answer",
                Some(&json!({ "sendResponse": true })),
            )
            .await?;
            return Ok(());
        }
        let current: Value = op
            .call(
                reqwest::Method::GET,
                &format!("{item}?fields=attendees"),
                "could not read the event",
                None,
            )
            .await?
            .json()
            .await
            .map_err(|e| CalErr::Other(e.to_string()))?;
        let attendees = current
            .get("attendees")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !attendees.iter().any(|a| js_truthy(a.get("self"))) {
            return Err(input(
                "You are not on the guest list of this event, so there is nothing to answer.",
            ));
        }
        let next: Vec<Value> = attendees
            .into_iter()
            .map(|mut a| {
                if js_truthy(a.get("self"))
                    && let Some(o) = a.as_object_mut()
                {
                    o.insert("responseStatus".into(), response.clone().into());
                }
                a
            })
            .collect();
        op.call(
            reqwest::Method::PATCH,
            &format!("{item}?sendUpdates=all"),
            "did not record the answer",
            Some(&json!({ "attendees": next })),
        )
        .await?;
        Ok(())
    }
    .await;
    Ok(match done {
        Ok(()) => Reply::ok(json!({ "success": true })),
        Err(e) => failure_reply(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_matches_node_vectors() {
        let g = parse_google_events(&json!({ "items": [
            { "id": "a", "summary": " ", "start": { "date": "2026-01-02" }, "end": { "date": "2026-01-03" },
              "attendees": [{ "email": "r@x", "resource": true }, { "email": "me@x", "self": true, "responseStatus": "accepted" }],
              "hangoutLink": "http://insecure", "recurringEventId": "s1", "transparency": "transparent" },
            { "id": "b", "status": "cancelled", "start": { "date": "2026-01-02" } },
        ] }));
        assert_eq!(g.len(), 1);
        assert_eq!(g[0]["title"], "(no title)");
        assert_eq!(g[0]["untitled"], true);
        assert_eq!(g[0]["start"], "2026-01-02T00:00:00.000Z");
        assert_eq!(g[0]["responseStatus"], "accepted");
        assert_eq!(g[0]["showAs"], "free");
        assert!(g[0].get("meetingUrl").is_none());
        assert_eq!(g[0]["attendees"].as_array().unwrap().len(), 1);
        assert_eq!(
            graph_all_day_date("2026-09-02T22:00:00Z", None),
            "2026-09-03"
        );
        assert_eq!(
            graph_all_day_date("2026-09-03T10:00:00Z", None),
            "2026-09-03"
        );
        assert_eq!(
            graph_all_day_date("2026-09-02T10:00:00Z", Some("Fiji Standard Time")),
            "2026-09-03"
        );
        let m = parse_graph_events(&json!({ "value": [
            { "id": "g", "subject": "S", "start": { "dateTime": "2026-01-01T09:00:00.0000000" }, "showAs": "oof", "type": "occurrence" }
        ] }));
        assert_eq!(m[0]["start"], "2026-01-01T09:00:00.000Z");
        assert_eq!(m[0]["showAs"], "away");
        assert_eq!(m[0]["recurring"], true);
    }

    #[test]
    fn calendars_preferences_and_rules() {
        let c = parse_graph_calendars(&json!({ "value": [
            { "id": "1", "name": "Mine", "isDefaultCalendar": true, "owner": { "address": "Me@x.org" }, "color": "lightRed" },
            { "id": "2", "name": " ", "owner": { "name": "Ann", "address": "ann@x.org" }, "canEdit": false },
        ] }));
        assert_eq!(c[0]["color"], "#d0554f");
        assert_eq!(c[1]["name"], "Calendar");
        assert_eq!(c[1]["shared"], true);
        assert_eq!(c[1]["owner"], "Ann");
        assert_eq!(c[1]["defaultVisible"], false);
        assert_eq!(
            validate_preferences(&json!({ "visible": ["google:a", "google:a"] })).unwrap()["visible"],
            json!(["google:a"])
        );
        assert!(validate_preferences(&json!({ "visible": ["apple:a"] })).is_err());
        assert!(validate_preferences(&json!([])).is_err());
        assert_eq!(
            validate_recurrence(
                &json!({ "frequency": "weekly", "interval": 1, "byDay": ["FR", "MO"] })
            )
            .unwrap(),
            *json!({ "frequency": "weekly", "byDay": ["MO", "FR"] })
                .as_object()
                .unwrap()
        );
        assert!(
            validate_recurrence(
                &json!({ "frequency": "daily", "until": "2026-01-01", "count": 2 })
            )
            .is_err()
        );
        assert_eq!(
            parse_graph_recurrence(Some(
                &json!({ "pattern": { "type": "weekly", "interval": 2, "daysOfWeek": ["friday", "monday"] }, "range": { "type": "numbered", "numberOfOccurrences": 3 } })
            )),
            Some(
                json!({ "frequency": "weekly", "interval": 2, "byDay": ["MO", "FR"], "count": 3 })
            )
        );
        assert_eq!(
            graph_recurrence(
                json!({ "frequency": "yearly" }).as_object().unwrap(),
                "2026-03-15",
                "Europe/Berlin"
            )["pattern"],
            json!({ "type": "absoluteYearly", "interval": 1, "dayOfMonth": 15, "month": 3 })
        );
        assert_eq!(
            shift_wall_time("2026-01-01T09:00:00.0000000", 3_600_000.0),
            "2026-01-01T10:00:00"
        );
        assert_eq!(
            count_guests(
                "google",
                Some(&json!([{ "self": true }, { "organizer": true }, { "email": "a" }])),
                None
            ),
            1
        );
        assert_eq!(
            count_guests(
                "microsoft",
                Some(
                    &json!([{ "emailAddress": { "address": "O@x" } }, { "type": "resource" }, {}])
                ),
                Some("o@x")
            ),
            1
        );
        assert_eq!(merge_attendees("microsoft", &["b@x.org".into()], &[json!({ "emailAddress": { "address": "a@x.org" }, "type": "resource" }), json!({ "emailAddress": { "address": "B@x.org" }, "status": { "response": "accepted" } })]).len(), 2);
        assert!(
            is_event_address("a@b.c") && !is_event_address("a@b") && !is_event_address("a b@c.d")
        );
        assert_eq!(
            html_to_text("<p>a&amp;lt;</p><script>x</script>b"),
            "a&lt;\n b"
        );
        assert_eq!(
            google_next(&json!({ "nextPageToken": "a b" }), "u?x=1"),
            Some("u?x=1&pageToken=a%20b".into())
        );
    }
}
