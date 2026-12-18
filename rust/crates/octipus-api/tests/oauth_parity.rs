//! OAuth token lookup parity (plan item 3g-2c): the same `getValidToken`
//! calls through Node's `OAuthManager` (tests/oauth-peer.ts) and through
//! [`octipus_api::oauth::OAuthManager`], each on its own copy of one seeded
//! database and against a fake token endpoint. Answers, the requests the
//! endpoint saw (path, Content-Type, form body) and the resulting vault and
//! audit rows (values decrypted, refreshed expiries relative to the run) must
//! be equal — except for the one recorded deviation: Node deletes an entry
//! whose refresh is refused, Rust keeps it (consistency audit §2.2, until
//! the calendar group 4f-2 is native). [`deviation`] applies exactly that
//! to Node's side, after checking Node really did it.
//!
//! `fixtures/oauth.json` is Node's side, recorded with `RECORD_OAUTH_FIXTURE=1`;
//! it keeps the check alive once src/ is gone. Needs Docker; the live
//! comparison also needs the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use chrono::{DateTime, SecondsFormat, Utc};
use octipus_api::oauth::OAuthManager;
use octipus_security::vault::{VaultCiphertext, VaultKeyRow, VaultKeys};
use serde_json::{Value, json};
use sqlx::PgPool;

const MASTER: &str = "test-only-master-key-0123456789abcdef";
const FAR: &str = "2999-01-01T00:00:00.000Z";
const PAST: &str = "2000-01-01T00:00:00.000Z";
/// The user whose refresh the fake refuses.
const REFUSED: &str = "00000000-0000-4000-8000-000000006405";

fn user(n: u8) -> String {
    format!("00000000-0000-4000-8000-0000000064{n:02}")
}

fn fixture() -> PathBuf {
    common::repo().join("rust/crates/octipus-api/tests/fixtures/oauth.json")
}

// ── fake token endpoint ──────────────────────────────────────────────────

type Seen = Arc<Mutex<Vec<Value>>>;

/// Answers by the form's `refresh_token`; records every request.
async fn token(
    State(seen): State<Seen>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, String) {
    let text = String::from_utf8_lossy(&body).into_owned();
    seen.lock().unwrap().push(json!({
        "path": uri.path(),
        "contentType": headers.get("content-type").and_then(|v| v.to_str().ok()),
        "body": text,
    }));
    let rt = url::form_urlencoded::parse(text.as_bytes())
        .find(|(k, _)| k == "refresh_token")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    let ok = |v: Value| (StatusCode::OK, v.to_string());
    match rt.as_str() {
        "rt-refused" => (
            StatusCode::BAD_REQUEST,
            json!({ "error": "invalid_grant" }).to_string(),
        ),
        "rt-rotate" => ok(
            json!({ "access_token": "rotated-new", "refresh_token": "rt-rotate-2",
            "expires_in": 3600, "token_type": "Bearer", "scope": " a  b " }),
        ),
        "rt-noexp" => ok(json!({ "access_token": "noexp-new", "token_type": "Bearer" })),
        "rt-badjson" => (StatusCode::OK, "not json".into()),
        "rt-null" => (StatusCode::OK, "null".into()),
        "rt-spaces" => ok(
            json!({ "access_token": "  spaced  ", "expires_in": "3600", "token_type": "Bearer" }),
        ),
        "rt-numtoken" => ok(json!({ "access_token": 42, "expires_in": 3600 })),
        "rt-noaccess" => ok(json!({ "expires_in": 3600, "token_type": "Bearer" })),
        "rt-empty" => ok(json!({ "access_token": "", "expires_in": 60 })),
        "qa-invalid-expiry" => ok(json!({ "access_token": "unused", "expires_in": "invalid" })),
        "qa-zero" => ok(json!({ "access_token": "zero-new", "expires_in": 0,
            "refresh_token": "", "scope": "  " })),
        "qa-negative" => ok(json!({ "access_token": "negative-new", "expires_in": -60 })),
        "qa-false" => ok(json!({ "access_token": false })),
        "qa-zero-token" => ok(json!({ "access_token": 0 })),
        "qa-array" => ok(json!({ "access_token": [] })),
        "qa-bom" => (
            StatusCode::OK,
            "\u{feff}{\"access_token\":\"bom-new\"}".into(),
        ),
        _ => ok(
            json!({ "access_token": format!("{rt}-new"), "expires_in": 3600, "token_type": "Bearer" }),
        ),
    }
}

async fn fake() -> (String, Seen) {
    let seen = Seen::default();
    let app = axum::Router::new().fallback(token).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (root, seen)
}

// ── seed ─────────────────────────────────────────────────────────────────

struct Row<'a> {
    user: &'a str,
    name: &'a str,
    kind: &'a str,
    value: &'a str,
    metadata: Value,
    active: bool,
    expires_at: Option<&'a str>,
    created: &'a str,
}

async fn put(db: &PgPool, keys: &VaultKeys, id: &str, r: Row<'_>) {
    let scope = if r.user == "system" { "system" } else { "user" };
    let ct = keys
        .seal_for_row(
            VaultKeyRow {
                scope,
                user_id: r.user,
                workspace_id: None,
            },
            r.value,
        )
        .unwrap();
    sqlx::query(
        "INSERT INTO vault (id, user_id, scope, name, credential_type, encrypted_value, encryption_iv,
           encryption_auth_tag, key_version, metadata, is_active, expires_at, created_at)
         VALUES ($1::uuid, $2, $3::vault_scope, $4, $5::credential_type, $6, $7, $8, $9, $10::jsonb, $11,
           $12::timestamptz, $13::timestamptz)",
    )
    .bind(id)
    .bind(r.user)
    .bind(scope)
    .bind(r.name)
    .bind(r.kind)
    .bind(ct.encrypted_value)
    .bind(ct.encryption_iv)
    .bind(ct.encryption_auth_tag)
    .bind(ct.key_version)
    .bind(r.metadata.to_string())
    .bind(r.active)
    .bind(r.expires_at)
    .bind(r.created)
    .execute(db)
    .await
    .unwrap();
}

/// An OAuth entry of `n`'s user. `config` is its `oauthConfig`.
async fn oauth(db: &PgPool, keys: &VaultKeys, n: u8, k: u8, value: &str, config: Value) {
    let u = user(n);
    put(
        db,
        keys,
        &format!("00000000-0000-4000-9000-00000064{n:02}{k:02}"),
        Row {
            user: &u,
            name: &format!("oauth_e{k}"),
            kind: "oauth_token",
            value,
            metadata: json!({ "oauthConfig": config, "keep": "me" }),
            active: true,
            expires_at: None,
            created: &format!("2026-01-0{}T00:00:00.000Z", k + 1),
        },
    )
    .await;
}

/// Every case's rows; the near-expiry stamp (2 min ahead) is returned.
async fn seed(db: &PgPool, keys: &VaultKeys) -> String {
    let near =
        (Utc::now() + chrono::Duration::minutes(2)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let system = [
        ("google_oauth_client_id", "gid"),
        ("google_oauth_client_secret", "g s&cret+/=é"),
        ("microsoft_oauth_client_id", "mid"),
        ("microsoft_oauth_client_secret", "msecret"),
        ("microsoft_oauth_tenant_id", "contoso"),
    ];
    for (i, (name, value)) in system.into_iter().enumerate() {
        put(
            db,
            keys,
            &format!("00000000-0000-4000-a000-00000000640{i}"),
            Row {
                user: "system",
                name,
                kind: "api_key",
                value,
                metadata: json!({}),
                active: true,
                expires_at: None,
                created: "2026-01-01T00:00:00.000Z",
            },
        )
        .await;
    }
    let g = |extra: Value| {
        let mut c = json!({ "provider": "google", "scopes": ["s1"] });
        c.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        c
    };
    oauth(
        db,
        keys,
        1,
        0,
        "tok-01",
        g(json!({ "expiresAt": FAR, "refreshToken": "rt-unused" })),
    )
    .await;
    oauth(db, keys, 2, 0, "tok-02", g(json!({}))).await;
    oauth(
        db,
        keys,
        3,
        0,
        "tok-03",
        g(json!({ "expiresAt": PAST, "refreshToken": "rt-ok" })),
    )
    .await;
    oauth(db, keys, 4, 0, "tok-04", g(json!({ "expiresAt": near, "refreshToken": "rt-rotate", "account": "me@x.org", "isDefault": true }))).await;
    oauth(
        db,
        keys,
        5,
        0,
        "tok-05",
        g(json!({ "expiresAt": PAST, "refreshToken": "rt-refused" })),
    )
    .await;
    oauth(db, keys, 6, 0, "tok-06", g(json!({ "expiresAt": PAST }))).await;
    oauth(db, keys, 7, 0, "tok-07", json!({ "provider": "microsoft", "scopes": ["Mail.Send"], "expiresAt": PAST, "refreshToken": "rt-ms" })).await;
    oauth(
        db,
        keys,
        8,
        0,
        "tok-a",
        g(json!({ "account": "a@x.org", "isDefault": false, "expiresAt": FAR })),
    )
    .await;
    oauth(
        db,
        keys,
        8,
        1,
        "tok-b",
        g(json!({ "account": "B@x.org", "isDefault": true, "expiresAt": FAR })),
    )
    .await;
    oauth(
        db,
        keys,
        9,
        0,
        "tok-unchosen",
        g(json!({ "isDefault": false })),
    )
    .await;
    oauth(db, keys, 9, 1, "tok-legacy", g(json!({}))).await;
    oauth(
        db,
        keys,
        10,
        0,
        "tok-10",
        g(json!({ "expiresAt": PAST, "refreshToken": "rt-noexp" })),
    )
    .await;
    oauth(
        db,
        keys,
        11,
        0,
        "tok-11",
        json!({ "provider": "github", "expiresAt": PAST, "refreshToken": "rt-gh" }),
    )
    .await;
    oauth(
        db,
        keys,
        12,
        0,
        "tok-12",
        json!({ "provider": "microsoft", "scopes": [] }),
    )
    .await;
    oauth(
        db,
        keys,
        14,
        0,
        "tok-14",
        g(json!({ "expiresAt": PAST, "refreshToken": "rt-badjson" })),
    )
    .await;
    oauth(
        db,
        keys,
        15,
        0,
        "tok-15",
        g(json!({ "expiresAt": "soon", "refreshToken": "rt-unused" })),
    )
    .await;
    oauth(
        db,
        keys,
        17,
        0,
        "tok-17",
        g(json!({ "expiresAt": PAST, "refreshToken": "rt-spaces" })),
    )
    .await;
    oauth(
        db,
        keys,
        18,
        0,
        "tok-18",
        g(json!({ "expiresAt": PAST, "refreshToken": "rt-numtoken" })),
    )
    .await;
    oauth(
        db,
        keys,
        19,
        0,
        "tok-19",
        g(json!({ "expiresAt": PAST, "refreshToken": "rt-noaccess" })),
    )
    .await;
    oauth(
        db,
        keys,
        20,
        0,
        "tok-20",
        g(json!({ "expiresAt": PAST, "refreshToken": "rt-null" })),
    )
    .await;
    oauth(
        db,
        keys,
        21,
        0,
        "tok-21",
        g(json!({ "expiresAt": PAST, "refreshToken": "rt-empty" })),
    )
    .await;
    oauth(
        db,
        keys,
        23,
        0,
        "tok-23",
        g(json!({ "expiresAt": 1000, "refreshToken": "rt-num" })),
    )
    .await;
    oauth(db, keys, 24, 0, "tok-24", json!({ "provider": "google", "scopes": [], "expiresAt": PAST, "refreshToken": "rt-defaults" })).await;
    // Not an entry getValidToken may use: inactive, expired in the vault, not an OAuth token.
    let (u13, u16, u22) = (user(13), user(16), user(22));
    let rows = [
        (&u13, "oauth_token", false, None),
        (&u16, "oauth_token", true, Some(PAST)),
        (&u22, "api_key", true, None),
    ];
    for (i, (u, kind, active, expires_at)) in rows.into_iter().enumerate() {
        put(
            db,
            keys,
            &format!("00000000-0000-4000-b000-00000000640{i}"),
            Row {
                user: u,
                name: "oauth_google",
                kind,
                value: "tok-hidden",
                metadata: json!({ "oauthConfig": { "provider": "google", "expiresAt": FAR } }),
                active,
                expires_at,
                created: "2026-01-01T00:00:00.000Z",
            },
        )
        .await;
    }
    near
}

fn cases() -> Vec<Value> {
    let c = |n: u8, provider: &str| json!({ "user": user(n), "provider": provider });
    let named =
        |n: u8, account: &str| json!({ "user": user(n), "provider": "google", "account": account });
    vec![
        c(1, "google"),
        c(2, "google"),
        c(3, "google"),
        c(3, "google"),
        c(4, "google"),
        c(4, "google"),
        c(5, "google"),
        c(6, "google"),
        c(7, "microsoft"),
        c(8, "google"),
        named(8, " A@X.org "),
        named(8, "b@x.org"),
        named(8, "c@x.org"),
        named(8, "not an address"),
        named(8, ""),
        c(9, "google"),
        c(10, "google"),
        c(10, "google"),
        c(11, "github"),
        c(12, "google"),
        c(12, "microsoft"),
        c(13, "google"),
        c(14, "google"),
        c(15, "google"),
        c(16, "google"),
        c(17, "google"),
        c(17, "google"),
        c(18, "google"),
        c(19, "google"),
        c(19, "google"),
        c(20, "google"),
        c(21, "google"),
        c(22, "google"),
        c(23, "google"),
        c(24, "google"),
        c(99, "google"),
    ]
}

// ── sides ────────────────────────────────────────────────────────────────

async fn node(url: &str, fake_root: &str, cases: &[Value]) -> Vec<Value> {
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let out = tokio::process::Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-api/tests/oauth-peer.ts"))
        .arg(Value::Array(cases.to_vec()).to_string())
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", MASTER)
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("TZ", "UTC")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", url)
        .env("FAKE_TOKEN_ROOT", fake_root)
        .output()
        .await
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "OAuth peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn rust(db: &PgPool, keys: Arc<VaultKeys>, fake_root: &str, cases: &[Value]) -> Vec<Value> {
    let m = OAuthManager::with_endpoints(
        db.clone(),
        keys,
        &format!("{fake_root}/google/token"),
        &format!("{fake_root}/microsoft"),
    );
    let mut answers = Vec::new();
    for c in cases {
        let s = |k: &str| c[k].as_str();
        answers.push(
            match m
                .valid_token_for(s("user").unwrap(), s("provider").unwrap(), s("account"))
                .await
            {
                Ok(t) => json!({ "token": t }),
                Err(e) => json!({ "error": e.to_string() }),
            },
        );
    }
    answers
}

/// Expiry stamps written during the run, in minutes from the row's own write
/// (`updated_at`, stamped by both sides with the refresh): `<now+60min>`.
/// Measuring from the run's start drifted a minute once a side ran past 30 s.
fn relative(v: &mut Value, near: &str, written: DateTime<Utc>) {
    let Some(at) = v.pointer_mut("/oauthConfig/expiresAt") else {
        return;
    };
    if at == near {
        *at = json!("<near>");
    } else if let Some(d) = at
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
    {
        let mins = (d.with_timezone(&Utc) - written).num_seconds();
        if mins.abs() < 86_400 {
            *at = json!(format!("<now+{}min>", (mins + 30).div_euclid(60)));
        }
    }
}

/// Vault rows (decrypted) and audit rows after a side ran.
async fn rows(db: &PgPool, keys: &VaultKeys, near: &str) -> Value {
    type Vault = (
        String,
        String,
        String,
        String,
        bool,
        i32,
        Option<String>,
        bool,
        String,
        String,
        String,
        String,
        String,
    );
    let vault: Vec<Vault> = sqlx::query_as(
        "SELECT id::text, user_id, scope::text, name, is_active, key_version, access_count,
                last_accessed_at IS NOT NULL, coalesce(metadata::text, 'null'),
                encrypted_value, encryption_iv, encryption_auth_tag, to_json(updated_at) #>> '{}'
         FROM vault ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let vault: Vec<Value> = vault
        .into_iter()
        .map(|(id, user, scope, name, active, version, count, accessed, metadata, ev, iv, tag, updated)| {
            let ct = VaultCiphertext { encrypted_value: ev, encryption_iv: iv, encryption_auth_tag: tag, key_version: version };
            let value = keys
                .decrypt_row(VaultKeyRow { scope: &scope, user_id: &user, workspace_id: None }, &ct)
                .unwrap()
                .plaintext;
            let mut metadata: Value = serde_json::from_str(&metadata).unwrap();
            let written = DateTime::parse_from_rfc3339(&updated).unwrap().with_timezone(&Utc);
            relative(&mut metadata, near, written);
            json!({ "id": id, "userId": user, "name": name, "isActive": active, "keyVersion": version,
                "accessCount": count, "accessed": accessed, "metadata": metadata, "value": value })
        })
        .collect();
    let audit: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' | ', user_id, action::text, resource_type, resource_id, details::text)
         FROM audit_log ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap();
    json!({ "vault": vault, "audit": audit })
}

/// Node's side as Rust must match it: the refused entry kept (§2.2).
fn deviation(mut side: Value) -> Value {
    let entry = side["rows"]["vault"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|r| r["userId"] == REFUSED)
        .unwrap();
    assert_eq!(
        entry["isActive"], false,
        "Node no longer deletes a refused entry: drop the deviation"
    );
    entry["isActive"] = json!(true);
    let deleted = format!(
        "{REFUSED} | credential_deleted | credential | {} | {{}}",
        entry["id"].as_str().unwrap()
    );
    let audit = side["rows"]["audit"].as_array_mut().unwrap();
    let before = audit.len();
    audit.retain(|a| a.as_str() != Some(&deleted));
    assert_eq!(
        audit.len(),
        before - 1,
        "Node's delete audit row is missing"
    );
    side
}

/// One seeded database per side, copied from the migrated one.
async fn databases(url: &str, pool: PgPool, keys: &VaultKeys) -> (String, String, String) {
    let near = seed(&pool, keys).await;
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    for name in ["node_side", "rust_side"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} TEMPLATE octipus"
        )))
        .execute(&admin)
        .await
        .unwrap();
    }
    admin.close().await;
    (
        near,
        url.replace("/octipus", "/node_side"),
        url.replace("/octipus", "/rust_side"),
    )
}

async fn rust_side(url: &str, keys: &Arc<VaultKeys>, near: &str, cases: &[Value]) -> Value {
    let (root, seen) = fake().await;
    let db = PgPool::connect(url).await.unwrap();
    let answers = rust(&db, keys.clone(), &root, cases).await;
    let requests = seen.lock().unwrap().clone();
    json!({ "answers": answers, "requests": requests, "rows": rows(&db, keys, near).await })
}

fn assert_side(cases: &[Value], expected: &Value, actual: &Value, what: &str) {
    for (i, c) in cases.iter().enumerate() {
        assert_eq!(
            actual["answers"][i], expected["answers"][i],
            "case {i} differs from {what}: {c}"
        );
    }
    assert_eq!(
        actual["requests"], expected["requests"],
        "token requests differ from {what}"
    );
    assert_eq!(
        actual["rows"]["audit"], expected["rows"]["audit"],
        "audit rows differ from {what}"
    );
    assert_eq!(
        actual["rows"]["vault"], expected["rows"]["vault"],
        "vault rows differ from {what}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let keys = Arc::new(VaultKeys::new(MASTER).unwrap());
    let (_pg, url, pool) = common::start_pg().await;
    let (near, node_url, rust_url) = databases(&url, pool, &keys).await;
    let cases = cases();

    let (root, seen) = fake().await;
    let answers = node(&node_url, &root, &cases).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let requests = seen.lock().unwrap().clone();
    let node_side = json!({ "answers": answers, "requests": requests, "rows": rows(&node_db, &keys, &near).await });

    let rust_side = rust_side(&rust_url, &keys, &near, &cases).await;
    assert_side(&cases, &deviation(node_side.clone()), &rust_side, "Node");

    if std::env::var_os("RECORD_OAUTH_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&node_side).unwrap();
        std::fs::create_dir_all(fixture().parent().unwrap()).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    let recorded: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/oauth.json (record with RECORD_OAUTH_FIXTURE=1)"),
    )
    .unwrap();
    assert_eq!(
        recorded, node_side,
        "Node moved away from the recorded fixture"
    );
}

/// The recorded Node side, replayed against Rust alone (survives phase 6).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let keys = Arc::new(VaultKeys::new(MASTER).unwrap());
    let (_pg, url, pool) = common::start_pg().await;
    let (near, _, rust_url) = databases(&url, pool, &keys).await;
    let cases = cases();
    let recorded: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/oauth.json (record with RECORD_OAUTH_FIXTURE=1)"),
    )
    .unwrap();
    assert_eq!(
        recorded["answers"].as_array().map(Vec::len),
        Some(cases.len()),
        "fixture and cases out of step"
    );
    assert!(
        recorded["requests"]
            .as_array()
            .is_some_and(|r| r.len() >= 10),
        "the fixture must carry the refresh requests"
    );
    assert_side(
        &cases,
        &deviation(recorded),
        &rust_side(&rust_url, &keys, &near, &cases).await,
        "the fixture",
    );
}

/// Malformed grants must not overwrite tokens; zero expiry removes the expiry,
/// negative expiry refreshes again, and provider credentials remain system-only.
/// These extra vectors do not rewrite the existing recorded Node baseline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_edge_cases_match_node() {
    let keys = Arc::new(VaultKeys::new(MASTER).unwrap());
    let (_pg, url, pool) = common::start_pg().await;
    let (near, node_url, rust_url) = databases(&url, pool, &keys).await;
    let grants = [
        "qa-invalid-expiry",
        "qa-zero",
        "qa-negative",
        "qa-false",
        "qa-zero-token",
        "qa-array",
        "qa-bom",
    ];
    let mut cases = Vec::new();
    for (i, grant) in grants.iter().enumerate() {
        let n = 30 + u8::try_from(i).unwrap();
        for db_url in [&node_url, &rust_url] {
            let db = PgPool::connect(db_url).await.unwrap();
            oauth(
                &db,
                &keys,
                n,
                0,
                "original",
                json!({ "provider": "google",
                "expiresAt": PAST, "refreshToken": grant, "scopes": ["keep.scope"] }),
            )
            .await;
            db.close().await;
        }
        let c = json!({ "user": user(n), "provider": "google" });
        cases.extend([c.clone(), c]);
    }
    // Same account belongs to user 8, never to this user.
    cases.push(json!({ "user": user(99), "provider": "google", "account": "B@x.org" }));
    let (root, seen) = fake().await;
    let answers = node(&node_url, &root, &cases).await;
    assert_eq!(
        answers,
        vec![
            json!({"token": null}),
            json!({"token": null}),
            json!({"token": "zero-new"}),
            json!({"token": "zero-new"}),
            json!({"token": "negative-new"}),
            json!({"token": "negative-new"}),
            json!({"token": false}),
            json!({"token": "original"}),
            json!({"token": 0}),
            json!({"token": "original"}),
            json!({"token": null}),
            json!({"token": null}),
            json!({"token": "bom-new"}),
            json!({"token": "bom-new"}),
            json!({"token": null}),
        ]
    );
    let db = PgPool::connect(&node_url).await.unwrap();
    let mut expected = json!({ "answers": answers, "requests": seen.lock().unwrap().clone(),
        "rows": rows(&db, &keys, &near).await });
    assert_eq!(expected["requests"].as_array().unwrap().len(), 10);
    // Accepted malformed-grant deviation (user decision, item 2727575d): Node
    // leaks a falsy non-string access_token (`false`, `0`) through its declared
    // string return type; OAuthTokens returns no token. Both keep the stored
    // token, so the next lookup matches. Assert exactly these two answers and
    // relax no row or request comparison.
    for (i, raw) in [(6, json!(false)), (8, json!(0))] {
        assert_eq!(expected["answers"][i], json!({ "token": raw }));
        expected["answers"][i] = json!({"token": null});
    }
    assert_side(
        &cases,
        &expected,
        &rust_side(&rust_url, &keys, &near, &cases).await,
        "Node edge cases",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_provider_credentials_and_tenant_match_node() {
    let keys = Arc::new(VaultKeys::new(MASTER).unwrap());
    let (_pg, url, pool) = common::start_pg().await;
    let (near, node_url, rust_url) = databases(&url, pool, &keys).await;
    for db_url in [&node_url, &rust_url] {
        let db = PgPool::connect(db_url).await.unwrap();
        sqlx::query(
            "UPDATE vault SET is_active = false WHERE user_id = 'system'
            AND name IN ('google_oauth_client_secret', 'microsoft_oauth_tenant_id')",
        )
        .execute(&db)
        .await
        .unwrap();
        // A user's identically named credential cannot replace the system secret.
        put(
            &db,
            &keys,
            "00000000-0000-4000-a000-000000006499",
            Row {
                user: &user(3),
                name: "google_oauth_client_secret",
                kind: "api_key",
                value: "user-only",
                metadata: json!({}),
                active: true,
                expires_at: None,
                created: PAST,
            },
        )
        .await;
        db.close().await;
    }
    let cases = vec![
        json!({ "user": user(1), "provider": "google" }),
        json!({ "user": user(3), "provider": "google" }),
        json!({ "user": user(3), "provider": "google" }),
        json!({ "user": user(7), "provider": "microsoft" }),
    ];
    let (root, seen) = fake().await;
    let answers = node(&node_url, &root, &cases).await;
    assert_eq!(
        answers,
        vec![
            json!({"token": "tok-01"}),
            json!({"token": null}),
            json!({"token": null}),
            json!({"token": "rt-ms-new"})
        ]
    );
    let db = PgPool::connect(&node_url).await.unwrap();
    let expected = json!({ "answers": answers, "requests": seen.lock().unwrap().clone(),
        "rows": rows(&db, &keys, &near).await });
    assert_eq!(expected["requests"].as_array().unwrap().len(), 1);
    assert_eq!(
        expected["requests"][0]["path"],
        "/microsoft/common/oauth2/v2.0/token"
    );
    assert_side(
        &cases,
        &expected,
        &rust_side(&rust_url, &keys, &near, &cases).await,
        "Node missing credentials",
    );
}
