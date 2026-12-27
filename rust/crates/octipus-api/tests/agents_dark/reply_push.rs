//! A message sent with `notify`: the phone is told when its answer is there.
use super::chat_qa::{FakeProvider, model_row};
use super::replace::Chat;
use super::*;
use octipus_security::vault::{VaultKeyRow, VaultKeys};
use std::sync::Mutex;

const MASTER: &str = "test-only-master-key-0123456789abcdef";

/// A fake Appwrite that records the pushes it is asked to send.
struct Pushes {
    seen: Arc<Mutex<Vec<Value>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Pushes {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Pushes {
    /// Starts it and stores its address and Alice's phone.
    async fn start(pool: &PgPool) -> Self {
        let seen = Arc::<Mutex<Vec<Value>>>::default();
        let log = Arc::clone(&seen);
        let app = Router::new().fallback(
            move |uri: axum::http::Uri, body: axum::body::Bytes| async move {
                if uri.path() == "/messaging/messages/push" {
                    log.lock()
                        .unwrap()
                        .push(serde_json::from_slice(&body).unwrap());
                }
                (StatusCode::CREATED, "{}")
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = json!({"endpoint": format!("http://{addr}"), "projectId": "p",
                            "providerId": "fcm", "apiKey": "k"});
        let row = VaultKeys::new(MASTER)
            .unwrap()
            .encrypt_for_row(
                VaultKeyRow {
                    scope: "system",
                    user_id: "system",
                    workspace_id: None,
                },
                &config.to_string(),
            )
            .unwrap();
        sqlx::query(
            "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value,
               encryption_iv, encryption_auth_tag, key_version)
             VALUES ('system', 'system', 'appwrite_push', 'api_key', $1, $2, $3, $4)",
        )
        .bind(row.encrypted_value)
        .bind(row.encryption_iv)
        .bind(row.encryption_auth_tag)
        .bind(row.key_version)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO push_tokens (user_id, token, platform) VALUES ($1::uuid, 'phone', 'android')",
        )
        .bind(ALICE)
        .execute(pool)
        .await
        .unwrap();
        Self { seen, server }
    }

    /// The titles of all pushes so far, once there are `n`.
    async fn titles(&self, n: usize) -> Vec<Value> {
        for _ in 0..500 {
            let seen = self.seen.lock().unwrap().clone();
            if seen.len() >= n {
                return seen.iter().map(|p| p["title"].clone()).collect();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("fewer than {n} pushes");
    }
}

#[tokio::test]
async fn a_message_that_asks_for_it_is_told_of_on_the_phone() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let pushes = Pushes::start(&pool).await;
    let fake = FakeProvider::start().await;
    model_row(&pool, &fake, "remote-model", "cloud", true).await;
    let mut chat =
        Chat::open_with(&pool, [("MASTER_KEY".to_owned(), MASTER.to_owned())].into()).await;

    // Neither one that does not ask, nor a command, nor a program's turn.
    chat.say("quiet", json!({})).await;
    chat.say("/help", json!({"notify": true})).await;
    let app = chat.app.clone();
    let rest = |body: Value| {
        let app = app.clone();
        async move {
            let (status, reply) = send(&app, "POST", "/api/chat", "alice", body).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
        }
    };
    rest(json!({"message": "one", "sessionId": CHAT, "oneShot": true, "notify": true})).await;

    // Over the socket and over REST.
    chat.say("loud", json!({"notify": true})).await;
    pushes.titles(1).await;
    rest(json!({"message": "two", "sessionId": CHAT, "notify": true})).await;
    assert_eq!(
        pushes.titles(2).await,
        ["Octipus answered", "Octipus answered"]
    );

    pool.close().await;
    drop(pg);
}
