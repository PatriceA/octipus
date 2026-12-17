//! Correlate a visitor's REST room post with its peer gateway acknowledgement.
use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::link::{LinkError, LinkEvent};
use super::{Visitor, lock};

pub(super) type Waiters = HashMap<(String, String), Waiter>;

pub(super) struct Waiter {
    handle: String,
    client: String,
    reply: oneshot::Sender<Result<Value, LinkError>>,
}

struct Connection<'a> {
    visitor: &'a Visitor,
    host: &'a str,
    url: &'a str,
    handle: &'a str,
    conn: String,
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        lock(&self.visitor.post_waiters).remove(&(self.host.to_owned(), self.conn.clone()));
        let pool = self.visitor.pool.clone();
        if pool.is_up(self.host) {
            let (host, url, handle, conn) = (
                self.host.to_owned(),
                self.url.to_owned(),
                self.handle.to_owned(),
                self.conn.clone(),
            );
            tokio::spawn(async move {
                if let Err(err) = pool
                    .request(&host, &url, "conn.close", json!({}), &handle, &conn)
                    .await
                {
                    tracing::debug!(
                        code = err.code,
                        "Could not close REST federation connection"
                    );
                }
            });
        }
    }
}

impl Visitor {
    pub(super) async fn post_room(
        &self,
        host: &str,
        url: &str,
        handle: &str,
        mut frame: Value,
    ) -> Result<Value, LinkError> {
        let conn = format!("rest:{}", uuid::Uuid::new_v4());
        let client = frame["clientId"]
            .as_str()
            .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
        frame["clientId"] = json!(client);
        let (reply, result) = oneshot::channel();
        lock(&self.post_waiters).insert(
            (host.to_owned(), conn.clone()),
            Waiter {
                handle: handle.to_owned(),
                client,
                reply,
            },
        );
        let connection = Connection {
            visitor: self,
            host,
            url,
            handle,
            conn,
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            self.pool
                .request(
                    host,
                    url,
                    "gateway.frame",
                    json!({"frame":frame}),
                    handle,
                    &connection.conn,
                )
                .await?;
            result
                .await
                .map_err(|_| LinkError::new("host_unreachable", "Link closed"))?
        })
        .await
        .map_err(|_| LinkError::new("timeout", "The host did not answer the post"))?
    }

    pub(super) fn answer_post(&self, host: &str, event: &LinkEvent) -> bool {
        if !event.conn.starts_with("rest:") {
            return false;
        }
        let key = (host.to_owned(), event.conn.clone());
        let mut waiters = lock(&self.post_waiters);
        let Some(waiter) = waiters
            .get(&key)
            .filter(|waiter| waiter.handle == event.as_)
        else {
            return true;
        };
        let body = &event.body;
        let result = match body["type"].as_str() {
            Some("room.posted") if body["clientId"] == waiter.client => {
                match body["messageId"].as_str() {
                    Some(id) if crate::pipeline::workspace::is_uuid(id) => {
                        let mut answer = json!({"messageId": id, "clientId": waiter.client});
                        if body["queuedPosition"].is_number() {
                            answer["queuedPosition"] = body["queuedPosition"].clone();
                        }
                        if body["notQueued"].is_string() {
                            answer["notQueued"] = body["notQueued"].clone();
                        }
                        Ok(answer)
                    }
                    _ => Err(LinkError::new(
                        "bad_answer",
                        "The host returned an invalid answer to room.post",
                    )),
                }
            }
            Some("error") => {
                let code = body["code"]
                    .as_str()
                    .unwrap_or("refused")
                    .to_ascii_lowercase();
                let message = body["message"]
                    .as_str()
                    .unwrap_or("The host refused the post");
                Err(LinkError::new(&code, message))
            }
            _ => return true,
        };
        if let Some(waiter) = waiters.remove(&key) {
            let _ = waiter.reply.send(result);
        }
        true
    }
}
