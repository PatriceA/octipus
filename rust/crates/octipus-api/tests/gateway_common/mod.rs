//! A stub [`GatewayBackend`] for the gateway socket tests: fixed session
//! tokens, a workspace resolver that knows every hint but `bad`, and the
//! per-user cap 2 (the Node peer runs with `GATEWAY_MAX_CONNECTIONS_PER_USER=2`).
#![allow(dead_code, clippy::unwrap_used)]

use std::net::IpAddr;
use std::sync::Arc;

use axum::http::HeaderMap;
use octipus_api::gateway::{AuthUser, BoxFut, GatewayBackend, UserChanges};

pub struct Stub {
    pub changes: Arc<UserChanges>,
    /// Session token → (user id, admin).
    pub sessions: Vec<(&'static str, &'static str, bool)>,
    /// Viewer token → `exp` seconds, for any artifact id.
    pub viewers: Vec<(&'static str, i64)>,
    pub master_key: Option<String>,
    pub api_tokens: Vec<(&'static str, &'static str)>,
}

impl Stub {
    pub fn new(changes: Arc<UserChanges>) -> Self {
        Self {
            changes,
            sessions: vec![("tok-admin", "u1", true), ("tok-user", "u2", false)],
            viewers: vec![],
            master_key: None,
            api_tokens: vec![],
        }
    }
}

impl GatewayBackend for Stub {
    fn validate_session<'a>(
        &'a self,
        token: &'a str,
    ) -> BoxFut<'a, Result<Option<AuthUser>, String>> {
        Box::pin(async move {
            if token == "tok-change" {
                self.changes.mark_user_changed("u3");
                return Ok(Some(AuthUser {
                    id: "u3".into(),
                    is_admin: false,
                    scopes: vec![],
                }));
            }
            Ok(self
                .sessions
                .iter()
                .find(|(t, _, _)| *t == token)
                .map(|(_, id, admin)| AuthUser {
                    id: (*id).into(),
                    is_admin: *admin,
                    scopes: vec![],
                }))
        })
    }
    fn validate_api_token<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFut<'a, Result<Option<AuthUser>, String>> {
        Box::pin(async move {
            Ok(self
                .api_tokens
                .iter()
                .find(|(t, _)| *t == key)
                .map(|(_, id)| AuthUser {
                    id: (*id).into(),
                    is_admin: false,
                    scopes: vec!["read".into()],
                }))
        })
    }
    fn artifacts_module_on(&self) -> BoxFut<'_, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }
    fn authorize_artifact_viewer<'a>(
        &'a self,
        token: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<i64>, String>> {
        Box::pin(async move {
            Ok(self
                .viewers
                .iter()
                .find(|(t, _)| *t == token)
                .map(|(_, exp)| *exp))
        })
    }
    fn resolve_workspace<'a>(
        &'a self,
        _: &'a str,
        hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            Ok(match hint {
                Some("bad") => None,
                h => Some(format!("ws-{}", h.unwrap_or("default"))),
            })
        })
    }
    fn may_read_artifact<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }
    fn max_connections_per_user(&self) -> BoxFut<'_, usize> {
        Box::pin(async { 2 })
    }
    fn client_ip<'a>(&'a self, _: &'a HeaderMap, peer: Option<IpAddr>) -> BoxFut<'a, String> {
        Box::pin(async move { peer.map_or_else(|| "unknown".to_owned(), |p| p.to_string()) })
    }
    fn hand_to_node(&self) -> BoxFut<'_, bool> {
        Box::pin(async { false })
    }
    fn master_key(&self) -> Option<String> {
        self.master_key.clone()
    }
}
