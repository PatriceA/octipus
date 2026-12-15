//! `/api/artifacts/*`, dark (3j-3b-6): src/api/routes/artifacts.ts over the
//! artifact tables and [`octipus_artifacts`].
//!
//! Mounted only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `artifacts`; listed in `native-routes.json` since the joint cutover (c9764a53). The store is
//! `contentRepos(principal).artifacts`: the request's workspace, `private`
//! rows for their creator only, writes by the space role, nothing for a
//! guest.
//!
//! A version's JS bundle is built by [`octipus_artifacts::bundler`] (oxc;
//! its bytes and SHA-256 differ from esbuild's, an accepted deviation). A
//! refresh fetches `http`, `rss` and `toolbox` sources here, each hop judged
//! by the operator's egress policy as Node's `fetchGuarded` does.
//!
//! Still Node's ([`to_node`]): a refresh with a `tool` or `mcp` source, or a
//! toolbox source running an agent tool or MCP tool (the agent tool registry
//! and the MCP bridge), and starting an agent refresh run
//! (`startAgentRefresh` past its first check). The lifecycle bus is not
//! emitted (Node in-process listeners only).
//!
//! The hosted pages (`/a`, `/__artifacts__`) are 3j-3b-6c.

#![allow(clippy::many_single_char_names)]

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete as del, get, post};
use octipus_artifacts::repository::{
    ARTIFACT_COLUMNS, Artifact, assert_no_credential_templates, get_by_id, get_version,
    list_share_links, list_versions, revoke_share_link,
};
use octipus_artifacts::slug::{is_valid_slug, public_slug_conflict};
use octipus_artifacts::toolbox::collectors::{self, Collected};
use octipus_artifacts::version_writer::{
    WriteVersion, build_failed_warning, restore_version, write_version,
};
use octipus_artifacts::viewer_access::{ARTIFACT_ACCESS_CLOSE_CODE, ViewerRevocations};
use octipus_models::js;
use octipus_models::ssrf::{self, HopCheck};
use octipus_security::crypto::{generate_token, js_trim};
use octipus_tools::artifacts::ArtifactUrls;
use octipus_tools::egress_policy::{EgressPolicy, PolicyJudge};
use octipus_tools::git::{EgressJudge, EgressTarget};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::spaces::{Out, Refusal, Sp, can, done, iso, literal, object, refuse, string};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};
use crate::task_queue::{ScheduleOptions, schedule};

/// `AGENT_REFRESH_MAX_INSTRUCTION_CHARS` (src/shared/artifacts.ts).
const MAX_INSTRUCTION_CHARS: usize = 4000;
/// `AGENT_REFRESH_MIN_INTERVAL_MINUTES` / `..._MAX_...`.
const MIN_INTERVAL: f64 = 60.0;
const MAX_INTERVAL: f64 = 7.0 * 24.0 * 60.0;
/// `AGENT_REFRESH_TASK`.
const AGENT_REFRESH_TASK: &str = "artifact:agent-refresh";
/// `REFRESH_CLAIM_STALE_MS`, in seconds (`MAX_REFRESH_RUNTIME_MS` + 5 min).
const CLAIM_STALE_SECONDS: i64 = 15 * 60;
const TYPES: [&str; 5] = ["dashboard", "table", "rss", "news", "html"];
const VISIBILITIES: [&str; 4] = ["private", "workspace", "signed", "public"];
const SOURCE_KINDS: [&str; 5] = ["tool", "http", "rss", "mcp", "skill_query"];
const NOT_OWNER_SEE: &str = "only the artifact's owner can see or change its agent refresh";

/// The process-wide viewer revocation cutoffs (`revokedAt` in
/// viewer-access.ts), shared with the hosted pages once they are ported.
pub(crate) static VIEWER_REVOCATIONS: LazyLock<ViewerRevocations> =
    LazyLock::new(ViewerRevocations::default);

// ── the store ────────────────────────────────────────────────────────────

/// `contentRepos(principal).artifacts` of one request.
struct Store<'a> {
    sp: Sp<'a>,
    state: &'a AppState,
    user: String,
    workspace: String,
    /// The member's space role and the space's archived flag; `None` personal.
    space: Option<(String, bool)>,
}

/// `{ error: 'unauthenticated' }`, 401.
fn unauthenticated() -> Refusal {
    Refusal::Reply(Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "unauthenticated" }),
    ))
}

fn not_found(what: &str) -> Refusal {
    Refusal::Reply(Reply::status(
        StatusCode::NOT_FOUND,
        json!({ "error": what }),
    ))
}

fn bad_request(body: Value) -> Refusal {
    Refusal::Reply(Reply::status(StatusCode::BAD_REQUEST, body))
}

fn fail(e: impl std::fmt::Display) -> Refusal {
    Refusal::Fail(Failure::internal(e.to_string()))
}

impl<'a> Store<'a> {
    /// The user check, then `artifactStore(principal)` (no resolved workspace
    /// throws, a 500 in Node).
    async fn open(state: &'a AppState, p: &Principal) -> Out<Self> {
        let user = p.user.as_ref().ok_or_else(unauthenticated)?;
        let (workspace, space) = match &p.workspace {
            Some(Workspace::Personal { id }) => (id.clone(), None),
            Some(Workspace::Shared { id, role, archived }) => {
                (id.clone(), Some((role.clone(), *archived)))
            }
            None => return Err(fail("workspace not resolved")),
        };
        Ok(Self {
            sp: Sp::new(state).await?,
            state,
            user: user.id.clone(),
            workspace,
            space,
        })
    }

    fn db(&self) -> &PgPool {
        self.sp.db
    }

    /// A guest sees no artifact (S6).
    fn hidden(&self) -> bool {
        matches!(&self.space, Some((role, _)) if role == "guest")
    }

    /// `assertWrite`: `assertSpaceCan(space, 'write')`; a personal workspace
    /// is always writable by its owner.
    fn assert_write(&self) -> Out<()> {
        let Some((role, archived)) = &self.space else {
            return Ok(());
        };
        if *archived {
            return refuse("archived", "This space is archived");
        }
        if !can(Some(role), "write") {
            return refuse(
                "forbidden_role",
                format!("Your role ({role}) cannot write in this space"),
            );
        }
        Ok(())
    }

    /// `visible()` as SQL over `artifacts`, binding `$1` workspace, `$2`
    /// user, `$3` hidden.
    const VISIBLE: &'static str = "workspace_id = $1::uuid AND deleted_at IS NULL \
         AND (visibility IN ('workspace', 'signed', 'public') OR created_by_user_id = $2::uuid) \
         AND NOT $3::bool";

    async fn list(&self) -> Out<Vec<Artifact>> {
        Ok(sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE {} ORDER BY artifacts.updated_at DESC LIMIT 200",
            Self::VISIBLE
        )))
        .bind(&self.workspace)
        .bind(&self.user)
        .bind(self.hidden())
        .fetch_all(self.db())
        .await?)
    }

    /// `findById`: `null` for an id that is not a uuid.
    async fn find_by_id(&self, id: &str) -> Out<Option<Artifact>> {
        if !is_uuid(id) {
            return Ok(None);
        }
        Ok(sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE id = $4::uuid AND {} LIMIT 1",
            Self::VISIBLE
        )))
        .bind(&self.workspace)
        .bind(&self.user)
        .bind(self.hidden())
        .bind(id)
        .fetch_optional(self.db())
        .await?)
    }

    /// `resolve`: a uuid-shaped key by id first, then by slug.
    async fn resolve(&self, key: &str) -> Out<Option<Artifact>> {
        if let Some(a) = self.find_by_id(key).await? {
            return Ok(Some(a));
        }
        Ok(sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE slug = $4 AND {} LIMIT 1",
            Self::VISIBLE
        )))
        .bind(&self.workspace)
        .bind(&self.user)
        .bind(self.hidden())
        .bind(key)
        .fetch_optional(self.db())
        .await?)
    }

    /// The artifact of `id` or the 404 every `/:id` route answers.
    async fn require(&self, id: &str) -> Out<Artifact> {
        self.find_by_id(id)
            .await?
            .ok_or_else(|| not_found("not found"))
    }

    /// `getArtifactsHostMode` + `publicLinkBase`. The front proxies every
    /// request while `artifacts.host` is set (`node_pipeline`), so only the
    /// `/__artifacts__` prefix mode reaches this.
    fn urls(&self) -> ArtifactUrls {
        ArtifactUrls {
            public_base: self.sp.public_link_base(),
            subdomain: None,
        }
    }

    /// The row with Node's `embedUrl`/`outerUrl`/`appUrl`/`shareUrl`.
    fn with_urls(&self, a: &Artifact) -> Out<Value> {
        let urls = self.urls();
        let mut v = serde_json::to_value(a).map_err(fail)?;
        v["embedUrl"] = urls.embed(&a.slug).into();
        v["outerUrl"] = urls.outer(&a.slug).into();
        v["appUrl"] = urls.app(&a.id).into();
        v["shareUrl"] = urls.shareable(&a.visibility, &a.slug, &a.id).into();
        Ok(v)
    }

    /// `artifactsRepository.getById` as JSON (`null` once gone).
    async fn row(&self, id: &str) -> Out<Value> {
        let a = get_by_id(self.db(), id).await.map_err(fail)?;
        serde_json::to_value(a).map_err(fail)
    }

    fn bundles(&self) -> PathBuf {
        bundles_root(&self.sp)
    }

    /// `writeVersion` with the bundle step Node runs after it.
    async fn write(&self, w: &WriteVersion<'_>) -> Out<(String, Vec<String>)> {
        let written = write_version(self.db(), &self.bundles(), w)
            .await
            .map_err(fail)?;
        let mut warnings = written.warnings;
        if let Some(source) = &written.build_source {
            let built = octipus_artifacts::bundler::build_and_store(
                &self.bundles(),
                w.artifact_id,
                &written.version_id,
                source,
            );
            if let Err(message) = built {
                tracing::error!(
                    artifact_id = w.artifact_id,
                    version_id = written.version_id,
                    messages = message,
                    "artifact.bundle.failed"
                );
                warnings.push(build_failed_warning(&message));
            }
        }
        Ok((written.version_id, warnings))
    }

    /// `announceVersion`: `artifact.version_updated` to the artifact's viewers.
    fn announce_version(&self, artifact_id: &str, version_id: &str) {
        publish(
            self.state,
            artifact_id,
            "artifact.version_updated",
            "artifact-api",
            &json!({ "artifactId": artifact_id, "versionId": version_id }),
        );
    }
}

/// `resolveArtifactSettings().bundlesDir`.
pub(crate) fn bundles_root(sp: &Sp<'_>) -> PathBuf {
    sp.setting("artifacts.bundlesDir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                std::env::current_dir()
                    .unwrap_or_default()
                    .join("data")
                    .join("artifacts")
            },
            PathBuf::from,
        )
}

/// `publishToArtifact`: an event for the connections granted
/// `artifact:<id>`.
fn publish(state: &AppState, artifact_id: &str, kind: &str, source: &str, payload: &Value) {
    let Some(gw) = state.gateway() else {
        return;
    };
    let id = generate_token::<12>().unwrap_or_default();
    gw.publish_to_resource(
        &format!("artifact:{artifact_id}"),
        &json!({ "type": "event", "event": {
            "type": kind, "source": source, "payload": payload.clone(),
            "id": id, "timestamp": chrono::Utc::now().timestamp_millis(),
        }}),
    );
}

/// `revokeArtifactViewers`: refuse every viewer token issued so far and
/// close the artifact's viewer sockets.
fn revoke_viewers(state: &AppState, artifact_id: &str, reason: &str) {
    VIEWER_REVOCATIONS.revoke(artifact_id, chrono::Utc::now().timestamp());
    if let Some(gw) = state.gateway() {
        let closed = gw.close_artifact_viewers(artifact_id, ARTIFACT_ACCESS_CLOSE_CODE, reason);
        if closed > 0 {
            tracing::info!(
                artifact_id,
                closed,
                reason,
                "Closed artifact viewer connections"
            );
        }
    }
}

fn parse(text: &str) -> Out<Value> {
    serde_json::from_str(text).map_err(fail)
}

fn number(b: &Map<String, Value>, key: &str) -> Out<Option<f64>> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        _ => Err(Refusal::Fail(Failure::Validation("body".into()))),
    }
}

/// `t.Optional(t.Record(t.String(), t.Unknown()))`.
fn record<'b>(b: &'b Map<String, Value>, key: &str) -> Out<Option<&'b Value>> {
    match b.get(key) {
        None => Ok(None),
        Some(v @ Value::Object(_)) => Ok(Some(v)),
        _ => Err(Refusal::Fail(Failure::Validation("body".into()))),
    }
}

#[allow(clippy::unnecessary_wraps)] // the `Out` every handler body returns
fn ok(body: Value) -> Out<Reply> {
    Ok(Reply::ok(body))
}

// ── hand-over to Node ────────────────────────────────────────────────────

/// Whether the hand-over reads the body: never (a template's script is
/// bundled here).
pub(crate) fn reads_body(_method: &axum::http::Method, _rest: &str) -> bool {
    false
}

/// Requests Node answers: an agent refresh run (the research worker), and a
/// refresh of an artifact with a source that runs an agent tool or an MCP
/// server's tool (a `tool`/`mcp` source, or the toolbox collectors
/// `art_collect_octipus_tool`/`art_collect_mcp`): the tool registry and the
/// MCP bridge are Node's.
pub(crate) async fn to_node(
    native: &crate::pipeline::Native,
    method: &axum::http::Method,
    rest: &str,
    _body: &[u8],
) -> bool {
    if *method != axum::http::Method::POST {
        return false;
    }
    if rest.ends_with("/agent-refresh/run") {
        return true;
    }
    let Some(id) = rest
        .strip_prefix('/')
        .and_then(|r| r.strip_suffix("/refresh"))
    else {
        return false;
    };
    if !is_uuid(id) {
        return false;
    }
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM artifact_data_sources
           WHERE artifact_id = $1::uuid AND (kind::text IN ('tool', 'mcp')
             OR (kind::text = 'toolbox' AND tool_id IN ('art_collect_octipus_tool', 'art_collect_mcp'))))",
    )
    .bind(id)
    .fetch_one(&native.db)
    .await
    .unwrap_or_else(|err| {
        tracing::error!(%err, artifact_id = id, "Artifact refresh hand-over check failed; Node answers");
        true
    })
}

/// A `PUT /api/artifacts/{id}` handed to Node: the artifact id and its
/// visibility and deletion state before Node answers. Node's
/// `revokeArtifactViewers` only moves Node's in-process cutoffs, while the
/// dark pages and gateway check Rust's, so [`after_handed_update`] applies
/// the same revocation here.
pub(crate) async fn before_handed_update(
    db: &PgPool,
    method: &axum::http::Method,
    path: &str,
) -> Option<(String, Option<(String, bool)>)> {
    let id = path.strip_prefix("/api/artifacts/")?;
    if *method != axum::http::Method::PUT || !is_uuid(id) {
        return None;
    }
    let before = visibility_state(db, id).await;
    Some((id.to_owned(), before))
}

async fn visibility_state(db: &PgPool, id: &str) -> Option<(String, bool)> {
    sqlx::query_as(
        "SELECT visibility::text, deleted_at IS NOT NULL FROM artifacts WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .unwrap_or_else(|err| {
        tracing::error!(%err, artifact_id = id, "Artifact visibility read failed");
        None
    })
}

/// After Node answered a handed-over update with success: revoke viewers
/// when the visibility changed (or the read failed: refusing is safe).
pub(crate) async fn after_handed_update(
    state: &AppState,
    db: &PgPool,
    (id, before): (String, Option<(String, bool)>),
) {
    let after = visibility_state(db, &id).await;
    if before.is_none() || after.is_none() || before != after {
        revoke_viewers(state, &id, "Artifact visibility changed");
    }
}

/// The routes of cutover group `artifacts`, behind the pipeline.
pub(crate) fn api_routes() -> Vec<(&'static str, MethodRouter<Arc<AppState>>)> {
    vec![
        ("/api/artifacts", get(list).post(create)),
        ("/api/artifacts/_meta", get(meta)),
        ("/api/artifacts/spec/{slugOrId}", get(spec)),
        (
            "/api/artifacts/{id}",
            get(get_one).put(update).delete(delete),
        ),
        ("/api/artifacts/{id}/versions", get(versions)),
        (
            "/api/artifacts/{id}/versions/{versionId}/restore",
            post(restore),
        ),
        (
            "/api/artifacts/{id}/data-sources",
            get(list_sources).post(create_source),
        ),
        (
            "/api/artifacts/{id}/data-sources/{sourceId}",
            del(delete_source),
        ),
        ("/api/artifacts/{id}/data/{sourceName}", get(data)),
        ("/api/artifacts/{id}/refresh", post(refresh)),
        (
            "/api/artifacts/{id}/agent-refresh",
            get(agent_refresh).put(set_agent_refresh),
        ),
        (
            "/api/artifacts/{id}/agent-refresh/run",
            post(run_agent_refresh),
        ),
        (
            "/api/artifacts/{id}/share-links",
            get(share_links).post(create_share_link),
        ),
        (
            "/api/artifacts/{id}/share-links/{linkId}",
            del(delete_share_link),
        ),
        ("/api/artifacts/{id}/feed.rss", get(feed)),
    ]
}

// ── list / create / meta ─────────────────────────────────────────────────

/// `GET /api/artifacts/_meta`.
pub(crate) async fn meta() -> Reply {
    Reply::ok(json!({ "mode": { "mode": "path-prefix", "pathPrefix": "/__artifacts__" } }))
}

/// `GET /api/artifacts`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let items = s
                .list()
                .await?
                .iter()
                .map(|a| s.with_urls(a))
                .collect::<Out<Vec<_>>>()?;
            ok(json!({ "artifacts": items }))
        }
        .await,
    )
}

/// `POST /api/artifacts`.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(
            &bytes,
            &["slug", "title", "type", "visibility", "htmlTemplate", "css", "createdByAgentId"],
        )?;
        let slug = string(&b, "slug", (0, usize::MAX), true)?.unwrap_or_default();
        let title = string(&b, "title", (0, usize::MAX), true)?.unwrap_or_default();
        let kind = literal(&b, "type", &TYPES, true)?.unwrap_or_default();
        let visibility = literal(&b, "visibility", &VISIBILITIES, false)?.unwrap_or("workspace");
        let template = string(&b, "htmlTemplate", (0, usize::MAX), false)?;
        let css = string(&b, "css", (0, usize::MAX), false)?;
        let agent = string(&b, "createdByAgentId", (0, usize::MAX), false)?;
        let s = Store::open(&state, &p).await?;
        if !is_valid_slug(slug) {
            return Err(bad_request(
                json!({ "error": "invalid slug (lowercase, digits, dashes, 1-64 chars)" }),
            ));
        }
        let public = visibility == "public";
        if public
            && let Some(c) = public_slug_conflict(s.db(), &s.workspace, slug)
                .await
                .map_err(fail)?
        {
            return Ok(Reply::status(StatusCode::CONFLICT, serde_json::to_value(c).map_err(fail)?));
        }
        s.assert_write()?;
        let created: Result<String, sqlx::Error> = sqlx::query_scalar(
            "INSERT INTO artifacts (slug, created_by_agent_id, title, type, visibility, workspace_id, created_by_user_id)
             VALUES ($1, $2, $3, $4::artifact_type, $5::artifact_visibility, $6::uuid, $7::uuid) RETURNING id::text",
        )
        .bind(slug)
        .bind(agent)
        .bind(title)
        .bind(kind)
        .bind(visibility)
        .bind(&s.workspace)
        .bind(&s.user)
        .fetch_one(s.db())
        .await;
        // ponytail: Node answers a slug clash with 500 `create failed`: its
        // `uniqueViolation` reads `constraint`, postgres.js sets
        // `constraint_name` (known-issue candidate, docs/handoffs/e261bee9.md).
        // Kept for parity; the fix answers `slugTakenConflict` (409).
        let id = created.map_err(|e| create_failed(&e))?;
        let mut warnings = vec![];
        if template.is_some_and(|t| !t.is_empty()) || css.is_some_and(|c| !c.is_empty()) {
            let w = WriteVersion {
                artifact_id: &id,
                template: template.unwrap_or(""),
                css: css.unwrap_or(""),
                change_summary: "initial",
                user_id: &s.user,
                previous_version_id: None,
                template_provided: true,
                script: None,
            };
            match s.write(&w).await {
                Ok((_, w)) => warnings = w,
                Err(Refusal::Fail(f)) => return Err(create_failed(&f)),
                Err(r) => return Err(r),
            }
        }
        Ok(Reply::status(
            StatusCode::CREATED,
            json!({ "artifact": s.row(&id).await?, "warnings": warnings }),
        ))
    }
    .await)
}

/// The create route's catch-all: `artifacts.create.failed`, 500.
fn create_failed(err: &dyn std::fmt::Display) -> Refusal {
    tracing::error!(%err, "artifacts.create.failed");
    Refusal::Reply(Reply::status(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "create failed" }),
    ))
}

// ── spec / single / update / delete ──────────────────────────────────────

/// `GET /api/artifacts/spec/{slugOrId}`.
pub(crate) async fn spec(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(key): Path<String>,
) -> Result<Reply, Failure> {
    done(async {
        let s = Store::open(&state, &p).await?;
        let Some(a) = s.resolve(&key).await? else {
            return Err(not_found("not found"));
        };
        let urls = s.urls();
        let version = match &a.current_version_id {
            Some(v) => get_version(s.db(), v).await.map_err(fail)?.map(|v| {
                json!({ "id": v.id, "html_template": v.html_template, "css": v.css,
                    "change_summary": v.change_summary, "created_at": v.created_at })
            }),
            None => None,
        };
        let rows = |sql: String| json_rows(s.db(), sql, &a.id);
        let sources = rows(format!(
            "SELECT json_build_object('id', id, 'name', name, 'kind', kind, 'tool_id', tool_id,
               'config', config_json, 'refresh_seconds', refresh_seconds, 'last_status', last_status,
               'last_error', last_error, 'last_run_at', {})::text
             FROM artifact_data_sources WHERE artifact_id = $1::uuid",
            iso("last_run_at")
        ))
        .await?;
        let transforms = rows(
            "SELECT json_build_object('id', id, 'name', name, 'tool_id', tool_id, 'input_name', input_name,
               'params', params_json, 'position', position)::text
             FROM artifact_transforms WHERE artifact_id = $1::uuid ORDER BY position, created_at".into(),
        )
        .await?;
        let widgets = rows(
            "SELECT json_build_object('id', id, 'slot', slot, 'tool_id', tool_id, 'bind', bind_json,
               'params', params_json, 'position', position)::text
             FROM artifact_widgets WHERE artifact_id = $1::uuid ORDER BY position, created_at".into(),
        )
        .await?;
        let exports = rows(
            "SELECT json_build_object('id', id, 'export_id', export_id, 'tool_id', tool_id,
               'bind', bind_json, 'params', params_json)::text
             FROM artifact_exports WHERE artifact_id = $1::uuid ORDER BY created_at".into(),
        )
        .await?;
        ok(json!({
            "artifact": {
                "id": a.id, "slug": a.slug, "title": a.title, "type": a.kind,
                "visibility": a.visibility, "workspaceId": a.workspace_id,
                "currentVersionId": a.current_version_id,
                "embedUrl": urls.embed(&a.slug), "outerUrl": urls.outer(&a.slug),
                "appUrl": urls.app(&a.id), "shareUrl": urls.shareable(&a.visibility, &a.slug, &a.id),
                "createdAt": a.created_at, "updatedAt": a.updated_at,
            },
            "version": version,
            "sources": sources,
            "transforms": transforms,
            "widgets": widgets,
            "exports": exports,
        }))
    }
    .await)
}

/// Rows of `sql` (one JSON text column, `$1` the artifact) as JSON.
async fn json_rows(db: &PgPool, sql: String, artifact_id: &str) -> Out<Vec<Value>> {
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(artifact_id)
        .fetch_all(db)
        .await?;
    texts.iter().map(|t| parse(t)).collect()
}

/// `GET /api/artifacts/{id}`.
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            let version = match &a.current_version_id {
                Some(v) => get_version(s.db(), v).await.map_err(fail)?,
                None => None,
            };
            ok(json!({
                "artifact": s.with_urls(&a)?,
                "currentVersion": serde_json::to_value(version).map_err(fail)?,
            }))
        }
        .await,
    )
}

/// `PUT /api/artifacts/{id}`.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(
            &bytes,
            &["title", "visibility", "htmlTemplate", "css", "changeSummary", "allowedEmbedOrigins"],
        )?;
        let title = string(&b, "title", (0, usize::MAX), false)?;
        let visibility = literal(&b, "visibility", &VISIBILITIES, false)?;
        let template = string(&b, "htmlTemplate", (0, usize::MAX), false)?;
        let css = string(&b, "css", (0, usize::MAX), false)?;
        let summary = string(&b, "changeSummary", (0, usize::MAX), false)?;
        let origins: Option<Vec<String>> = match b.get("allowedEmbedOrigins") {
            None => None,
            Some(Value::Array(a)) => Some(
                a.iter()
                    .map(|o| o.as_str().map(str::to_owned))
                    .collect::<Option<_>>()
                    .ok_or_else(|| Refusal::Fail(Failure::Validation("body".into())))?,
            ),
            Some(_) => return Err(Refusal::Fail(Failure::Validation("body".into()))),
        };
        let s = Store::open(&state, &p).await?;
        let a = s.require(&id).await?;
        s.assert_write()?;
        if let Some(bad) = origins
            .iter()
            .flatten()
            .find(|o| !octipus_artifacts::csp::is_embed_origin(o))
        {
            return Err(bad_request(json!({
                "error": format!("allowedEmbedOrigins: \"{bad}\" is not an origin (https://host[:port] or https://*.host)")
            })));
        }
        if visibility == Some("public")
            && a.visibility != "public"
            && let Some(c) = public_slug_conflict(s.db(), &a.workspace_id, &a.slug)
                .await
                .map_err(fail)?
        {
            return Ok(Reply::status(StatusCode::CONFLICT, serde_json::to_value(c).map_err(fail)?));
        }
        if title.is_some() || visibility.is_some() || origins.is_some() {
            // `update`: `assertNoCredentialTemplates(patch)` throws (a 500).
            let patch = json!({ "title": title, "visibility": visibility, "allowedEmbedOrigins": origins });
            assert_no_credential_templates(title.into_iter().chain(visibility), Some(&patch))
                .map_err(fail)?;
            sqlx::query(
                "UPDATE artifacts SET title = COALESCE($2, title),
                   visibility = COALESCE($3::artifact_visibility, visibility),
                   allowed_embed_origins = COALESCE($4::jsonb, allowed_embed_origins), updated_at = now()
                 WHERE id = $1::uuid",
            )
            .bind(&a.id)
            .bind(title)
            .bind(visibility)
            .bind(origins.as_ref().map(|o| json!(o).to_string()))
            .execute(s.db())
            .await?;
            if visibility.is_some_and(|v| v != a.visibility) {
                revoke_viewers(&state, &a.id, "Artifact visibility changed");
            }
        }
        let mut warnings = vec![];
        if template.is_some() || css.is_some() {
            let prev = match &a.current_version_id {
                Some(v) => get_version(s.db(), v).await.map_err(fail)?,
                None => None,
            };
            let (version_id, w) = s
                .write(&WriteVersion {
                    artifact_id: &a.id,
                    template: template
                        .or(prev.as_ref().map(|p| p.html_template.as_str()))
                        .unwrap_or(""),
                    css: css.or(prev.as_ref().map(|p| p.css.as_str())).unwrap_or(""),
                    change_summary: summary.unwrap_or(""),
                    user_id: &s.user,
                    previous_version_id: prev.as_ref().map(|p| p.id.as_str()),
                    template_provided: template.is_some(),
                    script: None,
                })
                .await?;
            warnings = w;
            s.announce_version(&a.id, &version_id);
        }
        ok(json!({ "artifact": s.row(&a.id).await?, "warnings": warnings }))
    }
    .await)
}

/// `DELETE /api/artifacts/{id}`: soft delete.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            s.assert_write()?;
            sqlx::query("UPDATE artifacts SET deleted_at = now() WHERE id = $1::uuid")
                .bind(&a.id)
                .execute(s.db())
                .await?;
            revoke_viewers(&state, &a.id, "Artifact deleted");
            ok(json!({ "ok": true }))
        }
        .await,
    )
}

// ── versions ─────────────────────────────────────────────────────────────

/// `GET /api/artifacts/{id}/versions`.
pub(crate) async fn versions(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            let v = list_versions(s.db(), &a.id).await.map_err(fail)?;
            ok(json!({ "versions": serde_json::to_value(v).map_err(fail)? }))
        }
        .await,
    )
}

/// `POST /api/artifacts/{id}/versions/{versionId}/restore`.
pub(crate) async fn restore(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, version)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            s.assert_write()?;
            // `getVersion` of a non-uuid fails in Postgres in Node (a 500).
            let target = get_version(s.db(), &version).await.map_err(fail)?;
            let Some(target) = target.filter(|t| t.artifact_id == a.id) else {
                return Err(not_found("version not found"));
            };
            let version_id = restore_version(s.db(), &s.bundles(), &a.id, &target, &s.user)
                .await
                .map_err(fail)?;
            s.announce_version(&a.id, &version_id);
            ok(json!({ "artifact": s.row(&a.id).await?, "versionId": version_id }))
        }
        .await,
    )
}

// ── data sources ─────────────────────────────────────────────────────────

/// An `artifact_data_sources` row as Node's JSON.
fn source_json() -> String {
    format!(
        "json_build_object('id', id, 'artifactId', artifact_id, 'name', name, 'kind', kind,
           'toolId', tool_id, 'configJson', config_json, 'refreshSeconds', refresh_seconds,
           'principalId', principal_id, 'lastRunAt', {}, 'lastStatus', last_status,
           'lastError', last_error, 'pausedAt', {}, 'pausedReason', paused_reason,
           'createdAt', {}, 'updatedAt', {})::text",
        iso("last_run_at"),
        iso("paused_at"),
        iso("created_at"),
        iso("updated_at")
    )
}

async fn sources(db: &PgPool, artifact_id: &str) -> Out<Vec<Value>> {
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM artifact_data_sources WHERE artifact_id = $1::uuid",
        source_json()
    )))
    .bind(artifact_id)
    .fetch_all(db)
    .await?;
    rows.iter().map(|r| parse(r)).collect()
}

/// `getLatestSnapshot` of the source named `name`; `Err` when there is no
/// such source.
async fn latest_data(db: &PgPool, artifact_id: &str, name: &str) -> Out<Value> {
    let source: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM artifact_data_sources WHERE artifact_id = $1::uuid AND name = $2 LIMIT 1",
    )
    .bind(artifact_id)
    .bind(name)
    .fetch_optional(db)
    .await?;
    let Some(source) = source else {
        return Err(not_found("source not found"));
    };
    let snap: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('payload', payload_json, 'capturedAt', {}, 'snapshotId', id)::text
         FROM artifact_data_snapshots WHERE source_id = $1::uuid ORDER BY captured_at DESC LIMIT 1",
        iso("captured_at")
    )))
    .bind(&source)
    .fetch_optional(db)
    .await?;
    match snap {
        Some(s) => parse(&s),
        None => Ok(json!({ "payload": null, "capturedAt": null })),
    }
}

/// `GET /api/artifacts/{id}/data-sources`.
pub(crate) async fn list_sources(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            ok(json!({ "sources": sources(s.db(), &a.id).await? }))
        }
        .await,
    )
}

/// `spaceSourceRefusal`: personal-agent kinds are refused in a space.
fn space_source_refusal(kind: &str, in_space: bool) -> Option<String> {
    (in_space && matches!(kind, "tool" | "mcp")).then(|| {
        format!(
            "a {kind} data source runs as your personal agent, so it is not available on an artifact in a shared space"
        )
    })
}

/// `POST /api/artifacts/{id}/data-sources`.
pub(crate) async fn create_source(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(&bytes, &["name", "kind", "config", "refreshSeconds"])?;
        let name = string(&b, "name", (0, usize::MAX), true)?.unwrap_or_default();
        let kind = literal(&b, "kind", &SOURCE_KINDS, true)?.unwrap_or_default();
        let config = record(&b, "config")?.cloned().unwrap_or_else(|| json!({}));
        let refresh = number(&b, "refreshSeconds")?.unwrap_or(300.0);
        let s = Store::open(&state, &p).await?;
        let a = s.require(&id).await?;
        s.assert_write()?;
        if let Some(refusal) = space_source_refusal(kind, s.space.is_some()) {
            return Err(bad_request(json!({ "error": refusal })));
        }
        assert_no_credential_templates([name, kind], Some(&config)).map_err(fail)?;
        // ponytail: a fractional refreshSeconds fails Postgres' integer cast
        // in Node too (a 500); both answer through the error path.
        let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
            "INSERT INTO artifact_data_sources (artifact_id, name, kind, config_json, refresh_seconds, principal_id)
             VALUES ($1::uuid, $2, $3::artifact_source_kind, $4::jsonb, $5::text::integer, $6)
             RETURNING {}",
            source_json()
        )))
        .bind(&a.id)
        .bind(name)
        .bind(kind)
        .bind(config.to_string())
        .bind(js::number_to_string(refresh))
        .bind(&s.user)
        .fetch_one(s.db())
        .await?;
        Ok(Reply::status(StatusCode::CREATED, json!({ "source": parse(&row)? })))
    }
    .await)
}

/// `DELETE /api/artifacts/{id}/data-sources/{sourceId}`.
pub(crate) async fn delete_source(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, source)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            s.assert_write()?;
            let owner: Option<String> = sqlx::query_scalar(
                "SELECT artifact_id::text FROM artifact_data_sources WHERE id = $1::uuid LIMIT 1",
            )
            .bind(&source)
            .fetch_optional(s.db())
            .await?;
            if owner.as_deref() != Some(a.id.as_str()) {
                return Err(not_found("source not found"));
            }
            sqlx::query("DELETE FROM artifact_data_sources WHERE id = $1::uuid")
                .bind(&source)
                .execute(s.db())
                .await?;
            ok(json!({ "ok": true }))
        }
        .await,
    )
}

/// `GET /api/artifacts/{id}/data/{sourceName}`.
pub(crate) async fn data(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, name)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            ok(latest_data(s.db(), &a.id, &name).await?)
        }
        .await,
    )
}

// ── refresh ──────────────────────────────────────────────────────────────

/// JavaScript truthiness of a config value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

/// What `dispatch` throws before it fetches anything, or `None` when the
/// source would fetch.
fn dispatch_refusal(kind: &str, tool_id: Option<&str>, id: &str, cfg: &Value) -> Option<String> {
    let has = |k: &str| truthy(cfg.get(k));
    match kind {
        "tool" if !has("tool") => Some("tool source: missing config.tool".into()),
        "http" if !has("url") => Some("http source: missing config.url".into()),
        "rss" if !has("url") => Some("rss source: missing config.url".into()),
        "mcp" if !has("server") || !has("tool") => Some("mcp source: missing server/tool".into()),
        "skill_query" if !has("skill") || !has("prompt") => {
            Some("skill_query: missing skill/prompt".into())
        }
        "skill_query" => Some("skill_query refresh not yet enabled (rate limit pending)".into()),
        "toolbox" if tool_id.is_none_or(str::is_empty) => {
            Some(format!("toolbox source {id}: missing tool_id"))
        }
        "tool" | "http" | "rss" | "mcp" | "toolbox" => None,
        other => Some(format!("unknown source kind: {other}")),
    }
}

/// `refreshSource`: one source's refresh result.
#[allow(clippy::too_many_lines)] // Node's checks in order, then the dispatch
async fn refresh_source(
    state: &AppState,
    db: &PgPool,
    judge: Option<&PolicyJudge>,
    source_id: &str,
) -> Out<Value> {
    type Row = (
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT s.artifact_id::text, s.name, s.kind::text, s.tool_id, s.config_json::text, s.principal_id,
                s.paused_at::text, s.paused_reason
         FROM artifact_data_sources s WHERE s.id = $1::uuid LIMIT 1",
    )
    .bind(source_id)
    .fetch_optional(db)
    .await?;
    let Some((artifact_id, name, kind, tool_id, config, principal, paused, reason)) = row else {
        tracing::error!(source_id, "artifact.refresh.source_missing");
        return Ok(json!({ "ok": false, "error": "source not found" }));
    };
    if paused.is_some() {
        return Ok(
            json!({ "ok": false, "error": format!("source paused ({})", reason.as_deref().unwrap_or("paused")) }),
        );
    }
    let space: Option<(String, bool)> = sqlx::query_as(
        "SELECT w.id::text, w.archived_at IS NOT NULL FROM artifacts a JOIN workspaces w ON w.id = a.workspace_id
         WHERE a.id = $1::uuid AND w.kind = 'shared' LIMIT 1",
    )
    .bind(&artifact_id)
    .fetch_optional(db)
    .await?;
    if space.as_ref().is_some_and(|(_, archived)| *archived) {
        return Ok(json!({ "ok": false, "error": "This space is archived" }));
    }
    if let Some((space_id, _)) = &space {
        let role: Option<String> = sqlx::query_scalar(
            "SELECT role::text FROM workspace_members WHERE workspace_id = $1::uuid AND user_id::text = $2 LIMIT 1",
        )
        .bind(space_id)
        .bind(&principal)
        .fetch_optional(db)
        .await?;
        if !can(role.as_deref(), "write") {
            // ponytail: Node also runs `syncDataSources` (pauses the
            // principal's sources); that lands with the membership port.
            return Ok(json!({ "ok": false, "error": "source paused (membership)" }));
        }
    }
    let cfg = parse(&config)?;
    let refused = if space.is_some() && matches!(kind.as_str(), "tool" | "mcp") {
        space_source_refusal(&kind, true)
    } else {
        dispatch_refusal(&kind, tool_id.as_deref(), source_id, &cfg)
    };
    // `withEgressSubject({ tool: 'artifacts', userId: principal })`.
    let ctx = octipus_tools::ToolContext {
        user_id: principal.clone(),
        ..Default::default()
    };
    let check = |hop: &str, addresses: Option<&[std::net::IpAddr]>| {
        egress_check(judge, &ctx, hop, addresses)
    };
    let fetched = match (refused, kind.as_str()) {
        (Some(e), _) => Err(e),
        (None, "http") => fetch_http(&cfg, &check).await,
        (None, "rss") => fetch_rss(&cfg, &check).await,
        (None, "toolbox") => {
            let tool_id = tool_id.as_deref().unwrap_or_default();
            match collectors::dispatch(tool_id, &cfg, &check).await {
                Ok(Collected::Payload(p)) => Ok(p),
                // ponytail: an agent or MCP tool is Node's (`to_node`); only a
                // source added after that check reaches this.
                Ok(Collected::NeedsAgentRuntime) => Err(format!(
                    "{tool_id} sources are not refreshed by this server yet"
                )),
                Err(e) => Err(e),
            }
        }
        // ponytail: tool/mcp refreshes are Node's (`to_node`); only a source
        // added after that check reaches this.
        (None, _) => Err(format!(
            "{kind} sources are not refreshed by this server yet"
        )),
    };
    let error = match fetched {
        Ok(payload) => {
            return record_snapshot(state, db, source_id, &artifact_id, &name, payload).await;
        }
        Err(e) => e,
    };
    tracing::error!(source_id, kind, error, "artifact.refresh.failed");
    sqlx::query(
        "UPDATE artifact_data_sources SET last_status = 'error', last_error = $2, last_run_at = now(), updated_at = now()
         WHERE id = $1::uuid",
    )
    .bind(source_id)
    .bind(&error)
    .execute(db)
    .await?;
    publish(
        state,
        &artifact_id,
        "artifact.source_error",
        "artifact-refresh",
        &json!({ "artifactId": artifact_id, "sourceName": name, "error": error }),
    );
    Ok(json!({ "ok": false, "error": error }))
}

/// `createSnapshot` + `updateSourceStatus(ok)` + `artifact.data_updated`,
/// then the history pruned to the newest 50 (not awaited).
async fn record_snapshot(
    state: &AppState,
    db: &PgPool,
    source_id: &str,
    artifact_id: &str,
    name: &str,
    payload: Value,
) -> Out<Value> {
    // `payload_json` is NOT NULL and drizzle binds a JS `null`/`undefined`
    // (a `null` body, or a `jsonpath` that misses) as SQL NULL: Node's
    // `createSnapshot` throws before any status update, a 500.
    if payload.is_null() {
        return Err(fail(format!(
            "artifact.refresh: null payload for source {source_id} violates not-null constraint"
        )));
    }
    // `assertNoCredentialTemplates(record)`: thrown, a 500 as in Node.
    let record = json!({ "sourceId": source_id, "payloadJson": payload });
    assert_no_credential_templates(std::iter::empty::<&str>(), Some(&record)).map_err(fail)?;
    let (snapshot_id, captured): (String, String) = sqlx::query_as(AssertSqlSafe(format!(
        "INSERT INTO artifact_data_snapshots (source_id, payload_json) VALUES ($1::uuid, $2::jsonb)
         RETURNING id::text, {}",
        iso("captured_at")
    )))
    .bind(source_id)
    .bind(payload.to_string())
    .fetch_one(db)
    .await?;
    sqlx::query(
        "UPDATE artifact_data_sources SET last_status = 'ok', last_error = NULL, last_run_at = now(), updated_at = now()
         WHERE id = $1::uuid",
    )
    .bind(source_id)
    .execute(db)
    .await?;
    publish(
        state,
        artifact_id,
        "artifact.data_updated",
        "artifact-refresh",
        &json!({ "artifactId": artifact_id, "sourceName": name, "snapshotId": snapshot_id, "capturedAt": captured }),
    );
    let (db2, sid) = (db.clone(), source_id.to_owned());
    tokio::spawn(async move {
        let pruned = sqlx::query(
            "DELETE FROM artifact_data_snapshots WHERE id IN (
               SELECT id FROM artifact_data_snapshots WHERE source_id = $1::uuid
               ORDER BY captured_at DESC OFFSET 50)",
        )
        .bind(&sid)
        .execute(&db2)
        .await;
        if let Err(err) = pruned {
            tracing::error!(source_id = sid, %err, "artifact.refresh.prune_failed");
        }
    });
    tracing::info!(source_id, snapshot_id, "artifact.refresh.ok");
    Ok(json!({ "ok": true, "snapshotId": snapshot_id, "payload": payload }))
}

/// `runHttp`: the configured request through the SSRF guard; JSON when the
/// response says so, else text, then the optional dotted `jsonpath`.
async fn fetch_http(cfg: &Value, check: &HopCheck<'_>) -> Result<Value, String> {
    let url = js_string_of(cfg.get("url"));
    let mut headers = vec![];
    if let Some(h) = cfg.get("headers").and_then(Value::as_object) {
        // `resolveVaultHeaders`: artifact fetches are never credential sinks.
        assert_no_credential_templates(std::iter::empty::<&str>(), Some(&Value::Object(h.clone())))
            .map_err(|e| e.to_string())?;
        headers.extend(h.iter().map(|(k, v)| (k.clone(), js_string_of(Some(v)))));
    }
    let req = octipus_models::ssrf::Request {
        method: cfg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_owned(),
        headers,
        body: cfg.get("body").map(|b| b.to_string().into_bytes()),
    };
    let res = ssrf::fetch_guarded_response_with(
        &url,
        &req,
        5,
        &ssrf::system_resolve,
        ssrf::is_private_ip,
        check,
    )
    .await?;
    decode_http_source(res, cfg).await
}

/// Decode a guarded response independently of transport, preserving Node's
/// content-type selection and missing-jsonpath result.
async fn decode_http_source(res: reqwest::Response, cfg: &Value) -> Result<Value, String> {
    let status = res.status();
    if !status.is_success() {
        // ponytail: the canonical reason phrase; Node shows the server's own.
        return Err(format!(
            "http {}: {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        ));
    }
    let json_type = res
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("application/json"));
    let bytes = res.bytes().await.map_err(|e| e.to_string())?;
    let text = octipus_models::ssrf::body_text(&bytes);
    let data = if json_type {
        serde_json::from_str::<Value>(&text)
            .map_err(|e| crate::schedule_fire::json_parse_error(&text, &e))?
    } else {
        Value::String(text)
    };
    Ok(
        match cfg
            .get("jsonpath")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            Some(path) => octipus_artifacts::source::apply_json_path(&data, path)
                .cloned()
                .unwrap_or(Value::Null),
            None => data,
        },
    )
}

/// `runRss`: `{ items }` of the feed at `config.url`.
async fn fetch_rss(cfg: &Value, check: &HopCheck<'_>) -> Result<Value, String> {
    let url = js_string_of(cfg.get("url"));
    let req = octipus_models::ssrf::Request {
        method: "GET".into(),
        headers: vec![(
            "accept".into(),
            "application/rss+xml, application/xml".into(),
        )],
        body: None,
    };
    let res = ssrf::fetch_guarded_response_with(
        &url,
        &req,
        5,
        &ssrf::system_resolve,
        ssrf::is_private_ip,
        check,
    )
    .await?;
    if !res.status().is_success() {
        return Err(format!("rss {}", res.status().as_u16()));
    }
    let bytes = res.bytes().await.map_err(|e| e.to_string())?;
    let body = ssrf::body_text(&bytes);
    Ok(json!({ "items": octipus_artifacts::source::parse_rss(&body) }))
}

/// The egress policy's judgement of one hop (`enforceEgressForUrl(url, …,
/// 'fetch')` under the `artifacts` subject): `EgressDeniedError`'s message.
/// `addresses` are the ones the hop connects to (see [`HopCheck`]).
fn egress_check(
    judge: Option<&PolicyJudge>,
    ctx: &octipus_tools::ToolContext,
    hop: &str,
    addresses: Option<&[std::net::IpAddr]>,
) -> Result<(), String> {
    let Some(judge) = judge else {
        return Ok(());
    };
    let Some(target) = url::Url::parse(hop).ok().and_then(|u| {
        let scheme = match u.scheme() {
            "http" => "http",
            "https" => "https",
            _ => return None,
        };
        Some(EgressTarget {
            host: u.host_str()?.to_owned(),
            port: u32::from(u.port_or_known_default()?),
            scheme,
        })
    }) else {
        return Ok(());
    };
    // `None` is the name-only precheck before the lookup (see [`HopCheck`]).
    let denial = match addresses {
        None => judge.refuses_hop(ctx, &target, None),
        Some(a) => {
            let addresses: Option<Vec<String>> =
                (!a.is_empty()).then(|| a.iter().map(ToString::to_string).collect());
            judge.refuses_resolved(ctx, &target, addresses.as_deref())
        }
    };
    let Some(denial) = denial else {
        return Ok(());
    };
    let (host, port, scheme) = (denial.host.as_str(), target.port, target.scheme);
    tracing::warn!(
        host,
        port,
        scheme,
        tool = "artifacts",
        rule = denial.rule,
        "Egress refused by policy"
    );
    judge.report(ctx, "artifacts", host, port, scheme, &denial.rule);
    Err(format!(
        "Network access to {host}:{port} ({scheme}) is denied by the operator's egress policy for tool artifacts — {}. Do not retry this host; use an allowed source or ask the user.",
        denial.rule
    ))
}

/// `String(value)` of a config value (`undefined` for a missing one).
fn js_string_of(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => js::number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(other) => other.to_string(),
    }
}

/// `POST /api/artifacts/{id}/refresh`.
pub(crate) async fn refresh(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            s.assert_write()?;
            let policy =
                s.sp.setting("security.egressPolicy")
                    .cloned()
                    .map(serde_json::from_value::<EgressPolicy>)
                    .transpose()
                    .map_err(fail)?
                    .unwrap_or_default();
            let judge = PolicyJudge::active(policy, "artifacts", "fetch", Some(s.db().clone()));
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT id::text FROM artifact_data_sources WHERE artifact_id = $1::uuid",
            )
            .bind(&a.id)
            .fetch_all(s.db())
            .await?;
            // `Promise.all`: every source refreshes even when one throws;
            // the first failure then answers.
            let mut results = vec![];
            for source in &ids {
                results.push(refresh_source(&state, s.db(), judge.as_ref(), source).await);
            }
            let results = results.into_iter().collect::<Out<Vec<_>>>()?;
            ok(json!({ "refreshed": ids.len(), "results": results }))
        }
        .await,
    )
}

// ── agent refresh ────────────────────────────────────────────────────────

fn not_owner(message: &str) -> Refusal {
    Refusal::Reply(Reply::status(
        StatusCode::FORBIDDEN,
        json!({ "error": message, "code": "not_owner" }),
    ))
}

/// `toView` of the artifact's `artifact_agent_refresh` row, or `null`.
async fn refresh_view(db: &PgPool, artifact_id: &str) -> Out<Value> {
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('instruction', instruction, 'instructionSetBy', instruction_set_by,
           'intervalMinutes', interval_minutes, 'nextRunAt', {}, 'scheduleDisabledReason', schedule_disabled_reason,
           'running', run_started_at IS NOT NULL AND now() - run_started_at < make_interval(secs => {CLAIM_STALE_SECONDS}),
           'runStartedAt', {}, 'lastAttemptAt', {}, 'lastOutcome', last_outcome, 'lastError', last_error,
           'lastSuccessAt', {}, 'consecutiveFailures', consecutive_failures)::text
         FROM artifact_agent_refresh WHERE artifact_id = $1::uuid LIMIT 1",
        iso("next_run_at"),
        iso("run_started_at"),
        iso("last_attempt_at"),
        iso("last_success_at")
    )))
    .bind(artifact_id)
    .fetch_optional(db)
    .await?;
    row.map_or(Ok(Value::Null), |r| parse(&r))
}

/// `GET /api/artifacts/{id}/agent-refresh`.
pub(crate) async fn agent_refresh(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            if a.created_by_user_id != s.user {
                return Err(not_owner(NOT_OWNER_SEE));
            }
            ok(json!({ "refresh": refresh_view(s.db(), &a.id).await? }))
        }
        .await,
    )
}

/// `PUT /api/artifacts/{id}/agent-refresh`.
pub(crate) async fn set_agent_refresh(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(&bytes, &["instruction", "intervalMinutes"])?;
        let instruction = string(&b, "instruction", (0, usize::MAX), false)?;
        // `t.Optional(t.Union([t.Number(), t.Null()]))`: absent, null or a number.
        let interval: Option<Option<f64>> = match b.get("intervalMinutes") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::Number(n)) => Some(n.as_f64()),
            Some(_) => return Err(Refusal::Fail(Failure::Validation("body".into()))),
        };
        let s = Store::open(&state, &p).await?;
        let a = s.require(&id).await?;
        s.assert_write()?;
        if a.created_by_user_id != s.user {
            return Err(not_owner(NOT_OWNER_SEE));
        }
        if s.space.is_some() {
            return Err(bad_request(json!({
                "error": "agent refresh runs as your personal agent, so it is not available on an artifact in a shared space",
                "code": "refresh_unavailable",
            })));
        }
        if let Some(Some(n)) = interval
            && (n.fract() != 0.0 || !(MIN_INTERVAL..=MAX_INTERVAL).contains(&n))
        {
            return Err(bad_request(json!({
                "error": "intervalMinutes must be a whole number from 60 to 10080, or null for manual refresh only"
            })));
        }
        if let Some(raw) = instruction {
            let text = js_trim(raw);
            if text.is_empty() || js::utf16_len(text) > MAX_INSTRUCTION_CHARS {
                return Err(bad_request(
                    json!({ "error": "instruction must be 1-4000 characters" }),
                ));
            }
            sqlx::query(
                "INSERT INTO artifact_agent_refresh (artifact_id, owner_user_id, instruction, instruction_set_by, created_at, updated_at)
                 VALUES ($1::uuid, $2::uuid, $3, 'owner', now(), now())
                 ON CONFLICT (artifact_id) DO UPDATE SET instruction = $3, instruction_set_by = 'owner', updated_at = now()",
            )
            .bind(&a.id)
            .bind(&s.user)
            .bind(text)
            .execute(s.db())
            .await?;
        }
        let existing: Option<(Option<i32>, Option<String>)> = sqlx::query_as(
            "SELECT interval_minutes, schedule_chain FROM artifact_agent_refresh WHERE artifact_id = $1::uuid",
        )
        .bind(&a.id)
        .fetch_optional(s.db())
        .await?;
        match (existing, interval) {
            (None, Some(Some(_))) => {
                return Err(bad_request(json!({ "error": "set a refresh instruction first" })));
            }
            (Some(row), Some(next)) => set_schedule(s.db(), &a.id, row, next).await?,
            _ => {}
        }
        ok(json!({ "refresh": refresh_view(s.db(), &a.id).await? }))
    }
    .await)
}

/// `setAgentRefreshSchedule`: on every `interval` minutes (a new chain and
/// its first queued run one interval from now) or off; the interval it
/// already runs at changes nothing.
async fn set_schedule(
    db: &PgPool,
    artifact_id: &str,
    (current, chain): (Option<i32>, Option<String>),
    interval: Option<f64>,
) -> Out<()> {
    let Some(minutes) = interval else {
        if current.is_some() || chain.is_some() {
            sqlx::query(
                "UPDATE artifact_agent_refresh SET interval_minutes = NULL, schedule_chain = NULL, next_run_at = NULL,
                   schedule_set_at = NULL, schedule_disabled_reason = NULL, consecutive_failures = 0, updated_at = now()
                 WHERE artifact_id = $1::uuid",
            )
            .bind(artifact_id)
            .execute(db)
            .await?;
        }
        return Ok(());
    };
    // Checked whole and in range above.
    #[allow(clippy::cast_possible_truncation)]
    let minutes = minutes as i32;
    if current == Some(minutes) && chain.is_some() {
        return Ok(());
    }
    let chain = generate_token::<16>().map_err(fail)?;
    let delay_ms = i64::from(minutes) * 60_000;
    sqlx::query(
        "UPDATE artifact_agent_refresh SET interval_minutes = $2, schedule_chain = $3,
           next_run_at = now() + make_interval(mins => $2), schedule_set_at = now(),
           schedule_disabled_reason = NULL, consecutive_failures = 0, updated_at = now()
         WHERE artifact_id = $1::uuid",
    )
    .bind(artifact_id)
    .bind(minutes)
    .bind(&chain)
    .execute(db)
    .await?;
    schedule(
        db,
        &format!("artifact:{artifact_id}"),
        AGENT_REFRESH_TASK,
        json!({ "artifactId": artifact_id, "chain": chain }),
        &ScheduleOptions {
            max_attempts: Some(1),
            delay_ms: delay_ms.max(1),
            ..ScheduleOptions::default()
        },
    )
    .await
    .map_err(fail)?;
    Ok(())
}

/// `POST /api/artifacts/{id}/agent-refresh/run`.
pub(crate) async fn run_agent_refresh(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            s.assert_write()?;
            if a.created_by_user_id != s.user {
                return Err(not_owner(
                    "only the artifact's owner can refresh it with an agent",
                ));
            }
            let has_row: Option<i32> = sqlx::query_scalar(
                "SELECT 1 FROM artifact_agent_refresh WHERE artifact_id = $1::uuid",
            )
            .bind(&a.id)
            .fetch_optional(s.db())
            .await?;
            // ponytail: past this check Node claims the run and starts the
            // owner's agent; the runner lands with 3j-3b-6c, until then the
            // route refuses with the same code.
            let error = if has_row.is_none() {
                "This artifact has no refresh instruction"
            } else {
                "Agent refresh runs are not available on this server yet"
            };
            Err(bad_request(
                json!({ "error": error, "code": "refresh_unavailable" }),
            ))
        }
        .await,
    )
}

// ── share links ──────────────────────────────────────────────────────────

/// `POST /api/artifacts/{id}/share-links`.
pub(crate) async fn create_share_link(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["ttlSeconds", "scope"])?;
            let ttl = number(&b, "ttlSeconds")?.unwrap_or(3600.0);
            let scope = record(&b, "scope")?;
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            s.assert_write()?;
            let minted =
                octipus_artifacts::share_link::mint_share_link(s.db(), &a.id, &s.user, ttl, scope)
                    .await
                    .map_err(fail)?;
            Ok(Reply::status(
                StatusCode::CREATED,
                json!({ "id": minted.id, "token": minted.token, "expiresAt": minted.expires_at }),
            ))
        }
        .await,
    )
}

/// `GET /api/artifacts/{id}/share-links`.
pub(crate) async fn share_links(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            let links = list_share_links(s.db(), &a.id).await.map_err(fail)?;
            ok(json!({ "links": serde_json::to_value(links).map_err(fail)? }))
        }
        .await,
    )
}

/// `DELETE /api/artifacts/{id}/share-links/{linkId}`.
pub(crate) async fn delete_share_link(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, link)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let s = Store::open(&state, &p).await?;
            let a = s.require(&id).await?;
            s.assert_write()?;
            let links = list_share_links(s.db(), &a.id).await.map_err(fail)?;
            if !links.iter().any(|l| l.id == link) {
                return Err(not_found("share link not found"));
            }
            if let Some(artifact) = revoke_share_link(s.db(), &link).await.map_err(fail)? {
                revoke_viewers(&state, &artifact, "Share link revoked");
            }
            ok(json!({ "ok": true }))
        }
        .await,
    )
}

// ── RSS export ───────────────────────────────────────────────────────────

/// `GET /api/artifacts/{id}/feed.rss`: the items of every rss source's
/// latest snapshot, deduplicated by link.
pub(crate) async fn feed(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Response, Failure> {
    let out: Out<Response> = async {
        let s = Store::open(&state, &p).await?;
        let a = s.require(&id).await?;
        let payloads: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT (SELECT n.payload_json::text FROM artifact_data_snapshots n WHERE n.source_id = s.id
                     ORDER BY n.captured_at DESC LIMIT 1)
             FROM artifact_data_sources s WHERE s.artifact_id = $1::uuid AND s.kind = 'rss'",
        )
        .bind(&a.id)
        .fetch_all(s.db())
        .await?;
        let mut seen = std::collections::HashSet::new();
        let mut items = vec![];
        for payload in payloads.into_iter().flatten() {
            let payload = parse(&payload)?;
            for it in payload.get("items").and_then(Value::as_array).into_iter().flatten() {
                // ponytail: an item that is not `{ title, link, … }` strings is
                // skipped; Node would print `undefined` for it.
                let Ok(item) =
                    serde_json::from_value::<octipus_artifacts::render::RssItem>(it.clone())
                else {
                    continue;
                };
                if seen.insert(item.link.clone()) {
                    items.push(item);
                }
            }
        }
        let xml = octipus_artifacts::render::render_rss_feed(
            &a.title,
            &format!("artifact:{}", a.id),
            &items,
        );
        Ok(([(CONTENT_TYPE, "application/rss+xml; charset=utf-8")], xml).into_response())
    }
    .await;
    match out {
        Ok(r) => Ok(r),
        Err(e) => done(Err(e)).map(IntoResponse::into_response),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_egress_precheck_defers_address_rules_to_the_pinned_answer() {
        let policy = serde_json::from_value(json!({
            "default": "deny",
            "rules": [{"action": "allow", "cidr": "192.0.2.0/24"}]
        }))
        .unwrap();
        let judge = PolicyJudge::active(policy, "artifacts", "fetch", None)
            .unwrap()
            .with_resolver(Box::new(|_| {
                panic!("guarded fetch already resolved this hop")
            }));
        let ctx = octipus_tools::ToolContext::default();
        let url = "https://source.invalid/feed";
        assert_eq!(egress_check(Some(&judge), &ctx, url, None), Ok(()));
        let allowed = ["192.0.2.4".parse().unwrap()];
        assert_eq!(
            egress_check(Some(&judge), &ctx, url, Some(&allowed)),
            Ok(())
        );
        let refused = ["198.51.100.4".parse().unwrap()];
        let mixed = [allowed[0], refused[0]];
        for addresses in [&refused[..], &mixed[..], &[]] {
            let err = egress_check(Some(&judge), &ctx, url, Some(addresses)).unwrap_err();
            assert!(err.contains("source.invalid:443"), "{err}");
        }
    }

    fn response(status: u16, content_type: Option<&str>, body: &[u8]) -> reqwest::Response {
        let mut builder = axum::http::Response::builder().status(status);
        if let Some(content_type) = content_type {
            builder = builder.header(CONTENT_TYPE, content_type);
        }
        builder.body(body.to_vec()).unwrap().into()
    }

    #[tokio::test]
    async fn http_source_json_paths_preserve_values_and_missing_paths() {
        let body = b"\xef\xbb\xbf{\"rows\":[{\"zero\":0,\"flag\":false,\"nil\":null}]}";
        for (path, expected) in [
            ("rows.0.zero", json!(0)),
            ("rows.0.flag", json!(false)),
            ("rows.0.nil", Value::Null),
            ("rows.1.zero", Value::Null),
            ("rows.0.missing", Value::Null),
            ("rows.0.zero.child", Value::Null),
        ] {
            let res = response(200, Some("application/json; charset=utf-8"), body);
            assert_eq!(
                decode_http_source(res, &json!({"jsonpath": path})).await,
                Ok(expected),
                "{path}"
            );
        }
        for cfg in [
            json!({}),
            json!({"jsonpath": ""}),
            json!({"jsonpath": null}),
        ] {
            let res = response(200, Some("application/json"), body);
            assert_eq!(
                decode_http_source(res, &cfg).await,
                Ok(json!({"rows": [{"zero": 0, "flag": false, "nil": null}]}))
            );
        }
    }

    #[tokio::test]
    async fn http_source_content_type_and_errors_match_fetch_contract() {
        for content_type in [None, Some("text/plain"), Some("application/problem+json")] {
            let res = response(200, content_type, b"{\"value\":1}");
            assert_eq!(
                decode_http_source(res, &json!({})).await,
                Ok(json!("{\"value\":1}"))
            );
        }
        let res = response(200, Some("text/plain"), b"\xef\xbb\xbfa\xffb");
        assert_eq!(
            decode_http_source(res, &json!({})).await,
            Ok(json!("a\u{fffd}b"))
        );
        let res = response(200, Some("text/plain"), b"{\"value\":1}");
        assert_eq!(
            decode_http_source(res, &json!({"jsonpath": "value"})).await,
            Ok(Value::Null)
        );
        for body in [b"".as_slice(), b"{bad", b"{\"value\":1} trailing"] {
            let res = response(200, Some("application/json"), body);
            assert!(decode_http_source(res, &json!({})).await.is_err());
        }
        let res = response(503, Some("application/json"), b"not JSON");
        assert_eq!(
            decode_http_source(res, &json!({})).await,
            Err("http 503: Service Unavailable".into())
        );
        let res = response(204, None, b"");
        assert_eq!(decode_http_source(res, &json!({})).await, Ok(json!("")));
    }

    #[tokio::test]
    async fn benchmark_isolated_http_source_decoding() {
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            let res = response(
                200,
                Some("application/json"),
                b"{\"rows\":[{\"value\":42}]}",
            );
            assert_eq!(
                decode_http_source(res, &json!({"jsonpath": "rows.0.value"})).await,
                Ok(json!(42))
            );
        }
        eprintln!("1000 isolated HTTP source decodes: {:?}", start.elapsed());
    }

    #[test]
    fn refresh_refusals_match_node() {
        let none = json!({});
        assert_eq!(
            dispatch_refusal("rss", None, "s", &none).as_deref(),
            Some("rss source: missing config.url")
        );
        assert_eq!(
            dispatch_refusal("http", None, "s", &json!({ "url": "" })).as_deref(),
            Some("http source: missing config.url")
        );
        assert_eq!(
            dispatch_refusal("mcp", None, "s", &json!({ "server": "a" })).as_deref(),
            Some("mcp source: missing server/tool")
        );
        assert_eq!(
            dispatch_refusal(
                "skill_query",
                None,
                "s",
                &json!({ "skill": "a", "prompt": "b" })
            )
            .as_deref(),
            Some("skill_query refresh not yet enabled (rate limit pending)")
        );
        assert_eq!(
            dispatch_refusal("toolbox", Some(""), "s1", &none).as_deref(),
            Some("toolbox source s1: missing tool_id")
        );
        assert_eq!(
            dispatch_refusal("rss", None, "s", &json!({ "url": "https://x" })),
            None
        );
        assert_eq!(
            space_source_refusal("mcp", true).as_deref(),
            Some(
                "a mcp data source runs as your personal agent, so it is not available on an artifact in a shared space"
            )
        );
        assert_eq!(space_source_refusal("rss", true), None);
    }
}
