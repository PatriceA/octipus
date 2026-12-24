//! `/api/modules` (src/api/routes/modules.ts) over the module registry
//! (src/core/modules/registry.ts) and the capability views
//! (src/core/capabilities/gates.ts `capabilityViews`).
//!
//! The module definitions are `MODULES` (src/modules/index.ts) recorded
//! into `modules_defs.json`; rerecord it when a module is added:
//! `bun -e "import {MODULES} from './src/modules/index.ts'; …"` (see the
//! file's keys). The setting `modules.enabled` is written through the
//! settings service's row-locked `update`, as Node's `setModuleOn` does.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, get, post, put};
use octipus_models::registry::ModelRegistry;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::notes::{body_object, utf16_len};
use super::settings::ctx;
use super::voice::speech::{Dir, Speech};
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};
use crate::protection_policy as policy;
use crate::{AppState, NativeRoute};

pub(crate) const MODULES_SETTING: &str = "modules.enabled";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModuleDef {
    pub id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) profiles: Vec<String>,
    depends_on: Vec<String>,
    routes: Vec<String>,
    pages: Vec<String>,
    pub(crate) tools: Vec<String>,
    jobs: Vec<String>,
}

static MODULES: LazyLock<Vec<ModuleDef>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("modules_defs.json")).unwrap_or_else(|err| {
        tracing::error!(%err, "modules_defs.json does not parse; no modules");
        Vec::new()
    })
});

pub(crate) fn modules() -> &'static [ModuleDef] {
    &MODULES
}

/// `moduleById`.
pub(crate) fn module_by_id(id: &str) -> Option<&'static ModuleDef> {
    modules().iter().find(|m| m.id == id)
}

/// `effective(set)`: listed and with everything it depends on on.
pub(crate) fn effective(set: &[String]) -> HashSet<&'static str> {
    fn visit(
        id: &str,
        set: &[String],
        on: &mut HashSet<&'static str>,
        seen: &mut HashSet<String>,
    ) -> bool {
        let Some(m) = module_by_id(id) else {
            return false;
        };
        if on.contains(m.id.as_str()) {
            return true;
        }
        if !set.contains(&m.id) || !seen.insert(m.id.clone()) {
            return false;
        }
        let ok = m.depends_on.iter().all(|d| visit(d, set, on, seen));
        if ok {
            on.insert(m.id.as_str());
        }
        ok
    }
    let mut on = HashSet::new();
    for id in set {
        visit(id, set, &mut on, &mut HashSet::new());
    }
    on
}

/// `dependents(id)`: directly or through another, in discovery order.
fn dependents(id: &str) -> Vec<&'static str> {
    fn walk(target: &str, out: &mut Vec<&'static str>) {
        for m in modules() {
            if m.depends_on.iter().any(|d| d == target) && !out.contains(&m.id.as_str()) {
                out.push(m.id.as_str());
                walk(&m.id, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(id, &mut out);
    out
}

/// `withDependencies(id)`.
fn with_dependencies(id: &str) -> Vec<String> {
    fn walk(target: &str, out: &mut Vec<String>) {
        if out.iter().any(|o| o == target) {
            return;
        }
        out.push(target.to_owned());
        for dep in module_by_id(target)
            .map(|m| m.depends_on.as_slice())
            .unwrap_or_default()
        {
            walk(dep, out);
        }
    }
    let mut out = Vec::new();
    walk(id, &mut out);
    out
}

/// `nextEnabled(current, id, on)`; `Err` is `ModuleChangeError`'s message.
pub(crate) fn next_enabled(current: &[String], id: &str, on: bool) -> Result<Vec<String>, String> {
    if module_by_id(id).is_none() {
        return Err(format!("Unknown module: {id}"));
    }
    // An insertion-ordered set, as JS's `Set`.
    let mut set: Vec<String> = Vec::new();
    for c in current {
        if !set.contains(c) {
            set.push(c.clone());
        }
    }
    if on {
        for m in with_dependencies(id) {
            if !set.contains(&m) {
                set.push(m);
            }
        }
    } else {
        let eff = effective(&set);
        let blocking: Vec<&str> = dependents(id)
            .into_iter()
            .filter(|m| eff.contains(m))
            .collect();
        if !blocking.is_empty() {
            let one = blocking.len() == 1;
            return Err(format!(
                "{} {} {id}: turn {} off first",
                blocking.join(", "),
                if one { "needs" } else { "need" },
                if one { "it" } else { "them" }
            ));
        }
        set.retain(|m| m != id);
    }
    let mut out: Vec<String> = modules()
        .iter()
        .filter(|m| set.contains(&m.id))
        .map(|m| m.id.clone())
        .collect();
    out.extend(set.into_iter().filter(|m| module_by_id(m).is_none()));
    Ok(out)
}

/// The stored value as Node's `update` callbacks read it: strings only.
fn strings(current: &Value) -> Vec<String> {
    current
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

// ── capabilities (`capabilityViews`) ─────────────────────────────────────

/// `CAPABILITY_INFO`: id, title, needs, setupHref.
const CAPABILITIES: [(&str, &str, &str, &str); 6] = [
    (
        "embedding",
        "Search & memory",
        "an embedding model",
        "/topics",
    ),
    (
        "see",
        "Reading images",
        "a model that can read images (a vision-capable main model, or one bound to the Vision lane)",
        "/topics",
    ),
    (
        "ocr",
        "Reading scanned documents",
        "an OCR or vision model",
        "/topics",
    ),
    (
        "draw",
        "Image generation",
        "an image generation model",
        "/topics",
    ),
    (
        "hear",
        "Speech to text",
        "a speech-to-text engine",
        "/settings?tab=voice",
    ),
    (
        "speak",
        "Text to speech",
        "a text-to-speech engine",
        "/settings?tab=voice",
    ),
];

// The `none` reasons of src/models/media-resolver.ts (routes/topics.rs holds
// the same strings for `/api/topics`).
const OCR_NONE: &str = "No model can read scanned documents: nothing is bound to the OCR or Vision lane, and the default model cannot read images.";
const DRAW_NONE: &str = "No model is bound to the Image generation lane.";

#[allow(clippy::unnecessary_wraps)] // the resolvers' `Err` type
fn could_not(err: &impl std::fmt::Display) -> Option<String> {
    Some(format!("could not be checked: {err}"))
}

/// One resolver: `None` when on, else the reason (`None` reason → `needs …`).
async fn resolve(state: &AppState, db: &PgPool, cap: &str) -> Result<(), Option<String>> {
    match cap {
        "embedding" => {
            let row = ModelRegistry::new(db.clone())
                .get_model_for_topic("embedding")
                .await
                .map_err(|e| could_not(&e))?;
            let bound = row.is_some_and(|r| {
                r.topics
                    .as_ref()
                    .is_some_and(|t| t.iter().any(|t| t == "embedding"))
                    || r.topic_roles.get("embedding").is_some()
            });
            if bound { Ok(()) } else { Err(None) }
        }
        "see" => super::topics::see_none(db)
            .await
            .map_or(Ok(()), |r| Err(Some(r))),
        "ocr" | "draw" => match super::topics::media_row(db, cap).await {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(Some(
                if cap == "ocr" { OCR_NONE } else { DRAW_NONE }.to_owned(),
            )),
            Err(e) => Err(could_not(&e)),
        },
        _ => {
            let dir = if cap == "hear" { Dir::Stt } else { Dir::Tts };
            let sp = Speech::new(state).map_err(|e| could_not(&e))?;
            let v = sp.status(dir, true).await.map_err(|e| could_not(&e))?;
            if v["available"] == Value::Bool(true) {
                Ok(())
            } else {
                Err(v["reason"].as_str().map(str::to_owned))
            }
        }
    }
}

/// `isCapabilityOn(cap)`, computed now.
pub(crate) async fn capability_on(state: &AppState, db: &PgPool, cap: &str) -> bool {
    resolve(state, db, cap).await.is_ok()
}

/// `capabilityViews()`, computed now (Node reads its last snapshot, which a
/// model or voice change refreshes).
pub(crate) async fn capability_views(state: &AppState, db: &PgPool) -> Vec<Value> {
    let mut out = Vec::with_capacity(CAPABILITIES.len());
    for (id, title, needs, href) in CAPABILITIES {
        let mut v = json!({ "id": id, "title": title, "on": true });
        if let Err(reason) = resolve(state, db, id).await {
            v["on"] = json!(false);
            v["reason"] = json!(reason.unwrap_or_else(|| format!("needs {needs}")));
        }
        v["setupHref"] = json!(href);
        out.push(v);
    }
    out
}

// ── routes ───────────────────────────────────────────────────────────────

/// The `modules` tag.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("modules"),
    };
    vec![
        (r("GET", "/api/modules"), get(list)),
        (r("POST", "/api/modules/enable"), post(enable)),
        (r("PUT", "/api/modules/{id}"), put(set)),
    ]
}

fn module_views(on: &HashSet<&str>, protection: &Value) -> Vec<Value> {
    modules()
        .iter()
        .map(|m| {
            let mut view = json!({
                "id": m.id, "title": m.title, "description": m.description,
                "profiles": m.profiles, "dependsOn": m.depends_on,
                "requiredBy": dependents(&m.id), "pages": m.pages, "routes": m.routes,
                "tools": m.tools, "jobs": m.jobs, "on": on.contains(m.id.as_str()),
            });
            // Why it cannot be turned on, or does not work while it is.
            if m.id == policy::MODULE && protection["missing"].is_string() {
                view["blocked"] = protection["missing"].clone();
            }
            view
        })
        .collect()
}

/// What protection levels need and have, for `user`.
pub(crate) async fn protection_status(state: &AppState, db: &PgPool, user: &str) -> Value {
    let user = Some(user).filter(|u| !u.is_empty());
    match policy::status(state, &ModelRegistry::new(db.clone()), user).await {
        Ok(v) => v,
        Err(err) => {
            tracing::error!(%err, "The local models for protection levels could not be read");
            json!({ "localModel": null, "localModels": [], "preferred": null, "externalConfidential": false,
                    "missing": format!("The local models could not be checked: {err}") })
        }
    }
}

/// Why `ids` cannot be turned on: protection without a local
/// model would block every conversation that holds confidential content.
async fn turn_on_refusal(
    state: &AppState,
    user: &str,
    ids: &[String],
) -> Result<Option<String>, Failure> {
    let asked = ids
        .iter()
        .any(|id| with_dependencies(id).iter().any(|d| d == policy::MODULE));
    if !asked || listed(state).await?.iter().any(|id| id == policy::MODULE) {
        return Ok(None);
    }
    let status = protection_status(state, state.db()?, user).await;
    Ok(status["missing"]
        .as_str()
        .map(|why| format!("Protection levels cannot be turned on. {why}")))
}

/// `modulesResponse()` under `listed` (the setting's value).
async fn response(state: &AppState, db: &PgPool, listed: &[String], user: &str) -> Value {
    let known: Vec<String> = listed
        .iter()
        .filter(|id| module_by_id(id).is_some())
        .cloned()
        .collect();
    let on = effective(&known);
    // `[...enabledModules()]`: the Set's insertion order is the listing's.
    let mut enabled: Vec<&str> = Vec::new();
    for id in &known {
        if on.contains(id.as_str()) && !enabled.contains(&id.as_str()) {
            enabled.push(id);
        }
    }
    let protection = protection_status(state, db, user).await;
    json!({
        "modules": module_views(&on, &protection),
        "enabled": enabled,
        "protection": protection,
        "capabilities": capability_views(state, db).await,
    })
}

async fn listed(state: &AppState) -> Result<Vec<String>, Failure> {
    let c = ctx(state).await?;
    Ok(strings(&c.get(MODULES_SETTING).await?))
}

fn denied(p: &Principal) -> Option<Reply> {
    admin_denied(p).map(|(s, b)| Reply::status(s, b))
}

/// `GET /api/modules`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ));
    };
    let listed = listed(&state).await?;
    Ok(Reply::ok(
        response(&state, state.db()?, &listed, &user.id).await,
    ))
}

/// `body: { ids: t.Array(t.String({ maxLength: 64 }), { maxItems: 64 }) }`.
fn ids(body: &Bytes) -> Result<Vec<String>, Failure> {
    let b = body_object(body)?;
    let invalid = || Failure::Validation("body".into());
    let arr = b.get("ids").and_then(Value::as_array).ok_or_else(invalid)?;
    if arr.len() > 64 {
        return Err(invalid());
    }
    arr.iter()
        .map(|v| match v {
            Value::String(s) if utf16_len(s) <= 64 => Ok(s.clone()),
            _ => Err(invalid()),
        })
        .collect()
}

async fn write(
    state: &AppState,
    user: &str,
    change: impl FnOnce(Value) -> Result<Value, String>,
    details: impl FnOnce(&Value) -> Value,
) -> Result<Result<Value, String>, Failure> {
    let c = ctx(state).await?;
    let value = match c.update(MODULES_SETTING, user, change).await? {
        Ok(v) => v,
        Err(e) => return Ok(Err(e)),
    };
    c.audit_as(user, "setting", MODULES_SETTING, &details(&value))
        .await?;
    c.settle().await;
    Ok(Ok(response(state, c.db, &strings(&value), user).await))
}

/// `POST /api/modules/enable`.
pub(crate) async fn enable(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let ids = ids(&body)?;
    let unknown: Vec<&str> = ids
        .iter()
        .filter(|id| module_by_id(id).is_none())
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Unknown module: {}", unknown.join(", ")) }),
        ));
    }
    let user = p.user.as_ref().map(|u| u.id.clone()).unwrap_or_default();
    if let Some(why) = turn_on_refusal(&state, &user, &ids).await? {
        return Ok(Reply::status(StatusCode::CONFLICT, json!({ "error": why })));
    }
    let turned_on = ids.clone();
    let r = write(
        &state,
        &user,
        move |current| {
            let mut next = strings(&current);
            for id in &ids {
                next = next_enabled(&next, id, true)?;
            }
            Ok(json!(next))
        },
        |enabled| json!({ "key": MODULES_SETTING, "turnedOn": turned_on, "enabled": enabled }),
    )
    .await?;
    // Every id was checked: `nextEnabled` cannot refuse a turn-on.
    r.map(Reply::ok).map_err(Failure::Internal)
}

/// `PUT /api/modules/{id}`.
pub(crate) async fn set(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    if utf16_len(&id) > 64 {
        return Err(Failure::Validation("params".into()));
    }
    let on = body_object(&body)?
        .get("on")
        .and_then(Value::as_bool)
        .ok_or_else(|| Failure::Validation("body".into()))?;
    if module_by_id(&id).is_none() {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Unknown module: {id}") }),
        ));
    }
    let user = p.user.as_ref().map(|u| u.id.clone()).unwrap_or_default();
    if on && let Some(why) = turn_on_refusal(&state, &user, std::slice::from_ref(&id)).await? {
        return Ok(Reply::status(StatusCode::CONFLICT, json!({ "error": why })));
    }
    let module = id.clone();
    let r = write(
        &state,
        &user,
        move |current| next_enabled(&strings(&current), &module, on).map(|v| json!(v)),
        |enabled| json!({ "key": MODULES_SETTING, "module": id, "on": on, "enabled": enabled }),
    )
    .await?;
    Ok(match r {
        Ok(v) => Reply::ok(v),
        Err(e) => Reply::status(StatusCode::CONFLICT, json!({ "error": e })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_enabled_orders_known_first_and_keeps_unknown() {
        let first = modules()[0].id.clone();
        let last = modules().last().unwrap().id.clone();
        let cur = vec!["future-mod".to_owned(), last.clone()];
        assert_eq!(
            next_enabled(&cur, &first, true).unwrap(),
            vec![first.clone(), last.clone(), "future-mod".into()]
        );
        assert_eq!(
            next_enabled(&cur, &last, false).unwrap(),
            vec!["future-mod".to_owned()]
        );
        assert_eq!(
            next_enabled(&cur, "nope", true).unwrap_err(),
            "Unknown module: nope"
        );
        assert_eq!(modules().len(), 10);
    }

    #[test]
    fn ids_schema() {
        assert!(ids(&Bytes::from_static(br#"{"ids":["mail"]}"#)).is_ok());
        assert!(ids(&Bytes::from_static(br#"{"ids":[1]}"#)).is_err());
        assert!(ids(&Bytes::from_static(b"{}")).is_err());
        let long = format!(r#"{{"ids":["{}"]}}"#, "x".repeat(65));
        assert!(ids(&Bytes::from(long)).is_err());
    }
}
