//! Two Rust installs exchange a signed federation link with Node unreachable.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use octipus_api::{AppState, pipeline::Native, router};
use octipus_security::tokens::session_cache_key;
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;

const USER: &str = "11111111-1111-4111-8111-111111111111";
const TOKEN: &str = "federation-test-session";

struct Install {
    address: SocketAddr,
    request: Client,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    storage: tempfile::TempDir,
}

impl Drop for Install {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Install {
    async fn start(db: &PgPool, mode: &str) -> Self {
        sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, $2, true)")
            .bind(USER)
            .bind(if mode == "host" { "host" } else { "visitor" })
            .execute(db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO kv_store (key,value,expires_at) VALUES ($1,$2,now() + interval '1 hour')",
        )
        .bind(session_cache_key(TOKEN))
        .bind(
            json!({"userId":USER,"username":mode,"isAdmin":true,
                "expiresAt":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()})
            .to_string(),
        )
        .execute(db)
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let env = HashMap::from([
            (
                "MASTER_KEY".to_owned(),
                "test-only-master-key-0123456789abcdef".to_owned(),
            ),
            ("PUBLIC_URL".to_owned(), format!("http://{address}")),
            ("FEDERATION_MODE".to_owned(), mode.to_owned()),
            ("FEDERATION_LAN_CIDRS".to_owned(), "127.0.0.1/32".to_owned()),
            (
                "WORKSPACE_PATH".to_owned(),
                storage.path().to_str().unwrap().to_owned(),
            ),
        ]);
        let state = Arc::new(
            AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
                .unwrap()
                .with_native(Native::new(db.clone(), env)),
        );
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        Self {
            address,
            request: Client::builder()
                .timeout(Duration::from_secs(12))
                .build()
                .unwrap(),
            server,
            storage,
        }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        expected: StatusCode,
    ) -> Value {
        let request = self
            .request
            .request(method, format!("http://{}{path}", self.address))
            .bearer_auth(TOKEN);
        let request = if let Some(body) = body {
            request.json(&body)
        } else {
            request
        };
        let res = request.send().await.unwrap();
        let code = res.status();
        let body = res.text().await.unwrap();
        assert_eq!(code, expected, "{path}: {body}");
        serde_json::from_str(&body).unwrap()
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn native_peer_join_subscribe_post_and_leave() {
    let (host_pg, _, host_db) = common::start_pg().await;
    let (visitor_pg, _, visitor_db) = common::start_pg().await;
    let host = Install::start(&host_db, "host").await;
    let visitor = Install::start(&visitor_db, "visit").await;
    let space = host
        .call(
            Method::POST,
            "/api/spaces",
            Some(json!({"name":"Federation test"})),
            StatusCode::CREATED,
        )
        .await;
    let space_id = space["id"].as_str().unwrap();
    let rooms = host
        .call(
            Method::GET,
            &format!("/api/spaces/{space_id}/rooms"),
            None,
            StatusCode::OK,
        )
        .await;
    let room = rooms["rooms"][0]["id"].as_str().unwrap();
    let mode_path = format!("/api/spaces/{space_id}/rooms/{room}/mode");
    let mode = host
        .call(
            Method::PUT,
            &mode_path,
            Some(json!({"timezone":"Europe/Berlin"})),
            StatusCode::OK,
        )
        .await;
    assert_eq!(mode["timezone"], "Europe/Berlin");
    host.call(
        Method::PUT,
        &mode_path,
        Some(json!({"timezone":"Antarctica/Unknown"})),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let invite = host
        .call(
            Method::POST,
            &format!("/api/spaces/{space_id}/invites"),
            Some(json!({"role":"editor"})),
            StatusCode::CREATED,
        )
        .await;
    let link = invite["federatedUrl"].as_str().unwrap();
    let joined = visitor
        .call(
            Method::POST,
            "/api/remote-spaces/join",
            Some(json!({"link":link,"confirm":true})),
            StatusCode::CREATED,
        )
        .await;
    let pointer = joined["remoteSpace"]["id"].as_str().unwrap();
    assert_eq!(joined["remoteSpace"]["spaceId"], space_id);

    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/gateway", visitor.address))
            .await
            .unwrap();
    socket.send(Message::Text(json!({"type":"auth","method":"session_token","clientType":"webchat","credentials":{"token":TOKEN}}).to_string().into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let frame: Value = serde_json::from_str(&text).unwrap();
            assert_ne!(frame["type"], "auth_error", "{frame}");
            assert_ne!(frame["type"], "error", "{frame}");
            if frame["type"] == "auth_ok" {
                break;
            }
        }
        socket
            .send(Message::Text(
                json!({"type":"remote.frame","remoteSpaceId":pointer,
            "frame":{"type":"space.subscribe","spaceId":space_id}})
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        loop {
            let frame = socket
                .next()
                .await
                .expect("host subscription frame")
                .unwrap();
            if let Message::Text(text) = frame {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == "remote.event" {
                    assert_ne!(frame["event"]["type"], "error", "{frame}");
                    if frame["event"]["type"] == "subscribed" {
                        assert_eq!(frame["remoteSpaceId"], pointer);
                        break;
                    }
                }
            }
        }
    })
    .await
    .unwrap();
    socket.close(None).await.unwrap();

    let post = visitor
        .call(
            Method::POST,
            &format!("/api/remote-spaces/{pointer}/rooms/{room}/messages"),
            Some(json!({"content":"Hello from the visitor"})),
            StatusCode::OK,
        )
        .await;
    let message: String = sqlx::query_scalar("SELECT content FROM messages WHERE id = $1::uuid")
        .bind(post["messageId"].as_str().unwrap())
        .fetch_one(&host_db)
        .await
        .unwrap();
    assert_eq!(message, "Hello from the visitor");
    let left = visitor
        .call(
            Method::DELETE,
            &format!("/api/remote-spaces/{pointer}"),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(left["left"], true);
    let members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM workspace_members WHERE workspace_id = $1::uuid")
            .bind(space_id)
            .fetch_one(&host_db)
            .await
            .unwrap();
    assert_eq!(members, 1);
    let directory = host.storage.path().join("spaces").join(space_id);
    std::fs::create_dir_all(&directory).unwrap();
    sqlx::query(
        "UPDATE workspaces SET archived_at = now() - interval '30 days' WHERE id = $1::uuid",
    )
    .bind(space_id)
    .execute(&host_db)
    .await
    .unwrap();
    let purged = host
        .call(
            Method::DELETE,
            &format!("/api/spaces/{space_id}"),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(purged["workspaceId"], space_id);
    assert_eq!(purged["deleted"]["workspace_members"], 1);
    assert!(!directory.exists());
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE workspace_id = $1::uuid AND action = 'space_purged'",
    )
    .bind(space_id)
    .fetch_one(&host_db)
    .await
    .unwrap();
    assert_eq!(audit, 1);
    assert_identity_access(&host_db).await;
    assert_identity_access(&visitor_db).await;
    drop((visitor, host, visitor_pg, host_pg));
}

async fn assert_identity_access(db: &PgPool) {
    let (id, count, timestamp_set): (String, String, bool) = sqlx::query_as(
        "SELECT id::text, access_count, last_accessed_at IS NOT NULL
         FROM vault WHERE user_id = 'system' AND name = 'federation.identity'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(count, "1");
    assert!(timestamp_set);

    let actions: Vec<(String, String)> = sqlx::query_as(
        "SELECT action::text, details::text FROM audit_log
         WHERE user_id = 'system' AND resource_type = 'credential' AND resource_id = $1
         ORDER BY action::text",
    )
    .bind(id)
    .fetch_all(db)
    .await
    .unwrap();
    let actions: Vec<_> = actions
        .into_iter()
        .map(|(action, details)| (action, serde_json::from_str::<Value>(&details).unwrap()))
        .collect();
    assert_eq!(
        actions,
        [
            ("credential_accessed".to_owned(), json!({})),
            (
                "credential_created".to_owned(),
                json!({"name":"federation.identity","credentialType":"certificate","scope":"system"}),
            ),
        ]
    );
}
