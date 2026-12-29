//! OAuth sign-in to a remote MCP server through the routes: discovery from
//! the 401, registration, the callback, renewal of a refused token, a request
//! for more permissions, a service without registration, and sign-out. The MCP
//! server and the sign-in service are local fakes on two ports.
//! Needs Docker; the container carries `octipus-rust-test=1`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::{session_cache_key, user_sessions_key};
use octipus_tools::mcp_client::bridge;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ADMIN: &str = "44444444-4444-4444-8444-444444444444";
const ALICE: &str = "11111111-1111-4111-8111-111111111111";

/// What both fakes share: the token the server accepts, and what they saw.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct World {
    server: String,
    service: String,
    valid: String,
    refresh: String,
    issued: u32,
    /// The service registers clients.
    registers: bool,
    refuses_refresh: bool,
    /// The token service answers with the page of something in front of it.
    outage: bool,
    wants_scope: bool,
    registered: Vec<Value>,
    token_requests: Vec<(HashMap<String, String>, Option<String>)>,
    revoked: Vec<String>,
    calls: Vec<String>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn world(&self) -> MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
}

fn form(body: &Bytes) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .into_owned()
        .collect::<HashMap<_, _>>()
}

async fn mcp(State(fake): State<Fake>, headers: HeaderMap, body: Bytes) -> Response {
    let mut w = fake.world();
    let sent = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if w.valid.is_empty() || sent != format!("Bearer {}", w.valid) {
        let challenge = format!(
            "Bearer resource_metadata=\"{}/meta\", scope=\"read\"",
            w.server
        );
        return (StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)]).into_response();
    }
    let msg: Value = serde_json::from_slice(&body).unwrap();
    let result = match msg["method"].as_str() {
        Some("initialize") => json!({"capabilities": {"tools": {}}}),
        Some("tools/list") => json!({"tools": [{"name": "remote", "inputSchema": {}}]}),
        Some("tools/call") if w.wants_scope => {
            let challenge = "Bearer error=\"insufficient_scope\", scope=\"write\"";
            return (StatusCode::FORBIDDEN, [("www-authenticate", challenge)]).into_response();
        }
        Some("tools/call") => {
            w.calls.push(sent.to_owned());
            json!({"content": [{"type": "text", "text": "done"}]})
        }
        Some("shutdown") => json!({}),
        _ => return StatusCode::ACCEPTED.into_response(),
    };
    axum::Json(json!({"jsonrpc": "2.0", "id": msg["id"], "result": result})).into_response()
}

async fn meta(State(fake): State<Fake>) -> Response {
    let w = fake.world();
    axum::Json(json!({"resource": format!("{}/mcp", w.server),
        "authorization_servers": [format!("{}/tenant", w.service)]}))
    .into_response()
}

async fn service_meta(State(fake): State<Fake>) -> Response {
    let w = fake.world();
    let at = |p: &str| format!("{}{p}", w.service);
    let mut m = json!({"issuer": at("/tenant"), "authorization_endpoint": at("/authorize?theme=a"),
        "token_endpoint": at("/token"), "revocation_endpoint": at("/revoke"),
        "code_challenge_methods_supported": ["S256"], "scopes_supported": ["offline_access"],
        "authorization_response_iss_parameter_supported": true});
    if w.registers {
        m["registration_endpoint"] = at("/register").into();
    }
    axum::Json(m).into_response()
}

async fn register(State(fake): State<Fake>, axum::Json(body): axum::Json<Value>) -> Response {
    fake.world().registered.push(body);
    (
        StatusCode::CREATED,
        axum::Json(json!({"client_id": "registered"})),
    )
        .into_response()
}

async fn token(State(fake): State<Fake>, headers: HeaderMap, body: Bytes) -> Response {
    let mut w = fake.world();
    if w.outage {
        return (StatusCode::FORBIDDEN, "<h1>Maintenance</h1>").into_response();
    }
    let sent = form(&body);
    let basic = headers
        .get("authorization")
        .map(|v| v.to_str().unwrap().to_owned());
    let refresh = sent.get("grant_type").unwrap() == "refresh_token";
    let stale = refresh && (w.refuses_refresh || sent.get("refresh_token") != Some(&w.refresh));
    let mistyped = sent.get("client_id").is_some_and(|c| c == "mistyped");
    w.token_requests.push((sent, basic));
    if mistyped {
        let refused = json!({"error": "invalid_client"});
        return (StatusCode::UNAUTHORIZED, axum::Json(refused)).into_response();
    }
    if stale {
        let refused = json!({"error": "invalid_grant"});
        return (StatusCode::BAD_REQUEST, axum::Json(refused)).into_response();
    }
    w.issued += 1;
    let n = w.issued;
    w.valid = format!("access-{n}");
    w.refresh = format!("refresh-{n}");
    axum::Json(json!({"access_token": w.valid, "refresh_token": w.refresh,
        "token_type": "Bearer", "expires_in": 3600}))
    .into_response()
}

async fn revoke(State(fake): State<Fake>, body: Bytes) -> StatusCode {
    let token = form(&body).remove("token").unwrap();
    fake.world().revoked.push(token);
    StatusCode::OK
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn session(pool: &PgPool, token: &str, user: &str, admin: bool) {
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": user, "username": "u", "isAdmin": admin, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    let key = session_cache_key(token);
    let hash = key.strip_prefix("session:").unwrap().to_owned();
    for (k, v) in [
        (key, value.to_string()),
        (user_sessions_key(user), json!([hash]).to_string()),
    ] {
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(k)
            .bind(v)
            .execute(pool)
            .await
            .unwrap();
    }
}

struct Client {
    app: Router,
    pool: PgPool,
}

struct Got {
    status: StatusCode,
    cookie: String,
    text: String,
}

impl Got {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

impl Client {
    async fn send(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Got {
        let mut req = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let mut req = req
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let cookie = res
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok()?.split(';').next())
            .find(|c| c.starts_with("octipus_oauth_browser="))
            .unwrap_or_default()
            .to_owned();
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        Got {
            status,
            cookie,
            text: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn admin(&self, method: &str, uri: &str, body: Option<Value>) -> Got {
        self.send(
            method,
            uri,
            &[("authorization", "Bearer admin-token")],
            body,
        )
        .await
    }

    async fn server(&self) -> Value {
        self.admin("GET", "/api/mcp/servers", None).await.json()["servers"][0].clone()
    }

    /// Start, "sign in" and come back in the same browser.
    async fn sign_in(&self, body: Value, iss: &str) -> Got {
        let started = self
            .admin("POST", "/api/mcp/servers/s1/oauth", Some(body))
            .await;
        assert_eq!(started.status, StatusCode::OK, "{}", started.text);
        let to = url::Url::parse(started.json()["url"].as_str().unwrap()).unwrap();
        let value = |name: &str| to.query_pairs().find(|(k, _)| k == name).unwrap().1;
        let redirect = url::Url::parse(&value("redirect_uri")).unwrap();
        let back = format!(
            "{}?code=the-code&state={}&iss={}",
            redirect.path(),
            value("state"),
            url::form_urlencoded::byte_serialize(iss.as_bytes()).collect::<String>()
        );
        self.send("GET", &back, &[("cookie", &started.cookie)], None)
            .await
    }

    async fn stored(&self) -> Option<(String, String)> {
        sqlx::query_as(
            "SELECT encrypted_value, metadata::text FROM vault WHERE name = 'mcp_oauth_s1' AND is_active",
        )
        .fetch_optional(&self.pool)
        .await
        .unwrap()
    }
}

async fn call_tool() -> Result<Value, String> {
    let conn = bridge().connection("s1").ok_or("not connected")?;
    bridge().call_tool(&conn.id, "remote", json!({})).await
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_remote_server_is_used_with_a_sign_in() {
    let (_pg, _url, pool) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin, password_hash) VALUES
           ('{ADMIN}', 'admin', true, 'x'), ('{ALICE}', 'alice', false, NULL);"
    )))
    .execute(&pool)
    .await
    .unwrap();
    session(&pool, "admin-token", ADMIN, true).await;
    session(&pool, "alice-token", ALICE, false).await;
    let env: Env = [(
        "MASTER_KEY".to_owned(),
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
    )]
    .into();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    );
    // As the server does at its start: this gives the bridge its connector.
    octipus_api::start_background(&state);
    bridge().when_initially_connected().await;
    let c = Client {
        app: router(state),
        pool,
    };
    let fake = Fake::default();
    let server = serve(
        Router::new()
            .route("/mcp", post(mcp))
            .route("/meta", get(meta))
            .with_state(fake.clone()),
    )
    .await;
    let service = serve(
        Router::new()
            .route(
                "/.well-known/oauth-authorization-server/tenant",
                get(service_meta),
            )
            .route("/register", post(register))
            .route("/token", post(token))
            .route("/revoke", post(revoke))
            .with_state(fake.clone()),
    )
    .await;
    let issuer = format!("{service}/tenant");
    {
        let mut w = fake.world();
        w.server.clone_from(&server);
        w.service.clone_from(&service);
        w.registers = true;
    }
    let config = json!({"id": "s1", "name": "Vendor", "command": "", "isEnabled": true,
        "transport": "streamable-http", "sseUrl": format!("{server}/mcp")});
    let added = c.admin("POST", "/api/mcp/servers", Some(config)).await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.text);
    assert_eq!(c.server().await["signIn"], "none");
    assert_eq!(c.server().await["status"], "disconnected");

    // Administrators only.
    let alice = [("authorization", "Bearer alice-token")];
    for method in ["POST", "DELETE"] {
        let got = c
            .send(method, "/api/mcp/servers/s1/oauth", &alice, None)
            .await;
        assert_eq!(got.status, StatusCode::FORBIDDEN);
    }

    // A page at a plain address in the network cannot be returned to.
    let lan = [
        ("authorization", "Bearer admin-token"),
        ("origin", "http://192.168.1.5:3000"),
        ("host", "192.168.1.5:3000"),
    ];
    let got = c
        .send("POST", "/api/mcp/servers/s1/oauth", &lan, None)
        .await;
    assert_eq!(got.status, StatusCode::BAD_REQUEST, "{}", got.text);
    assert!(got.text.contains("oauth.publicUrl"), "{}", got.text);

    // The first sign-in: discovered, registered, bound to the browser.
    let started = c.admin("POST", "/api/mcp/servers/s1/oauth", None).await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.text);
    let to = url::Url::parse(started.json()["url"].as_str().unwrap()).unwrap();
    let q: HashMap<String, String> = to.query_pairs().into_owned().collect();
    assert!(
        to.as_str()
            .starts_with(&format!("{service}/authorize?theme=a&"))
    );
    assert_eq!(q["client_id"], "registered");
    assert_eq!(q["resource"], format!("{server}/mcp"));
    assert_eq!(q["scope"], "read offline_access");
    assert_eq!(q["code_challenge_method"], "S256");
    let redirect = q["redirect_uri"].clone();
    assert!(redirect.starts_with("http://localhost:"), "{redirect}");
    let callback = url::Url::parse(&redirect).unwrap().path().to_owned();
    assert!(callback.starts_with("/api/auth/oauth/mcp_") && callback.ends_with("/callback"));
    {
        let w = fake.world();
        assert_eq!(w.registered[0]["redirect_uris"], json!([redirect]));
        assert_eq!(w.registered[0]["application_type"], "native");
        assert_eq!(w.registered[0]["token_endpoint_auth_method"], "none");
    }
    let back = format!("{callback}?code=the-code&state={}&iss={issuer}", q["state"]);
    // Another browser cannot finish it, and it is then used up.
    let got = c.send("GET", &back, &[], None).await;
    assert_eq!(got.status, StatusCode::BAD_REQUEST);
    assert!(got.text.contains("another browser"), "{}", got.text);
    let cookie = [("cookie", started.cookie.as_str())];
    let got = c.send("GET", &back, &cookie, None).await;
    assert!(got.text.contains("no longer valid"), "{}", got.text);
    // An answer of another service sends no code anywhere, whether it names
    // itself or comes in at its own callback.
    let started = c.admin("POST", "/api/mcp/servers/s1/oauth", None).await;
    let to = url::Url::parse(started.json()["url"].as_str().unwrap()).unwrap();
    let state = to.query_pairs().find(|(k, _)| k == "state").unwrap().1;
    let elsewhere =
        format!("/api/auth/oauth/mcp_000000000000/callback?code=c&state={state}&iss={issuer}");
    let cookie = [("cookie", started.cookie.as_str())];
    let got = c.send("GET", &elsewhere, &cookie, None).await;
    assert!(got.text.contains("does not come from"), "{}", got.text);
    let got = c.sign_in(json!({}), "https://evil.example").await;
    assert_eq!(got.status, StatusCode::BAD_REQUEST);
    assert!(fake.world().token_requests.is_empty());

    let got = c.sign_in(json!({}), &issuer).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert!(got.text.contains("Signed in to Vendor"), "{}", got.text);
    {
        let w = fake.world();
        let (sent, basic) = &w.token_requests[0];
        assert_eq!(sent["code"], "the-code");
        assert_eq!(sent["client_id"], "registered");
        assert_eq!(sent["redirect_uri"], redirect);
        assert_eq!(sent["resource"], format!("{server}/mcp"));
        assert_eq!(sent["code_verifier"].len(), 43);
        assert_eq!(*basic, None);
    }
    let shown = c.server().await;
    assert_eq!(shown["signIn"], "active");
    assert_eq!(shown["status"], "connected");
    assert_eq!(shown["toolCount"], 1);
    let (secret, metadata) = c.stored().await.unwrap();
    assert!(!secret.contains("access-1") && !metadata.contains("access-1"));

    // A token the server refuses is renewed once, and the call goes through.
    fake.world().valid = "elsewhere".into();
    call_tool().await.unwrap();
    {
        let w = fake.world();
        assert_eq!(w.token_requests[1].0["refresh_token"], "refresh-1");
        assert_eq!(w.calls, ["Bearer access-2"]);
    }

    // An outage of the token service does not end the sign-in.
    {
        let mut w = fake.world();
        w.valid = "elsewhere".into();
        w.outage = true;
    }
    call_tool().await.unwrap_err();
    assert_eq!(c.server().await["signIn"], "active");
    fake.world().outage = false;
    // A renewed token is used although the database cannot store it, also by a
    // new connection: the refresh token before it is used up.
    let store = |on: &'static str| sqlx::raw_sql(on).execute(&c.pool);
    store(
        "CREATE FUNCTION full_disk() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'disk full'; END $$;
         CREATE TRIGGER full_disk BEFORE INSERT OR UPDATE OF encrypted_value ON vault
           FOR EACH ROW EXECUTE FUNCTION full_disk();",
    )
    .await
    .unwrap();
    call_tool().await.unwrap();
    bridge().disconnect("s1").await;
    c.admin("POST", "/api/mcp/servers/s1/connect", None).await;
    call_tool().await.unwrap();
    store("DROP TRIGGER full_disk ON vault").await.unwrap();
    fake.world().valid = "elsewhere".into();
    call_tool().await.unwrap();

    // More permissions are asked for at the next sign-in.
    fake.world().wants_scope = true;
    let refused = call_tool().await.unwrap_err();
    assert!(refused.contains("(write)"), "{refused}");
    assert_eq!(c.server().await["signIn"], "more");
    fake.world().wants_scope = false;
    let started = c.admin("POST", "/api/mcp/servers/s1/oauth", None).await;
    assert!(
        started.text.contains("scope=read+offline_access+write"),
        "{}",
        started.text
    );
    // Starting one leaves the current sign-in alone.
    assert_eq!(c.server().await["signIn"], "more");

    // The service ends the sign-in.
    let connect = || c.admin("POST", "/api/mcp/servers/s1/connect", None);
    bridge().disconnect("s1").await;
    connect().await;
    {
        let mut w = fake.world();
        w.valid = "elsewhere".into();
        w.refuses_refresh = true;
    }
    let refused = call_tool().await.unwrap_err();
    assert!(refused.contains("Sign in again"), "{refused}");
    assert_eq!(c.server().await["signIn"], "ended");

    // A service without registration needs a client of the administrator.
    {
        let mut w = fake.world();
        w.registers = false;
        w.refuses_refresh = false;
        w.token_requests.clear();
    }
    let got = c.admin("POST", "/api/mcp/servers/s1/oauth", None).await;
    assert_eq!(got.status, StatusCode::BAD_REQUEST);
    assert_eq!(got.json()["needsClient"], true);
    assert_eq!(got.json()["redirectUri"], redirect);
    // A mistyped one is not kept.
    let got = c.sign_in(json!({"clientId": "mistyped"}), &issuer).await;
    assert!(
        got.text.contains("does not accept the client"),
        "{}",
        got.text
    );
    let got = c.admin("POST", "/api/mcp/servers/s1/oauth", None).await;
    assert_eq!(got.json()["needsClient"], true);
    fake.world().token_requests.clear();
    let own = json!({"clientId": "own", "clientSecret": "s:1", "scope": "all"});
    let got = c.sign_in(own, &issuer).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    // `base64("own:s%3A1")`
    assert_eq!(
        fake.world().token_requests[0].1.as_deref(),
        Some("Basic b3duOnMlM0Ex")
    );
    // The entered client and scope are kept for the next time.
    let started = c.admin("POST", "/api/mcp/servers/s1/oauth", None).await;
    assert!(started.text.contains("scope=all"), "{}", started.text);
    let got = c.sign_in(json!({}), &issuer).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert_eq!(c.server().await["status"], "connected");

    // Another address gets no token.
    let config = c.admin("GET", "/api/mcp/servers/s1/config", None).await;
    let edit = json!({"revision": config.json()["server"]["revision"],
        "sseUrl": format!("{server}/mcp?other")});
    let got = c
        .admin("PUT", "/api/mcp/servers/s1/config", Some(edit))
        .await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert_eq!(c.server().await["signIn"], "none");
    bridge().disconnect("s1").await;
    let got = connect().await;
    assert!(got.text.contains("401"), "{}", got.text);

    // Sign-out tells the service and deletes the entry.
    let last = fake.world().refresh.clone();
    let got = c.admin("DELETE", "/api/mcp/servers/s1/oauth", None).await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(fake.world().revoked, [last]);
    assert!(c.stored().await.is_none());

    // The client document exists only for a public address.
    let got = c
        .send("GET", "/api/auth/oauth/mcp_1a2b/client.json", &[], None)
        .await;
    assert_eq!(got.status, StatusCode::NOT_FOUND);
    octipus_api::stop_background().await;
}
