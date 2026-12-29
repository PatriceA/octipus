//! Two Rust installs exchange a signed federation link with Node unreachable.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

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
    storage: std::path::PathBuf,
    dir: Option<tempfile::TempDir>,
}

impl Drop for Install {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Install {
    async fn start(db: &PgPool, mode: &str) -> Self {
        Self::seed(db, mode).await;
        let storage = tempfile::tempdir().unwrap();
        let mut install = Self::serve(db.clone(), mode, "127.0.0.1:0", storage.path()).await;
        install.dir = Some(storage);
        install
    }

    async fn seed(db: &PgPool, mode: &str) {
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
    }

    async fn serve(db: PgPool, mode: &str, bind: &str, storage: &std::path::Path) -> Self {
        // A restarted peer takes its old port back once the dead one let go.
        let mut tries = 0;
        let listener = loop {
            match tokio::net::TcpListener::bind(bind).await {
                Ok(l) => break l,
                Err(_) if tries < 50 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => panic!("bind {bind}: {e}"),
            }
        };
        let address = listener.local_addr().unwrap();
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
                storage.to_str().unwrap().to_owned(),
            ),
        ]);
        let state = Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_native(Native::new(db, env)),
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
            storage: storage.to_owned(),
            dir: None,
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
    let directory = host.storage.join("spaces").join(space_id);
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

/// A host install in its own runtime: shutting the runtime down drops every
/// task, socket and link of it at once, as a killed process would.
struct Peer {
    runtime: Option<tokio::runtime::Runtime>,
    install: Option<Install>,
}

impl Peer {
    fn start(url: &str, bind: &str, storage: &std::path::Path, seed: bool) -> Self {
        let (url, bind, storage) = (url.to_owned(), bind.to_owned(), storage.to_owned());
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let install = runtime.block_on(async {
                let db = PgPool::connect(&url).await.unwrap();
                if seed {
                    Install::seed(&db, "host").await;
                }
                Install::serve(db, "host", &bind, &storage).await
            });
            Self {
                runtime: Some(runtime),
                install: Some(install),
            }
        })
        .join()
        .unwrap()
    }

    fn install(&self) -> &Install {
        self.install.as_ref().unwrap()
    }

    fn kill(mut self) {
        drop(self.install.take());
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        drop(self.install.take());
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

type Gateway =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The next `remote.*` frame on the browser socket, past host broadcasts
/// such as presence.
async fn next_remote(socket: &mut Gateway) -> Value {
    next_frame(socket, false).await
}

async fn next_frame(socket: &mut Gateway, broadcasts: bool) -> Value {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Message::Text(text) = socket.next().await.expect("socket open").unwrap() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["type"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("remote."))
                    && (broadcasts || frame["event"]["type"] != "event")
                {
                    return frame;
                }
            }
        }
    })
    .await
    .expect("a remote frame in time")
}

async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..300 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{what} never happened");
}

/// KI #55: the host restarts under a live browser connection. The visitor
/// announces the link down, redials, re-issues the delivered space
/// subscription and announces the link up, and a leave made while
/// the host is down stays a tombstone until the restarted host has
/// removed the member. A left pointer delivers nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn peer_restart_relinks_resubscribes_and_delivers_a_pending_leave() {
    let (host_pg, host_url, host_db) = common::start_pg().await;
    let (visitor_pg, _, visitor_db) = common::start_pg().await;
    let storage = tempfile::tempdir().unwrap();
    let host = Peer::start(&host_url, "127.0.0.1:0", storage.path(), true);
    let bind = host.install().address.to_string();
    let visitor = Install::start(&visitor_db, "visit").await;
    let space = host
        .install()
        .call(
            Method::POST,
            "/api/spaces",
            Some(json!({"name":"Restart test"})),
            StatusCode::CREATED,
        )
        .await;
    let space_id = space["id"].as_str().unwrap().to_owned();
    let invite = host
        .install()
        .call(
            Method::POST,
            &format!("/api/spaces/{space_id}/invites"),
            Some(json!({"role":"editor"})),
            StatusCode::CREATED,
        )
        .await;
    let joined = visitor
        .call(
            Method::POST,
            "/api/remote-spaces/join",
            Some(json!({"link":invite["federatedUrl"],"confirm":true})),
            StatusCode::CREATED,
        )
        .await;
    let pointer = joined["remoteSpace"]["id"].as_str().unwrap().to_owned();

    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/gateway", visitor.address))
            .await
            .unwrap();
    socket.send(Message::Text(json!({"type":"auth","method":"session_token","clientType":"webchat","credentials":{"token":TOKEN}}).to_string().into())).await.unwrap();
    let subscribe = json!({"type":"remote.frame","remoteSpaceId":pointer,
        "frame":{"type":"space.subscribe","spaceId":space_id}})
    .to_string();
    socket
        .send(Message::Text(subscribe.clone().into()))
        .await
        .unwrap();
    loop {
        let frame = next_remote(&mut socket).await;
        assert_ne!(frame["event"]["type"], "error", "{frame}");
        if frame["event"]["type"] == "subscribed" {
            break;
        }
    }

    host.kill();
    let down = next_remote(&mut socket).await;
    assert_eq!(
        (down["type"].as_str(), down["state"].as_str()),
        (Some("remote.link"), Some("down")),
        "{down}"
    );
    assert_eq!(down["remoteSpaceId"], pointer.as_str());

    let host = Peer::start(&host_url, &bind, storage.path(), false);
    // The host forgot every subscription with its process: presence for the
    // space reaches the browser again only through the re-issued subscribe.
    let mut order = Vec::new();
    while !(order.iter().any(|f| f == "link:up") && order.iter().any(|f| f == "presence")) {
        let frame = next_frame(&mut socket, true).await;
        order.push(match frame["type"].as_str() {
            Some("remote.link") => format!("link:{}", frame["state"].as_str().unwrap()),
            _ if frame["event"]["event"]["type"] == "space.presence" => {
                assert_eq!(
                    frame["event"]["event"]["payload"]["spaceId"],
                    space_id.as_str()
                );
                "presence".to_owned()
            }
            _ => format!("event:{}", frame["event"]["type"].as_str().unwrap_or("?")),
        });
    }
    assert!(
        !order.iter().any(|f| f == "event:error" || f == "link:down"),
        "{order:?}"
    );

    host.kill();
    assert_eq!(next_remote(&mut socket).await["state"], "down");
    let left = visitor
        .call(
            Method::DELETE,
            &format!("/api/remote-spaces/{pointer}"),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(left, json!({"left":true,"pending":true}));
    let tombstone: bool =
        sqlx::query_scalar("SELECT left_at IS NOT NULL FROM remote_spaces WHERE id = $1::uuid")
            .bind(&pointer)
            .fetch_one(&visitor_db)
            .await
            .unwrap();
    assert!(
        tombstone,
        "the leave waits as a tombstone while the host is away"
    );

    socket.send(Message::Text(subscribe.into())).await.unwrap();
    let refused = next_remote(&mut socket).await;
    assert_eq!(refused["event"]["code"], "NOT_FOUND", "{refused}");

    let host = Peer::start(&host_url, &bind, storage.path(), false);
    let members = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM workspace_members WHERE workspace_id = $1::uuid",
        )
        .bind(&space_id)
        .fetch_one(&host_db)
        .await
        .unwrap()
    };
    eventually(
        "the pending leave reaching the restarted host",
        async || members().await == 1,
    )
    .await;
    eventually("the tombstone being cleared after delivery", async || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM remote_spaces")
            .fetch_one(&visitor_db)
            .await
            .unwrap()
            == 0
    })
    .await;
    drop(socket);
    drop((visitor, host, visitor_pg, host_pg));
}
