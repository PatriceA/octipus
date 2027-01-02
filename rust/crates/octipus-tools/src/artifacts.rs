//! The `artifacts` tool group (`src/tools/artifacts/index.ts`): the agent's
//! way to create, update, inspect, refresh and delete live artifacts and to
//! attach their sources, transforms, widgets and exports.
//!
//! Native: the argument checks, every database read and write (the
//! `ArtifactStore` of `reposFor(context)` in personal scope, the
//! `ArtifactsRepository` methods the handlers call, the agent refresh
//! instruction), versions through [`octipus_artifacts::version_writer`],
//! slug conflicts, the URL builders of `core/artifacts/host.ts` and
//! removing a purged artifact's bundles.
//!
//! Through [`ArtifactsHost`], because they are not native yet: the space
//! role check (`can('write')` of a space member), the toolbox registry, the
//! plugin protection level check, running a source (`refreshSource`), the
//! refresh scheduler, building a version's JS bundle (esbuild in Node), and
//! the events (`announceVersion`, the lifecycle bus, closing viewer
//! connections).
//!
//! Deliberate fixes over Node (docs/plans/octipus-known-issues.md, #10): a
//! database failure answers `Artifact query failed.` where Node throws
//! Drizzle's `Failed query: …` with the SQL and its parameters, and a
//! `source_id` that is not a uuid answers `source not found`.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use octipus_artifacts::repository::{
    ARTIFACT_COLUMNS, Artifact, assert_no_credential_templates, get_version,
};
use octipus_artifacts::slug::{
    SlugConflict, SlugConflictCode, public_slug_conflict, slug_taken_conflict,
};
use octipus_artifacts::version_writer::{WriteVersion, build_failed_warning, write_version};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::permissions::{Level, Permission};
use crate::profiles::is_uuid;
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "artifacts";
/// `AGENT_REFRESH_MAX_INSTRUCTION_CHARS` (src/shared/artifacts.ts).
const MAX_INSTRUCTION_CHARS: usize = 4000;
const NO_WORKSPACE: &str = "Live artifacts need a workspace, and this agent has none (context.workspaceId is unset). Run it from a signed-in session in a workspace.";
const VISIBILITIES: [&str; 4] = ["private", "workspace", "signed", "public"];

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "List + inspect artifacts",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Create / update artifacts and sources",
        default_level: Level::Ask,
        dangerous: false,
    },
];

/// Where the hosted pages live (`getArtifactsHostMode` + `publicLinkBase`),
/// resolved from the settings by the caller.
#[derive(Debug, Clone, Default)]
pub struct ArtifactUrls {
    /// `publicLinkBase()`: no trailing slash, empty when no public URL is set.
    pub public_base: String,
    /// Subdomain mode: `(proto, host)`; `None` is the `/__artifacts__` prefix.
    pub subdomain: Option<(String, String)>,
}

impl ArtifactUrls {
    fn page(&self, slug: &str) -> String {
        let slug = js::encode_uri_component(slug);
        match &self.subdomain {
            Some((proto, host)) => format!("{proto}://{host}/a/{slug}"),
            None => format!("{}/__artifacts__/a/{slug}", self.public_base),
        }
    }

    /// `buildArtifactEmbedUrl`.
    #[must_use]
    pub fn embed(&self, slug: &str) -> String {
        format!("{}/embed", self.page(slug))
    }

    /// `buildArtifactOuterUrl`.
    #[must_use]
    pub fn outer(&self, slug: &str) -> String {
        self.page(slug)
    }

    /// `buildArtifactAppUrl`.
    #[must_use]
    pub fn app(&self, id: &str) -> String {
        format!(
            "{}/artifacts/view?id={}",
            self.public_base,
            js::encode_uri_component(id)
        )
    }

    /// `pickShareableUrl`: only a public artifact has an anonymous link.
    #[must_use]
    pub fn shareable(&self, visibility: &str, slug: &str, id: &str) -> String {
        if visibility == "public" {
            self.outer(slug)
        } else {
            self.app(id)
        }
    }
}

/// What the tool needs from the rest of the install. Every `Err` is the
/// message of what Node's counterpart throws.
pub trait ArtifactsHost: Send + Sync + 'static {
    /// `can('write')` of the member in the space of `ctx` (only asked for a
    /// space turn).
    ///
    /// # Errors
    /// The `SpaceError` message when the role may not write.
    fn space_write(&self, ctx: &ToolContext) -> Result<(), String>;
    /// The toolbox registry (`ensureToolboxLoaded` + `get`): the family of
    /// `tool_id` (`collect`, `transform`, `widget`, `export`), `None` unknown.
    fn toolbox_family(&self, tool_id: &str) -> impl Future<Output = Option<String>> + Send;
    /// `pluginProtectionRefusal(sessionId, server)`.
    fn plugin_protection_refusal(
        &self,
        session_id: &str,
        server: &str,
    ) -> impl Future<Output = Option<String>> + Send;
    /// `refreshSource(id)`: the source's refresh result.
    fn refresh_source(&self, source_id: &str)
    -> impl Future<Output = Result<Value, String>> + Send;
    /// `scheduleArtifactRefresh(id)`; failures are dropped, as in Node.
    fn schedule_refresh(&self, source_id: &str);
    /// `buildAndStoreBundle`: build `source` to the version's `bundle.js`.
    fn build_bundle(
        &self,
        artifact_id: &str,
        version_id: &str,
        source: &str,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// `announceVersion`: gateway and lifecycle events of a new version.
    fn announce_version(&self, artifact_id: &str, version_id: &str);
    /// The lifecycle bus's `artifact:created`.
    fn artifact_created(&self, artifact: &Artifact, user_id: &str, agent_id: &str);
    /// `revokeArtifactViewers(id, reason)`.
    fn revoke_viewers(&self, artifact_id: &str, reason: &str);
}

/// The `artifacts` group on a database pool. Handlers run on the blocking
/// pool (see `middleware::run_handler`) and block on the runtime there.
pub struct Artifacts<H> {
    db: PgPool,
    /// `bundlesRoot()`.
    bundles: PathBuf,
    urls: ArtifactUrls,
    host: Arc<H>,
    handlers: Vec<Handler>,
}

impl<H: ArtifactsHost> Artifacts<H> {
    #[must_use]
    pub fn new(db: PgPool, bundles: PathBuf, urls: ArtifactUrls, host: H) -> Self {
        Self {
            db,
            bundles,
            urls,
            host: Arc::new(host),
            handlers: handlers(),
        }
    }
}

const SOURCES_PARAM_DESCRIPTION: &str = concat!(
    "Initial data sources. PREFERRED: pass `{ name, kind: \"toolbox\", tool_id: \"<art_collect_*>\", config: <params>, refresh_seconds? }` — ",
    "discover ids via `artifacts_toolbox__list({ family: \"collect\" })` / `artifacts_toolbox__search` / `artifacts_toolbox__describe`. ",
    "DEPRECATED inline kinds (kept for back-compat, do not author new artifacts with these): ",
    "`http` / `rss` / `tool` / `mcp` / `skill_query` with config matching the legacy shape — see docs/ARTIFACTS.md. ",
    "Example: `[{ \"name\": \"feed\", \"kind\": \"toolbox\", \"tool_id\": \"art_collect_rss\", \"config\": { \"url\": \"https://hnrss.org/frontpage\" } }]`. ",
    "For widgets (table/list/charts/diagrams) and exports (csv/json/markdown), attach AFTER create with `add_artifact_widget` / `add_artifact_export` so you do not have to author HTML by hand."
);

const CREATE_DESCRIPTION: &str = concat!(
    "Create a persistent hosted artifact (dashboard, news feed, RSS reader, table). ",
    "Returns `{ embedUrl, outerUrl, appUrl, shareUrl, visibility, warnings }`. ",
    "`shareUrl` is the link to hand the user: `outerUrl` for `public`, in-app `appUrl` for `workspace` / `private` / `signed`. Signed external sharing requires a share-link token; never hand out a bare signed outerUrl. ",
    "RECOMMENDED FLOW (toolbox-first — no hand-authored HTML): ",
    "(a) `artifacts_toolbox__search` / `artifacts_toolbox__describe` to pick collector + widget + export tool ids; ",
    "(b) call this with `sources: [{ name, kind: \"toolbox\", tool_id, config }]` and leave `html_template` empty; ",
    "(c) after create, call `add_artifact_transform` / `add_artifact_widget` / `add_artifact_export` to fill in the page — widgets without a template render via the default CSS grid; ",
    "(d) call `artifacts_toolbox__validate` BEFORE add_* calls to fail fast on bad wiring. ",
    "IMPORTANT: ",
    "(1) If you DO pass `html_template` with `{{data.<name>.…}}` placeholders, every `<name>` MUST exist in `sources[]` or in a transform attached later. ",
    "(2) Default `visibility` is `workspace`, which means the public URL returns 404 to anyone not signed in. Pass `visibility: \"public\"` for a shareable link or `\"signed\"` for share-token only. ",
    "(3) After create, the page only auto-refreshes when at least one viewer has loaded it recently — open the `outerUrl` to confirm the first render. ",
    "(4) Interactive pages work: `<script>` blocks and `onclick=\"…\"` handlers in `html_template` are compiled into a CSP-pinned bundle served with the page. Third-party/CDN `<script src>` is not allowed — inline the code. ",
    "(5) If you author `html_template` or `css` BY HAND, call `artifacts_toolbox__design` first — it returns the product palette, type scale and layout rules. Without it hand-authored pages come out looking like a generic default, which is the most common complaint about this feature."
);

const REFRESH_INSTRUCTION_DESCRIPTION: &str = concat!(
    "Optional. The instruction an agent re-runs later to regenerate this page with current information ",
    "(e.g. \"Summarise the five most-discussed Rust releases this week as a table with links\"). ",
    "The refresh agent gets ONLY this text (not the current page) and read-only web search, and must reply with a complete ```html page. ",
    "It is stored as \"set by agent\" for the owner to review; it runs only when the owner clicks \"Refresh with agent\" or sets a schedule on the artifact page, as the owner and on their budget. ",
    "Write it self-contained: say what to look up, how to lay the page out, and what to leave out."
);

const UPDATE_DESCRIPTION: &str = concat!(
    "Update an artifact. Body changes (template/css) create a new version. ",
    "For most edits prefer the granular tools — add/remove sources, transforms, widgets, exports — which preserve the existing version and snapshot history. ",
    "Use this tool when you genuinely need a new HTML template version. ",
    "Same template/source coupling applies as `create_live_artifact` — if you reference a new `{{data.<name>.…}}`, attach the source first via `add_artifact_data_source`."
);

const GET_DESCRIPTION: &str = concat!(
    "Read the full pipeline spec of one artifact in the current workspace. ",
    "Pass `slug` (preferred) or `id`. Returns the artifact metadata together with its ",
    "current `sources`, `transforms`, `widgets`, `exports`, and the active version body ",
    "(`html_template`, `css`). Use this BEFORE `artifacts_toolbox__validate` when validating an ",
    "existing artifact — feed the returned arrays back to the validator verbatim. ",
    "Returns `{ error: \"not found\" }` when slug/id does not resolve in the workspace."
);

const SOURCE_CONFIG_DESCRIPTION: &str = concat!(
    "Source params. ",
    "toolbox: whatever the collector takes — call `artifacts_toolbox__describe({ id: tool_id })` for the parameter schema and a worked example. ",
    "http: `{ url, method?, headers? }`. ",
    "rss: `{ url }` (returns `items[]` with title/link/pubDate/summary). ",
    "tool: `{ tool, params? }`. ",
    "mcp: `{ server, tool, params? }`. ",
    "skill_query: `{ skill, prompt }`."
);

/// `createParameterSchema` with `enum`/`items` set where Node sets them (in
/// Node's key order: type, description, enum, items).
fn with(mut schema: Value, prop: &str, key: &str, value: Value) -> Value {
    schema["properties"][prop][key] = value;
    schema
}

#[allow(clippy::too_many_lines)] // one declaration per handler
fn handlers() -> Vec<Handler> {
    let h = |name, description, permission_action, parameters| Handler {
        name,
        description,
        parameters,
        permission_action,
    };
    let s = |params: &[(&str, &str, &str, bool)]| {
        let params: Vec<_> = params
            .iter()
            .map(|(n, t, d, r)| (*n, *t, *d, *r, None))
            .collect();
        parameter_schema(&params)
    };
    let artifact_id = ("artifact_id", "string", "Artifact id", true);
    let create = s(&[
        (
            "slug",
            "string",
            "URL slug (lowercase, digits, dashes, 1-64 chars)",
            true,
        ),
        ("title", "string", "Display title", true),
        ("type", "string", "Artifact type", true),
        (
            "visibility",
            "string",
            "`private` (only creator), `workspace` (default — anonymous URL returns 404), `signed` (requires share token), `public` (anyone with URL).",
            false,
        ),
        (
            "html_template",
            "string",
            "Template body. Use `{{data.<sourceName>.<path>}}` to bind to a data source — every `<sourceName>` referenced must appear in `sources[]`.",
            false,
        ),
        ("css", "string", "Optional CSS", false),
        ("sources", "array", SOURCES_PARAM_DESCRIPTION, false),
        (
            "refresh_instruction",
            "string",
            REFRESH_INSTRUCTION_DESCRIPTION,
            false,
        ),
    ]);
    let create = with(
        create,
        "type",
        "enum",
        json!(["dashboard", "table", "rss", "news", "html"]),
    );
    let create = with(create, "visibility", "enum", json!(VISIBILITIES));
    let create = with(create, "sources", "items", json!({ "type": "object" }));
    let update = s(&[
        ("id", "string", "Artifact id", true),
        ("title", "string", "New title", false),
        (
            "visibility",
            "string",
            "`private` | `workspace` (anonymous URL 404s) | `signed` | `public`",
            false,
        ),
        (
            "html_template",
            "string",
            "New template body. Must reference only `{{data.<name>.…}}` sources that already exist (see list_live_artifacts → sources, or call add_artifact_data_source first).",
            false,
        ),
        ("css", "string", "New CSS", false),
        (
            "change_summary",
            "string",
            "Short description of the change",
            false,
        ),
    ]);
    let update = with(update, "visibility", "enum", json!(VISIBILITIES));
    let add_source = s(&[
        artifact_id,
        (
            "name",
            "string",
            "Source name (unique per artifact). Must match the `{{data.<name>.…}}` placeholders in the artifact template, and `inputName` in any transform that feeds off it.",
            true,
        ),
        (
            "kind",
            "string",
            "Source kind. Prefer `toolbox` and set `tool_id`.",
            true,
        ),
        (
            "tool_id",
            "string",
            "Required when `kind = \"toolbox\"`. Registered collector id, e.g. `art_collect_http_json`, `art_collect_rss`, `art_collect_html_scrape`. Discover via `artifacts_toolbox__list({ family: \"collect\" })`.",
            false,
        ),
        ("config", "object", SOURCE_CONFIG_DESCRIPTION, false),
        (
            "refresh_seconds",
            "number",
            "Refresh interval in seconds (default 300, minimum 30). Refresh only runs while the artifact has recent viewers.",
            false,
        ),
    ]);
    let add_source = with(
        add_source,
        "kind",
        "enum",
        json!(["toolbox", "tool", "http", "rss", "mcp", "skill_query"]),
    );
    vec![
        h("create_live_artifact", CREATE_DESCRIPTION, "write", create),
        h("update_live_artifact", UPDATE_DESCRIPTION, "write", update),
        h(
            "add_artifact_data_source",
            "Attach a data source to an artifact. The `name` you pick is what templates and transforms bind to (`{{data.<name>.…}}` / `inputName: \"<name>\"`). PREFERRED: `kind: \"toolbox\"` + `tool_id` — discover ids via `artifacts_toolbox__list({ family: \"collect\" })` / `artifacts_toolbox__search` / `artifacts_toolbox__describe`. Legacy inline kinds (`http`/`rss`/`tool`/`mcp`/`skill_query`) still work for back-compat but should not be used for new sources.",
            "write",
            add_source,
        ),
        h(
            "remove_artifact_data_source",
            "Detach a data source.",
            "write",
            s(&[artifact_id, ("source_id", "string", "Source id", true)]),
        ),
        h(
            "delete_live_artifact",
            "Soft-delete an artifact (cleanup task purges after 30d). Pass purge_now=true to drop it immediately.",
            "write",
            s(&[
                ("id", "string", "Artifact id", true),
                (
                    "purge_now",
                    "boolean",
                    "Skip soft-delete and remove immediately",
                    false,
                ),
            ]),
        ),
        h(
            "list_live_artifacts",
            "List all live artifacts in the current workspace.",
            "read",
            s(&[]),
        ),
        h(
            "get_live_artifact",
            GET_DESCRIPTION,
            "read",
            s(&[
                (
                    "slug",
                    "string",
                    "Artifact slug (preferred — stable, user-facing)",
                    false,
                ),
                ("id", "string", "Artifact UUID (alternative to slug)", false),
            ]),
        ),
        h(
            "refresh_live_artifact",
            "Force-refresh all sources of an artifact.",
            "write",
            s(&[("id", "string", "Artifact id", true)]),
        ),
        h(
            "add_artifact_transform",
            "Attach a toolbox transform to an artifact. The transform runs at render time over the named upstream source/transform output. Use artifacts_toolbox__search to find a transform id.",
            "write",
            s(&[
                artifact_id,
                (
                    "name",
                    "string",
                    "Unique transform name (data-bus key). Must be a valid identifier.",
                    true,
                ),
                (
                    "tool_id",
                    "string",
                    "Toolbox transform id, e.g. `art_transform_group_count`.",
                    true,
                ),
                (
                    "input_name",
                    "string",
                    "Upstream source or transform name to feed in.",
                    true,
                ),
                ("params", "object", "Transform-specific parameters.", false),
                (
                    "position",
                    "number",
                    "Lower runs earlier. Default 0.",
                    false,
                ),
            ]),
        ),
        h(
            "remove_artifact_transform",
            "Detach a transform by name.",
            "write",
            s(&[
                artifact_id,
                ("name", "string", "Transform name to remove", true),
            ]),
        ),
        h(
            "add_artifact_widget",
            "Attach a toolbox widget instance. The widget renders into a `<x-widget id=\"<slot>\"/>` placeholder in the template, or into the default CSS-grid layout when no template is set. `bind` maps widget param names to data-bus paths like `\"issues.items\"`.",
            "write",
            s(&[
                artifact_id,
                (
                    "slot",
                    "string",
                    "Unique slot id (matches `<x-widget id=\"...\"/>`). Pattern [a-zA-Z0-9_-]+.",
                    true,
                ),
                (
                    "tool_id",
                    "string",
                    "Toolbox widget id, e.g. `art_widget_table`.",
                    true,
                ),
                (
                    "bind",
                    "object",
                    "Map of widget-param-name → data-bus path, e.g. `{ rows: \"issues.items\" }`.",
                    false,
                ),
                (
                    "params",
                    "object",
                    "Static widget params merged with resolved binds. Set `span` (1-4) to influence the default layout column span.",
                    false,
                ),
                (
                    "position",
                    "number",
                    "Order in the default layout. Default 0.",
                    false,
                ),
            ]),
        ),
        h(
            "remove_artifact_widget",
            "Detach a widget by slot.",
            "write",
            s(&[
                artifact_id,
                ("slot", "string", "Widget slot to remove", true),
            ]),
        ),
        h(
            "add_artifact_export",
            "Register a download exporter on an artifact. Exposes `GET /a/:slug/export/<export_id>`; data is built fresh from sources + transforms on every request. `bind` maps the exporter's param names to data-bus paths.",
            "write",
            s(&[
                artifact_id,
                (
                    "export_id",
                    "string",
                    "Public id used in the URL. Pattern [a-zA-Z0-9_-]+.",
                    true,
                ),
                (
                    "tool_id",
                    "string",
                    "Toolbox export id, e.g. `art_export_csv`.",
                    true,
                ),
                (
                    "bind",
                    "object",
                    "Map of export-param-name → data-bus path, e.g. `{ rows: \"issues.items\" }`.",
                    false,
                ),
                (
                    "params",
                    "object",
                    "Static params merged with resolved binds (filename, columns, etc).",
                    false,
                ),
            ]),
        ),
        h(
            "remove_artifact_export",
            "Remove a registered export by public id.",
            "write",
            s(&[
                artifact_id,
                ("export_id", "string", "Public export id", true),
            ]),
        ),
    ]
}

fn db_failure(e: &sqlx::Error) -> ToolError {
    tracing::warn!(error = %e, "artifacts: query failed");
    ToolError::Failed("Artifact query failed.".into())
}

fn lib_failure(e: octipus_artifacts::Error) -> ToolError {
    match e {
        octipus_artifacts::Error::Db(e) => db_failure(&e),
        other => ToolError::Failed(other.to_string()),
    }
}

/// JavaScript's `String(v)` for the primitives a handler interpolates
/// (`None` is `undefined`).
// ponytail: objects/arrays stringify as JSON, not "[object Object]"; add when a caller sends them.
fn js_str(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "null".into(),
        Some(other) => js::stringify(other),
    }
}

/// A value as node-postgres binds it: `JSON.stringify` text, read back with
/// `#>> '{}'` for a text or integer column (`null`: SQL NULL).
fn param(v: &Value) -> String {
    js::stringify(v)
}

/// `x ?? fallback` for an argument.
fn or<'a>(v: Option<&'a Value>, fallback: &'a Value) -> &'a Value {
    v.filter(|v| !v.is_null()).unwrap_or(fallback)
}

/// `typeof x === 'string' ? x.trim() : ''`.
fn trimmed(v: Option<&Value>) -> String {
    v.and_then(Value::as_str)
        .map(js::trim)
        .unwrap_or_default()
        .to_owned()
}

#[allow(clippy::expect_used)] // fixed pattern, compiled by the tests
static DATA_REF_RE: LazyLock<regress::Regex> = LazyLock::new(|| {
    regress::Regex::new(r"\{\{\s*data\.([a-zA-Z_][a-zA-Z0-9_]*)").expect("data reference pattern")
});

/// `diffTemplateAndSources`: `{{data.X}}` names without a source, and
/// sources the template never names.
fn diff_template_and_sources(template: &str, names: &[String]) -> (Vec<String>, Vec<String>) {
    let mut refs: Vec<String> = Vec::new();
    for m in DATA_REF_RE.find_iter(template) {
        if let Some(r) = m.group(1) {
            let name = &template[r];
            if !refs.iter().any(|x| x == name) {
                refs.push(name.to_owned());
            }
        }
    }
    let missing = refs
        .iter()
        .filter(|r| !names.contains(r))
        .cloned()
        .collect();
    let unused = names
        .iter()
        .filter(|n| !refs.contains(n))
        .cloned()
        .collect();
    (missing, unused)
}

/// `spaceSourceRefusal` (src/core/artifacts/refresh.ts).
fn space_source_refusal(kind: &str, in_space: bool) -> Option<String> {
    (in_space && matches!(kind, "tool" | "mcp")).then(|| {
        format!("a {kind} data source runs as your personal agent, so it is not available on an artifact in a shared space")
    })
}

/// `slugConflictResult`: the conflict and what to do next.
fn slug_conflict_result(c: &SlugConflict) -> Value {
    let next = c.suggested_slug.as_ref().map_or_else(
        || "Pick another slug".to_owned(),
        |s| format!("Retry with slug \"{s}\" (free)"),
    );
    let or = if c.code == SlugConflictCode::SlugTaken {
        ", or update the existing artifact (list_live_artifacts finds it)"
    } else {
        ""
    };
    json!({
        "error": format!("{}. {next}{or}.", c.error),
        "code": c.code, "slug": c.slug, "suggested_slug": c.suggested_slug,
    })
}

fn not_found() -> Value {
    json!({ "error": "not found" })
}

/// Row shapes as Drizzle hands them to the handler (times as `Date` JSON).
macro_rules! iso {
    ($col:literal) => {
        concat!(
            "to_char(",
            $col,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')"
        )
    };
}
const SOURCE_ROW: &str = concat!(
    "json_build_object('id', id, 'artifactId', artifact_id, 'name', name, 'kind', kind, 'toolId', tool_id, ",
    "'configJson', config_json, 'refreshSeconds', refresh_seconds, 'lastStatus', last_status, ",
    "'lastError', last_error, 'lastRunAt', ",
    iso!("last_run_at"),
    ")::text"
);
const TRANSFORM_ROW: &str = "json_build_object('id', id, 'name', name, 'toolId', tool_id, \
    'inputName', input_name, 'paramsJson', params_json, 'position', position)::text";
const WIDGET_ROW: &str = "json_build_object('id', id, 'slot', slot, 'toolId', tool_id, \
    'bindJson', bind_json, 'paramsJson', params_json, 'position', position)::text";
const EXPORT_ROW: &str = "json_build_object('id', id, 'exportId', export_id, 'toolId', tool_id, \
    'bindJson', bind_json, 'paramsJson', params_json)::text";

fn parse(row: &str) -> Result<Value, ToolError> {
    serde_json::from_str(row).map_err(|e| ToolError::Failed(e.to_string()))
}

/// `assertNoCredentialTemplates` over a record's strings and JSON.
fn no_credentials(strings: &[&str], json: &Value) -> Result<(), ToolError> {
    assert_no_credential_templates(strings.iter().copied(), Some(json)).map_err(lib_failure)
}

impl<H: ArtifactsHost> Artifacts<H> {
    /// `requireWorkspaceId`: thrown before any write, a definite no-op.
    fn workspace(ctx: &ToolContext) -> Result<&str, ToolError> {
        ctx.workspace_id
            .as_deref()
            .filter(|w| !w.is_empty())
            .ok_or_else(|| ToolError::NotExecuted(NO_WORKSPACE.into()))
    }

    /// The store's workspace: the space's in a space, else the agent's.
    fn store_workspace(ctx: &ToolContext) -> Result<&str, ToolError> {
        match &ctx.space {
            Some(space) if ctx.in_space => Ok(space.workspace_id.as_str()),
            _ => Self::workspace(ctx),
        }
    }

    /// `ArtifactStore.can('write')`: a no-op in personal scope.
    fn can_write(&self, ctx: &ToolContext) -> Result<(), ToolError> {
        if ctx.in_space {
            self.host.space_write(ctx).map_err(ToolError::Failed)?;
        }
        Ok(())
    }

    /// The store's door: `assertPersonalWorkspace` in personal scope.
    async fn enter(&self, ctx: &ToolContext) -> Result<(), ToolError> {
        if ctx.in_space {
            return Ok(());
        }
        let workspace = Self::workspace(ctx)?;
        if !is_uuid(workspace) {
            return Err(ToolError::Failed(format!(
                "Not a workspace id: {workspace}"
            )));
        }
        let kind: Option<String> =
            sqlx::query_scalar("SELECT kind::text FROM workspaces WHERE id = $1::uuid LIMIT 1")
                .bind(workspace)
                .fetch_optional(&self.db)
                .await
                .map_err(|e| db_failure(&e))?;
        if kind.as_deref() == Some("shared") {
            return Err(ToolError::Failed("Personal repositories cannot write into a shared workspace; use contentRepos(principal) with the space principal".into()));
        }
        Ok(())
    }

    /// The `ArtifactStore` filter: live rows of the workspace the caller may
    /// see (`private` is the creator's; a guest sees none). `$1` workspace, `$2` user.
    fn visible(ctx: &ToolContext) -> &'static str {
        if ctx.own_turns_only {
            "FALSE AND workspace_id = $1::uuid AND $2::text IS NOT NULL"
        } else {
            "workspace_id = $1::uuid AND deleted_at IS NULL \
             AND (visibility IN ('workspace', 'signed', 'public') OR created_by_user_id::text = $2)"
        }
    }

    /// `ArtifactStore.findById` / `findBySlug`.
    async fn store_find(
        &self,
        ctx: &ToolContext,
        column: &str,
        value: &str,
    ) -> Result<Option<Artifact>, ToolError> {
        if column == "id" && !is_uuid(value) {
            return Ok(None);
        }
        self.enter(ctx).await?;
        let key = if column == "id" {
            "id = $3::uuid"
        } else {
            "slug = $3"
        };
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE {key} AND {} LIMIT 1",
            Self::visible(ctx)
        )))
        .bind(Self::store_workspace(ctx)?)
        .bind(&ctx.user_id)
        .bind(value)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| db_failure(&e))
    }

    /// `findArtifact`: one artifact of the agent's workspace.
    async fn find(
        &self,
        ctx: &ToolContext,
        id: Option<&Value>,
        write: bool,
    ) -> Result<Option<Artifact>, ToolError> {
        Self::workspace(ctx)?;
        if write {
            self.can_write(ctx)?;
        }
        self.store_find(ctx, "id", &js_str(id)).await
    }

    /// `listSources`: no order, as Node's query.
    async fn sources(&self, artifact_id: &str) -> Result<Vec<Value>, ToolError> {
        self.rows(
            &format!("SELECT {SOURCE_ROW} FROM artifact_data_sources WHERE artifact_id = $1::uuid"),
            artifact_id,
        )
        .await
    }

    async fn rows(&self, sql: &str, artifact_id: &str) -> Result<Vec<Value>, ToolError> {
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql.to_owned()))
            .bind(artifact_id)
            .fetch_all(&self.db)
            .await
            .map_err(|e| db_failure(&e))?
            .iter()
            .map(|r| parse(r))
            .collect()
    }

    /// `artifactsRepository.createSource`.
    #[allow(clippy::too_many_arguments)] // one per column of Node's record
    async fn create_source(
        &self,
        artifact_id: &str,
        name: Option<&Value>,
        kind: Option<&Value>,
        tool_id: Option<&str>,
        config: &Value,
        refresh_seconds: &Value,
        principal: &str,
    ) -> Result<Value, ToolError> {
        let (name_text, kind_text) = (js_str(name), js_str(kind));
        no_credentials(
            &[
                artifact_id,
                &name_text,
                &kind_text,
                tool_id.unwrap_or(""),
                principal,
            ],
            config,
        )?;
        let row: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "INSERT INTO artifact_data_sources (artifact_id, name, kind, tool_id, config_json, refresh_seconds, principal_id)
             VALUES ($1::uuid, $2::jsonb #>> '{{}}', ($3::jsonb #>> '{{}}')::artifact_source_kind, $4,
               $5::jsonb, ($6::jsonb #>> '{{}}')::integer, $7)
             RETURNING {SOURCE_ROW}"
        )))
        .bind(artifact_id)
        .bind(param(name.unwrap_or(&Value::Null)))
        .bind(param(kind.unwrap_or(&Value::Null)))
        .bind(tool_id)
        .bind(param(config))
        .bind(param(refresh_seconds))
        .bind(principal)
        .fetch_one(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        parse(&row)
    }

    /// `sourcePluginRefusal`: a source calling a plugin's server is checked
    /// against the package's `maxProtection` now.
    async fn plugin_refusal(&self, ctx: &ToolContext, config: Option<&Value>) -> Option<String> {
        let server = config?.get("server")?.as_str()?;
        let refusal = self
            .host
            .plugin_protection_refusal(&ctx.session_id, server)
            .await?;
        Some(format!(
            "a data source on {server} is not allowed: {refusal}"
        ))
    }

    /// `writeVersion` with the bundle built by the host.
    async fn write(&self, w: &WriteVersion<'_>) -> Result<(String, Vec<String>), ToolError> {
        let mut written = write_version(&self.db, &self.bundles, w)
            .await
            .map_err(lib_failure)?;
        if let Some(source) = &written.build_source
            && let Err(message) = self
                .host
                .build_bundle(w.artifact_id, &written.version_id, source)
                .await
        {
            written.warnings.push(build_failed_warning(&message));
        }
        Ok((written.version_id, written.warnings))
    }

    #[allow(clippy::too_many_lines)] // Node's handler, step for step
    async fn create(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let slug = js_str(args.get("slug"));
        if !octipus_artifacts::slug::is_valid_slug(&slug) {
            return Ok(json!({ "error": "invalid slug (lowercase/digits/dashes, 1-64 chars)" }));
        }
        let workspace = Self::workspace(ctx)?;
        let instruction = trimmed(args.get("refresh_instruction"));
        if js::utf16_len(&instruction) > MAX_INSTRUCTION_CHARS {
            return Ok(
                json!({ "error": format!("refresh_instruction is longer than {MAX_INSTRUCTION_CHARS} characters") }),
            );
        }
        if !instruction.is_empty() && ctx.in_space {
            return Ok(
                json!({ "error": "refresh_instruction: agent refresh runs as your personal agent, so it is not available on an artifact in a shared space" }),
            );
        }
        // ponytail: a non-array `sources` is none here; Node throws "is not iterable".
        let sources: &[Value] = args
            .get("sources")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        for s in sources {
            if let Some(refusal) = space_source_refusal(&js_str(s.get("kind")), ctx.in_space) {
                return Ok(
                    json!({ "error": format!("source \"{}\": {refusal}", js_str(s.get("name"))) }),
                );
            }
        }
        let visibility = or(args.get("visibility"), &json!("workspace")).clone();
        let visibility_text = js_str(Some(&visibility));
        if visibility_text == "public"
            && let Some(c) = public_slug_conflict(&self.db, workspace, &slug)
                .await
                .map_err(lib_failure)?
        {
            return Ok(slug_conflict_result(&c));
        }

        // `reposFor(context).artifacts.create`: stamped with the workspace and author.
        self.can_write(ctx)?;
        self.enter(ctx).await?;
        let created = sqlx::query_as::<_, Artifact>(sqlx::AssertSqlSafe(format!(
            "INSERT INTO artifacts (slug, created_by_agent_id, title, type, visibility, workspace_id, created_by_user_id)
             VALUES ($1, $2, $3::jsonb #>> '{{}}', ($4::jsonb #>> '{{}}')::artifact_type,
               ($5::jsonb #>> '{{}}')::artifact_visibility, $6::uuid, $7::uuid)
             RETURNING {ARTIFACT_COLUMNS}"
        )))
        .bind(&slug)
        .bind(&ctx.agent_id)
        .bind(param(args.get("title").unwrap_or(&Value::Null)))
        .bind(param(args.get("type").unwrap_or(&Value::Null)))
        .bind(param(&visibility))
        .bind(Self::store_workspace(ctx)?)
        .bind(&ctx.user_id)
        .fetch_one(&self.db)
        .await;
        let a = match created {
            Ok(a) => a,
            // The unique index decides: a create that loses a race gets this too.
            Err(e)
                if e.as_database_error().and_then(|d| d.constraint())
                    == Some("artifacts_workspace_id_slug_uq") =>
            {
                let c =
                    slug_taken_conflict(&self.db, workspace, &slug, visibility_text == "public")
                        .await
                        .map_err(lib_failure)?;
                return Ok(slug_conflict_result(&c));
            }
            Err(e) => return Err(db_failure(&e)),
        };

        let template = or(args.get("html_template"), &json!("")).clone();
        let template_text = js_str(Some(&template));
        let mut warnings: Vec<String> = Vec::new();
        if truthy(Some(&template)) || truthy(args.get("css")) {
            let css = js_str(Some(or(args.get("css"), &json!(""))));
            let (_, w) = self
                .write(&WriteVersion {
                    artifact_id: &a.id,
                    template: &template_text,
                    css: &css,
                    change_summary: "initial",
                    user_id: &ctx.user_id,
                    previous_version_id: None,
                    template_provided: true,
                    script: None,
                })
                .await?;
            warnings.extend(w);
        }

        let mut source_ids = Vec::new();
        for s in sources {
            let name = js_str(s.get("name"));
            let kind = s.get("kind");
            let tool_id = trimmed(s.get("tool_id"));
            let toolbox = kind.and_then(Value::as_str) == Some("toolbox");
            if toolbox {
                if tool_id.is_empty() {
                    return Ok(
                        json!({ "error": format!("source \"{name}\": kind=\"toolbox\" requires tool_id") }),
                    );
                }
                let refusal = match self.host.toolbox_family(&tool_id).await {
                    None => Some(format!(
                        "unknown toolbox tool \"{tool_id}\" — call artifacts_toolbox__search to discover valid ids"
                    )),
                    Some(f) if f != "collect" => {
                        Some(format!("tool \"{tool_id}\" is a {f} tool, not a collector"))
                    }
                    Some(_) => None,
                };
                if let Some(r) = refusal {
                    return Ok(json!({ "error": format!("source \"{name}\": {r}") }));
                }
            } else if !tool_id.is_empty() {
                return Ok(
                    json!({ "error": format!("source \"{name}\": tool_id is only valid with kind=\"toolbox\"") }),
                );
            }
            if let Some(r) = self.plugin_refusal(ctx, s.get("config")).await {
                return Ok(json!({ "error": format!("source \"{name}\": {r}") }));
            }
            let created = self
                .create_source(
                    &a.id,
                    s.get("name"),
                    kind,
                    toolbox.then_some(tool_id.as_str()),
                    or(s.get("config"), &json!({})),
                    or(s.get("refresh_seconds"), &json!(300)),
                    &ctx.user_id,
                )
                .await?;
            let id = js_str(created.get("id"));
            self.host.schedule_refresh(&id);
            source_ids.push(id);
        }

        if !instruction.is_empty() {
            // For the owner to review on the artifact page; this tool cannot set a schedule.
            sqlx::query(
                "INSERT INTO artifact_agent_refresh (artifact_id, owner_user_id, instruction, instruction_set_by, created_at, updated_at)
                 VALUES ($1::uuid, $2::uuid, $3, 'agent', now(), now())
                 ON CONFLICT (artifact_id) DO UPDATE SET instruction = EXCLUDED.instruction,
                   instruction_set_by = EXCLUDED.instruction_set_by, updated_at = EXCLUDED.updated_at",
            )
            .bind(&a.id)
            .bind(&ctx.user_id)
            .bind(&instruction)
            .execute(&self.db)
            .await
            .map_err(|e| db_failure(&e))?;
        }

        if truthy(Some(&template)) {
            let names: Vec<String> = sources.iter().map(|s| js_str(s.get("name"))).collect();
            let (missing, unused) = diff_template_and_sources(&template_text, &names);
            if !missing.is_empty() {
                warnings.push(format!(
                    "Template references {{{{data.{}}}}} but no source(s) with those names were created — the page will render blank. Call add_artifact_data_source for each missing name, or rewrite the template.",
                    missing.join("}}, {{data.")
                ));
            }
            if !unused.is_empty() {
                warnings.push(format!(
                    "Sources [{}] are attached but unused by the template.",
                    unused.join(", ")
                ));
            }
        }
        if matches!(visibility_text.as_str(), "workspace" | "private") {
            warnings.push(format!(
                "visibility is \"{visibility_text}\" — share the in-app appUrl (the outerUrl returns 404 to anonymous viewers). Pass visibility:\"public\" for an anon-shareable link."
            ));
        }

        self.host.artifact_created(&a, &ctx.user_id, &ctx.agent_id);
        Ok(json!({
            "id": a.id,
            "slug": a.slug,
            "visibility": visibility,
            "embedUrl": self.urls.embed(&a.slug),
            "outerUrl": self.urls.outer(&a.slug),
            "appUrl": self.urls.app(&a.id),
            "shareUrl": self.urls.shareable(&visibility_text, &a.slug, &a.id),
            "sourceIds": source_ids,
            "warnings": warnings,
            "message": format!("Artifact \"{}\" created", a.title),
        }))
    }

    async fn update(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(a) = self.find(ctx, args.get("id"), true).await? else {
            return Ok(not_found());
        };
        if args.get("visibility").and_then(Value::as_str) == Some("public")
            && a.visibility != "public"
            && let Some(c) = public_slug_conflict(&self.db, &a.workspace_id, &a.slug)
                .await
                .map_err(lib_failure)?
        {
            let example = c
                .suggested_slug
                .as_ref()
                .map_or_else(String::new, |s| format!(" (e.g. \"{s}\")"));
            return Ok(json!({
                "error": format!("{}. Its slug cannot change: create a public copy under a free slug{example}, or keep this one non-public.", c.error),
                "code": c.code, "slug": c.slug, "suggested_slug": c.suggested_slug,
            }));
        }
        let current_visibility = Value::String(a.visibility.clone());
        let visibility = or(args.get("visibility"), &current_visibility).clone();
        if truthy(args.get("title")) || truthy(args.get("visibility")) {
            let title = or(args.get("title"), &Value::String(a.title.clone())).clone();
            let (title_text, visibility_text) = (js_str(Some(&title)), js_str(Some(&visibility)));
            no_credentials(&[&title_text, &visibility_text], &Value::Null)?;
            // `before`: the live row, so a deleted artifact revokes nothing.
            let before = octipus_artifacts::repository::get_by_id(&self.db, &a.id)
                .await
                .map_err(lib_failure)?;
            sqlx::query(
                "UPDATE artifacts SET title = $1::jsonb #>> '{}', \
                 visibility = ($2::jsonb #>> '{}')::artifact_visibility, updated_at = now() WHERE id = $3::uuid",
            )
            .bind(param(&title))
            .bind(param(&visibility))
            .bind(&a.id)
            .execute(&self.db)
            .await
            .map_err(|e| db_failure(&e))?;
            if before.is_some_and(|b| b.visibility != visibility_text) {
                self.host
                    .revoke_viewers(&a.id, "Artifact visibility changed");
            }
        }
        let mut warnings: Vec<String> = Vec::new();
        // `!== undefined`: a JSON `null` is defined.
        if args.contains_key("html_template") || args.contains_key("css") {
            let prev = match &a.current_version_id {
                Some(v) => get_version(&self.db, v).await.map_err(lib_failure)?,
                None => None,
            };
            let template = match args.get("html_template").filter(|v| !v.is_null()) {
                Some(t) => js_str(Some(t)),
                None => prev
                    .as_ref()
                    .map(|p| p.html_template.clone())
                    .unwrap_or_default(),
            };
            let css = match args.get("css").filter(|v| !v.is_null()) {
                Some(c) => js_str(Some(c)),
                None => prev.as_ref().map(|p| p.css.clone()).unwrap_or_default(),
            };
            let summary = js_str(Some(or(args.get("change_summary"), &json!(""))));
            let (version_id, w) = self
                .write(&WriteVersion {
                    artifact_id: &a.id,
                    template: &template,
                    css: &css,
                    change_summary: &summary,
                    user_id: &ctx.user_id,
                    previous_version_id: prev.as_ref().map(|p| p.id.as_str()),
                    template_provided: args.contains_key("html_template"),
                    script: None,
                })
                .await?;
            warnings.extend(w);
            self.host.announce_version(&a.id, &version_id);
            if !template.is_empty() {
                let names: Vec<String> = self
                    .sources(&a.id)
                    .await?
                    .iter()
                    .map(|s| js_str(s.get("name")))
                    .collect();
                let (missing, _) = diff_template_and_sources(&template, &names);
                if !missing.is_empty() {
                    warnings.push(format!(
                        "Template references {{{{data.{}}}}} but no source with that name exists on this artifact — the page will render blank until you add it.",
                        missing.join("}}, {{data.")
                    ));
                }
            }
        }
        Ok(
            json!({ "id": a.id, "visibility": visibility, "warnings": warnings, "message": "Artifact updated" }),
        )
    }

    async fn add_source(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(a) = self.find(ctx, args.get("artifact_id"), true).await? else {
            return Ok(not_found());
        };
        let kind = args.get("kind");
        let kind_text = js_str(kind);
        if let Some(refusal) = space_source_refusal(&kind_text, ctx.in_space) {
            return Ok(json!({ "error": refusal }));
        }
        let tool_id = trimmed(args.get("tool_id"));
        let toolbox = kind.and_then(Value::as_str) == Some("toolbox");
        if toolbox {
            if tool_id.is_empty() {
                return Ok(
                    json!({ "error": "kind=\"toolbox\" requires tool_id (use artifacts_toolbox__search to find a collector)" }),
                );
            }
            match self.host.toolbox_family(&tool_id).await {
                None => {
                    return Ok(
                        json!({ "error": format!("unknown toolbox tool \"{tool_id}\" — call artifacts_toolbox__search to discover valid ids") }),
                    );
                }
                Some(f) if f != "collect" => {
                    return Ok(
                        json!({ "error": format!("tool \"{tool_id}\" is a {f} tool, not a collector — sources require family=\"collect\"") }),
                    );
                }
                Some(_) => {}
            }
        } else if !tool_id.is_empty() {
            return Ok(
                json!({ "error": format!("tool_id is only valid when kind=\"toolbox\" (got kind=\"{kind_text}\")") }),
            );
        }
        if let Some(r) = self.plugin_refusal(ctx, args.get("config")).await {
            return Ok(json!({ "error": r }));
        }
        let refresh = or(args.get("refresh_seconds"), &json!(300)).clone();
        if refresh.as_f64().is_none_or(|n| n < 30.0) {
            return Ok(json!({ "error": "refresh_seconds must be a number ≥ 30" }));
        }
        let created = self
            .create_source(
                &a.id,
                args.get("name"),
                kind,
                toolbox.then_some(tool_id.as_str()),
                or(args.get("config"), &json!({})),
                &refresh,
                &ctx.user_id,
            )
            .await?;
        self.host.schedule_refresh(&js_str(created.get("id")));
        Ok(json!({
            "id": created["id"], "name": created["name"], "kind": kind.cloned().unwrap_or(Value::Null),
            "toolId": created["toolId"], "message": "Data source attached",
        }))
    }

    async fn remove_source(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(a) = self.find(ctx, args.get("artifact_id"), true).await? else {
            return Ok(not_found());
        };
        // A source id that is not a uuid finds nothing (#10).
        let id = js_str(args.get("source_id"));
        let gone = is_uuid(&id)
            && sqlx::query(
                "DELETE FROM artifact_data_sources WHERE id = $1::uuid AND artifact_id = $2::uuid",
            )
            .bind(&id)
            .bind(&a.id)
            .execute(&self.db)
            .await
            .map_err(|e| db_failure(&e))?
            .rows_affected()
                > 0;
        Ok(if gone {
            json!({ "ok": true, "message": "Data source removed" })
        } else {
            json!({ "error": "source not found" })
        })
    }

    async fn delete(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(a) = self.find(ctx, args.get("id"), true).await? else {
            return Ok(not_found());
        };
        if truthy(args.get("purge_now")) {
            sqlx::query("DELETE FROM artifacts WHERE id = $1::uuid")
                .bind(&a.id)
                .execute(&self.db)
                .await
                .map_err(|e| db_failure(&e))?;
            self.host.revoke_viewers(&a.id, "Artifact deleted");
            // `deleteArtifactBundles`: built JS lives on disk, not in the row.
            match tokio::fs::remove_dir_all(self.bundles.join(&a.id)).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(ToolError::Failed(e.to_string()));
                }
                _ => {}
            }
            return Ok(
                json!({ "id": a.id, "purged": true, "message": format!("Artifact \"{}\" purged", a.title) }),
            );
        }
        sqlx::query("UPDATE artifacts SET deleted_at = now() WHERE id = $1::uuid")
            .bind(&a.id)
            .execute(&self.db)
            .await
            .map_err(|e| db_failure(&e))?;
        self.host.revoke_viewers(&a.id, "Artifact deleted");
        Ok(
            json!({ "id": a.id, "message": format!("Artifact \"{}\" deleted (purged in 30 days)", a.title) }),
        )
    }

    async fn list(&self, ctx: &ToolContext) -> Result<Value, ToolError> {
        Self::workspace(ctx)?;
        self.enter(ctx).await?;
        let items: Vec<Artifact> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE {} ORDER BY updated_at DESC LIMIT 200",
            Self::visible(ctx)
        )))
        .bind(Self::store_workspace(ctx)?)
        .bind(&ctx.user_id)
        .fetch_all(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        let artifacts: Vec<Value> = items
            .iter()
            .map(|a| {
                json!({
                    "id": a.id, "slug": a.slug, "title": a.title, "type": a.kind,
                    "visibility": a.visibility, "url": self.urls.embed(&a.slug),
                    "appUrl": self.urls.app(&a.id),
                    "shareUrl": self.urls.shareable(&a.visibility, &a.slug, &a.id),
                    "updatedAt": a.updated_at,
                })
            })
            .collect();
        Ok(json!({ "artifacts": artifacts }))
    }

    async fn get(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
        let slug = trimmed(args.get("slug"));
        let id = trimmed(args.get("id"));
        if slug.is_empty() && id.is_empty() {
            return Ok(json!({ "error": "slug or id is required" }));
        }
        Self::workspace(ctx)?;
        let found = if id.is_empty() {
            self.store_find(ctx, "slug", &slug).await?
        } else {
            self.store_find(ctx, "id", &id).await?
        };
        let Some(a) = found else {
            return Ok(not_found());
        };
        let version = match &a.current_version_id {
            Some(v) => get_version(&self.db, v).await.map_err(lib_failure)?,
            None => None,
        };
        let sources = self.sources(&a.id).await?;
        let transforms = self
            .rows(&format!("SELECT {TRANSFORM_ROW} FROM artifact_transforms WHERE artifact_id = $1::uuid ORDER BY position, created_at"), &a.id)
            .await?;
        let widgets = self
            .rows(&format!("SELECT {WIDGET_ROW} FROM artifact_widgets WHERE artifact_id = $1::uuid ORDER BY position, created_at"), &a.id)
            .await?;
        let exports = self
            .rows(&format!("SELECT {EXPORT_ROW} FROM artifact_exports WHERE artifact_id = $1::uuid ORDER BY created_at"), &a.id)
            .await?;
        Ok(json!({
            "artifact": {
                "id": a.id, "slug": a.slug, "title": a.title, "type": a.kind,
                "visibility": a.visibility, "workspaceId": a.workspace_id,
                "currentVersionId": a.current_version_id,
                "embedUrl": self.urls.embed(&a.slug), "outerUrl": self.urls.outer(&a.slug),
                "appUrl": self.urls.app(&a.id),
                "shareUrl": self.urls.shareable(&a.visibility, &a.slug, &a.id),
                "createdAt": a.created_at, "updatedAt": a.updated_at,
            },
            "version": version.map(|v| json!({
                "id": v.id, "html_template": v.html_template, "css": v.css,
                "change_summary": v.change_summary, "created_at": v.created_at,
            })),
            "sources": sources.iter().map(|s| json!({
                "id": s["id"], "name": s["name"], "kind": s["kind"], "tool_id": s["toolId"],
                "config": s["configJson"], "refresh_seconds": s["refreshSeconds"],
                "last_status": s["lastStatus"], "last_error": s["lastError"], "last_run_at": s["lastRunAt"],
            })).collect::<Vec<_>>(),
            "transforms": transforms.iter().map(|t| json!({
                "id": t["id"], "name": t["name"], "tool_id": t["toolId"], "input_name": t["inputName"],
                "params": t["paramsJson"], "position": t["position"],
            })).collect::<Vec<_>>(),
            "widgets": widgets.iter().map(|w| json!({
                "id": w["id"], "slot": w["slot"], "tool_id": w["toolId"], "bind": w["bindJson"],
                "params": w["paramsJson"], "position": w["position"],
            })).collect::<Vec<_>>(),
            "exports": exports.iter().map(|e| json!({
                "id": e["id"], "export_id": e["exportId"], "tool_id": e["toolId"],
                "bind": e["bindJson"], "params": e["paramsJson"],
            })).collect::<Vec<_>>(),
        }))
    }

    async fn refresh(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(a) = self.find(ctx, args.get("id"), true).await? else {
            return Ok(not_found());
        };
        let sources = self.sources(&a.id).await?;
        let runs = sources
            .iter()
            .map(|s| js_str(s.get("id")))
            .collect::<Vec<_>>();
        // `Promise.all`: every refresh starts and runs to its end even when a
        // sibling fails; a failure is the answer. `try_join_all` would drop
        // (cancel) the siblings at the first `Err`.
        // ponytail: waits for every refresh before answering where Node answers
        // at the first rejection; spawn the runs if that latency ever matters.
        let results =
            futures_util::future::join_all(runs.iter().map(|id| self.host.refresh_source(id)))
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .map_err(ToolError::Failed)?;
        Ok(json!({ "refreshed": sources.len(), "results": results }))
    }

    /// `createTransform` / `createWidget` / `createExport`: one row with its
    /// JSON columns checked for vault templates.
    async fn insert_child(
        &self,
        sql: &str,
        texts: &[Option<&Value>],
        jsons: &[&Value],
        artifact_id: &str,
    ) -> Result<Value, ToolError> {
        let strings: Vec<String> = texts.iter().map(|t| js_str(*t)).collect();
        let mut all: Vec<&str> = strings.iter().map(String::as_str).collect();
        all.push(artifact_id);
        for j in jsons {
            no_credentials(&all, j)?;
        }
        let mut q =
            sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql.to_owned())).bind(artifact_id);
        for t in texts {
            q = q.bind(param(t.unwrap_or(&Value::Null)));
        }
        for j in jsons {
            q = q.bind(param(j));
        }
        let row = q.fetch_one(&self.db).await.map_err(|e| db_failure(&e))?;
        parse(&row)
    }

    async fn add_transform(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(a) = self.find(ctx, args.get("artifact_id"), true).await? else {
            return Ok(not_found());
        };
        let created = self
            .insert_child(
                &format!(
                    "INSERT INTO artifact_transforms (artifact_id, name, tool_id, input_name, params_json, position)
                     VALUES ($1::uuid, $2::jsonb #>> '{{}}', $3::jsonb #>> '{{}}', $4::jsonb #>> '{{}}', $5::jsonb,
                       ($6::jsonb #>> '{{}}')::integer) RETURNING {TRANSFORM_ROW}"
                ),
                &[args.get("name"), args.get("tool_id"), args.get("input_name")],
                &[or(args.get("params"), &json!({})), or(args.get("position"), &json!(0))],
                &a.id,
            )
            .await?;
        Ok(json!({ "id": created["id"], "name": created["name"], "message": "Transform attached" }))
    }

    async fn add_widget(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(a) = self.find(ctx, args.get("artifact_id"), true).await? else {
            return Ok(not_found());
        };
        let created = self
            .insert_child(
                &format!(
                    "INSERT INTO artifact_widgets (artifact_id, slot, tool_id, bind_json, params_json, position)
                     VALUES ($1::uuid, $2::jsonb #>> '{{}}', $3::jsonb #>> '{{}}', $4::jsonb, $5::jsonb,
                       ($6::jsonb #>> '{{}}')::integer) RETURNING {WIDGET_ROW}"
                ),
                &[args.get("slot"), args.get("tool_id")],
                &[
                    or(args.get("bind"), &json!({})),
                    or(args.get("params"), &json!({})),
                    or(args.get("position"), &json!(0)),
                ],
                &a.id,
            )
            .await?;
        Ok(json!({ "id": created["id"], "slot": created["slot"], "message": "Widget attached" }))
    }

    async fn add_export(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(a) = self.find(ctx, args.get("artifact_id"), true).await? else {
            return Ok(not_found());
        };
        let export_id = js_str(args.get("export_id"));
        if export_id.is_empty()
            || !export_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Ok(json!({ "error": "export_id must match [a-zA-Z0-9_-]+" }));
        }
        let created = self
            .insert_child(
                &format!(
                    "INSERT INTO artifact_exports (artifact_id, export_id, tool_id, bind_json, params_json)
                     VALUES ($1::uuid, $2::jsonb #>> '{{}}', $3::jsonb #>> '{{}}', $4::jsonb, $5::jsonb)
                     RETURNING {EXPORT_ROW}"
                ),
                &[args.get("export_id"), args.get("tool_id")],
                &[or(args.get("bind"), &json!({})), or(args.get("params"), &json!({}))],
                &a.id,
            )
            .await?;
        let public = js_str(created.get("exportId"));
        Ok(json!({
            "id": created["id"], "exportId": created["exportId"],
            "downloadUrl": format!("{}/export/{public}", self.urls.outer(&a.slug)),
            "message": "Export registered",
        }))
    }

    /// `deleteTransformByName` / `deleteWidgetBySlot` / `deleteExportByPublicId`.
    async fn remove_child(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        (table, column, arg, message): (&str, &str, &str, &str),
    ) -> Result<Value, ToolError> {
        let Some(a) = self.find(ctx, args.get("artifact_id"), true).await? else {
            return Ok(not_found());
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE artifact_id = $1::uuid AND {column} = $2::jsonb #>> '{{}}'"
        )))
        .bind(&a.id)
        .bind(param(args.get(arg).unwrap_or(&Value::Null)))
        .execute(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        Ok(json!({ "ok": true, "message": message }))
    }

    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        match name {
            "create_live_artifact" => self.create(args, ctx).await,
            "update_live_artifact" => self.update(args, ctx).await,
            "add_artifact_data_source" => self.add_source(args, ctx).await,
            "remove_artifact_data_source" => self.remove_source(args, ctx).await,
            "delete_live_artifact" => self.delete(args, ctx).await,
            "list_live_artifacts" => self.list(ctx).await,
            "get_live_artifact" => self.get(args, ctx).await,
            "refresh_live_artifact" => self.refresh(args, ctx).await,
            "add_artifact_transform" => self.add_transform(args, ctx).await,
            "remove_artifact_transform" => {
                self.remove_child(
                    args,
                    ctx,
                    ("artifact_transforms", "name", "name", "Transform removed"),
                )
                .await
            }
            "add_artifact_widget" => self.add_widget(args, ctx).await,
            "remove_artifact_widget" => {
                self.remove_child(
                    args,
                    ctx,
                    ("artifact_widgets", "slot", "slot", "Widget removed"),
                )
                .await
            }
            "add_artifact_export" => self.add_export(args, ctx).await,
            "remove_artifact_export" => {
                self.remove_child(
                    args,
                    ctx,
                    (
                        "artifact_exports",
                        "export_id",
                        "export_id",
                        "Export removed",
                    ),
                )
                .await
            }
            other => Err(ToolError::Failed(format!("Unknown tool: {other}"))),
        }
    }
}

impl<H: ArtifactsHost> ToolGroup for Artifacts<H> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.run_async(name, args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_diff_keeps_first_appearance_order() {
        let names = ["b".to_owned(), "c".to_owned(), "c".to_owned()];
        let (missing, unused) = diff_template_and_sources(
            "{{ data.a.x }} {{data.b}} {{data.a}} {{\u{a0}data.z_1}}",
            &names,
        );
        assert_eq!(missing, ["a", "z_1"]);
        assert_eq!(unused, ["c", "c"]);
    }

    #[test]
    fn urls_follow_the_host_mode() {
        let prefix = ArtifactUrls {
            public_base: "https://octi.test".into(),
            subdomain: None,
        };
        assert_eq!(
            prefix.embed("a b"),
            "https://octi.test/__artifacts__/a/a%20b/embed"
        );
        assert_eq!(
            prefix.shareable("signed", "s", "i/d"),
            "https://octi.test/artifacts/view?id=i%2Fd"
        );
        let sub = ArtifactUrls {
            public_base: String::new(),
            subdomain: Some(("http".into(), "art.test".into())),
        };
        assert_eq!(sub.shareable("public", "s", "i"), "http://art.test/a/s");
        assert_eq!(sub.app("i"), "/artifacts/view?id=i");
    }
}
