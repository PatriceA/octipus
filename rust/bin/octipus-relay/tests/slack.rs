//! The shared Slack app against a fake Slack: OAuth install through a
//! one-use link, signed events and slash commands queued for the linked
//! install, the Web API pass-through with the workspace's own bot token,
//! file downloads, uninstall and unlink.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use octipus_relay::Relay;
use serde_json::{Value, json};

use crate::{common, start};

const SIGNING: &str = "signing-secret";

/// Web API calls the fake received: method, Authorization, body.
type Calls = Arc<Mutex<Vec<(String, String, String)>>>;

async fn fake_slack() -> (Calls, String) {
    use axum::extract::{Path, State};
    use axum::http::HeaderMap;
    let calls = Calls::default();
    let auth = |h: &HeaderMap| {
        h.get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let app = axum::Router::new()
        .route(
            "/files/{name}",
            axum::routing::get(move |h: HeaderMap, Path(name): Path<String>| async move {
                if auth(&h) == "Bearer xoxb-T1" {
                    (axum::http::StatusCode::OK, format!("content of {name}"))
                } else {
                    (axum::http::StatusCode::FORBIDDEN, String::new())
                }
            }),
        )
        .route(
            "/api/{method}",
            axum::routing::post(
                move |State(calls): State<Calls>,
                      Path(method): Path<String>,
                      h: HeaderMap,
                      body: String| async move {
                    calls
                        .lock()
                        .unwrap()
                        .push((method.clone(), auth(&h), body.clone()));
                    if method != "oauth.v2.access" {
                        return axum::Json(json!({"ok": true, "ts": "1.0"}));
                    }
                    let form: Vec<(String, String)> = serde_urlencoded::from_str(&body).unwrap();
                    let get = |k: &str| {
                        form.iter()
                            .find(|(n, _)| n == k)
                            .map(|(_, v)| v.clone())
                            .unwrap_or_default()
                    };
                    assert_eq!(
                        (get("client_id").as_str(), get("client_secret").as_str()),
                        ("CID", "CSECRET")
                    );
                    assert_eq!(
                        get("redirect_uri"),
                        "https://relay.test/slack/oauth/callback"
                    );
                    let (team, name, token) = match get("code").as_str() {
                        "c1" | "c3" => ("T1", "Acme", "xoxb-T1"),
                        "c4" => ("T4", "Delta", "xoxb-T4"),
                        "c2" => ("T2", "Beta", "xoxb-T2"),
                        _ => return axum::Json(json!({"ok": false, "error": "invalid_code"})),
                    };
                    axum::Json(json!({
                        "ok": true, "access_token": token, "token_type": "bot",
                        "bot_user_id": "UBOT", "team": {"id": team, "name": name},
                        "is_enterprise_install": false,
                    }))
                },
            ),
        )
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (calls, base)
}

fn signed(ts: u64, body: &str) -> [(String, String); 2] {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, SIGNING.as_bytes());
    let tag = ring::hmac::sign(&key, format!("v0:{ts}:{body}").as_bytes());
    let hex = tag.as_ref().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    [
        ("x-slack-request-timestamp".into(), ts.to_string()),
        ("x-slack-signature".into(), format!("v0={hex}")),
    ]
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// One poll as the instance: its slack rows, acknowledging nothing.
async fn slack_rows(http: &reqwest::Client, base: &str, token: &str) -> Vec<Value> {
    let v: Value = http
        .get(format!("{base}/v1/poll?timeout=0"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "slack")
        .map(|r| r["body"].clone())
        .collect()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario, in order
async fn slack_install_events_api_uninstall_and_unlink() {
    let pg = common::Pg::start();
    let (calls, slack_base) = fake_slack().await;
    let app = octipus_relay::slack::App::new(
        "CID".into(),
        "CSECRET".into(),
        SIGNING,
        &[9u8; 32],
        &slack_base,
        &slack_base,
    )
    .unwrap();
    let relay = Relay::connect(&pg.url, "https://relay.test".into())
        .await
        .unwrap()
        .with_slack(app);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(octipus_relay::serve(
        relay.clone(),
        listener,
        std::future::pending(),
    ));
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut tokens = Vec::new();
    for name in ["home", "work", "third"] {
        let invite = octipus_relay::create_invite(&relay.db, Duration::from_secs(60), "test")
            .await
            .unwrap();
        let t: Value = http
            .post(format!("{base}/v1/enroll"))
            .json(&json!({"invite": invite, "name": name}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        tokens.push(t["token"].as_str().unwrap().to_owned());
    }
    let (home, work, third) = (&tokens[0], &tokens[1], &tokens[2]);

    // Without the Slack settings the routes do not exist.
    let (_, plain) = start(&pg).await;
    let off = http
        .post(format!("{plain}/slack/events"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(off.status(), 404);

    // ── install: one-use link → consent page → OAuth callback ──
    let link = |token: &str| {
        let req = http
            .post(format!("{base}/v1/slack/link-token"))
            .bearer_auth(token)
            .json(&json!({"account": "pat"}));
        async move {
            let v: Value = req.send().await.unwrap().json().await.unwrap();
            let url = v["url"].as_str().unwrap().to_owned();
            assert!(
                url.starts_with("https://relay.test/slack/install?token="),
                "{url}"
            );
            url.rsplit('=').next().unwrap().to_owned()
        }
    };
    let callback = |code: &str, state: &str| {
        http.get(format!(
            "{base}/slack/oauth/callback?code={code}&state={state}"
        ))
        .send()
    };
    let t1 = link(home).await;
    let page = http
        .get(format!("{base}/slack/install?token={t1}"))
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), 200);
    assert!(
        page.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    let html = page.text().await.unwrap();
    assert!(
        html.contains("<strong>home</strong> (account pat)"),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            "{slack_base}/oauth/v2/authorize?client_id=CID&amp;scope=channels%3Ahistory"
        )),
        "{html}"
    );
    assert!(html.contains(&format!("state={t1}")), "{html}");
    let bad = callback("nope", &t1).await.unwrap();
    assert_eq!(bad.status(), 400, "Slack refused the code");
    let ok = callback("c1", &t1).await.unwrap();
    assert_eq!(ok.status(), 200);
    assert!(ok.text().await.unwrap().contains("<strong>Acme</strong>"));
    assert_eq!(
        callback("c1", &t1).await.unwrap().status(),
        410,
        "the link works once"
    );
    let stored: Vec<u8> =
        sqlx::query_scalar("SELECT bot_token FROM slack_teams WHERE team_id = 'T1'")
            .fetch_one(&relay.db)
            .await
            .unwrap();
    assert!(
        !stored.windows(7).any(|w| w == b"xoxb-T1"),
        "the bot token is stored encrypted"
    );
    let t2 = link(work).await;
    assert_eq!(callback("c2", &t2).await.unwrap().status(), 200);
    // A workspace linked to one install cannot be taken by another; the
    // refused link stays unspent.
    let t3 = link(third).await;
    assert_eq!(callback("c3", &t3).await.unwrap().status(), 409);
    assert_eq!(
        http.get(format!("{base}/slack/install?token={t3}"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http.get(format!("{base}/slack/oauth/callback?error=access_denied"))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );

    // ── events: signed, fresh and for a linked team only ──
    let send_event = |body: Value, sign_ts: u64| {
        let body = body.to_string();
        let mut req = http
            .post(format!("{base}/slack/events"))
            .header("content-type", "application/json");
        for (k, v) in signed(sign_ts, &body) {
            req = req.header(k, v);
        }
        req.body(body).send()
    };
    let challenge = send_event(
        json!({"type": "url_verification", "challenge": "ch4"}),
        now(),
    )
    .await
    .unwrap();
    assert_eq!(challenge.json::<Value>().await.unwrap()["challenge"], "ch4");
    let message = |team: &str, id: &str, text: &str| {
        json!({"type": "event_callback", "team_id": team, "event_id": id,
               "event": {"type": "message", "channel": "D1", "channel_type": "im",
                         "user": "U1", "text": text, "ts": "2.0"}})
    };
    let res = send_event(message("T1", "Ev1", "hello"), now())
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let rows = slack_rows(&http, &base, home).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["type"], "events_api");
    assert_eq!(rows[0]["envelope_id"], "Ev1");
    assert_eq!(rows[0]["payload"]["event"]["text"], "hello");
    assert!(slack_rows(&http, &base, work).await.is_empty());

    // Bad signature, stale timestamp: refused, nothing queued.
    let body = message("T1", "Ev5", "forged").to_string();
    let forged = http
        .post(format!("{base}/slack/events"))
        .header("x-slack-request-timestamp", now().to_string())
        .header("x-slack-signature", format!("v0={}", "ab".repeat(32)))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), 401);
    let stale = send_event(message("T1", "Ev6", "old"), now() - 600)
        .await
        .unwrap();
    assert_eq!(stale.status(), 401);
    // A team that is not linked: accepted (Slack must not retry) and dropped.
    let unrouted = send_event(message("T9", "Ev7", "lost"), now())
        .await
        .unwrap();
    assert_eq!(unrouted.status(), 200);
    // Slack's retry of an event already queued, an event without id and an
    // event type the adapter does not handle: not queued.
    let mut retry = message("T1", "Ev1", "hello").to_string();
    let mut req = http
        .post(format!("{base}/slack/events"))
        .header("x-slack-retry-num", "1");
    for (k, v) in signed(now(), &retry) {
        req = req.header(k, v);
    }
    assert_eq!(
        req.body(std::mem::take(&mut retry))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let mut no_id = message("T1", "x", "no id");
    no_id.as_object_mut().unwrap().remove("event_id");
    assert_eq!(send_event(no_id, now()).await.unwrap().status(), 200);
    let mut mention = message("T1", "Ev8", "<@UBOT> hi");
    mention["event"]["type"] = json!("app_mention");
    assert_eq!(send_event(mention, now()).await.unwrap().status(), 200);
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM queue WHERE kind = 'slack'")
        .fetch_one(&relay.db)
        .await
        .unwrap();
    assert_eq!(queued, 1, "only the first message is queued");

    // Slash commands arrive form-encoded and are queued as Socket Mode
    // `slash_commands` envelopes; an unlinked team hears why.
    let command = |team: &str| {
        let body = serde_urlencoded::to_string([
            ("command", "/link"),
            ("team_id", team),
            ("user_id", "U1"),
            ("trigger_id", "tr1"),
            ("response_url", "https://hooks.slack.com/x"),
        ])
        .unwrap();
        let mut req = http
            .post(format!("{base}/slack/commands"))
            .header("content-type", "application/x-www-form-urlencoded");
        for (k, v) in signed(now(), &body) {
            req = req.header(k, v);
        }
        req.body(body).send()
    };
    let res = command("T2").await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "");
    let rows = slack_rows(&http, &base, work).await;
    assert_eq!(rows[0]["type"], "slash_commands");
    assert_eq!(rows[0]["envelope_id"], "tr1");
    assert_eq!(rows[0]["payload"]["command"], "/link");
    assert!(
        command("T9")
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("not linked")
    );

    // ── Web API: the caller's own bot token, never another team's ──
    let call = |token: &str, method: &str, body: Value| {
        http.post(format!("{base}/slack/api/{method}"))
            .bearer_auth(token)
            .json(&body)
            .send()
    };
    let last = || calls.lock().unwrap().last().cloned().unwrap();
    let v: Value = call(
        home,
        "chat.postMessage",
        json!({"channel": "D1", "text": "hi"}),
    )
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(v["ok"], true);
    let (method, auth, body) = last();
    assert_eq!(
        (method.as_str(), auth.as_str()),
        ("chat.postMessage", "Bearer xoxb-T1")
    );
    assert!(body.contains("\"text\":\"hi\""), "{body}");
    call(work, "auth.test", json!({})).await.unwrap();
    assert_eq!(last().1, "Bearer xoxb-T2");
    // Form bodies (the upload methods) pass too.
    let form = http
        .post(format!("{base}/slack/api/files.completeUploadExternal"))
        .bearer_auth(home)
        .form(&[("files", "[]"), ("channel_id", "D1")])
        .send()
        .await
        .unwrap();
    assert_eq!(form.json::<Value>().await.unwrap()["ok"], true);
    assert_eq!(last().2, "files=%5B%5D&channel_id=D1");
    let before = calls.lock().unwrap().len();
    for (token, method, body, error) in [
        (third, "auth.test", json!({}), "not_authed"),
        (
            home,
            "chat.postMessage",
            json!({"team_id": "T2", "channel": "C1"}),
            "team_not_linked_to_this_install",
        ),
        (home, "admin.users.list", json!({}), "unknown_method"),
    ] {
        let v: Value = call(token, method, body)
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(v, json!({"ok": false, "error": error}));
    }
    assert_eq!(
        call("wrong", "auth.test", json!({}))
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        calls.lock().unwrap().len(),
        before,
        "refused calls never reach Slack"
    );

    // Files: only from Slack's file host, with the caller's token.
    let file = |token: &str, url: &str| {
        http.get(format!("{base}/slack/file"))
            .query(&[("url", url)])
            .bearer_auth(token)
            .send()
    };
    let got = file(home, &format!("{slack_base}/files/a.txt"))
        .await
        .unwrap();
    assert_eq!(got.status(), 200);
    assert_eq!(got.text().await.unwrap(), "content of a.txt");
    assert_eq!(
        file(work, &format!("{slack_base}/files/a.txt"))
            .await
            .unwrap()
            .status(),
        502,
        "Slack refused another team's token; its answer is not passed on as the file"
    );
    assert_eq!(
        file(home, "https://evil.example/files/a.txt")
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        file(third, &format!("{slack_base}/files/a.txt"))
            .await
            .unwrap()
            .status(),
        403
    );

    // ── uninstall in Slack, unlink from the install ──
    // A late uninstall event from before the team was linked changes nothing.
    send_event(
        json!({"type": "event_callback", "team_id": "T1", "event_id": "Ev0",
               "event_time": now() - 3600, "event": {"type": "app_uninstalled"}}),
        now(),
    )
    .await
    .unwrap();
    let v: Value = call(home, "auth.test", json!({}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["ok"], true, "still linked");
    let gone = send_event(
        json!({"type": "event_callback", "team_id": "T1", "event_id": "Ev2",
               "event": {"type": "app_uninstalled"}}),
        now(),
    )
    .await
    .unwrap();
    assert_eq!(gone.status(), 200);
    let v: Value = call(home, "auth.test", json!({}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["error"], "not_authed");
    assert_eq!(
        slack_rows(&http, &base, home).await.len(),
        1,
        "the uninstall event itself is not queued"
    );
    // T1 is free again: the third install may now link it.
    assert_eq!(callback("c3", &t3).await.unwrap().status(), 200);

    let unlink = |token: &str| {
        http.delete(format!("{base}/v1/slack/team"))
            .bearer_auth(token)
            .send()
    };
    assert_eq!(unlink(work).await.unwrap().status(), 204);
    let (method, _, body) = last();
    assert_eq!(method, "apps.uninstall");
    assert!(
        body.contains("token=xoxb-T2") && body.contains("client_id=CID"),
        "{body}"
    );
    assert_eq!(unlink(work).await.unwrap().status(), 404);
    let teams: Vec<String> = sqlx::query_scalar("SELECT team_id FROM slack_teams")
        .fetch_all(&relay.db)
        .await
        .unwrap();
    assert_eq!(teams, ["T1"]);

    // Linking another workspace replaces the first and uninstalls the app there.
    let t4 = link(third).await;
    assert_eq!(callback("c4", &t4).await.unwrap().status(), 200);
    let (method, _, body) = last();
    assert_eq!(method, "apps.uninstall");
    assert!(body.contains("token=xoxb-T1"), "{body}");
    let teams: Vec<String> = sqlx::query_scalar("SELECT team_id FROM slack_teams")
        .fetch_all(&relay.db)
        .await
        .unwrap();
    assert_eq!(teams, ["T4"]);

    // tokens_revoked for the bot token drops the team too.
    send_event(
        json!({"type": "event_callback", "team_id": "T4", "event_id": "Ev3",
               "event": {"type": "tokens_revoked", "tokens": {"bot": ["UBOT"]}}}),
        now(),
    )
    .await
    .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM slack_teams")
        .fetch_one(&relay.db)
        .await
        .unwrap();
    assert_eq!(left, 0);
}
