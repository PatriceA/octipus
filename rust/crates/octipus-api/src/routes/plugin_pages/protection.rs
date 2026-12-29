//! Data access of a package (src/plugins/packages/protection-policy.ts,
//! plugin-protection-repository.ts) and `GET/PUT /api/plugin-packages/{name}/protection`.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use octipus_plugins::service::PackageRow;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{
    Out, Params, admin_denied, body_object, db, default_max_protection, effective_max_protection,
    find_row, granted_host_scopes, invalid, name_ok, now_iso, ok, package_audit, param,
    protection_approval, reply, run_problem, runtime, setup, str_list, user_id, workspace_id,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal};

/// `^sha256:[a-f0-9]{64}$`.
pub(super) fn hash_ok(h: &str) -> bool {
    h.strip_prefix("sha256:").is_some_and(|x| {
        x.len() == 64
            && x.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

/// The stored approval's schema (strict).
pub(super) fn approval_ok(v: &Value) -> bool {
    let Some(o) = v.as_object() else { return false };
    let keys_ok = o.keys().all(|k| {
        [
            "contentHash",
            "level",
            "connections",
            "approvedBy",
            "approvedAt",
        ]
        .contains(&k.as_str())
    });
    let conns_ok = o
        .get("connections")
        .and_then(Value::as_array)
        .is_some_and(|a| {
            a.len() <= 100
                && a.iter().all(|c| {
                    c.as_object().is_some_and(|c| {
                        c.len() == 3
                            && c.get("id").is_some_and(Value::is_string)
                            && c.get("pathPrefix").is_some_and(Value::is_string)
                            && c.get("origin")
                                .and_then(Value::as_str)
                                .is_some_and(|u| url::Url::parse(u).is_ok())
                    })
                })
        });
    keys_ok
        && conns_ok
        && o.get("contentHash")
            .and_then(Value::as_str)
            .is_some_and(hash_ok)
        && o.get("level")
            .and_then(Value::as_u64)
            .is_some_and(|l| (1..=4).contains(&l))
        && o.get("approvedBy").is_some_and(Value::is_string)
        && o.get("approvedAt").is_some_and(Value::is_string)
}

/// `configurableProtectionMaximum`.
pub(super) fn configurable_maximum(m: &Value, scopes: &[String]) -> u8 {
    let network = m
        .get("network")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has = |list: &[&str]| scopes.iter().any(|s| list.contains(&s.as_str()));
    if network || has(&["web:read", "model:complete", "agent:run", "mail:send"]) {
        1
    } else if has(&["repos:collect", "connections:read"]) {
        2
    } else {
        4
    }
}

/// `approvedProtectionLevel`.
pub(super) fn approved_level(row: &PackageRow, approval: Option<&Value>) -> u8 {
    let scopes = granted_host_scopes(row);
    match approval {
        Some(a) if a.get("contentHash").and_then(Value::as_str) == row.content_hash.as_deref() => {
            let level = a
                .get("level")
                .and_then(Value::as_u64)
                .and_then(|l| u8::try_from(l).ok())
                .unwrap_or(1);
            level.min(configurable_maximum(&row.manifest, &scopes))
        }
        _ => effective_max_protection(&row.manifest, &scopes),
    }
}

/// `packageProtectionLevel`.
pub(super) async fn package_level(db: &PgPool, row: &PackageRow) -> Result<u8, Failure> {
    Ok(approved_level(
        row,
        protection_approval(db, &row.name).await?.as_ref(),
    ))
}

/// `protectionView`.
pub(super) async fn view_of(db: &PgPool, row: &PackageRow) -> Result<Value, Failure> {
    let approval = protection_approval(db, &row.name).await?;
    Ok(view_with(row, approval.as_ref()))
}

fn view_with(row: &PackageRow, approval: Option<&Value>) -> Value {
    let max = configurable_maximum(&row.manifest, &granted_host_scopes(row));
    json!({
        "contentHash": row.content_hash.clone().unwrap_or_default(),
        "declaredLevel": default_max_protection(&row.manifest),
        "allowedLevel": approved_level(row, approval),
        "configurableMaximum": max,
        "approval": approval.cloned().unwrap_or(Value::Null),
        "needsReview": approval.is_some_and(|a| a.get("contentHash").and_then(Value::as_str) != row.content_hash.as_deref()),
        "explanation": explanation(max),
    })
}

fn explanation(max: u8) -> &'static str {
    match max {
        1 => {
            "This package can send data beyond named connections. Its current capabilities support Public data only."
        }
        2 => {
            "Internal data can be approved for selected connections. Chat and the Octipus protected view are available; custom plugin pages stay Public-only."
        }
        _ => {
            "Data stays in the sandbox and approved host reads. Use chat or the Octipus protected view for protected data."
        }
    }
}

/// `GET /api/plugin-packages/{name}/protection`.
pub(crate) async fn view(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
) -> Out {
    let name = param(&p, "name");
    if !name_ok(name) {
        return Err(invalid("params"));
    }
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    let rt = runtime(&state).await?;
    Ok(match find_row(&rt, name).await? {
        Some(row) => ok(view_of(&db(&state)?, &row).await?),
        None => reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "Package not installed" }),
        ),
    })
}

/// The PUT body: `{ contentHash, level: 1-4, connections: string[] (≤100, each ≤100) }`.
pub(super) fn approve_body(bytes: &[u8]) -> Result<(String, u8, Vec<String>), Failure> {
    let b = body_object(bytes)?;
    let bad = || invalid("body");
    let hash = b
        .get("contentHash")
        .and_then(Value::as_str)
        .filter(|h| hash_ok(h))
        .ok_or_else(bad)?;
    let level = b
        .get("level")
        .and_then(Value::as_f64)
        .filter(|l| [1.0, 2.0, 3.0, 4.0].contains(l))
        .ok_or_else(bad)?;
    let conns = b
        .get("connections")
        .and_then(Value::as_array)
        .filter(|a| a.len() <= 100)
        .ok_or_else(bad)?;
    let conns = conns
        .iter()
        .map(|c| {
            c.as_str()
                .filter(|s| s.encode_utf16().count() <= 100)
                .map(str::to_owned)
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(bad)?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 1..=4
    Ok((hash.to_owned(), level as u8, conns))
}

fn conflict(msg: &str) -> axum::response::Response {
    reply(StatusCode::CONFLICT, json!({ "error": msg }))
}

/// `PUT /api/plugin-packages/{name}/protection`: approve a data access level.
pub(crate) async fn approve(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
    bytes: Bytes,
) -> Out {
    let name = param(&p, "name");
    if !name_ok(name) {
        return Err(invalid("params"));
    }
    let (hash, level, wanted) = approve_body(&bytes)?;
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:admin").await? {
        return Ok(r);
    }
    let rt = runtime(&state).await?;
    let db = db(&state)?;
    let row = match find_row(&rt, name).await? {
        Some(r)
            if r.content_hash.as_deref() == Some(hash.as_str())
                && run_problem(&rt, &r.name).await.is_none() =>
        {
            r
        }
        _ => {
            return Ok(conflict(
                "The package changed or is not approved to run. Review its content before changing data access.",
            ));
        }
    };
    let view = view_of(&db, &row).await?;
    if u64::from(level) > view["configurableMaximum"].as_u64().unwrap_or(1) {
        return Ok(conflict(view["explanation"].as_str().unwrap_or("")));
    }
    let user = user_id(&principal).to_owned();
    let available = setup::available_connections(&state, &user, workspace_id(&principal)).await?;
    let mut connections = Vec::new();
    let mut seen = Vec::new();
    for id in wanted {
        if seen.contains(&id) {
            continue;
        }
        let Some(c) = available.iter().find(|c| c.id == id) else {
            return Ok(conflict(
                "A selected connection is unavailable. Refresh the available connections.",
            ));
        };
        connections.push(json!({ "id": id, "origin": c.origin, "pathPrefix": c.path_prefix }));
        seen.push(id);
    }
    let host = str_list(row.manifest.get("host"));
    let bounded = host
        .iter()
        .any(|s| *s == "repos:collect" || *s == "connections:read");
    if level > 1 && bounded && connections.is_empty() {
        return Ok(conflict(
            "Select the connections trusted for Internal data. Other destinations remain denied.",
        ));
    }
    let approval = json!({
        "contentHash": hash,
        "level": level,
        "connections": connections,
        "approvedBy": user,
        "approvedAt": now_iso(),
    });
    let settings = protected_settings(&row, level);
    put_approval(&db, &row.name, &approval, &settings).await?;
    // Tokens issued under the old approval stop now (`revokePluginTokens`).
    crate::routes::plugin_host::revoke_plugin_tokens(&row.name);
    package_audit(
        &db,
        &user,
        "data_access_approved",
        &row.name,
        json!({ "level": level, "contentHash": hash, "connections": approval["connections"] }),
    )
    .await?;
    // `resetReadLevels`.
    let pattern = format!(
        "plugin-read-level:{}:%",
        row.name
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    sqlx::query("DELETE FROM kv_store WHERE key LIKE $1")
        .bind(pattern)
        .execute(&db)
        .await?;
    // The write made the running server stale, and the package's model rows
    // carry the level: take both now. Last, so that a failed sync or a caller
    // that goes away leaves the audit and the reset above done.
    rt.servers
        .sync_with(&rt.svc)
        .await
        .map_err(|e| Failure::internal(e.to_string()))?;
    Ok(ok(view_with(&row, Some(&approval))))
}

/// The settings a level approval writes: each `protection` resource's
/// setting, and `collector_protection_level` of a collector.
pub(super) fn protected_settings(row: &PackageRow, level: u8) -> Map<String, Value> {
    let mut settings = row.settings.clone();
    let lv = level.to_string();
    let fields = row
        .manifest
        .get("settings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let allows = |f: &Value| {
        f.get("options")
            .and_then(Value::as_array)
            .is_none_or(|o| o.iter().any(|x| x.as_str() == Some(lv.as_str())))
    };
    let resources = row
        .manifest
        .get("setup")
        .and_then(|s| s.get("resources"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for r in resources
        .iter()
        .filter(|r| r.get("kind").and_then(Value::as_str) == Some("protection"))
    {
        let Some(key) = r.get("setting").and_then(Value::as_str) else {
            continue;
        };
        if fields
            .iter()
            .any(|f| f.get("key").and_then(Value::as_str) == Some(key) && allows(f))
        {
            settings.insert(key.to_owned(), lv.clone().into());
        }
    }
    if str_list(row.manifest.get("host")).contains(&"repos:collect")
        && fields.iter().any(|f| {
            f.get("key").and_then(Value::as_str) == Some("collector_protection_level") && allows(f)
        })
    {
        settings.insert("collector_protection_level".into(), lv.into());
    }
    settings
}

/// `pluginProtectionRepository.put`: the approval, the settings, and the
/// store's entries raised to the level, in one transaction.
async fn put_approval(
    db: &PgPool,
    name: &str,
    approval: &Value,
    settings: &Map<String, Value>,
) -> Result<(), Failure> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, NULL)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = NULL",
    )
    .bind(format!("plugin-protection:{name}"))
    .bind(approval.to_string())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE plugin_packages SET settings = $2::jsonb, updated_at = now() WHERE name = $1",
    )
    .bind(name)
    .bind(Value::Object(settings.clone()).to_string())
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE plugin_store SET protection_level = $2 WHERE package_name = $1 AND protection_level < $2")
        .bind(name)
        .bind(i16::try_from(approval["level"].as_u64().unwrap_or(1)).unwrap_or(1))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(manifest: Value) -> PackageRow {
        PackageRow {
            name: "p".into(),
            version: "1.0.0".into(),
            manifest,
            enabled: true,
            content_hash: Some(format!("sha256:{}", "a".repeat(64))),
            signed_by: None,
            signature_hash: None,
            in_process_approved_hash: None,
            in_process_approved_by: None,
            in_process_approved_at: None,
            approved_host_scopes: Some(vec!["repos:collect".into()]),
            approved_contributions_hash: None,
            origin: None,
            settings: Map::new(),
            installed_by: None,
            installed_at: String::new(),
            updated_at: String::new(),
            revision: String::new(),
        }
    }

    #[test]
    fn put_refusals_are_schema_422s() {
        let h = format!("sha256:{}", "a".repeat(64));
        assert!(approve_body(br#"{"maxProtection":"nope"}"#).is_err());
        assert!(
            approve_body(
                format!(r#"{{"contentHash":"{h}","level":5,"connections":[]}}"#).as_bytes()
            )
            .is_err()
        );
        assert!(
            approve_body(
                format!(r#"{{"contentHash":"{h}","level":1.5,"connections":[]}}"#).as_bytes()
            )
            .is_err()
        );
        assert!(
            approve_body(
                format!(
                    r#"{{"contentHash":"{}","level":1,"connections":[]}}"#,
                    h.to_uppercase()
                )
                .as_bytes()
            )
            .is_err()
        );
        assert!(
            approve_body(
                format!(r#"{{"contentHash":"{h}","level":1,"connections":[1]}}"#).as_bytes()
            )
            .is_err()
        );
        let long = "x".repeat(101);
        assert!(
            approve_body(
                format!(r#"{{"contentHash":"{h}","level":1,"connections":["{long}"]}}"#).as_bytes()
            )
            .is_err()
        );
        let (hh, l, c) = approve_body(
            format!(r#"{{"contentHash":"{h}","level":2,"connections":["a","a"]}}"#).as_bytes(),
        )
        .unwrap();
        assert_eq!((hh, l, c), (h, 2, vec!["a".to_owned(), "a".to_owned()]));
    }

    #[test]
    fn levels_and_views() {
        let r = row(json!({"host": ["repos:collect"], "settings": [
            {"key": "lvl", "options": ["1", "2"]}, {"key": "collector_protection_level"}],
            "setup": {"resources": [{"kind": "protection", "setting": "lvl"}]}}));
        assert_eq!(
            configurable_maximum(&r.manifest, &granted_host_scopes(&r)),
            2
        );
        assert_eq!(approved_level(&r, None), 1);
        let a = json!({"contentHash": r.content_hash, "level": 4, "connections": [], "approvedBy": "u", "approvedAt": "t"});
        assert!(approval_ok(&a));
        assert_eq!(approved_level(&r, Some(&a)), 2);
        let v = view_with(&r, Some(&a));
        assert_eq!(v["needsReview"], false);
        assert_eq!(v["explanation"], explanation(2));
        let stale = json!({"contentHash": format!("sha256:{}", "b".repeat(64)), "level": 2, "connections": [], "approvedBy": "u", "approvedAt": "t"});
        assert_eq!(view_with(&r, Some(&stale))["needsReview"], true);
        let s = protected_settings(&r, 2);
        assert_eq!(
            (s["lvl"].clone(), s["collector_protection_level"].clone()),
            (json!("2"), json!("2"))
        );
        assert!(!protected_settings(&r, 3).contains_key("lvl"));
        assert!(!approval_ok(&json!({"contentHash": "x"})));
    }
}
