//! `calendar:read` and `calendar:write` (src/plugins/packages/host-calendar.ts):
//! the calendars the user connected (Google, Microsoft 365), personal
//! workspace only, at `plugins.calendarProtectionLevel`.
//!
//! The provider calls are the ones these routes make in Node
//! (src/core/calendar/events.ts `listCalendarEvents` without named calendars,
//! manage.ts `calendarWriteBody`, `writeCalendarEvent` and
//! `calendarEventAttendees` without attendees, recurrence or reminders).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery};
use axum::response::Response;
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use octipus_models::js;
use serde_json::{Map, Value, json};

use super::authz::{Authorized, Host, run};
use super::mail::{
    Item, Obj, Outcome, Refusal, body_of, config_int, denied, grant_denies, inbox_off, invalid,
    item, module_on, native, note_read, personal_only, query_of,
};
use super::validate as v;
use crate::pipeline::{Failure, Native};

/// The longest window one read covers (as the Calendar page).
const CALENDAR_MAX_DAYS: i64 = 93;
const PROVIDERS: [&str; 2] = ["google", "microsoft"];
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const GRAPH_SELECT: &str = "id,subject,bodyPreview,start,end,location,organizer,attendees,isAllDay,isCancelled,type,seriesMasterId,showAs,webLink,originalStartTimeZone,onlineMeeting,onlineMeetingUrl,responseStatus";

#[cfg(test)]
pub(super) static TEST_PROVIDER: std::sync::Mutex<Option<(String, String)>> =
    std::sync::Mutex::new(None);

/// The provider API roots (a test points both at its stub).
fn roots() -> (String, String) {
    #[cfg(test)]
    if let Some((root, _)) = TEST_PROVIDER.lock().ok().and_then(|g| g.clone()) {
        return (format!("{root}/google"), format!("{root}/graph"));
    }
    (
        "https://www.googleapis.com/calendar/v3".into(),
        "https://graph.microsoft.com/v1.0".into(),
    )
}

/// `getOAuthManager().getValidToken(userId, provider)`.
async fn token(native: &Native, user_id: &str, provider: &str) -> Result<Option<String>, Failure> {
    #[cfg(test)]
    if let Some((_, t)) = TEST_PROVIDER.lock().ok().and_then(|g| g.clone()) {
        return Ok((!t.is_empty()).then_some(t));
    }
    crate::oauth::OAuthManager::new(native.db.clone(), native.vault_keys().await?)
        .valid_token_for(user_id, provider, None)
        .await
}

/// `calendarLevel()`.
async fn calendar_level(native: &Native) -> u8 {
    u8::try_from(config_int(native, "plugins.calendarProtectionLevel", 3, 1..=4).await).unwrap_or(3)
}

/// `calendarRefusal(grant, principal, action, providers)`.
async fn calendar_refusal(
    native: &Native,
    a: &Authorized,
    action: &str,
    providers: &[&str],
) -> Result<Option<Refusal>, Failure> {
    if let Some(r) = personal_only(a, "The connected calendar") {
        return Ok(Some(r));
    }
    if !module_on(native, "inbox").await {
        return Ok(Some(inbox_off()));
    }
    for p in providers {
        let tool = if *p == "google" {
            "google-workspace"
        } else {
            "microsoft365"
        };
        if grant_denies(native, &a.grant, tool, &format!("calendar_{action}")).await? {
            return Ok(Some(denied(&format!(
                "calendar {action} in your {p} account"
            ))));
        }
    }
    Ok(None)
}

/// `new Date(text)` for the ISO forms a caller sends: an instant with an
/// offset, a date (UTC midnight), or a date-time without one.
///
/// ponytail: a date-time without offset is read as UTC (Node: the process's
/// zone, UTC in the container); other `Date.parse` forms are refused.
fn js_date(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.to_utc());
    }
    for f in ["%Y-%m-%dT%H:%M%:z", "%Y-%m-%dT%H:%M:%S%.f%:z"] {
        if let Ok(d) = DateTime::parse_from_str(s, f) {
            return Some(d.to_utc());
        }
    }
    if let Some(naive) = s.strip_suffix('Z')
        && let Ok(d) = NaiveDateTime::parse_from_str(naive, "%Y-%m-%dT%H:%M")
    {
        return Some(d.and_utc());
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|d| d.and_utc());
    }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())
        .map(|d| d.and_utc())
}

/// `Date.toISOString()`.
fn iso(d: DateTime<Utc>) -> String {
    d.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `encodeURIComponent`.
fn enc(s: &str) -> String {
    js::encode_uri_component(s)
}

// ── Reading ───────────────────────────────────────────────────────────────

/// Only an https link is offered.
fn https_url(v: &Value) -> Option<String> {
    let s = v.as_str()?;
    (url::Url::parse(s).ok()?.scheme() == "https").then(|| s.to_owned())
}

fn trimmed(v: &Value) -> Option<String> {
    v.as_str()
        .map(js::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn attendee(name: &Value, email: &Value, response: Option<&str>) -> Option<Value> {
    let (n, e) = (trimmed(name), trimmed(email));
    if n.is_none() && e.is_none() {
        return None;
    }
    let mut out = Map::new();
    if let Some(n) = n {
        out.insert("name".into(), n.into());
    }
    if let Some(e) = e {
        out.insert("email".into(), e.into());
    }
    if let Some(r) = response {
        out.insert("response".into(), r.into());
    }
    Some(Value::Object(out))
}

fn google_response(s: &Value) -> Option<&'static str> {
    match s.as_str()? {
        "accepted" => Some("accepted"),
        "declined" => Some("declined"),
        "tentative" => Some("tentative"),
        "needsAction" => Some("needsAction"),
        _ => None,
    }
}

fn graph_response(s: &Value) -> Option<&'static str> {
    match s.as_str()? {
        "accepted" => Some("accepted"),
        "declined" => Some("declined"),
        "tentativelyAccepted" => Some("tentative"),
        "notResponded" => Some("needsAction"),
        _ => None,
    }
}

/// The common head of a parsed event: id, title (and `untitled`), start, allDay, attendees, provider.
fn event_head(
    id: &str,
    title: &Value,
    start: String,
    all_day: bool,
    attendees: Vec<Value>,
    provider: &str,
) -> Map<String, Value> {
    let mut e = Map::new();
    e.insert("id".into(), id.into());
    if let Some(t) = trimmed(title) {
        e.insert("title".into(), t.into());
    } else {
        e.insert("title".into(), "(no title)".into());
        e.insert("untitled".into(), true.into());
    }
    e.insert("start".into(), start.into());
    e.insert("allDay".into(), all_day.into());
    e.insert("attendees".into(), attendees.into());
    e.insert("provider".into(), provider.into());
    e
}

/// `parseGoogleEvents`.
fn parse_google(response: &Value) -> Vec<Value> {
    let Some(items) = response["items"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if item["status"] == "cancelled" {
            continue;
        }
        let start_raw = item["start"]["dateTime"]
            .as_str()
            .or(item["start"]["date"].as_str());
        let (Some(id), Some(start_raw)) = (
            item["id"].as_str().filter(|s| !s.is_empty()),
            start_raw.filter(|s| !s.is_empty()),
        ) else {
            continue;
        };
        let all_day = item["start"]["dateTime"].as_str().is_none();
        let at = |raw: &str| {
            if all_day {
                Some(format!("{raw}T00:00:00.000Z"))
            } else {
                js_date(raw).map(iso)
            }
        };
        // ponytail: an unparseable dateTime is skipped (Node throws on toISOString).
        let Some(start) = at(start_raw) else { continue };
        let attendees: Vec<Value> = item["attendees"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["resource"] != true)
            .filter_map(|a| {
                attendee(
                    &a["displayName"],
                    &a["email"],
                    google_response(&a["responseStatus"]),
                )
            })
            .collect();
        let mut e = event_head(id, &item["summary"], start, all_day, attendees, "google");
        if let Some(end) = item["end"]["dateTime"]
            .as_str()
            .or(item["end"]["date"].as_str())
            .filter(|s| !s.is_empty())
            .and_then(at)
        {
            e.insert("end".into(), end.into());
        }
        if let Some(d) = trimmed(&item["description"]) {
            e.insert("description".into(), d.into());
        }
        if let Some(l) = trimmed(&item["location"]) {
            e.insert("location".into(), l.into());
        }
        if let Some(o) = attendee(
            &item["organizer"]["displayName"],
            &item["organizer"]["email"],
            None,
        ) {
            e.insert("organizer".into(), o);
        }
        let mine = item["attendees"]
            .as_array()
            .and_then(|a| a.iter().find(|x| x["self"] == true))
            .and_then(|x| google_response(&x["responseStatus"]));
        if let Some(m) = mine {
            e.insert("responseStatus".into(), m.into());
        }
        let video = item["conferenceData"]["entryPoints"]
            .as_array()
            .and_then(|p| p.iter().find(|x| x["entryPointType"] == "video"))
            .map_or(&Value::Null, |x| &x["uri"]);
        if let Some(m) = https_url(&item["hangoutLink"]).or_else(|| https_url(video)) {
            e.insert("meetingUrl".into(), m.into());
        }
        if let Some(series) = item["recurringEventId"].as_str().filter(|s| !s.is_empty()) {
            e.insert("recurring".into(), true.into());
            e.insert("seriesId".into(), series.into());
        }
        if item["transparency"] == "transparent" {
            e.insert("showAs".into(), "free".into());
        }
        if let Some(w) = https_url(&item["htmlLink"]) {
            e.insert("webUrl".into(), w.into());
        }
        out.push(Value::Object(e));
    }
    out
}

/// `graphAllDayDate`: the UTC midnight nearest to an all-day event's start.
fn graph_all_day_date(utc: &str, zone: Option<&str>) -> String {
    use chrono::Timelike;
    let Some(at) = js_date(utc) else {
        return utc.chars().take(10).collect();
    };
    let minutes = at.hour() * 60 + at.minute();
    let far_east = zone.is_some_and(|z| {
        let z = z.to_lowercase();
        [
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
        ]
        .iter()
        .any(|n| z.contains(n))
    });
    let ahead = minutes > 12 * 60 || (minutes >= 10 * 60 && far_east);
    let day = at.date_naive() + chrono::Days::new(u64::from(ahead));
    day.format("%Y-%m-%d").to_string()
}

/// `parseGraphEvents`.
#[allow(clippy::too_many_lines)] // one port of parseGraphEvents
fn parse_graph(response: &Value) -> Vec<Value> {
    let Some(items) = response["value"].as_array() else {
        return Vec::new();
    };
    let utc = |raw: &str| {
        if raw.ends_with('Z') {
            raw.to_owned()
        } else {
            format!("{raw}Z")
        }
    };
    let mut out = Vec::new();
    for item in items {
        if item["isCancelled"] == true {
            continue;
        }
        let (Some(id), Some(start)) = (
            item["id"].as_str().filter(|s| !s.is_empty()),
            item["start"]["dateTime"].as_str().filter(|s| !s.is_empty()),
        ) else {
            continue;
        };
        let all_day = item["isAllDay"] == true;
        let start_raw = utc(start);
        let Some(start_at) = js_date(&start_raw) else {
            continue;
        };
        let zone = item["originalStartTimeZone"].as_str();
        let start = if all_day {
            format!("{}T00:00:00.000Z", graph_all_day_date(&start_raw, zone))
        } else {
            iso(start_at)
        };
        let attendees: Vec<Value> = item["attendees"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["type"] != "resource")
            .filter_map(|a| {
                attendee(
                    &a["emailAddress"]["name"],
                    &a["emailAddress"]["address"],
                    graph_response(&a["status"]["response"]),
                )
            })
            .collect();
        let mut e = event_head(id, &item["subject"], start, all_day, attendees, "microsoft");
        if let Some(end_raw) = item["end"]["dateTime"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(utc)
            && let Some(end_at) = js_date(&end_raw)
        {
            let end = if all_day {
                format!("{}T00:00:00.000Z", graph_all_day_date(&end_raw, zone))
            } else {
                iso(end_at)
            };
            e.insert("end".into(), end.into());
        }
        if let Some(d) = trimmed(&item["bodyPreview"]) {
            e.insert("description".into(), d.into());
        }
        if let Some(l) = trimmed(&item["location"]["displayName"]) {
            e.insert("location".into(), l.into());
        }
        if let Some(o) = attendee(
            &item["organizer"]["emailAddress"]["name"],
            &item["organizer"]["emailAddress"]["address"],
            None,
        ) {
            e.insert("organizer".into(), o);
        }
        if let Some(m) = graph_response(&item["responseStatus"]["response"]) {
            e.insert("responseStatus".into(), m.into());
        }
        if let Some(m) = https_url(&item["onlineMeeting"]["joinUrl"])
            .or_else(|| https_url(&item["onlineMeetingUrl"]))
        {
            e.insert("meetingUrl".into(), m.into());
        }
        let series = item["seriesMasterId"].as_str().filter(|s| !s.is_empty());
        if series.is_some() || item["type"] == "occurrence" || item["type"] == "exception" {
            e.insert("recurring".into(), true.into());
        }
        if let Some(s) = series {
            e.insert("seriesId".into(), s.into());
        }
        let show_as = match item["showAs"].as_str() {
            Some("free" | "workingElsewhere") => Some("free"),
            Some("tentative") => Some("tentative"),
            Some("oof") => Some("away"),
            _ => None,
        };
        if let Some(s) = show_as {
            e.insert("showAs".into(), s.into());
        }
        if let Some(w) = https_url(&item["webLink"]) {
            e.insert("webUrl".into(), w.into());
        }
        out.push(Value::Object(e));
    }
    out
}

/// One provider's first page of the default calendar: events and whether more were there.
async fn read_provider(
    provider: &str,
    token: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    limit: i64,
) -> Result<(Vec<Value>, bool), String> {
    let (google, graph) = roots();
    let req = if provider == "google" {
        reqwest::Client::new().get(format!(
            "{google}/calendars/primary/events?timeMin={}&timeMax={}&singleEvents=true&orderBy=startTime&maxResults={limit}",
            enc(&iso(from)), enc(&iso(to))
        ))
    } else {
        reqwest::Client::new()
            .get(format!(
                "{graph}/me/calendarView?startDateTime={}&endDateTime={}&$select={GRAPH_SELECT}&$orderby=start/dateTime&$top={limit}",
                enc(&iso(from)), enc(&iso(to))
            ))
            .header("Prefer", "outlook.timezone=\"UTC\"")
    };
    let res = req
        .bearer_auth(token)
        .timeout(LIST_TIMEOUT)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("calendar API {}", res.status().as_u16()));
    }
    let body: Value = res.json().await.map_err(|e| e.to_string())?;
    let events = if provider == "google" {
        parse_google(&body)
    } else {
        parse_graph(&body)
    };
    let more = body["nextPageToken"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
        || body["@odata.nextLink"]
            .as_str()
            .is_some_and(|s| !s.is_empty());
    let truncated = i64::try_from(events.len()).unwrap_or(i64::MAX) >= limit || more;
    Ok((events, truncated))
}

pub(crate) async fn calendar_list(h: Host, RawQuery(q): RawQuery) -> Response {
    let Some(q) = query_of(q.as_deref(), v::calendar_query) else {
        return invalid();
    };
    let state = Arc::clone(&h.state);
    run(
        &h,
        "calendar.list",
        Some("calendar:read"),
        false,
        |a| async move {
            let native = native(&state)?;
            Ok(super::mail::answer(list(native, &a, &q).await?, &[]))
        },
    )
    .await
}

async fn list(native: &Native, a: &Authorized, q: &Obj) -> Outcome<Value> {
    let g = &a.grant;
    if let Some(r) = calendar_refusal(native, a, "read", &PROVIDERS).await? {
        return Ok(Err(r));
    }
    let level = calendar_level(native).await;
    if level > g.max_protection {
        return Ok(Err(Refusal::new(
            403,
            "protection_level",
            format!(
                "Calendar events are at protection level {level}; this package may see up to {}",
                g.max_protection
            ),
        )));
    }
    let text = |k: &str| q.get(k).and_then(Value::as_str).unwrap_or_default();
    let window = js_date(text("from"))
        .zip(js_date(text("to")))
        .filter(|(start, end)| {
            end > start && (*end - *start).num_milliseconds() <= CALENDAR_MAX_DAYS * 86_400_000
        });
    let Some((from, to)) = window else {
        return Ok(Err(Refusal::new(
            400,
            "invalid",
            format!("from and to are dates, to after from, at most {CALENDAR_MAX_DAYS} days apart"),
        )));
    };
    let limit = q
        .get("limit")
        .and_then(Value::as_str)
        .and_then(crate::routes::notifications::js_parse_int)
        .filter(|n| *n != 0.0)
        .unwrap_or(100.0)
        .clamp(1.0, 250.0);
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit as i64;
    let (mut events, mut providers, mut partial, mut truncated) =
        (Vec::new(), Vec::new(), false, false);
    for provider in PROVIDERS {
        // A provider that is not connected is silently absent.
        let Some(tok) = token(native, &g.user_id, provider).await.ok().flatten() else {
            continue;
        };
        match read_provider(provider, &tok, from, to, limit).await {
            Ok((e, more)) => {
                events.extend(e);
                providers.push(provider);
                truncated |= more;
            }
            Err(err) => {
                tracing::warn!(%err, user_id = %g.user_id, provider, "calendar: could not list events for provider");
                partial = true;
            }
        }
    }
    events.sort_by(|x, y| x["start"].as_str().cmp(&y["start"].as_str()));
    note_read(a, level).await?;
    for e in &mut events {
        e["protectionLevel"] = level.into();
    }
    Ok(Ok(json!({
        "events": events, "providers": providers, "partial": partial, "truncated": truncated,
        "protectionLevel": level,
    })))
}

// ── Writing ───────────────────────────────────────────────────────────────

/// `writeRefusal`: a call holding data above the calendars' level may not write there.
async fn write_refusal(native: &Native, a: &Authorized) -> Option<Refusal> {
    let level = calendar_level(native).await;
    let held = a.grant.read_level();
    (held > level).then(|| Refusal::new(
        403,
        "read_level",
        format!("This call works at protection level {held} (what the package has read for this user, or what the calling session holds); calendar events are kept at level {level}, so it may not write them"),
    ))
}

/// `calendarWriteBody(provider, input)` for a plugin's event: the provider's
/// body, or the `CalendarInputError` message.
fn write_body(provider: &str, b: &Obj) -> Result<Value, String> {
    let text = |k: &str| b.get(k).and_then(Value::as_str);
    let title = js::trim(text("title").unwrap_or_default());
    if title.is_empty() {
        return Err("An event title is required.".into());
    }
    let all_day = b.get("allDay") == Some(&Value::Bool(true));
    let instant = |s: &str| -> Option<DateTime<Utc>> {
        if all_day {
            let ok = s.len() == 10 && NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok();
            return ok.then(|| js_date(s)).flatten();
        }
        let zoned = s.contains('T')
            && (s.ends_with('Z') || {
                let tail = s.as_bytes();
                tail.len() >= 6
                    && matches!(tail[tail.len() - 6], b'+' | b'-')
                    && tail[tail.len() - 3] == b':'
                    && [1, 2, 4, 5]
                        .iter()
                        .all(|i| tail[tail.len() - 6 + i].is_ascii_digit())
            });
        zoned.then(|| js_date(s)).flatten()
    };
    let (start_s, end_s) = (
        text("start").unwrap_or_default(),
        text("end").unwrap_or_default(),
    );
    let (Some(start), Some(end)) = (instant(start_s), instant(end_s)) else {
        return Err(
            "Choose a valid start and a later end. All-day end dates are exclusive.".into(),
        );
    };
    if end <= start {
        return Err(
            "Choose a valid start and a later end. All-day end dates are exclusive.".into(),
        );
    }
    let mut body = Map::new();
    if provider == "google" {
        body.insert("summary".into(), title.into());
        let time = |raw: &str, at: DateTime<Utc>| {
            if all_day {
                json!({"date": raw, "dateTime": null, "timeZone": null})
            } else {
                json!({"date": null, "dateTime": iso(at), "timeZone": "UTC"})
            }
        };
        body.insert("start".into(), time(start_s, start));
        body.insert("end".into(), time(end_s, end));
        if let Some(l) = text("location") {
            body.insert("location".into(), l.into());
        }
        if let Some(d) = text("description") {
            body.insert("description".into(), d.into());
        }
    } else {
        body.insert("subject".into(), title.into());
        let time = |raw: &str, at: DateTime<Utc>| {
            if all_day {
                json!({"dateTime": format!("{raw}T00:00:00"), "timeZone": "UTC"})
            } else {
                json!({"dateTime": iso(at), "timeZone": "UTC"})
            }
        };
        body.insert("start".into(), time(start_s, start));
        body.insert("end".into(), time(end_s, end));
        body.insert("isAllDay".into(), all_day.into());
        if let Some(l) = text("location") {
            body.insert("location".into(), json!({"displayName": l}));
        }
        if let Some(d) = text("description") {
            body.insert("body".into(), json!({"contentType": "Text", "content": d}));
        }
    }
    Ok(Value::Object(body))
}

/// Why a provider call failed: the user's input (400 `invalid`) or anything else (thrown).
enum CallError {
    Input(String),
    Other(Failure),
}

/// `providerCall`: one call with the caller's own token.
async fn provider_call(
    native: &Native,
    user_id: &str,
    provider: &str,
    method: reqwest::Method,
    url: String,
    what: &str,
    body: Option<&Value>,
) -> Result<Value, CallError> {
    let token = token(native, user_id, provider)
        .await
        .map_err(CallError::Other)?;
    let Some(token) = token else {
        return Err(CallError::Input(
            "This calendar is not connected. Connect it in Settings → Integrations.".into(),
        ));
    };
    let mut req = reqwest::Client::new()
        .request(method, url)
        .bearer_auth(token)
        .timeout(WRITE_TIMEOUT);
    if let Some(b) = body {
        req = req.json(b);
    }
    let res = req
        .send()
        .await
        .map_err(|e| CallError::Other(Failure::internal(e.to_string())))?;
    if !res.status().is_success() {
        return Err(CallError::Other(Failure::internal(format!(
            "The calendar provider {what} (HTTP {}).",
            res.status().as_u16()
        ))));
    }
    Ok(res.json().await.unwrap_or(Value::Null))
}

/// `eventsUrl(provider)`: the default calendar's events.
fn events_url(provider: &str) -> String {
    let (google, graph) = roots();
    if provider == "google" {
        format!("{google}/calendars/primary/events")
    } else {
        format!("{graph}/me/events")
    }
}

/// `countGuests` of the event now (`calendarEventAttendees`).
async fn guests(
    native: &Native,
    user_id: &str,
    provider: &str,
    id: &str,
) -> Result<usize, CallError> {
    let query = if provider == "google" {
        "?fields=attendees"
    } else {
        "?$select=attendees,organizer"
    };
    let event = provider_call(
        native,
        user_id,
        provider,
        reqwest::Method::GET,
        format!("{}/{}{query}", events_url(provider), enc(id)),
        "could not read the event",
        None,
    )
    .await?;
    let Some(list) = event["attendees"].as_array() else {
        return Ok(0);
    };
    if provider == "google" {
        return Ok(list
            .iter()
            .filter(|a| {
                a.is_object()
                    && a["self"] != true
                    && a["organizer"] != true
                    && a["resource"] != true
            })
            .count());
    }
    let own = event["organizer"]["emailAddress"]["address"]
        .as_str()
        .map(|s| js::trim(s).to_lowercase())
        .filter(|s| !s.is_empty());
    Ok(list
        .iter()
        .filter(|a| a.is_object() && a["type"] != "resource")
        .filter(|a| {
            let addr = a["emailAddress"]["address"]
                .as_str()
                .map(|s| js::trim(s).to_lowercase());
            !(own.is_some() && addr == own)
        })
        .count())
}

fn input_or<T>(r: Result<T, CallError>) -> Outcome<T> {
    match r {
        Ok(v) => Ok(Ok(v)),
        Err(CallError::Input(e)) => Ok(Err(Refusal::new(400, "invalid", e))),
        Err(CallError::Other(f)) => Err(f),
    }
}

pub(crate) async fn calendar_create(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::calendar_event) else {
        return invalid();
    };
    let state = Arc::clone(&h.state);
    run(
        &h,
        "calendar.create",
        Some("calendar:write"),
        false,
        |a| async move {
            let native = native(&state)?;
            let provider = b["provider"].as_str().unwrap_or_default().to_owned();
            let out = create(native, &a, &provider, &b).await?;
            let details: Vec<(&str, Value)> = match &out {
                Ok(v) => vec![
                    ("provider", provider.clone().into()),
                    ("eventId", v["id"].clone()),
                ],
                Err(_) => Vec::new(),
            };
            Ok(super::mail::answer(out, &details))
        },
    )
    .await
}

async fn create(native: &Native, a: &Authorized, provider: &str, b: &Obj) -> Outcome<Value> {
    let refused = match calendar_refusal(native, a, "write", &[provider]).await? {
        Some(r) => Some(r),
        None => write_refusal(native, a).await,
    };
    if let Some(r) = refused {
        return Ok(Err(r));
    }
    let body = match write_body(provider, b) {
        Ok(b) => b,
        Err(e) => return Ok(Err(Refusal::new(400, "invalid", e))),
    };
    let answer = match input_or(
        provider_call(
            native,
            &a.grant.user_id,
            provider,
            reqwest::Method::POST,
            events_url(provider),
            "rejected the change",
            Some(&body),
        )
        .await,
    )? {
        Ok(v) => v,
        Err(r) => return Ok(Err(r)),
    };
    let id = answer["id"].as_str().unwrap_or_default().to_owned();
    if id.is_empty() {
        return Ok(Err(Refusal::new(
            502,
            "provider_error",
            "The calendar saved the event but named no id for it",
        )));
    }
    item(
        &a.db,
        Item::Record,
        &a.grant,
        "calendar_event",
        provider,
        &id,
    )
    .await?;
    Ok(Ok(json!({"id": id, "provider": provider})))
}

/// `EVENT_ID_RE`: `/^[A-Za-z0-9_=+/@.-]{1,1024}$/`.
fn event_id_ok(id: &str) -> bool {
    (1..=1024).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_=+/@.-".contains(&c))
}

pub(crate) async fn calendar_update(h: Host, Path(id): Path<String>, bytes: Bytes) -> Response {
    let Some(b) = (v::id(&id, 1, 1024))
        .then(|| body_of(&bytes, v::calendar_event))
        .flatten()
    else {
        return invalid();
    };
    let state = Arc::clone(&h.state);
    run(
        &h,
        "calendar.update",
        Some("calendar:write"),
        false,
        |a| async move {
            let native = native(&state)?;
            let provider = b["provider"].as_str().unwrap_or_default().to_owned();
            let out = update(native, &a, &provider, &id, &b).await?;
            Ok(super::mail::answer(out, &[])
                .detail("provider", provider)
                .detail("eventId", id))
        },
    )
    .await
}

async fn update(
    native: &Native,
    a: &Authorized,
    provider: &str,
    id: &str,
    b: &Obj,
) -> Outcome<Value> {
    let refused = match calendar_refusal(native, a, "write", &[provider]).await? {
        Some(r) => Some(r),
        None => write_refusal(native, a).await,
    };
    if let Some(r) = refused {
        return Ok(Err(r));
    }
    if !event_id_ok(id) {
        return Ok(Err(Refusal::new(404, "not_found", "Event not found")));
    }
    if !item(&a.db, Item::Owns, &a.grant, "calendar_event", provider, id).await? {
        return Ok(Err(Refusal::new(
            403,
            "not_created_by_plugin",
            "This package may change only the events it created",
        )));
    }
    let body = match write_body(provider, b) {
        Ok(b) => b,
        Err(e) => return Ok(Err(Refusal::new(400, "invalid", e))),
    };
    // Someone the user invited since would get the change.
    match input_or(guests(native, &a.grant.user_id, provider, id).await)? {
        Ok(0) => {}
        Ok(_) => {
            return Ok(Err(Refusal::new(
                409,
                "has_attendees",
                "The event has attendees now; a change would reach them, so the package may not change it",
            )));
        }
        Err(r) => return Ok(Err(r)),
    }
    let url = format!("{}/{}", events_url(provider), enc(id));
    if let Err(r) = input_or(
        provider_call(
            native,
            &a.grant.user_id,
            provider,
            reqwest::Method::PATCH,
            url,
            "rejected the change",
            Some(&body),
        )
        .await,
    )? {
        return Ok(Err(r));
    }
    Ok(Ok(json!({"id": id, "provider": provider})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_all_day_dates_round_to_the_nearest_midnight() {
        assert_eq!(
            graph_all_day_date("2026-09-02T22:00:00Z", None),
            "2026-09-03"
        );
        assert_eq!(
            graph_all_day_date("2026-09-03T10:00:00Z", None),
            "2026-09-03"
        );
        assert_eq!(
            graph_all_day_date("2026-09-03T11:00:00Z", Some("Pacific/Kiritimati")),
            "2026-09-04"
        );
    }

    #[test]
    fn write_bodies_follow_calendar_write_body() {
        let b = |v: Value| v.as_object().unwrap().clone();
        let ok = b(
            json!({"provider": "google", "title": " T ", "start": "2026-01-01T10:00:00+01:00", "end": "2026-01-01T11:00:00Z", "allDay": false}),
        );
        assert_eq!(
            write_body("google", &ok).unwrap(),
            json!({"summary": "T", "start": {"date": null, "dateTime": "2026-01-01T09:00:00.000Z", "timeZone": "UTC"},
                   "end": {"date": null, "dateTime": "2026-01-01T11:00:00.000Z", "timeZone": "UTC"}})
        );
        let day = b(
            json!({"title": "D", "start": "2026-01-01", "end": "2026-01-02", "allDay": true, "location": "L"}),
        );
        assert_eq!(
            write_body("microsoft", &day).unwrap()["start"],
            json!({"dateTime": "2026-01-01T00:00:00", "timeZone": "UTC"})
        );
        for bad in [
            json!({"title": "  ", "start": "2026-01-01", "end": "2026-01-02", "allDay": true}),
            json!({"title": "x", "start": "2026-01-01T10:00:00", "end": "2026-01-01T11:00:00Z", "allDay": false}),
            json!({"title": "x", "start": "2026-01-02", "end": "2026-01-01", "allDay": true}),
            json!({"title": "x", "start": "2026-02-30", "end": "2026-03-01", "allDay": true}),
        ] {
            assert!(write_body("google", &b(bad.clone())).is_err(), "{bad}");
        }
    }
}
