//! One person's connection to `/gateway`.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

type Stream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub struct Socket(Stream);

impl Socket {
    /// Signed in, except for `nobody`.
    pub async fn open(base: &str, who: &str) -> Self {
        let url = format!("{}/gateway", base.replacen("http", "ws", 1));
        let mut socket = Self(tokio_tungstenite::connect_async(url).await.unwrap().0);
        if who != "nobody" {
            socket
                .send(&json!({"type": "auth", "method": "session_token",
                    "credentials": {"token": who}, "clientType": "webchat"}))
                .await;
            let end = tokio::time::Instant::now() + Duration::from_secs(10);
            while !socket
                .next(end)
                .await
                .expect("an answer to the sign-in")
                .contains("\"auth_ok\"")
            {}
        }
        socket
    }

    /// A closed connection hears nothing more, which is an answer too.
    pub async fn send(&mut self, frame: &Value) {
        let _ = self.0.send(Message::Text(frame.to_string().into())).await;
    }

    async fn next(&mut self, end: tokio::time::Instant) -> Option<String> {
        loop {
            match tokio::time::timeout_at(end, self.0.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => return Some(text.to_string()),
                Ok(Some(Ok(Message::Close(_)) | Err(_)) | None) | Err(_) => return None,
                Ok(Some(Ok(_))) => {}
            }
        }
    }

    pub async fn hear(&mut self, time: Duration) -> String {
        let end = tokio::time::Instant::now() + time;
        let mut heard = String::new();
        while let Some(text) = self.next(end).await {
            heard.push_str(&text);
            heard.push('\n');
        }
        heard
    }
}
