//! Plugin packages of the Rust backend (Node's
//! `src/plugins/packages/service.ts`, docs/PLUGIN-PACKAGES.md): installing
//! from a directory or the bundled plugins, upgrading under Node's rules,
//! uninstalling, settings, secrets, content pinning, the approvals, and the
//! `PluginPackageView` the admin API lists.
//!
//! Not mounted yet: the routes flip in a later item. What runs packages (the
//! MCP bridge, contribution bindings, marketplace revocations) reaches this
//! module through [`HostState`]; the vault through [`PluginVault`].
//!
//! Two runtimes Node runs, this host never does (D14): `in-process` packages
//! with a JavaScript entry install and list, but stay disabled with
//! [`IN_PROCESS_RUST_PROBLEM`]; `~/.octipus/extensions` entries are listed as
//! disabled cards ([`EXTENSION_PROBLEM`]). An `in-process` package whose
//! entry is a `.wasm` component ([`crate::in_process`]) is approved and
//! enabled as in Node, and runs in the registry.

// The error carries Node's problem list and details; it is returned once per admin request.
#![allow(clippy::result_large_err)]

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use std::future::Future;

use std::path::{Path, PathBuf};

use octipus_models::registry::{ModelRegistry, PluginModels};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::declarations::{
    IN_PROCESS_RUST_PROBLEM, SandboxHost, declaration_items, network_status, node_server_problem,
    sandbox_plan,
};
use crate::integrity::{
    CONTENT_MISMATCH_PROBLEM, check_package_tree, hash_package_content, is_content_hash,
};
use crate::manifest::{
    PLUGIN_HOST_SCOPES, PLUGIN_MODEL_CLI_TOOLS_APPROVAL, parse_manifest, runtime_of,
    validate_record_data,
};
use crate::pack::{LISTING_FILE, MANIFEST_FILE, SIGNATURE_FILE};
use crate::signing::package_permissions;
use crate::trust::{
    SignatureCheck, TrustedPublisher, config_revoked_key_ids, shortfall, signature_on_disk,
    status_view, verify,
};

/// The problem shown for a package whose signature file changed since its content was approved.
pub const SIGNATURE_FILE_CHANGED_PROBLEM: &str =
    "octipus-plugin.sig changed since the content was approved; approve its content to run it";
/// The problem of a `~/.octipus/extensions` entry on this host.
pub const EXTENSION_PROBLEM: &str = "An extension in ~/.octipus/extensions is TypeScript the Node server loaded into its own process; this server never loads JavaScript. Rebuild it as a plugin package (runtime \"package\" or \"wasm\") to run it here";
/// `IN_PROCESS_UNAPPROVED_PROBLEM`.
pub const IN_PROCESS_UNAPPROVED_PROBLEM: &str =
    "Not approved to run in the server process (for this content); approve that to load it";

/// `inProcessApproved`: the in-process approval covers the approved content.
#[must_use]
pub fn in_process_approved(row: &PackageRow) -> bool {
    row.content_hash.is_some() && row.in_process_approved_hash == row.content_hash
}

/// The plugins Octipus ships (`SHIPPED_PLUGINS`).
pub const SHIPPED_PLUGINS: [&str; 2] = ["reader", "research"];

/// `PluginValidation`.
#[derive(Debug, Clone, Default)]
pub struct Validation {
    pub name: Option<String>,
    pub version: Option<String>,
    pub content_hash: Option<String>,
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
}

impl Validation {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// The refusal an agent gets for an in-process plugin, at validation and at install.
pub const IN_PROCESS_REFUSAL: &str = "runtime \"in-process\": an agent cannot install a plugin that runs in the server process. Write a sandboxed package instead (leave runtime out, or \"package\"): a server, its tools and their effects.";

/// An argument that names a file of the package, by its look: a path or a script extension.
fn names_a_file(arg: &str) -> bool {
    let scheme = crate::zod::re(r"^[a-z][a-z0-9+.-]*://");
    let ext = crate::zod::re(r"(?i)\.(?:m?js|cjs|ts|mts|py|rb|sh|php|pl|jar|wasm)$");
    !arg.starts_with('-')
        && (arg.contains(['/', '\\']) || ext.is_match(arg))
        && !scheme.is_match(arg)
}

/// Whether `rel` stays inside the package: relative, no `..` segment out of it.
fn inside_package(rel: &str) -> bool {
    !Path::new(rel).is_absolute()
        && !rel
            .replace('\\', "/")
            .split('/')
            .fold((0_i32, false), |(d, out), seg| {
                let d = match seg {
                    ".." => d - 1,
                    "" | "." => d,
                    _ => d + 1,
                };
                (d, out || d < 0)
            })
            .1
}

/// `serverProblems`: the files `server.command` and `server.args` start the package from.
fn server_problems(dir: &Path, server: &Value, warnings: &mut Vec<String>) -> Vec<String> {
    let mut problems = Vec::new();
    let is_file = |rel: &str| std::fs::symlink_metadata(dir.join(rel)).is_ok_and(|m| m.is_file());
    let command = s(server, "command");
    if Path::new(command).is_absolute() {
        warnings.push(format!("server.command: {command} is an absolute path; it ties the package to hosts that have it there"));
    } else if command.contains(['/', '\\']) {
        if !inside_package(command) {
            problems.push(format!(
                "server.command: {command} leads outside the package"
            ));
        } else if !is_file(command) {
            problems.push(format!(
                "server.command: {command} is not a file in the package"
            ));
        }
    } else {
        let on_path = std::env::var_os("PATH").is_some_and(|p| {
            std::env::split_paths(&p).any(|d| {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::metadata(d.join(command))
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        });
        if !on_path {
            warnings.push(format!("server.command: \"{command}\" is not on this host's PATH; the server would not start here"));
        }
    }
    for arg in arr(server, "args").iter().filter_map(Value::as_str) {
        if !names_a_file(arg) {
            continue;
        }
        if !inside_package(arg) {
            problems.push(format!("server.args: {arg} leads outside the package (the server runs from the package directory; reference its own files)"));
        } else if !is_file(arg) {
            problems.push(format!("server.args: {arg} is not a file in the package"));
        }
    }
    problems
}

/// A refusal (`PluginPackageError`).
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct PluginPackageError {
    /// `not_found`, `exists`, `invalid`, `incomplete`, `conflict`, or `internal` (a database or I/O failure).
    pub code: &'static str,
    pub message: String,
    pub problems: Vec<String>,
    /// What a client can act on: `actualHash`, `contributionsHash`, `sourceChange`.
    pub details: Map<String, Value>,
}

impl PluginPackageError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            code,
            problems: vec![message.clone()],
            message,
            details: Map::new(),
        }
    }

    fn with(mut self, problems: Vec<String>, details: Value) -> Self {
        if !problems.is_empty() {
            self.problems = problems;
        }
        if let Value::Object(d) = details {
            self.details = d;
        }
        self
    }
}

impl From<sqlx::Error> for PluginPackageError {
    fn from(e: sqlx::Error) -> Self {
        Self::new("internal", e.to_string())
    }
}

pub(crate) type Res<T> = Result<T, PluginPackageError>;

fn io(e: &std::io::Error) -> PluginPackageError {
    PluginPackageError::new("internal", e.to_string())
}

/// A marketplace revocation in force (`plugin_revocations`).
#[derive(Debug, Clone)]
pub struct Revocation {
    pub reason: String,
    /// ISO time it was first seen.
    pub since: String,
}

/// What runs packages, reported to the service (the bridge, contribution
/// bindings, the marketplace's keys and revocations). Every method has the
/// answer of a host that runs nothing yet.
pub trait HostState: Send + Sync {
    /// The bridge's problem of an enabled package's server (`pluginProblem`).
    fn server_problem(&self, _name: &str) -> Option<String> {
        None
    }
    /// Whether the package's server is connected.
    fn connected(&self, _name: &str) -> bool {
        false
    }
    /// The bound contribution keys (`command:x`, `prompt`, …) and binding problems.
    fn contribution_binding(&self, _name: &str) -> Option<(Vec<String>, Vec<String>)> {
        None
    }
    /// The last run of each contribution key.
    fn last_runs(&self, _name: &str) -> Map<String, Value> {
        Map::new()
    }
    /// The length of the bound prompt section.
    fn bound_prompt_chars(&self, _name: &str) -> Option<usize> {
        None
    }
    /// The marketplace's revocation of this version.
    fn package_revocation(
        &self,
        _name: &str,
        _version: &str,
    ) -> impl Future<Output = Res<Option<Revocation>>> + Send {
        async { Ok(None) }
    }
    /// The marketplace's revocation of a key.
    fn key_revocation(
        &self,
        _key_id: &str,
    ) -> impl Future<Output = Res<Option<Revocation>>> + Send {
        async { Ok(None) }
    }
    /// The keys the marketplace revoked (`revokedKeyIds`).
    fn revoked_key_ids(&self) -> impl Future<Output = Res<Vec<String>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// The marketplace's signing keys as last accepted (`persistedSigningPublishers`).
    fn marketplace_publishers(&self) -> impl Future<Output = Res<Vec<TrustedPublisher>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// After every change: re-sync servers and contributions (`syncPluginServers`).
    fn sync(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
}

/// The host that runs nothing (tests, and until the runner lands).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoHost;
impl HostState for NoHost {}

/// The system rows of the vault a package's secrets live in.
pub trait PluginVault: Send + Sync {
    /// The names of the active system secrets.
    fn system_secret_names(&self) -> impl Future<Output = Res<Vec<String>>> + Send;
    /// `vault.setSystemSecret(name, value, { description, tags })`.
    fn set_system_secret(
        &self,
        name: &str,
        value: &str,
        description: &str,
        tags: &[&str],
    ) -> impl Future<Output = Res<()>> + Send;
    /// Delete every active system row of that name.
    fn delete_system_secret(&self, name: &str) -> impl Future<Output = Res<()>> + Send;
    /// `vault.getSystemSecret(name)`: the value, for the server's environment.
    fn system_secret(&self, name: &str) -> impl Future<Output = Res<Option<String>>> + Send;
}

/// The configuration the service reads (`workspace.rootPath`, `plugins.*`).
#[derive(Debug, Clone)]
pub struct PluginConfig {
    /// `workspace.rootPath`: packages under `plugin-packages/`, data under `plugin-data/`.
    pub workspace_root: PathBuf,
    /// The install's `plugins/` (the bundled plugins), if any.
    pub bundled_root: Option<PathBuf>,
    /// `plugins.requireSignature`.
    pub require_signature: bool,
    /// `plugins.trustedPublishers`.
    pub trusted_publishers: Vec<TrustedPublisher>,
    /// `plugins.revokedKeys`.
    pub revoked_keys: Vec<String>,
    /// `plugins.sandbox` and this host's runner.
    pub sandbox: SandboxHost,
    /// `~/.octipus/extensions`, listed as disabled cards.
    pub extensions_dir: Option<PathBuf>,
}

/// A `plugin_packages` row.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageRow {
    pub name: String,
    pub version: String,
    pub manifest: Value,
    pub enabled: bool,
    pub content_hash: Option<String>,
    pub signed_by: Option<String>,
    pub signature_hash: Option<String>,
    pub in_process_approved_hash: Option<String>,
    pub in_process_approved_by: Option<String>,
    pub in_process_approved_at: Option<String>,
    pub approved_host_scopes: Option<Vec<String>>,
    pub approved_contributions_hash: Option<String>,
    pub origin: Option<Value>,
    pub settings: Map<String, Value>,
    pub installed_by: Option<String>,
    pub installed_at: String,
    pub updated_at: String,
    /// The row's `xmin` when read: `configure` writes only while it is unchanged.
    pub revision: String,
}

const ISO: &str = r#"'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'"#;

fn row_sql(filter: &str) -> String {
    let t = |c: &str| format!("to_char({c} AT TIME ZONE 'UTC', {ISO})");
    format!(
        "SELECT jsonb_build_object('name', name, 'version', version, 'manifest', manifest, 'enabled', enabled,
           'contentHash', content_hash, 'signedBy', signed_by, 'signatureHash', signature_hash,
           'inProcessApprovedHash', in_process_approved_hash, 'inProcessApprovedBy', in_process_approved_by,
           'inProcessApprovedAt', {}, 'approvedHostScopes', approved_host_scopes,
           'approvedContributionsHash', approved_contributions_hash, 'origin', origin, 'settings', settings,
           'installedBy', installed_by, 'installedAt', {}, 'updatedAt', {}, 'revision', xmin::text)::text
         FROM plugin_packages {filter}",
        t("in_process_approved_at"),
        t("installed_at"),
        t("updated_at"),
    )
}

/// What an install may be told (`InstallOptions`, the parts this host has).
#[allow(clippy::struct_excessive_bools)] // Node's option flags, one each
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    pub upgrade: bool,
    pub require_trusted_signature: bool,
    /// Recorded in the audit row (a URL, `bundled:<name>`).
    pub source: Option<String>,
    pub expect_name: Option<String>,
    pub expect_version: Option<String>,
    pub allow_signer_change: bool,
    pub allow_downgrade: bool,
    pub allow_source_change: bool,
    pub keep_store_data: bool,
    /// Provenance; default `{ "source": "directory" }`.
    pub origin: Option<Value>,
    /// `requireRuntime`: the runtime the package must declare.
    pub require_runtime: Option<String>,
    /// `expectListing.contentHash`: what the listing states, compared with the staged copy.
    pub expect_listing_hash: Option<String>,
    /// `expectListing.permissions`: the listing's permissions, compared with those computed.
    pub expect_listing_permissions: Option<Value>,
    /// `trustOnly`: only these publishers' keys count for the signature.
    pub trust_only: Option<Vec<TrustedPublisher>>,
    /// `consent`: the admin's consent from an install preview.
    pub consent: Option<InstallConsent>,
    /// `authoredBy`: the agent that wrote the package, kept in the audit row.
    pub authored_by: Option<Value>,
}

/// `InstallConsent`: checked on the staged copy before anything is claimed;
/// its approvals recorded in the same transaction as the row.
#[derive(Debug, Clone)]
pub struct InstallConsent {
    /// The content hash the admin agreed to.
    pub content_hash: String,
    /// The installed version's content hash when the admin agreed (`Some(None)`: installed without one), `None`: nothing installed.
    pub baseline: Option<Option<String>>,
    /// The base declarations (`declarationItems`) the admin saw, compared with those of the staged copy.
    pub base: Vec<Value>,
}

/// `ConsentApprovals`.
#[derive(Debug, Clone)]
struct Approvals {
    host_scopes: Vec<String>,
    contributions_hash: Option<String>,
    in_process_hash: Option<String>,
}

/// A change `configure` applies in one write.
#[derive(Debug, Clone, Default)]
pub struct Change {
    pub settings: Option<Value>,
    pub enabled: Option<bool>,
    pub approve_content: Option<Value>,
    pub approve_in_process: Option<Value>,
    pub approve_host_scopes: Option<Value>,
    pub approve_contributions: Option<Value>,
}

/// The plugin package service.
pub struct PluginPackages<H, V> {
    db: PgPool,
    cfg: PluginConfig,
    host: H,
    vault: V,
    /// Refused starts already audited (`mismatchesAudited`), keyed `<package>\n…`.
    audited: std::sync::Mutex<BTreeSet<String>>,
}

/// Who the host's own audit rows name (`SYSTEM_USER_ID`).
const SYSTEM_USER_ID: &str = "system";
/// `MAX_MISMATCHES_REMEMBERED`.
const MAX_AUDITED: usize = 1000;

/// What a package's server runs as (`serverFor`): prepared from its row,
/// before the runtime is chosen ([`crate::registry`]).
#[derive(Debug, Clone)]
pub struct ServerSpec {
    pub package: String,
    pub version: String,
    /// `title`, shown as the server's name.
    pub title: String,
    /// `package`, `wasm` (never `in-process`: no server).
    pub runtime: String,
    pub manifest: Value,
    pub dir: PathBuf,
    pub data_dir: PathBuf,
    /// The settings (`settingEnvName`) and the secrets set (by their key).
    pub env: Vec<(String, String)>,
    /// The manifest's `network` hosts.
    pub network: Vec<String>,
    /// Declared and approved host scopes (`grantedHostScopes`).
    pub host_scopes: Vec<String>,
    /// `plugins.sandbox` required, or a marketplace package (`package` runtime).
    pub sandbox_required: bool,
    pub enabled: bool,
    /// The declared tools and their effect, in manifest order.
    pub tools: Vec<(String, String)>,
    /// The manifest's own tool descriptions (what the model is told), trimmed.
    pub descriptions: Map<String, Value>,
    /// `approvedProtectionLevel`.
    pub max_protection: u8,
    /// `modelCliToolsGranted`.
    pub model_cli_tools: bool,
}

fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `compareVersions` (src/utils/semver.ts): MAJOR.MINOR.PATCH numerically,
/// then a release above any of its pre-releases, pre-releases by identifier.
#[must_use]
pub fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let split = |v: &str| {
        let (core, pre) = v
            .split_once('-')
            .map_or((v, None), |(c, p)| (c, Some(p.to_owned())));
        let nums: Vec<u64> = core.split('.').map(|x| x.parse().unwrap_or(0)).collect();
        (nums, pre)
    };
    let ((na, pa), (nb, pb)) = (split(left), split(right));
    for i in 0..3 {
        let o = na.get(i).unwrap_or(&0).cmp(nb.get(i).unwrap_or(&0));
        if o != Ordering::Equal {
            return o;
        }
    }
    match (pa, pb) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => {
            let (xs, ys): (Vec<&str>, Vec<&str>) = (x.split('.').collect(), y.split('.').collect());
            for (p, q) in xs.iter().zip(&ys) {
                let o = match (p.parse::<u64>(), q.parse::<u64>()) {
                    (Ok(m), Ok(n)) => m.cmp(&n),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    _ => p.cmp(q),
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
            xs.len().cmp(&ys.len())
        }
    }
}

/// `sourceClass`: the marketplace, one registry, or `direct`.
#[must_use]
pub fn source_class(origin: Option<&Value>) -> String {
    let source = origin.map(|o| s(o, "source")).unwrap_or_default();
    if source == "marketplace" || source.starts_with("registry:") {
        source.to_owned()
    } else {
        "direct".to_owned()
    }
}

fn describe_source(origin: Option<&Value>) -> String {
    let Some(o) = origin.filter(|o| !o.is_null()) else {
        return "an install made before provenance was recorded".to_owned();
    };
    let source = s(o, "source");
    if source == "marketplace" {
        return "the Octipus marketplace".to_owned();
    }
    source.strip_prefix("registry:").map_or_else(
        || format!("a {source} install"),
        |r| format!("the registry {r}"),
    )
}

/// `defaultMaxProtection`.
fn default_max_protection(m: &Value) -> u8 {
    if !arr(m.get("ui").unwrap_or(&Value::Null), "pages").is_empty() {
        return 1;
    }
    if let Some(level) = m.get("maxProtection").and_then(Value::as_u64) {
        return u8::try_from(level).unwrap_or(1);
    }
    let host: Vec<&str> = arr(m, "host").iter().filter_map(Value::as_str).collect();
    if !arr(m, "network").is_empty()
        || host.contains(&"web:read")
        || host.contains(&"agent:run")
        || host.contains(&"mail:send")
    {
        1
    } else {
        4
    }
}

pub(crate) const EGRESS_HOST_SCOPES: [&str; 6] = [
    "web:read",
    "model:complete",
    "agent:run",
    "mail:send",
    "connections:read",
    "repos:collect",
];

/// `grantedHostScopes`: declared and approved.
fn granted(m: &Value, approved: Option<&[String]>) -> Vec<String> {
    let ok: HashSet<&str> = approved
        .unwrap_or_default()
        .iter()
        .map(String::as_str)
        .collect();
    arr(m, "host")
        .iter()
        .filter_map(Value::as_str)
        .filter(|x| ok.contains(x))
        .map(str::to_owned)
        .collect()
}

/// `effectiveMaxProtection`.
fn effective_max_protection(m: &Value, granted: &[String]) -> u8 {
    if granted
        .iter()
        .any(|x| EGRESS_HOST_SCOPES.contains(&x.as_str()))
    {
        1
    } else {
        default_max_protection(m)
    }
}

/// The highest level an administrator's data approval can give a package, by
/// what it reaches: `network` hosts or not, and its host scopes.
pub(crate) fn approvable_maximum(network: bool, scopes: &[String]) -> u8 {
    let has = |list: &[&str]| scopes.iter().any(|x| list.contains(&x.as_str()));
    if network || has(&["web:read", "model:complete", "agent:run", "mail:send"]) {
        1
    } else if has(&["repos:collect", "connections:read"]) {
        2
    } else {
        4
    }
}

/// `approvedProtectionLevel` with the stored approval.
fn approved_protection_level(row: &PackageRow, approval: Option<&Value>) -> u8 {
    let scopes = granted(&row.manifest, row.approved_host_scopes.as_deref());
    let Some(a) = approval
        .filter(|a| a.get("contentHash").and_then(Value::as_str) == row.content_hash.as_deref())
    else {
        return effective_max_protection(&row.manifest, &scopes);
    };
    let max = approvable_maximum(!arr(&row.manifest, "network").is_empty(), &scopes);
    u8::try_from(a.get("level").and_then(Value::as_u64).unwrap_or(1))
        .unwrap_or(1)
        .min(max)
}

/// `hasContributions`.
pub(crate) fn has_contributions(m: &Value) -> bool {
    ["commands", "schedules", "events", "roles"]
        .iter()
        .any(|k| !arr(m, k).is_empty())
        || m.get("prompt").is_some()
        || m.get("context").is_some()
}

fn declares_trusted_input(m: &Value) -> bool {
    m.get("model").and_then(|x| x.get("trustedInput")) == Some(&Value::Bool(true))
}

/// `canonicalJson` (contributions/approval.ts).
fn canonical_json(v: &Value) -> String {
    match v {
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical_json).collect::<Vec<_>>().join(",")
        ),
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let parts: Vec<String> = keys
                .iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        octipus_models::js::stringify(&Value::from(k.as_str())),
                        canonical_json(&o[*k])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => octipus_models::js::stringify(other),
    }
}

const MAX_PROMPT_CHARS: usize = 8_000;

/// `readPromptFile` then the bytes: the text, checked as at install.
fn read_prompt(dir: &Path, file: &str) -> Result<(Vec<u8>, String), String> {
    let root = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    let path = std::fs::canonicalize(dir.join(file))
        .map_err(|_| format!("prompt: {file} is not in the package"))?;
    if !path.starts_with(&root) || path == root {
        return Err(format!("prompt: {file} leads outside the package"));
    }
    let meta = std::fs::metadata(&path).map_err(|e| e.to_string())?;
    let too_long = || format!("prompt: {file} is longer than {MAX_PROMPT_CHARS} characters");
    if !meta.is_file() {
        return Err(format!("prompt: {file} is not a file"));
    }
    if meta.len() > (MAX_PROMPT_CHARS * 4) as u64 {
        return Err(too_long());
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let text = String::from_utf8(bytes.clone())
        .map_err(|_| format!("prompt: {file} is not UTF-8 text"))?;
    if octipus_models::js::utf16_len(&text) > MAX_PROMPT_CHARS {
        return Err(too_long());
    }
    if octipus_models::js::trim(&text).is_empty() {
        return Err(format!("prompt: {file} is empty"));
    }
    Ok((bytes, text))
}

/// The contributions hash, the prompt text and each role's `(id, prompt text)`.
pub(crate) type Contributions = (Option<String>, Option<String>, Vec<(String, String)>);

/// `readContributions`: the contributions hash, the prompt text and each role's prompt text.
pub(crate) fn read_contributions(m: &Value, dir: &Path) -> Result<Contributions, String> {
    use sha2::{Digest, Sha256};
    if !has_contributions(m) {
        return Ok((None, None, Vec::new()));
    }
    let mut fields = Map::new();
    for f in [
        "commands",
        "schedules",
        "events",
        "prompt",
        "context",
        "roles",
    ] {
        if let Some(v) = m
            .get(f)
            .filter(|v| !v.as_array().is_some_and(Vec::is_empty))
        {
            fields.insert(f.into(), v.clone());
        }
    }
    let mut h = Sha256::new();
    h.update(canonical_json(&Value::Object(fields)).as_bytes());
    h.update(b"\n");
    let mut prompt_text = None;
    if let Some(p) = m.get("prompt") {
        let (bytes, text) = read_prompt(dir, s(p, "file"))?;
        h.update(&bytes);
        prompt_text = Some(text);
    }
    let mut roles = Vec::new();
    for role in arr(m, "roles") {
        let (bytes, text) = read_prompt(dir, s(role, "prompt"))?;
        h.update(format!("\n{}\n", bytes.len()).as_bytes());
        h.update(&bytes);
        roles.push((s(role, "id").to_owned(), text));
    }
    let hex: String = h.finalize().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    Ok((Some(format!("sha256:{hex}")), prompt_text, roles))
}

/// `otherCodeFiles` + `pathImportProblem` (in-process-bundle.ts), for an `entry`.
/// Scripts in `pages` (a `wasm` package's page folder) are allowed: they run in
/// the browser's sandboxed frame, never here.
fn entry_problems(dir: &Path, entry: &str, pages: Option<&str>) -> Vec<String> {
    fn walk(abs: &Path, rel: &str, entry: &str, pages: Option<&str>, out: &mut Vec<String>) {
        let code = crate::zod::re(r"(?i)\.(?:[cm]?[jt]sx?|node|wasm)$");
        let Ok(read) = std::fs::read_dir(abs) else {
            return;
        };
        for item in read.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if item.file_type().is_ok_and(|t| t.is_dir()) {
                if pages != Some(child.as_str()) {
                    walk(&item.path(), &child, entry, pages, out);
                }
            } else if code.is_match(&name) && child != entry {
                out.push(child);
            }
        }
    }
    let mut problems = Vec::new();
    let mut others = Vec::new();
    walk(dir, "", entry, pages, &mut others);
    others.sort();
    if !others.is_empty() {
        let mut shown = others
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if others.len() > 5 {
            let _ = write!(shown, " and {} more", others.len() - 5);
        }
        problems.push(format!(
            "an in-process plugin is one bundled module: the package may hold no code file but its entry {entry} (found {shown}); bundle it into one file (e.g. esbuild --bundle)"
        ));
    }
    let source =
        String::from_utf8_lossy(&std::fs::read(dir.join(entry)).unwrap_or_default()).into_owned();
    let import = crate::zod::re(
        r#"(?:\bfrom\s*|\bimport\s*\(\s*|\bimport\s+|\brequire\s*\(\s*)(['"`])(?:\.{1,2}/|/|file:)"#,
    );
    if let Some(m) = import.find(&source) {
        let line = source[..m.start()].split('\n').count();
        problems.push(format!(
            "entry: {entry} it imports a module by path (line {line}); bundle the plugin into one file (e.g. esbuild --bundle) and import only Node built-ins"
        ));
    }
    problems
}

/// Copy a package tree (regular files and directories only; the tree check refused the rest).
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for item in std::fs::read_dir(from)? {
        let item = item?;
        let kind = std::fs::symlink_metadata(item.path())?.file_type();
        let target = to.join(item.file_name());
        if kind.is_dir() {
            copy_tree(&item.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(item.path(), &target)?;
        } else {
            return Err(std::io::Error::other(format!(
                "The package contains a link or special file ({})",
                item.path().display()
            )));
        }
    }
    Ok(())
}

/// After its name: what a running install or upgrade of it began.
const BEGUN: &str = ".begun-";

/// The note for `repair_interrupted`: `{"new": true}`, or the content hash of
/// the package that an upgrade switched off, as `{"on": …}`. It is locked while
/// its process works, and a killed one leaves it behind unlocked.
struct Begun {
    path: PathBuf,
    _lock: std::fs::File,
}

impl Begun {
    fn write(root: &Path, name: &str, what: &Value) -> std::io::Result<Self> {
        let suffix = unique_suffix();
        // Under its own name only once it is locked and whole.
        let draft = root.join(format!("{name}.installing-{suffix}.note"));
        let mut lock = std::fs::File::create_new(&draft)?;
        // On a file system without locks the note stays, and nothing is repaired.
        let _ = lock.lock();
        std::io::Write::write_all(&mut lock, what.to_string().as_bytes())?;
        let path = root.join(format!("{name}{BEGUN}{suffix}"));
        std::fs::rename(&draft, &path)?;
        Ok(Self { path, _lock: lock })
    }

    fn done(self) {
        let _ = std::fs::remove_file(&self.path);
    }

    /// After a failure. When the row could not be put back, or nobody knows
    /// what became of it, the note stays for the next start.
    fn undone<T>(self, name: &str, row: Result<T, sqlx::Error>) {
        match row {
            Ok(_) => self.done(),
            Err(e) => tracing::error!(
                plugin = name,
                error = %e,
                "A failed install or upgrade is undone at the next start"
            ),
        }
    }

    /// Forget what earlier ones of `name` left behind.
    fn forget(root: &Path, name: &str) {
        for path in entries(root).unwrap_or_default() {
            let shown = path.file_name().unwrap_or_default().to_string_lossy();
            let of_name = shown.split_once(BEGUN).is_some_and(|(n, _)| n == name);
            let unused = |f: std::fs::File| f.try_lock().is_ok();
            if of_name && std::fs::File::open(&path).is_ok_and(unused) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// What `dir` holds; nothing when it does not exist yet.
fn entries(dir: &Path) -> Res<Vec<PathBuf>> {
    match std::fs::read_dir(dir) {
        Ok(found) => Ok(found.flatten().map(|e| e.path()).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(io(&e)),
    }
}

/// Another process may still be working on a younger one.
fn remove_older(path: &Path, than: std::time::Duration) {
    let age = std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok());
    if age.is_some_and(|age| age > than) {
        let _ = std::fs::remove_dir_all(path).or_else(|_| std::fs::remove_file(path));
    }
}

fn unique_suffix() -> String {
    format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple())
}

/// The signature state of files: the sha256 of the signature file, the check, and why it is malformed.
struct SignatureState {
    sha256: Option<String>,
    check: SignatureCheck,
    malformed: Option<String>,
}

/// What `stagePackage` hands on.
struct Staged {
    dir: PathBuf,
    manifest: Value,
    content_hash: String,
    signed_by: Option<String>,
    key_id: Option<String>,
    signature_hash: Option<String>,
    warnings: Vec<String>,
}

/// `modelTrustWarnings`.
fn model_trust_warnings(m: &Value) -> Vec<String> {
    if !declares_trusted_input(m) {
        return Vec::new();
    }
    let reason = m.get("model").map(|x| s(x, "reason")).unwrap_or_default();
    let mut out = vec![format!(
        "{} declares model.trustedInput (\"{reason}\"): its model calls stay off CLI lanes until an admin approves {PLUGIN_MODEL_CLI_TOOLS_APPROVAL}. {}",
        s(m, "name"),
        crate::declarations::MODEL_CLI_TOOLS_WARNING
    )];
    out.extend(sources_warning(m));
    out
}

/// `modelCliToolsSourcesWarning`.
fn sources_warning(m: &Value) -> Option<String> {
    let hosts: Vec<&str> = arr(m, "network").iter().filter_map(Value::as_str).collect();
    let reads: Vec<&str> = arr(m, "host")
        .iter()
        .filter_map(Value::as_str)
        .filter(|x| x.ends_with(":read") && *x != "store:read")
        .collect();
    if hosts.is_empty() && reads.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if !hosts.is_empty() {
        parts.push(format!("the network hosts {}", hosts.join(", ")));
    }
    if !reads.is_empty() {
        parts.push(format!("the host scopes {}", reads.join(", ")));
    }
    Some(format!(
        "It also reads from {}: approve only if you trust what they return, since it can reach its prompts.",
        parts.join(" and ")
    ))
}

impl<H: HostState, V: PluginVault> PluginPackages<H, V> {
    pub const fn new(db: PgPool, cfg: PluginConfig, host: H, vault: V) -> Self {
        Self {
            db,
            cfg,
            host,
            vault,
            audited: std::sync::Mutex::new(BTreeSet::new()),
        }
    }

    /// What runs packages, as given to [`PluginPackages::new`].
    pub const fn host(&self) -> &H {
        &self.host
    }

    /// The configuration, as given to [`PluginPackages::new`].
    pub const fn config(&self) -> &PluginConfig {
        &self.cfg
    }

    /// The database, as given to [`PluginPackages::new`].
    pub const fn db(&self) -> &PgPool {
        &self.db
    }

    /// Every installed package, by name.
    ///
    /// # Errors
    /// A database failure.
    pub async fn installed(&self) -> Res<Vec<PackageRow>> {
        self.rows().await
    }

    /// Make the model rows of the declared providers match `rows`, every
    /// installed package (`docs/PLUGIN-PACKAGES.md#model-providers`).
    ///
    /// # Errors
    /// A database failure.
    pub(crate) async fn reconcile_models(&self, rows: &[PackageRow]) -> Res<()> {
        let mut packages = Vec::new();
        for row in rows {
            // The level its tool calls get, with what an admin approved.
            let approval = self.protection_approval(&row.name).await?;
            packages.push(PluginModels {
                package: row.name.clone(),
                enabled: row.enabled,
                models: crate::provider::declared_models(
                    &row.manifest,
                    approved_protection_level(row, approval.as_ref()),
                ),
            });
        }
        ModelRegistry::new(self.db.clone())
            .reconcile_plugin_models(&packages)
            .await?;
        Ok(())
    }

    /// `pluginsRoot`.
    #[must_use]
    pub fn plugins_root(&self) -> PathBuf {
        self.cfg.workspace_root.join("plugin-packages")
    }

    /// Where the registry keeps the verified copies its servers run from.
    #[must_use]
    pub fn snapshot_root(&self) -> PathBuf {
        self.cfg.workspace_root.join("plugin-snapshots")
    }

    /// Where remote installs unpack their downloads (`plugin-downloads`).
    #[must_use]
    pub fn downloads_root(&self) -> PathBuf {
        self.cfg.workspace_root.join("plugin-downloads")
    }

    /// `packageDir`.
    #[must_use]
    pub fn package_dir(&self, name: &str) -> PathBuf {
        self.plugins_root().join(name)
    }

    /// `pluginDataDir`.
    #[must_use]
    pub fn data_dir(&self, name: &str) -> PathBuf {
        self.cfg.workspace_root.join("plugin-data").join(name)
    }

    /// `secretName`.
    #[must_use]
    pub fn secret_name(pkg: &str, key: &str) -> String {
        format!("plugin:{pkg}:{key}")
    }

    /// `assertStoreOutsideInstall`.
    fn assert_store_outside_install(&self) -> Res<()> {
        let Some(shipped) = &self.cfg.bundled_root else {
            return Ok(());
        };
        for dir in [
            self.plugins_root(),
            self.cfg.workspace_root.join("plugin-data"),
        ] {
            if dir.starts_with(shipped) {
                return Err(PluginPackageError::new(
                    "invalid",
                    format!(
                        "The plugin store {} is inside {}, where only the plugins Octipus ships live: set workspace.rootPath to a directory outside the Octipus install",
                        dir.display(),
                        shipped.display()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// `readManifest`.
    ///
    /// # Errors
    /// `invalid` with the manifest's problems.
    pub fn read_manifest(dir: &Path) -> Res<Value> {
        let raw = std::fs::read_to_string(dir.join(MANIFEST_FILE)).map_err(|e| {
            PluginPackageError::new(
                "invalid",
                format!("No {MANIFEST_FILE} in {}: {e}", dir.display()),
            )
        })?;
        let json: Value = serde_json::from_str(&raw).map_err(|e| {
            PluginPackageError::new("invalid", format!("{MANIFEST_FILE} is not valid JSON: {e}"))
        })?;
        let manifest = parse_manifest(&json).map_err(|e| {
            PluginPackageError::new(
                "invalid",
                format!("{MANIFEST_FILE} does not fit the contract"),
            )
            .with(e.problems, Value::Null)
        })?;
        if manifest.get("companions").is_some() {
            // ponytail: companion bundles (tar.gz) are not checked natively yet; refused, never installed unchecked. Owner: the companion-check follow-up.
            return Err(PluginPackageError::new("invalid", "Companion files do not fit the contract").with(
                vec!["companions: this host does not check companion bundles yet; install the package on a host that does".to_owned()],
                Value::Null,
            ));
        }
        Ok(manifest)
    }

    /// `validatePluginDirectory` (src/plugins/packages/authoring/validate.ts):
    /// what an install of `dir` would refuse, all at once, without installing.
    ///
    /// # Errors
    /// A database failure.
    pub async fn validate_directory(&self, dir: &Path) -> Res<Validation> {
        let mut v = Validation::default();
        if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            v.problems
                .push(format!("{} is not a directory", dir.display()));
            return Ok(v);
        }
        let Ok(raw) = std::fs::read_to_string(dir.join(MANIFEST_FILE)) else {
            v.problems.push(format!(
                "No {MANIFEST_FILE} at the root of {}",
                dir.display()
            ));
            return Ok(v);
        };
        let json: Value = match serde_json::from_str(&raw) {
            Ok(j) => j,
            Err(e) => {
                v.problems
                    .push(format!("{MANIFEST_FILE} is not valid JSON: {e}"));
                return Ok(v);
            }
        };
        if json.get("runtime").and_then(Value::as_str) == Some("in-process") {
            v.problems.push(IN_PROCESS_REFUSAL.to_owned());
        }
        let manifest = match Self::read_manifest(dir) {
            Ok(m) => Some(m),
            Err(e) => {
                v.problems
                    .extend(e.problems.iter().map(|p| format!("{MANIFEST_FILE}: {p}")));
                None
            }
        };
        let tree = check_package_tree(dir);
        if let Err(e) = &tree {
            v.problems.push(e.clone());
        }
        let Some(m) = manifest else {
            return Ok(v);
        };
        v.name = Some(s(&m, "name").to_owned());
        v.version = Some(s(&m, "version").to_owned());
        if runtime_of(&m) == "in-process" {
            return Ok(v);
        }
        if let Some(problem) = node_server_problem(&m, Some(dir)) {
            v.problems.push(format!("server.command: {problem}"));
        } else if let Some(server) = m.get("server") {
            v.problems
                .extend(server_problems(dir, server, &mut v.warnings));
        }
        v.problems
            .extend(self.contribution_install_problems(&m, dir).await?);
        v.warnings.extend(model_trust_warnings(&m));
        if let Some(current) = self.find_row(s(&m, "name")).await? {
            v.warnings.push(format!(
                "{} is installed (version {}): plugin_install with upgrade: true replaces it, only if an agent of the same user installed it",
                current.name, current.version
            ));
        }
        if tree.is_ok() {
            v.content_hash = hash_package_content(dir, s(&m, "name"), s(&m, "version"), true).ok();
        }
        Ok(v)
    }

    /// `agentAuthorship(name)`: the user of the agent that installed the current version of `name`.
    ///
    /// # Errors
    /// A database failure.
    pub async fn agent_authorship(&self, name: &str) -> Res<Option<String>> {
        let last: Option<Option<String>> = sqlx::query_scalar(
            "SELECT (details->'authoredBy')::text FROM audit_log WHERE resource_type = 'plugin_package' AND resource_id = $1 AND details->>'op' IN ('installed', 'upgraded') ORDER BY created_at DESC LIMIT 1",
        )
        .bind(name)
        .fetch_optional(&self.db)
        .await?;
        Ok(last
            .flatten()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(|b| b.get("kind").and_then(Value::as_str) == Some("agent"))
            .and_then(|b| b.get("userId").and_then(Value::as_str).map(str::to_owned)))
    }

    /// `isBundledName`.
    #[must_use]
    pub fn is_bundled_name(&self, name: &str) -> bool {
        self.bundled_dir(name).is_some()
    }

    /// `findRow`.
    ///
    /// # Errors
    /// A database failure.
    pub async fn find_row(&self, name: &str) -> Res<Option<PackageRow>> {
        let text: Option<String> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(row_sql("WHERE name = $1")))
                .bind(name)
                .fetch_optional(&self.db)
                .await?;
        text.map(|t| {
            serde_json::from_str(&t).map_err(|e| PluginPackageError::new("internal", e.to_string()))
        })
        .transpose()
    }

    async fn require_row(&self, name: &str) -> Res<PackageRow> {
        self.find_row(name).await?.ok_or_else(|| {
            PluginPackageError::new("not_found", format!("Plugin package not found: {name}"))
        })
    }

    async fn rows(&self) -> Res<Vec<PackageRow>> {
        let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(row_sql("ORDER BY name")))
            .fetch_all(&self.db)
            .await?;
        texts
            .iter()
            .map(|t| {
                serde_json::from_str(t)
                    .map_err(|e| PluginPackageError::new("internal", e.to_string()))
            })
            .collect()
    }

    /// `audit`: an `audit_log` row `settings_changed` / `plugin_package`.
    async fn audit(&self, actor: &str, op: &str, name: &str, details: Value) -> Res<()> {
        let mut d = Map::new();
        d.insert("op".into(), op.into());
        if let Value::Object(o) = details {
            d.extend(o);
        }
        sqlx::query("INSERT INTO audit_log (user_id, action, resource_type, resource_id, details) VALUES ($1, 'settings_changed', 'plugin_package', $2, $3::jsonb)")
            .bind(actor)
            .bind(name)
            .bind(Value::Object(d).to_string())
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// `signingPolicy` + `signatureState`.
    async fn signature_state(
        &self,
        dir: &Path,
        content_hash: &str,
        origin: Option<&Value>,
    ) -> Res<SignatureState> {
        self.signature_state_only(dir, content_hash, origin, None)
            .await
    }

    /// `signatureState(dir, contentHash, origin, only)`.
    async fn signature_state_only(
        &self,
        dir: &Path,
        content_hash: &str,
        origin: Option<&Value>,
        only: Option<&[TrustedPublisher]>,
    ) -> Res<SignatureState> {
        let marketplace = origin.map(|o| s(o, "source")) == Some("marketplace");
        let publishers = if let Some(only) = only {
            only.to_vec()
        } else if marketplace {
            self.host.marketplace_publishers().await?
        } else {
            self.cfg.trusted_publishers.clone()
        };
        let mut revoked: Vec<String> = self.cfg.revoked_keys.clone();
        revoked.extend(config_revoked_key_ids(&self.cfg.trusted_publishers));
        if marketplace {
            revoked.extend(self.host.revoked_key_ids().await?);
        }
        let mut seen = HashSet::new();
        revoked.retain(|k| seen.insert(k.clone()));
        Ok(match signature_on_disk(dir) {
            Ok(on_disk) => {
                let check = verify(
                    content_hash,
                    on_disk.as_ref().map(|(f, _)| f),
                    &publishers,
                    &revoked,
                );
                SignatureState {
                    sha256: on_disk.map(|(_, h)| h),
                    check,
                    malformed: None,
                }
            }
            Err(e) => SignatureState {
                sha256: None,
                check: SignatureCheck::Invalid(e.0.clone()),
                malformed: Some(e.0),
            },
        })
    }

    /// `acceptSignature`.
    async fn accept_signature(
        &self,
        dir: &Path,
        name: &str,
        hash: &str,
        require_trusted: bool,
        origin: Option<&Value>,
        only: Option<&[TrustedPublisher]>,
    ) -> Res<(Option<String>, Option<String>, Option<String>, Vec<String>)> {
        let state = self.signature_state_only(dir, hash, origin, only).await?;
        let sha = state.sha256;
        if let SignatureCheck::Valid { publisher, key_id } = &state.check {
            return Ok((
                Some(publisher.clone()),
                Some(key_id.clone()),
                sha,
                Vec::new(),
            ));
        }
        let short = shortfall(name, &state.check);
        let revoked = matches!(
            &state.check,
            SignatureCheck::Untrusted {
                status: "revoked",
                ..
            }
        );
        if matches!(state.check, SignatureCheck::Invalid(_)) || revoked {
            return Err(PluginPackageError::new(
                "invalid",
                format!("{short}; not installed"),
            ));
        }
        if require_trusted {
            return Err(PluginPackageError::new(
                "invalid",
                format!(
                    "{short}; a package installed from a URL must carry a valid signature by a trusted publisher"
                ),
            ));
        }
        if self.cfg.require_signature {
            return Err(PluginPackageError::new(
                "invalid",
                format!(
                    "{short}; plugins.requireSignature accepts only packages signed by a trusted publisher"
                ),
            ));
        }
        match state.check {
            SignatureCheck::UnknownKey(id) | SignatureCheck::Untrusted { key_id: id, .. } => Ok((
                None,
                Some(id),
                sha,
                vec![format!("{short}: installed as unsigned")],
            )),
            _ => Ok((None, None, sha, Vec::new())),
        }
    }

    /// `stagePackage`: copy, then read, check, hash and verify the copy only.
    async fn stage(
        &self,
        source: &Path,
        actor: &str,
        opts: &InstallOptions,
        origin: &Value,
    ) -> Res<Staged> {
        self.stage_into(source, actor, opts, origin, &self.plugins_root())
            .await
    }

    /// `stagePackage(source, …, area)`: staged in `area` (the plugin directory, or a preview's own).
    async fn stage_into(
        &self,
        source: &Path,
        actor: &str,
        opts: &InstallOptions,
        origin: &Value,
        area: &Path,
    ) -> Res<Staged> {
        let source = std::fs::canonicalize(source).map_err(|e| {
            PluginPackageError::new("invalid", format!("{}: {e}", source.display()))
        })?;
        if source.starts_with(self.plugins_root()) {
            return Err(PluginPackageError::new(
                "invalid",
                "The package is already in the plugin directory",
            ));
        }
        check_package_tree(&source).map_err(|e| PluginPackageError::new("invalid", e))?;
        std::fs::create_dir_all(area).map_err(|e| io(&e))?;
        let staging = area.join(format!(".installing-{}", unique_suffix()));
        let result = self.stage_in(&source, &staging, actor, opts, origin).await;
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        result
    }

    #[allow(clippy::too_many_lines)] // Node's checks, in Node's order
    async fn stage_in(
        &self,
        source: &Path,
        staging: &Path,
        actor: &str,
        opts: &InstallOptions,
        origin: &Value,
    ) -> Res<Staged> {
        copy_tree(source, staging)
            .map_err(|e| PluginPackageError::new("invalid", e.to_string()))?;
        let listing = staging.join(LISTING_FILE);
        if std::fs::symlink_metadata(&listing).is_ok_and(|m| m.is_file()) {
            std::fs::remove_file(&listing).map_err(|e| io(&e))?;
        }
        let manifest = Self::read_manifest(staging)?;
        check_package_tree(staging).map_err(|e| PluginPackageError::new("invalid", e))?;
        let (name, version) = (
            s(&manifest, "name").to_owned(),
            s(&manifest, "version").to_owned(),
        );
        if let Some(want) = opts.require_runtime.as_deref()
            && runtime_of(&manifest) != want
        {
            return Err(PluginPackageError::new(
                "invalid",
                format!(
                    "{name} declares runtime \"{}\"; only runtime \"{want}\" is accepted here; not installed",
                    runtime_of(&manifest)
                ),
            ));
        }
        if let Some(problem) = node_server_problem(&manifest, Some(staging)) {
            return Err(PluginPackageError::new(
                "invalid",
                format!("{name} {version} is not installed. {problem}"),
            ));
        }
        if let Some(want) = opts.expect_name.as_deref().filter(|w| *w != name) {
            return Err(PluginPackageError::new(
                "invalid",
                format!("The package is \"{name}\", not the expected \"{want}\"; not installed"),
            ));
        }
        if let Some(want) = opts.expect_version.as_deref().filter(|w| *w != version) {
            return Err(PluginPackageError::new(
                "invalid",
                format!("{name} is version {version}, not the expected {want}; not installed"),
            ));
        }
        if s(origin, "source") == "marketplace"
            && let Some(r) = self.host.package_revocation(&name, &version).await?
        {
            let reason = if r.reason.is_empty() {
                "no reason given"
            } else {
                &r.reason
            };
            let _ = self
                .audit(
                    "system",
                    "install_refused_revoked",
                    &name,
                    json!({ "version": version, "reason": r.reason, "actor": actor }),
                )
                .await;
            return Err(PluginPackageError::new(
                "invalid",
                format!("{name} {version} is revoked by the marketplace ({reason}); not installed"),
            ));
        }
        if let Some(listed) = &opts.expect_listing_permissions {
            let actual = package_permissions(&manifest, staging);
            if canonical_json(&actual) != canonical_json(listed) {
                self.audit_quietly("listing_mismatch", &name, json!({
                    "version": version, "actor": actor, "what": "permissions", "listed": listed, "actual": actual,
                    "source": origin.get("source").cloned().unwrap_or(Value::Null),
                })).await;
                return Err(PluginPackageError::new(
                    "invalid",
                    format!("The listing of {name} {version} does not state what the package asks for: its permissions differ from those computed from its manifest; not installed"),
                )
                .with(
                    vec![format!("listed: {}", canonical_json(listed)), format!("actual: {}", canonical_json(&actual))],
                    Value::Null,
                ));
            }
        }
        if let Some(entry) = manifest.get("entry").and_then(Value::as_str) {
            if !std::fs::symlink_metadata(staging.join(entry)).is_ok_and(|m| m.is_file()) {
                return Err(PluginPackageError::new(
                    "invalid",
                    format!("entry: {entry} is not a file in the package"),
                ));
            }
            let pages = manifest
                .get("ui")
                .filter(|_| runtime_of(&manifest) == "wasm")
                .map(|ui| ui.get("dir").and_then(Value::as_str).unwrap_or("ui"));
            let problems = entry_problems(staging, entry, pages);
            if let Some(first) = problems.first() {
                return Err(
                    PluginPackageError::new("invalid", format!("{first}; not installed"))
                        .with(problems, Value::Null),
                );
            }
        }
        let content_hash =
            hash_package_content(staging, &name, &version, false).map_err(|e| io(&e))?;
        if let Some(listed) = opts
            .expect_listing_hash
            .as_deref()
            .filter(|h| !h.is_empty() && *h != content_hash)
        {
            self.audit_quietly("listing_mismatch", &name, json!({
                "version": version, "actor": actor, "what": "contentHash", "listed": listed, "actual": content_hash,
                "source": origin.get("source").cloned().unwrap_or(Value::Null),
            })).await;
            return Err(PluginPackageError::new(
                "invalid",
                format!(
                    "{name} {version} hashes to {content_hash}, not to the {listed} its listing states; not installed"
                ),
            ));
        }
        let (signed_by, key_id, signature_hash, warnings) = self
            .accept_signature(
                staging,
                &name,
                &content_hash,
                opts.require_trusted_signature,
                Some(origin),
                opts.trust_only.as_deref(),
            )
            .await?;
        let fit = self
            .contribution_install_problems(&manifest, staging)
            .await?;
        if !fit.is_empty() {
            return Err(
                PluginPackageError::new("conflict", format!("{name}: {}", fit.join("; ")))
                    .with(fit, Value::Null),
            );
        }
        Ok(Staged {
            dir: staging.to_path_buf(),
            manifest,
            content_hash,
            signed_by,
            key_id,
            signature_hash,
            warnings,
        })
    }

    /// `contributionInstallProblems`: a command name another package took, a prompt or role prompt that cannot be read.
    async fn contribution_install_problems(&self, m: &Value, dir: &Path) -> Res<Vec<String>> {
        let mut out = Vec::new();
        let name = s(m, "name");
        let others: Vec<(String, String)> =
            sqlx::query_as("SELECT name, manifest::text FROM plugin_packages WHERE name <> $1")
                .bind(name)
                .fetch_all(&self.db)
                .await?;
        for c in arr(m, "commands") {
            let cmd = s(c, "name");
            for (other, text) in &others {
                let om: Value = serde_json::from_str(text).unwrap_or_default();
                if arr(&om, "commands").iter().any(|x| s(x, "name") == cmd) {
                    out.push(format!("the command /{cmd} is taken by {other}"));
                }
            }
        }
        if let Err(e) = read_contributions(m, dir) {
            out.push(e);
        }
        Ok(out)
    }

    /// `installFromDirectory`.
    ///
    /// # Errors
    /// Node's refusals; nothing installed is touched by a refused install.
    #[allow(clippy::too_many_lines)] // Node's steps, in Node's order
    pub async fn install_from_directory(
        &self,
        source: &Path,
        actor: &str,
        opts: &InstallOptions,
    ) -> Res<(PackageRow, Vec<String>)> {
        self.assert_store_outside_install()?;
        let origin = opts
            .origin
            .clone()
            .unwrap_or_else(|| json!({ "source": "directory" }));
        let staged = self.stage(source, actor, opts, &origin).await?;
        let approvals = match &opts.consent {
            Some(c) => match self.consent_check(&staged, c, actor, &origin).await {
                Ok(a) => Some(a),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&staged.dir);
                    return Err(e);
                }
            },
            None => None,
        };
        let name = s(&staged.manifest, "name").to_owned();
        let version = s(&staged.manifest, "version").to_owned();
        let target = self.package_dir(&name);
        let named = self
            .plugins_root()
            .join(format!("{name}.installing-{}", unique_suffix()));
        if let Err(e) = std::fs::rename(&staged.dir, &named) {
            let _ = std::fs::remove_dir_all(&staged.dir);
            return Err(io(&e));
        }
        let cleanup = |e: PluginPackageError| {
            let _ = std::fs::remove_dir_all(&named);
            e
        };
        let mut begun = None;
        let mut previous: Option<PackageRow> = None;
        let mut overrides = Map::new();
        let mut publisher_changes = false;
        if opts.upgrade {
            let current = self
                .find_row(&name)
                .await
                .map_err(cleanup)?
                .ok_or_else(|| {
                    cleanup(PluginPackageError::new(
                        "not_found",
                        format!("Plugin package not found: {name}; install it first"),
                    ))
                })?;
            if compare_versions(&version, &current.version).is_lt() {
                if !opts.allow_downgrade {
                    return Err(cleanup(PluginPackageError::new(
                        "conflict",
                        format!(
                            "{name} {version} is older than the installed {}; pass allowDowngrade to install it anyway",
                            current.version
                        ),
                    )));
                }
                overrides.insert("downgrade".into(), Value::Bool(true));
            }
            let (from, to) = (
                source_class(current.origin.as_ref()),
                source_class(Some(&origin)),
            );
            let source_change = from != to;
            if source_change {
                if !opts.allow_source_change {
                    let said = format!(
                        "{name} {} came from {}; this version comes from {}",
                        current.version,
                        describe_source(current.origin.as_ref()),
                        describe_source(Some(&origin))
                    );
                    return Err(cleanup(PluginPackageError::new("conflict", format!("{said}. Confirm the change of source to continue (allowSourceChange: true); it is recorded in the audit log")).with(
                        vec![format!("source: {from} → {to}")],
                        json!({ "sourceChange": { "from": from, "to": to } }),
                    )));
                }
                overrides.insert(
                    "sourceChange".into(),
                    json!({ "from": current.origin, "to": origin }),
                );
            }
            let signer = self.signer_change(
                &current,
                staged.signed_by.as_deref(),
                staged.key_id.as_deref(),
            );
            if let Some(change) = &signer {
                if !opts.allow_signer_change {
                    let to = change.get("to").and_then(Value::as_str).map_or_else(
                        || "is not signed by a trusted publisher".to_owned(),
                        |t| format!("by {t}"),
                    );
                    return Err(cleanup(PluginPackageError::new(
                        "conflict",
                        format!(
                            "{name} {} is signed by {}, this upgrade {to}; pass allowSignerChange to accept another publisher",
                            current.version,
                            s(change, "from")
                        ),
                    )));
                }
                overrides.insert("signerChange".into(), change.clone());
            }
            publisher_changes = signer.is_some() || source_change;
            if current.enabled {
                let what = json!({ "on": current.content_hash });
                let note = Begun::write(&self.plugins_root(), &name, &what);
                begun = Some(note.map_err(|e| cleanup(io(&e)))?);
            }
            let off = sqlx::query(
                "UPDATE plugin_packages SET enabled = false, updated_at = now() WHERE name = $1",
            )
            .bind(&name)
            .execute(&self.db)
            .await;
            // It may be off all the same, so the note stays.
            off.map_err(|e| cleanup(e.into()))?;
            if current.enabled {
                self.host.sync().await;
            }
            previous = Some(current);
        } else {
            let note = Begun::write(&self.plugins_root(), &name, &json!({ "new": true }));
            let note = note.map_err(|e| cleanup(io(&e)))?;
            let claimed = sqlx::query(
                "INSERT INTO plugin_packages (name, version, manifest, enabled, settings, installed_by, origin)
                 VALUES ($1, $2, $3::jsonb, false, '{}'::jsonb, $4::uuid, $5::jsonb) ON CONFLICT DO NOTHING",
            )
            .bind(&name)
            .bind(&version)
            .bind(staged.manifest.to_string())
            .bind(actor)
            .bind(origin.to_string())
            .execute(&self.db)
            .await;
            // It may be there all the same, so the note stays.
            let claimed = claimed.map_err(|e| cleanup(e.into()))?;
            if claimed.rows_affected() == 0 {
                note.done();
                let existing = self
                    .find_row(&name)
                    .await
                    .ok()
                    .flatten()
                    .map_or_else(|| "?".to_owned(), |r| r.version);
                return Err(cleanup(PluginPackageError::new(
                    "exists",
                    format!(
                        "Plugin package \"{name}\" is already installed (version {existing}); upgrade it instead"
                    ),
                )));
            }
            Begun::forget(&self.plugins_root(), &name);
            begun = Some(note);
        }
        let settings = previous
            .as_ref()
            .map_or_else(Map::new, |p| kept_settings(&staged.manifest, &p.settings));
        let written = self
            .write_install(
                &name,
                &staged,
                &settings,
                &origin,
                actor,
                previous.as_ref(),
                publisher_changes,
                opts.keep_store_data,
                approvals.as_ref(),
                (&named, &target),
            )
            .await;
        let store_changes = match written {
            Ok(changes) => {
                begun.into_iter().for_each(Begun::done);
                changes
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&named);
                if let Some(note) = begun {
                    let undo = if previous.is_some() {
                        "UPDATE plugin_packages SET enabled = true WHERE name = $1"
                    } else {
                        "DELETE FROM plugin_packages WHERE name = $1"
                    };
                    let undo = sqlx::query(undo).bind(&name).execute(&self.db).await;
                    note.undone(&name, undo);
                    if previous.is_some() {
                        self.host.sync().await;
                    }
                }
                return Err(e);
            }
        };
        self.reset_read_levels(&name).await?;
        let mut details = Map::new();
        details.insert("version".into(), version.clone().into());
        details.insert(
            "from".into(),
            previous
                .as_ref()
                .map_or(Value::Null, |p| p.version.clone().into()),
        );
        details.insert("contentHash".into(), staged.content_hash.clone().into());
        details.insert("signedBy".into(), staged.signed_by.clone().into());
        details.insert("keyId".into(), staged.key_id.clone().into());
        details.insert("runtime".into(), runtime_of(&staged.manifest).into());
        if let Some(by) = &opts.authored_by {
            details.insert("authoredBy".into(), by.clone());
        }
        if let Some(src) = &opts.source {
            details.insert("source".into(), src.clone().into());
        }
        details.insert("origin".into(), origin.clone());
        if let Some(prev) = previous
            .as_ref()
            .and_then(|p| p.approved_contributions_hash.clone())
            .filter(|h| {
                approvals
                    .as_ref()
                    .and_then(|a| a.contributions_hash.as_ref())
                    != Some(h)
            })
        {
            details.insert("contributionsApprovalCleared".into(), prev.into());
        }
        if previous
            .as_ref()
            .and_then(|p| p.approved_host_scopes.as_ref())
            .is_some_and(|a| a.iter().any(|x| x == PLUGIN_MODEL_CLI_TOOLS_APPROVAL))
            && !approvals.as_ref().is_some_and(|a| {
                a.host_scopes
                    .iter()
                    .any(|x| x == PLUGIN_MODEL_CLI_TOOLS_APPROVAL)
            })
        {
            details.insert("modelCliToolsApprovalCleared".into(), Value::Bool(true));
        }
        details.extend(overrides);
        details.extend(store_changes);
        if approvals.is_some() {
            details.insert("consented".into(), Value::Bool(true));
        }
        self.audit(
            actor,
            if previous.is_some() {
                "upgraded"
            } else {
                "installed"
            },
            &name,
            Value::Object(details),
        )
        .await?;
        self.host.sync().await;
        let row = self.require_row(&name).await?;
        let mut warnings = staged.warnings;
        warnings.extend(model_trust_warnings(&staged.manifest));
        Ok((row, warnings))
    }

    /// The row and the files, together: the transaction commits only after the files are swapped in.
    #[allow(clippy::too_many_arguments)]
    async fn write_install(
        &self,
        name: &str,
        staged: &Staged,
        settings: &Map<String, Value>,
        origin: &Value,
        actor: &str,
        previous: Option<&PackageRow>,
        publisher_changes: bool,
        keep_store: bool,
        approvals: Option<&Approvals>,
        (named, target): (&Path, &Path),
    ) -> Res<Map<String, Value>> {
        let mut tx = self.db.begin().await?;
        let updated = sqlx::query(
            "UPDATE plugin_packages SET version = $2, manifest = $3::jsonb, enabled = false, settings = $4::jsonb,
               content_hash = $5, signature_hash = $6, signed_by = $7, origin = $8::jsonb,
               in_process_approved_hash = NULL, in_process_approved_by = NULL, in_process_approved_at = NULL,
               approved_contributions_hash = NULL, approved_host_scopes = NULL, installed_by = $9::uuid, updated_at = now()
             WHERE name = $1",
        )
        .bind(name)
        .bind(s(&staged.manifest, "version"))
        .bind(staged.manifest.to_string())
        .bind(Value::Object(settings.clone()).to_string())
        .bind(&staged.content_hash)
        .bind(&staged.signature_hash)
        .bind(&staged.signed_by)
        .bind(origin.to_string())
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(PluginPackageError::new(
                "not_found",
                format!("Plugin package not found: {name}"),
            ));
        }
        if let Some(a) = approvals {
            sqlx::query(
                "UPDATE plugin_packages SET approved_host_scopes = $2::jsonb, approved_contributions_hash = $3,
                   in_process_approved_hash = COALESCE($4, in_process_approved_hash),
                   in_process_approved_by = CASE WHEN $4::text IS NULL THEN in_process_approved_by ELSE $5::uuid END,
                   in_process_approved_at = CASE WHEN $4::text IS NULL THEN in_process_approved_at ELSE now() END
                 WHERE name = $1",
            )
            .bind(name)
            .bind(json!(a.host_scopes).to_string())
            .bind(&a.contributions_hash)
            .bind(&a.in_process_hash)
            .bind(actor)
            .execute(&mut *tx)
            .await?;
        }
        let mut changes = Map::new();
        if previous.is_some() {
            let handover = publisher_changes.then_some(if keep_store { "keep" } else { "delete" });
            changes = upgrade_store(&mut tx, name, &staged.manifest, handover).await?;
            if publisher_changes {
                let forgotten = sqlx::query("DELETE FROM plugin_items WHERE package_name = $1")
                    .bind(name)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                if forgotten > 0 {
                    changes.insert("itemsForgotten".into(), forgotten.into());
                }
            }
        }
        // swapIn: the previous files kept as a backup until the row commits.
        let backup = target.with_file_name(format!("{name}.previous-{}", unique_suffix()));
        let moved = match std::fs::rename(target, &backup) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(io(&e)),
        };
        if let Err(e) = std::fs::rename(named, target) {
            if moved {
                let _ = std::fs::rename(&backup, target);
            }
            return Err(io(&e));
        }
        if let Err(e) = tx.commit().await {
            let _ = std::fs::remove_dir_all(target);
            if moved {
                let _ = std::fs::rename(&backup, target);
            }
            return Err(e.into());
        }
        if moved {
            let _ = std::fs::remove_dir_all(&backup);
        }
        Ok(changes)
    }

    /// Finish what a killed server left of an install or upgrade: the files
    /// and the row are changed one after the other. A package whose files are
    /// not those of its row gets the previous ones back and is on again if it
    /// was, a package that never got its files is forgotten, and what was put
    /// aside or being unpacked is removed.
    ///
    /// # Errors
    /// The plugin directory or the database cannot be read.
    pub async fn repair_interrupted(&self) -> Res<()> {
        const UNPACKING: std::time::Duration = std::time::Duration::from_hours(24);
        for path in entries(&self.plugins_root())? {
            let shown = path.file_name().unwrap_or_default().to_string_lossy();
            if let Some((name, _)) = shown.split_once(".previous-") {
                self.repair(name, &path).await?;
            } else if shown.contains(".installing-") {
                remove_older(&path, UNPACKING);
            }
        }
        for path in entries(&self.plugins_root())? {
            let shown = path.file_name().unwrap_or_default().to_string_lossy();
            if let Some((name, _)) = shown.split_once(BEGUN) {
                self.repair_begun(name, &path).await?;
            }
        }
        for path in entries(&self.downloads_root())? {
            remove_older(&path, UNPACKING);
        }
        Ok(())
    }

    /// `note` is what an install or upgrade of `name` began.
    async fn repair_begun(&self, name: &str, note: &Path) -> Res<()> {
        let Ok(mut file) = std::fs::File::open(note) else {
            return Ok(());
        };
        if file.try_lock().is_err() {
            return Ok(()); // It is still at work, maybe in another process.
        }
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut file, &mut text);
        let what: Value = serde_json::from_str(&text).unwrap_or_default();
        if what["new"] == true {
            // Claimed, but its files were never confirmed.
            let forgotten =
                sqlx::query("DELETE FROM plugin_packages WHERE name = $1 AND content_hash IS NULL")
                    .bind(name)
                    .execute(&self.db)
                    .await?;
            if forgotten.rows_affected() > 0 {
                let _ = std::fs::remove_dir_all(self.package_dir(name));
            }
        } else if let Some(hash) = what.get("on") {
            // After a finished upgrade it is off until its new version is agreed to.
            sqlx::query(
                "UPDATE plugin_packages SET enabled = true, updated_at = now()
                  WHERE name = $1 AND content_hash IS NOT DISTINCT FROM $2",
            )
            .bind(name)
            .bind(hash.as_str())
            .execute(&self.db)
            .await?;
        }
        let _ = std::fs::remove_file(note);
        Ok(())
    }

    /// `backup` holds the files `name` had before.
    async fn repair(&self, name: &str, backup: &Path) -> Res<()> {
        // An upgrade in another process holds the row until it is done.
        let mut tx = self.db.begin().await?;
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT version, content_hash FROM plugin_packages WHERE name = $1 FOR UPDATE",
        )
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
        let target = self.package_dir(name);
        let of_row = |dir: &Path| {
            row.as_ref().is_some_and(|(version, hash)| {
                hash.is_some() && hash_package_content(dir, name, version, false).ok() == *hash
            })
        };
        if row.is_none() || of_row(&target) {
            let _ = std::fs::remove_dir_all(backup);
        } else if of_row(backup) {
            if target.exists() {
                std::fs::remove_dir_all(&target).map_err(|e| io(&e))?;
            }
            std::fs::rename(backup, &target).map_err(|e| io(&e))?;
            tracing::warn!(
                plugin = name,
                "An interrupted upgrade was undone; the previous version is back"
            );
        }
        Ok(())
    }

    /// `signerChange`.
    fn signer_change(
        &self,
        current: &PackageRow,
        next_signed_by: Option<&str>,
        next_key: Option<&str>,
    ) -> Option<Value> {
        let from = current.signed_by.as_deref()?;
        let on_disk = signature_on_disk(&self.package_dir(&current.name))
            .ok()
            .flatten();
        let from_key = on_disk
            .filter(|(_, h)| Some(h) == current.signature_hash.as_ref())
            .map(|(f, _)| f.key_id);
        let to_key = next_signed_by.and(next_key);
        let same = from_key
            .as_deref()
            .map_or(next_signed_by == Some(from), |k| Some(k) == to_key);
        (!same).then(|| json!({ "from": from, "to": next_signed_by, "fromKeyId": from_key, "toKeyId": to_key }))
    }

    /// `resetReadLevels`.
    async fn reset_read_levels(&self, name: &str) -> Res<()> {
        let escaped: String = name
            .chars()
            .flat_map(|c| {
                if matches!(c, '%' | '_' | '\\') {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect();
        sqlx::query("DELETE FROM kv_store WHERE key LIKE $1")
            .bind(format!("plugin-read-level:{escaped}:%"))
            .execute(&self.db)
            .await?;
        Ok(())
    }

    async fn protection_approval(&self, name: &str) -> Res<Option<Value>> {
        let text: Option<String> =
            sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1 LIMIT 1")
                .bind(format!("plugin-protection:{name}"))
                .fetch_optional(&self.db)
                .await?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
    }

    /// `uninstall`.
    ///
    /// # Errors
    /// `not_found`, or a database or vault failure.
    pub async fn uninstall(&self, name: &str, actor: &str) -> Res<()> {
        let row = self.require_row(name).await?;
        let deleted = delete_store(&mut *self.db.acquire().await?, name).await?;
        sqlx::query("DELETE FROM kv_store WHERE key = $1")
            .bind(format!("plugin-protection:{name}"))
            .execute(&self.db)
            .await?;
        sqlx::query("DELETE FROM plugin_packages WHERE name = $1")
            .bind(name)
            .execute(&self.db)
            .await?;
        for dir in [self.package_dir(name), self.data_dir(name)] {
            match std::fs::remove_dir_all(&dir) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(&e)),
                _ => {}
            }
        }
        self.reset_read_levels(name).await?;
        let secrets = arr(&row.manifest, "secrets");
        if !secrets.is_empty() {
            let names = self.vault.system_secret_names().await?;
            for x in secrets {
                let wanted = Self::secret_name(name, s(x, "key"));
                if names.contains(&wanted) {
                    self.vault.delete_system_secret(&wanted).await?;
                }
            }
        }
        self.audit(
            actor,
            "uninstalled",
            name,
            json!({ "version": row.version, "storeEntriesDeleted": deleted.0 }),
        )
        .await?;
        self.host.sync().await;
        Ok(())
    }

    /// `checkHostScopeApproval`.
    fn check_host_scope_approval(m: &Value, value: &Value) -> Res<Vec<String>> {
        let list = value.as_array().filter(|a| {
            a.iter().all(|x| {
                x.as_str().is_some_and(|x| {
                    PLUGIN_HOST_SCOPES.contains(&x) || x == PLUGIN_MODEL_CLI_TOOLS_APPROVAL
                })
            })
        });
        let Some(list) = list else {
            return Err(PluginPackageError::new(
                "invalid",
                format!(
                    "approveHostScopes is a list of host API scopes, such as [\"notes:read\"] (and {PLUGIN_MODEL_CLI_TOOLS_APPROVAL} for a package that declares model.trustedInput)"
                ),
            ));
        };
        let mut declared: HashSet<&str> = arr(m, "host").iter().filter_map(Value::as_str).collect();
        if declares_trusted_input(m) {
            declared.insert(PLUGIN_MODEL_CLI_TOOLS_APPROVAL);
        }
        let scopes: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
        let undeclared: Vec<String> = scopes
            .iter()
            .filter(|x| !declared.contains(**x))
            .map(|x| {
                if *x == PLUGIN_MODEL_CLI_TOOLS_APPROVAL {
                    format!("{x} (it does not declare model.trustedInput)")
                } else {
                    (*x).to_owned()
                }
            })
            .collect();
        if !undeclared.is_empty() {
            return Err(PluginPackageError::new(
                "invalid",
                format!(
                    "{} does not declare the host API scopes {}",
                    s(m, "name"),
                    undeclared.join(", ")
                ),
            ));
        }
        let mut seen = HashSet::new();
        Ok(scopes
            .into_iter()
            .filter(|x| seen.insert(*x))
            .map(str::to_owned)
            .collect())
    }

    /// `missingConfiguration`.
    #[must_use]
    pub fn missing_configuration(
        row: &PackageRow,
        settings: &Map<String, Value>,
        set_secrets: &[String],
    ) -> Vec<String> {
        let mut missing = Vec::new();
        for f in arr(&row.manifest, "settings") {
            if f.get("required") == Some(&Value::Bool(true)) && !settings.contains_key(s(f, "key"))
            {
                missing.push(s(f, "label").to_owned());
            }
        }
        for x in arr(&row.manifest, "secrets") {
            if x.get("required") == Some(&Value::Bool(true))
                && !set_secrets.iter().any(|k| k == s(x, "key"))
            {
                missing.push(s(x, "label").to_owned());
            }
        }
        missing
    }

    /// `secretsSet`.
    async fn secrets_set(&self, row: &PackageRow, names: Option<&[String]>) -> Res<Vec<String>> {
        let declared = arr(&row.manifest, "secrets");
        if declared.is_empty() {
            return Ok(Vec::new());
        }
        let fetched;
        let names = if let Some(n) = names {
            n
        } else {
            fetched = self.vault.system_secret_names().await?;
            &fetched
        };
        Ok(declared
            .iter()
            .map(|x| s(x, "key"))
            .filter(|k| names.contains(&Self::secret_name(&row.name, k)))
            .map(str::to_owned)
            .collect())
    }

    /// `configure`: settings, approvals and enabled, checked, then one write.
    ///
    /// # Errors
    /// Node's refusals; nothing is saved when a check fails.
    #[allow(clippy::too_many_lines, clippy::cognitive_complexity)] // Node's checks, in Node's order
    pub async fn configure(&self, name: &str, change: &Change, actor: &str) -> Res<PackageRow> {
        let row = self.require_row(name).await?;
        let m = &row.manifest;
        let hash_arg = |v: &Option<Value>| {
            v.as_ref()
                .and_then(Value::as_str)
                .filter(|h| is_content_hash(h))
                .map(str::to_owned)
        };
        if change.approve_contributions.is_some() {
            if !has_contributions(m) {
                return Err(PluginPackageError::new(
                    "invalid",
                    format!(
                        "{name} declares no commands, schedules, events, prompt, context or roles; there is nothing to approve"
                    ),
                ));
            }
            if hash_arg(&change.approve_contributions).is_none() {
                return Err(PluginPackageError::new(
                    "invalid",
                    "approveContributions takes the contributions hash you reviewed (\"sha256:<64 hex>\", shown as contributions.hash), not true: what the package adds is approved only while it still hashes to it",
                ));
            }
        }
        if change.approve_content.is_some() && hash_arg(&change.approve_content).is_none() {
            return Err(PluginPackageError::new(
                "invalid",
                "approveContent takes the content hash you reviewed (\"sha256:<64 hex>\", shown as actualHash), not true: the files are approved only while they still hash to it",
            ));
        }
        let in_process = runtime_of(m) == "in-process";
        if change.approve_in_process.is_some() {
            if !in_process {
                return Err(PluginPackageError::new(
                    "invalid",
                    format!(
                        "{name} runs as a sandboxed package; approveInProcess is only for runtime \"in-process\""
                    ),
                ));
            }
            // D14: this host never runs JavaScript in its process, so there is nothing to approve here.
            if !crate::in_process::is_wasm_in_process(m) {
                return Err(PluginPackageError::new(
                    "incomplete",
                    format!("{name}: {IN_PROCESS_RUST_PROBLEM}"),
                ));
            }
            if hash_arg(&change.approve_in_process).is_none() {
                return Err(PluginPackageError::new(
                    "invalid",
                    "approveInProcess takes the content hash you reviewed (\"sha256:<64 hex>\", the approved contentHash), not true: running in the server process is approved for those bytes only",
                ));
            }
        }
        let approved_host_scopes = match &change.approve_host_scopes {
            Some(v) => Some(Self::check_host_scope_approval(m, v)?),
            None => row.approved_host_scopes.clone(),
        };
        let mut settings = row.settings.clone();
        if let Some(values) = &change.settings {
            let Some(values) = values.as_object() else {
                return Err(PluginPackageError::new(
                    "invalid",
                    "Settings must be an object",
                ));
            };
            let mut merged = row.settings.clone();
            merged.extend(values.clone());
            settings =
                validate_record_data(arr(m, "settings"), &Value::Object(merged)).map_err(|p| {
                    PluginPackageError::new("invalid", "The settings do not fit the package")
                        .with(p, Value::Null)
                })?;
        }
        let enabled = change.enabled.unwrap_or(row.enabled);
        let enabling = enabled && !row.enabled;
        let marketplace = row.origin.as_ref().map(|o| s(o, "source")) == Some("marketplace");
        if (enabling || change.approve_content.is_some() || change.approve_in_process.is_some())
            && marketplace
            && let Some(r) = self.host.package_revocation(name, &row.version).await?
        {
            let reason = if r.reason.is_empty() {
                "no reason given"
            } else {
                &r.reason
            };
            return Err(PluginPackageError::new(
                "incomplete",
                format!(
                    "{name} {} is revoked by the marketplace ({reason}); it cannot be enabled or approved. Upgrade to a version that is not revoked",
                    row.version
                ),
            ));
        }
        if enabling && in_process && !crate::in_process::is_wasm_in_process(m) {
            return Err(PluginPackageError::new(
                "incomplete",
                format!("{name} cannot be enabled. {IN_PROCESS_RUST_PROBLEM}"),
            ));
        }
        if enabling && let Some(problem) = node_server_problem(m, Some(&self.package_dir(name))) {
            return Err(PluginPackageError::new(
                "incomplete",
                format!("{name} cannot be enabled. {problem}"),
            ));
        }
        if enabling
            && let (_, _, Some(problem)) =
                sandbox_plan(&row.manifest, row.origin.as_ref(), &self.cfg.sandbox)
        {
            return Err(PluginPackageError::new(
                "incomplete",
                format!("{name} cannot be enabled. {problem}"),
            ));
        }
        if enabled {
            let set = self.secrets_set(&row, None).await?;
            let missing = Self::missing_configuration(&row, &settings, &set);
            if !missing.is_empty() {
                let problems = missing.iter().map(|x| format!("{x}: required")).collect();
                return Err(PluginPackageError::new(
                    "incomplete",
                    format!("Set {} before enabling {name}", missing.join(", ")),
                )
                .with(problems, Value::Null));
            }
        }
        if enabling {
            let ok: HashSet<&str> = approved_host_scopes
                .iter()
                .flatten()
                .map(String::as_str)
                .collect();
            let unapproved: Vec<&str> = arr(m, "host")
                .iter()
                .filter_map(Value::as_str)
                .filter(|x| !ok.contains(x))
                .collect();
            if !unapproved.is_empty() {
                let problems = unapproved
                    .iter()
                    .map(|x| format!("host: {x} not approved"))
                    .collect();
                return Err(PluginPackageError::new(
                    "incomplete",
                    format!(
                        "Approve the host API scopes {} before enabling {name} (approveHostScopes)",
                        unapproved.join(", ")
                    ),
                )
                .with(problems, Value::Null));
            }
        }
        let dir = self.package_dir(name);
        let hash_now = || hash_package_content(&dir, name, &row.version, false).map_err(|e| io(&e));
        let mut content_hash = row.content_hash.clone();
        let mut signed_by = row.signed_by.clone();
        let mut signature_hash = row.signature_hash.clone();
        let refuse_unsigned = |check: &SignatureCheck, doing: &str| -> Res<()> {
            if matches!(
                check,
                SignatureCheck::Untrusted {
                    status: "revoked",
                    ..
                }
            ) {
                return Err(PluginPackageError::new(
                    "incomplete",
                    format!(
                        "{}; {doing} it is refused until it is signed again by a trusted key, or its signature file is removed",
                        shortfall(name, check)
                    ),
                ));
            }
            if !self.cfg.require_signature || matches!(check, SignatureCheck::Valid { .. }) {
                return Ok(());
            }
            Err(PluginPackageError::new(
                "incomplete",
                format!(
                    "{}; plugins.requireSignature refuses {doing} it until it carries a valid signature by a trusted publisher",
                    shortfall(name, check)
                ),
            ))
        };
        let approving = hash_arg(&change.approve_content);
        if let Some(reviewed) = &approving {
            let actual = hash_now()?;
            if &actual != reviewed {
                return Err(PluginPackageError::new(
                    "conflict",
                    format!("The files of {name} hash to {actual}, not to the reviewed {reviewed}: they changed since they were reviewed; review them again"),
                )
                .with(vec![format!("approveContent: reviewed {reviewed}, actual {actual}")], json!({ "actualHash": actual })));
            }
            let sig = self
                .signature_state(&dir, &actual, row.origin.as_ref())
                .await?;
            if let Some(bad) = &sig.malformed {
                return Err(PluginPackageError::new(
                    "invalid",
                    format!("{bad}; remove it or sign the package again before approving"),
                ));
            }
            refuse_unsigned(&sig.check, "approving")?;
            signed_by = match &sig.check {
                SignatureCheck::Valid { publisher, .. } => Some(publisher.clone()),
                _ => None,
            };
            signature_hash = sig.sha256;
            content_hash = Some(actual);
        } else if enabling {
            let actual = hash_now()?;
            if let Some(recorded) = &row.content_hash
                && &actual != recorded
            {
                return Err(PluginPackageError::new(
                    "incomplete",
                    format!("{name} was modified since it was approved (hash mismatch: recorded {recorded}, actual {actual}); approve its content before enabling it"),
                )
                .with(vec![format!("contentHash: recorded {recorded}, actual {actual}")], json!({ "actualHash": actual })));
            }
            let sig = self
                .signature_state(&dir, &actual, row.origin.as_ref())
                .await?;
            if let Some(bad) = &sig.malformed {
                return Err(PluginPackageError::new(
                    "incomplete",
                    format!("{bad}; remove it or sign the package again before enabling {name}"),
                ));
            }
            if row.content_hash.is_some() && sig.sha256 != row.signature_hash {
                return Err(PluginPackageError::new(
                    "incomplete",
                    format!(
                        "{SIGNATURE_FILE} of {name} changed since its content was approved (recorded {}, actual {}); approve its content before enabling it",
                        row.signature_hash.as_deref().unwrap_or("none"),
                        sig.sha256.as_deref().unwrap_or("none")
                    ),
                )
                .with(Vec::new(), json!({ "actualHash": actual })));
            }
            refuse_unsigned(&sig.check, "enabling")?;
        }
        // Running in the server process is approved for one content hash: other content clears it.
        let in_process_cleared =
            row.in_process_approved_hash.is_some() && content_hash != row.in_process_approved_hash;
        let mut in_process_approved = if in_process_cleared {
            None
        } else {
            row.in_process_approved_hash.clone()
        };
        let approving_in_process = hash_arg(&change.approve_in_process);
        if let Some(reviewed) = &approving_in_process {
            if content_hash.as_ref() != Some(reviewed) {
                let shown = content_hash.as_deref().unwrap_or("not pinned yet");
                return Err(PluginPackageError::new(
                    "conflict",
                    format!("{name}'s approved content is {shown}, not the reviewed {reviewed}: approve running in the server process for the approved content"),
                )
                .with(vec![format!("approveInProcess: reviewed {reviewed}, approved content {}", content_hash.as_deref().unwrap_or("none"))], Value::Null));
            }
            let actual = if approving.is_some() {
                reviewed.clone()
            } else {
                hash_now()?
            };
            if &actual != reviewed {
                return Err(PluginPackageError::new(
                    "conflict",
                    format!("The files of {name} hash to {actual}, not to the reviewed {reviewed}: they changed since they were approved; review them and approve their content first"),
                )
                .with(vec![format!("approveInProcess: reviewed {reviewed}, actual {actual}")], json!({ "actualHash": actual })));
            }
            if approving.is_none() {
                let sig = self
                    .signature_state(&dir, &actual, row.origin.as_ref())
                    .await?;
                if let Some(bad) = &sig.malformed {
                    return Err(PluginPackageError::new(
                        "invalid",
                        format!(
                            "{bad}; remove it or sign the package again before approving it to run in the server process"
                        ),
                    ));
                }
                if sig.sha256 != signature_hash {
                    return Err(PluginPackageError::new(
                        "incomplete",
                        format!("{SIGNATURE_FILE} of {name} changed since its content was approved; approve its content first"),
                    )
                    .with(Vec::new(), json!({ "actualHash": actual })));
                }
                refuse_unsigned(&sig.check, "approving")?;
            }
            in_process_approved = Some(reviewed.clone());
        }
        if in_process
            && change.enabled == Some(true)
            && (content_hash.is_none() || in_process_approved != content_hash)
        {
            return Err(PluginPackageError::new(
                "incomplete",
                format!(
                    "{name} runs in the server process, with the server's full authority: approve that for its content first (approveInProcess: \"{}\"), then enable it",
                    content_hash.as_deref().unwrap_or("<its content hash>")
                ),
            ));
        }
        let mut approved_contributions = row.approved_contributions_hash.clone();
        let mut contributions_cleared = false;
        let approving_contributions = hash_arg(&change.approve_contributions);
        if has_contributions(m)
            && (approving_contributions.is_some() || approving.is_some() || enabling)
        {
            let current = read_contributions(m, &dir)
                .map_err(|e| {
                    PluginPackageError::new(
                        "invalid",
                        format!("The contributions of {name} cannot be read: {e}"),
                    )
                })?
                .0;
            let cur = current.clone().unwrap_or_default();
            if let Some(reviewed) = &approving_contributions {
                if Some(reviewed) != current.as_ref() {
                    return Err(PluginPackageError::new(
                        "conflict",
                        format!("The contributions of {name} hash to {cur}, not to the reviewed {reviewed}: they changed since they were reviewed; review them again"),
                    )
                    .with(vec![format!("approveContributions: reviewed {reviewed}, actual {cur}")], json!({ "contributionsHash": current })));
                }
                approved_contributions = Some(reviewed.clone());
            } else if approved_contributions.is_some() && approved_contributions != current {
                approved_contributions = None;
                contributions_cleared = true;
            }
            if enabling && approved_contributions != current {
                return Err(PluginPackageError::new(
                    "conflict",
                    format!("{name} adds commands, schedules, events, prompt text or turn context for every user: review them and approve them first (approveContributions: \"{cur}\"), then enable it"),
                )
                .with(vec![format!("approveContributions: required, contributions hash {cur}")], json!({ "contributionsHash": current })));
            }
        }
        let approval = self.protection_approval(name).await?;
        let cap_before =
            effective_max_protection(m, &granted(m, row.approved_host_scopes.as_deref()));
        let cap_after = effective_max_protection(m, &granted(m, approved_host_scopes.as_deref()));
        let mut tx = self.db.begin().await?;
        let written = sqlx::query(
            "UPDATE plugin_packages SET settings = $2::jsonb, enabled = $3, content_hash = $4, signature_hash = $5, signed_by = $6,
               approved_host_scopes = $7::jsonb, approved_contributions_hash = $8,
               in_process_approved_hash = CASE WHEN $11::text IS NOT NULL THEN $11 WHEN $9 THEN NULL ELSE in_process_approved_hash END,
               in_process_approved_by = CASE WHEN $11::text IS NOT NULL THEN $12::uuid WHEN $9 THEN NULL ELSE in_process_approved_by END,
               in_process_approved_at = CASE WHEN $11::text IS NOT NULL THEN now() WHEN $9 THEN NULL ELSE in_process_approved_at END,
               updated_at = now()
             WHERE name = $1 AND xmin::text = $10",
        )
        .bind(name)
        .bind(Value::Object(settings.clone()).to_string())
        .bind(enabled)
        .bind(&content_hash)
        .bind(&signature_hash)
        .bind(&signed_by)
        .bind(approved_host_scopes.as_ref().map(|a| json!(a).to_string()))
        .bind(&approved_contributions)
        .bind(in_process_cleared)
        .bind(&row.revision)
        .bind(&approving_in_process)
        .bind(actor)
        .execute(&mut *tx)
        .await?;
        // Checked against the row as read: a write in between (a revocation, an
        // upgrade) must not be overwritten with approvals derived from the old one.
        if written.rows_affected() == 0 {
            return Err(PluginPackageError::new(
                "conflict",
                format!(
                    "{name} changed while this change was checked; nothing was saved, try again"
                ),
            ));
        }
        let mut store_above = (0, 0);
        if cap_after < cap_before && m.get("store").is_some() && approval.is_none() {
            store_above = delete_above(&mut tx, name, cap_after).await?;
        }
        tx.commit().await?;
        if change.enabled.is_some() {
            // The admin decided now.
            Begun::forget(&self.plugins_root(), name);
        }
        if store_above.0 > 0 {
            self.audit(actor, "store_deleted_above_max_protection", name, json!({ "version": row.version, "maxProtection": cap_after, "previous": cap_before, "entries": store_above.0, "users": store_above.1 })).await?;
        }
        if let Some(h) = &approving_contributions {
            self.audit(actor, "contributions_approved", name, json!({ "version": row.version, "hash": h, "previous": row.approved_contributions_hash })).await?;
        }
        if contributions_cleared {
            self.audit(
                actor,
                "contributions_approval_cleared",
                name,
                json!({ "version": row.version, "previous": row.approved_contributions_hash }),
            )
            .await?;
        }
        if approving.is_some() {
            let mut d = json!({ "version": row.version, "from": row.content_hash, "to": content_hash, "signedBy": signed_by, "previousSignedBy": row.signed_by, "signatureHash": signature_hash });
            if in_process_cleared {
                d["inProcessApprovalCleared"] = json!(row.in_process_approved_hash);
            }
            self.audit(actor, "content_approved", name, d).await?;
        }
        if let Some(h) = &approving_in_process {
            self.audit(actor, "in_process_approved", name, json!({ "version": row.version, "hash": h, "signedBy": signed_by, "previous": row.in_process_approved_hash })).await?;
        }
        if change.approve_host_scopes.is_some() {
            self.audit(actor, "host_scopes_approved", name, json!({ "version": row.version, "scopes": approved_host_scopes, "previous": row.approved_host_scopes })).await?;
            let has = |a: Option<&Vec<String>>| {
                a.is_some_and(|a| a.iter().any(|x| x == PLUGIN_MODEL_CLI_TOOLS_APPROVAL))
            };
            let (before, after) = (
                has(row.approved_host_scopes.as_ref()),
                has(approved_host_scopes.as_ref()),
            );
            if before != after {
                let reason = m
                    .get("model")
                    .and_then(|x| x.get("reason"))
                    .cloned()
                    .unwrap_or(Value::Null);
                self.audit(
                    actor,
                    if after {
                        "model_cli_tools_approved"
                    } else {
                        "model_cli_tools_revoked"
                    },
                    name,
                    json!({ "version": row.version, "reason": reason }),
                )
                .await?;
            }
        }
        if let Some(values) = change.settings.as_ref().and_then(Value::as_object) {
            self.audit(
                actor,
                "settings_changed",
                name,
                json!({ "keys": crate::zod::js_keys(values) }),
            )
            .await?;
        }
        if change.enabled.is_some_and(|e| e != row.enabled) {
            self.audit(
                actor,
                if enabled { "enabled" } else { "disabled" },
                name,
                json!({ "version": row.version }),
            )
            .await?;
        }
        if !enabled && row.enabled {
            self.reset_read_levels(name).await?;
        }
        self.host.sync().await;
        self.require_row(name).await
    }

    /// `setSecret`: store, or with `None` or a blank value remove, a declared secret.
    ///
    /// # Errors
    /// `invalid` for an undeclared key, `incomplete` for removing a required one of an enabled package.
    pub async fn set_secret(
        &self,
        name: &str,
        key: &str,
        value: Option<&str>,
        actor: &str,
    ) -> Res<()> {
        let row = self.require_row(name).await?;
        let Some(decl) = arr(&row.manifest, "secrets")
            .iter()
            .find(|x| s(x, "key") == key)
        else {
            return Err(PluginPackageError::new(
                "invalid",
                format!("{name} declares no secret {key}"),
            ));
        };
        let remove = value.is_none_or(|v| octipus_models::js::trim(v).is_empty());
        if remove && decl.get("required") == Some(&Value::Bool(true)) && row.enabled {
            return Err(PluginPackageError::new(
                "incomplete",
                format!(
                    "{} is required while {name} is enabled; disable it first",
                    s(decl, "label")
                ),
            ));
        }
        let secret = Self::secret_name(name, key);
        match value.filter(|_| !remove) {
            None => {
                if self.vault.system_secret_names().await?.contains(&secret) {
                    self.vault.delete_system_secret(&secret).await?;
                }
            }
            Some(v) => {
                self.vault
                    .set_system_secret(
                        &secret,
                        v,
                        &format!("Secret {key} of plugin package {name}"),
                        &["system", "plugin"],
                    )
                    .await?;
            }
        }
        self.audit(
            actor,
            if remove {
                "secret_removed"
            } else {
                "secret_set"
            },
            name,
            json!({ "key": key }),
        )
        .await?;
        self.host.sync().await;
        Ok(())
    }

    /// `currentSignature`: the signature over the approved content now.
    async fn current_signature(&self, row: &PackageRow) -> Option<Value> {
        let hash = row.content_hash.as_ref()?;
        match self
            .signature_state(&self.package_dir(&row.name), hash, row.origin.as_ref())
            .await
        {
            Ok(sig) if sig.sha256 != row.signature_hash => Some(
                json!({ "status": "changed", "keyId": null, "publisher": null, "detail": format!("{SIGNATURE_FILE} changed since the content was approved") }),
            ),
            Ok(sig) => Some(status_view(&sig.check)),
            Err(e) => Some(
                json!({ "status": "invalid", "keyId": null, "publisher": null, "detail": format!("Could not read the signature: {}", e.message) }),
            ),
        }
    }

    /// `contributionsView`.
    fn contributions_view(&self, row: &PackageRow) -> Value {
        let m = &row.manifest;
        let binding = self.host.contribution_binding(&row.name);
        let bound = |key: &str| {
            binding
                .as_ref()
                .is_some_and(|(b, _)| b.iter().any(|k| k == key))
        };
        let effect = |tool: &str| {
            m.get("tools")
                .and_then(|t| t.get(tool))
                .and_then(|d| d.get("effect"))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let any = has_contributions(m);
        let runs = if any {
            self.host.last_runs(&row.name)
        } else {
            Map::new()
        };
        let run = |k: &str| runs.get(k).cloned().unwrap_or(Value::Null);
        let mut problems = binding.as_ref().map(|(_, p)| p.clone()).unwrap_or_default();
        let (mut hash, mut prompt_text, mut role_prompts) = (None, None, Vec::new());
        if any {
            match read_contributions(m, &self.package_dir(&row.name)) {
                Ok((h, p, r)) => (hash, prompt_text, role_prompts) = (h, p, r),
                Err(e) => problems.push(format!("Cannot be read: {e}")),
            }
        }
        let approved = any && hash.is_some() && hash == row.approved_contributions_hash;
        let opt = |v: Option<&Value>| v.cloned().unwrap_or(Value::Null);
        json!({
            "hash": hash,
            "approvedHash": row.approved_contributions_hash,
            "approved": approved,
            "commands": arr(m, "commands").iter().map(|c| json!({ "name": c.get("name"), "tool": c.get("tool"), "effect": effect(s(c, "tool")), "description": c.get("description"), "bound": bound(&format!("command:{}", s(c, "name"))) })).collect::<Vec<_>>(),
            "schedules": arr(m, "schedules").iter().map(|x| { let k = format!("schedule:{}", s(x, "id")); json!({ "id": x.get("id"), "cron": x.get("cron"), "tool": x.get("tool"), "effect": effect(s(x, "tool")), "bound": bound(&k), "lastRun": run(&k) }) }).collect::<Vec<_>>(),
            "events": arr(m, "events").iter().map(|e| { let k = format!("event:{}:{}", s(e, "on"), s(e, "tool")); json!({ "on": e.get("on"), "tool": e.get("tool"), "effect": effect(s(e, "tool")), "bound": bound(&k), "lastRun": run(&k) }) }).collect::<Vec<_>>(),
            "prompt": m.get("prompt").map_or(Value::Null, |p| json!({ "file": p.get("file"), "roles": opt(p.get("roles")), "text": prompt_text, "bound": bound("prompt"), "chars": self.host.bound_prompt_chars(&row.name) })),
            "context": m.get("context").map_or(Value::Null, |c| json!({ "tool": c.get("tool"), "effect": effect(s(c, "tool")), "roles": opt(c.get("roles")), "bound": bound("context"), "lastRun": run("context") })),
            "roles": arr(m, "roles").iter().map(|r| {
                let id = s(r, "id");
                json!({
                    "id": id, "displayName": r.get("displayName"), "description": r.get("description"), "lane": r.get("lane"), "tools": opt(r.get("tools")),
                    "coreTools": opt(r.get("coreTools")), "spawns": opt(r.get("spawns")), "spawnedBy": opt(r.get("spawnedBy")),
                    "criticalRules": r.get("criticalRules").cloned().unwrap_or_else(|| json!([])), "readOnly": r.get("readOnly") == Some(&Value::Bool(true)),
                    "limits": opt(r.get("limits")), "prompt": r.get("prompt"),
                    "text": role_prompts.iter().find(|(k, _)| k == id).map(|(_, t)| t.clone()), "bound": bound(&format!("role:{id}")),
                })
            }).collect::<Vec<_>>(),
            "problems": problems,
        })
    }

    /// `agentAuthorship` of each named package (the newest install row with `authoredBy`).
    async fn authorships(&self, names: &[String]) -> Res<Map<String, Value>> {
        let mut out = Map::new();
        if names.is_empty() {
            return Ok(out);
        }
        let iso = format!("to_char(created_at AT TIME ZONE 'UTC', {ISO})");
        let rows: Vec<(Option<String>, Option<String>, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT resource_id, details::text, {iso} FROM audit_log
             WHERE resource_type = 'plugin_package' AND resource_id = ANY($1) AND details->>'op' IN ('installed', 'upgraded')
             ORDER BY created_at DESC"
        )))
        .bind(names)
        .fetch_all(&self.db)
        .await?;
        let mut seen = HashSet::new();
        for (name, details, at) in rows {
            let Some(name) = name.filter(|n| seen.insert(n.clone())) else {
                continue;
            };
            let details: Value = details
                .and_then(|d| serde_json::from_str(&d).ok())
                .unwrap_or_default();
            let by = details.get("authoredBy").cloned().unwrap_or(Value::Null);
            if s(&by, "kind") == "agent" && by.get("userId").is_some_and(Value::is_string) {
                out.insert(name, json!({ "userId": by["userId"], "sessionId": by.get("sessionId").cloned().unwrap_or(Value::Null), "agentId": by.get("agentId").cloned().unwrap_or(Value::Null), "at": at }));
            }
        }
        Ok(out)
    }

    /// `revocationOf`.
    async fn revocation_of(&self, row: &PackageRow, signature: Option<&Value>) -> Res<Value> {
        let marketplace = row.origin.as_ref().map(|o| s(o, "source")) == Some("marketplace");
        if marketplace
            && let Some(r) = self
                .host
                .package_revocation(&row.name, &row.version)
                .await?
        {
            return Ok(
                json!({ "kind": "package", "keyId": null, "reason": r.reason, "source": "marketplace", "since": r.since }),
            );
        }
        let Some(sig) = signature.filter(|x| s(x, "status") == "revoked") else {
            return Ok(Value::Null);
        };
        let Some(key_id) = sig.get("keyId").and_then(Value::as_str) else {
            return Ok(Value::Null);
        };
        if marketplace && let Some(k) = self.host.key_revocation(key_id).await? {
            return Ok(
                json!({ "kind": "key", "keyId": key_id, "reason": k.reason, "source": "marketplace", "since": k.since }),
            );
        }
        let detail = s(sig, "detail")
            .strip_prefix("Signed, but ")
            .unwrap_or(s(sig, "detail"));
        Ok(
            json!({ "kind": "key", "keyId": key_id, "reason": detail, "source": "config", "since": null }),
        )
    }

    /// `viewOf`: the `PluginPackageView` of a row.
    #[allow(clippy::too_many_lines)] // Node's viewOf, field by field
    async fn view_of(
        &self,
        row: &PackageRow,
        secrets: Vec<String>,
        authored_by: Value,
    ) -> Res<Value> {
        let signature = self.current_signature(row).await;
        let runtime = runtime_of(&row.manifest).to_owned();
        let in_process = runtime == "in-process";
        // D14: a JavaScript entry is never loaded here.
        let js_in_process = in_process && !crate::in_process::is_wasm_in_process(&row.manifest);
        let (mut problem, connected, in_process_view) = if in_process {
            let approved = in_process_approved(row);
            let (problem, loaded) = if js_in_process {
                (Some(IN_PROCESS_RUST_PROBLEM.to_owned()), false)
            } else if !row.enabled {
                (None, false)
            } else if !approved {
                (Some(IN_PROCESS_UNAPPROVED_PROBLEM.to_owned()), false)
            } else {
                (
                    self.host.server_problem(&row.name),
                    self.host.connected(&row.name),
                )
            };
            let view = json!({ "approved": approved, "approvedHash": row.in_process_approved_hash, "approvedBy": row.in_process_approved_by, "approvedAt": row.in_process_approved_at, "loaded": loaded });
            (problem, loaded, view)
        } else {
            (
                if row.enabled {
                    self.host.server_problem(&row.name)
                } else {
                    None
                },
                self.host.connected(&row.name),
                Value::Null,
            )
        };
        let dir = self.package_dir(&row.name);
        if problem.is_none() {
            problem = node_server_problem(&row.manifest, Some(&dir)).map(str::to_owned);
        }
        let mut actual_hash = None;
        if !row.enabled && !js_in_process {
            if let Some(recorded) = &row.content_hash
                && let Ok(now) = hash_package_content(&dir, &row.name, &row.version, false)
            {
                if &now != recorded {
                    problem = Some(CONTENT_MISMATCH_PROBLEM.to_owned());
                    actual_hash = Some(now);
                } else if signature
                    .as_ref()
                    .is_some_and(|x| s(x, "status") == "changed")
                {
                    problem = Some(SIGNATURE_FILE_CHANGED_PROBLEM.to_owned());
                    actual_hash = Some(now);
                }
            }
        } else if matches!(
            problem.as_deref(),
            Some(CONTENT_MISMATCH_PROBLEM | SIGNATURE_FILE_CHANGED_PROBLEM)
        ) {
            actual_hash = hash_package_content(&dir, &row.name, &row.version, false).ok();
        }
        let enforcement = sandbox_plan(&row.manifest, row.origin.as_ref(), &self.cfg.sandbox);
        let permissions = package_permissions(&row.manifest, &dir);
        let declarations = declaration_items(
            &permissions,
            &row.manifest,
            Some((enforcement.1.as_deref(), enforcement.2.as_deref())),
        );
        let model_cli_tools = declares_trusted_input(&row.manifest).then(|| {
            let approved = row.approved_host_scopes.iter().flatten().any(|x| x == PLUGIN_MODEL_CLI_TOOLS_APPROVAL);
            let complete = |a: &[String]| a.iter().any(|x| x == "model:complete");
            let declared = arr(&row.manifest, "host").iter().any(|x| x == "model:complete");
            json!({
                "reason": row.manifest.get("model").map(|x| s(x, "reason")).unwrap_or_default(),
                "approved": approved,
                "active": approved && declared && complete(row.approved_host_scopes.as_deref().unwrap_or_default()),
                "sourcesWarning": sources_warning(&row.manifest),
            })
        });
        let revocation = self.revocation_of(row, signature.as_ref()).await?;
        let signed_by = signature
            .as_ref()
            .filter(|x| s(x, "status") == "valid")
            .and_then(|x| x.get("publisher").cloned())
            .unwrap_or(Value::Null);
        Ok(json!({
            "name": row.name,
            "version": row.version,
            "manifest": row.manifest,
            // An in-process plugin never runs here: shown off, whatever the row says.
            "enabled": row.enabled && !js_in_process,
            "settings": row.settings,
            "secretsSet": secrets,
            "problem": problem,
            "network": network_status(&row.manifest, row.origin.as_ref(), &self.cfg.sandbox),
            "connected": connected,
            "contentHash": row.content_hash,
            "actualHash": actual_hash,
            "signedBy": signed_by,
            "signature": signature,
            "runtime": runtime,
            "inProcess": in_process_view,
            "contributions": self.contributions_view(row),
            "approvedHostScopes": row.approved_host_scopes,
            "modelCliTools": model_cli_tools,
            "authoredBy": authored_by,
            "origin": row.origin,
            "revocation": revocation,
            "declarations": declarations,
            "installedBy": row.installed_by,
            "installedAt": row.installed_at,
            "updatedAt": row.updated_at,
        }))
    }

    /// `listPackages`, then a disabled card for each `~/.octipus/extensions` entry.
    ///
    /// # Errors
    /// A database or vault failure.
    pub async fn list_packages(&self) -> Res<Vec<Value>> {
        let rows = self.rows().await?;
        let names = if rows.iter().any(|r| !arr(&r.manifest, "secrets").is_empty()) {
            Some(self.vault.system_secret_names().await?)
        } else {
            None
        };
        let authors = self
            .authorships(&rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>())
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let secrets = self
                .secrets_set(row, Some(names.as_deref().unwrap_or_default()))
                .await?;
            out.push(
                self.view_of(
                    row,
                    secrets,
                    authors.get(&row.name).cloned().unwrap_or(Value::Null),
                )
                .await?,
            );
        }
        out.extend(self.extension_cards());
        Ok(out)
    }

    /// `packageView`.
    ///
    /// # Errors
    /// `not_found`, or a database or vault failure.
    pub async fn package_view(&self, name: &str) -> Res<Value> {
        let row = self.require_row(name).await?;
        let secrets = self.secrets_set(&row, None).await?;
        let author = self
            .authorships(std::slice::from_ref(&row.name))
            .await?
            .remove(&row.name)
            .unwrap_or(Value::Null);
        self.view_of(&row, secrets, author).await
    }

    /// The `~/.octipus/extensions` entries (`discoverInDir`), each a disabled card.
    #[must_use]
    pub fn extension_cards(&self) -> Vec<Value> {
        let Some(dir) = &self.cfg.extensions_dir else {
            return Vec::new();
        };
        let Ok(read) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut found: Vec<(String, PathBuf)> = Vec::new();
        for item in read.flatten() {
            let file = item.file_name().to_string_lossy().into_owned();
            if file.starts_with('.') || file.starts_with('_') {
                continue;
            }
            let path = item.path();
            match std::fs::metadata(&path) {
                Ok(m) if m.is_file() && Path::new(&file).extension().is_some_and(|x| x == "ts") => {
                    found.push((file.trim_end_matches(".ts").to_owned(), path));
                }
                Ok(m) if m.is_dir() && path.join("index.ts").exists() => {
                    found.push((file, path.join("index.ts")));
                }
                _ => {}
            }
        }
        found.sort();
        found
            .into_iter()
            .map(|(name, entry)| extension_card(&name, &entry))
            .collect()
    }

    /// `bundledDir`.
    fn bundled_dir(&self, name: &str) -> Option<PathBuf> {
        let root = self.cfg.bundled_root.as_ref()?;
        let ok = crate::zod::re(r"^[a-z][a-z0-9-]{1,49}$").is_match(name)
            && SHIPPED_PLUGINS.contains(&name);
        let dir = root.join(name);
        (ok && dir.join(MANIFEST_FILE).exists()).then_some(dir)
    }

    /// `installedFromBundle`.
    async fn installed_from_bundle(&self, row: &PackageRow, dir: &Path) -> Res<bool> {
        let last: Option<Option<String>> = sqlx::query_scalar(
            "SELECT details->>'source' FROM audit_log WHERE resource_type = 'plugin_package' AND resource_id = $1 AND details->>'op' IN ('installed', 'upgraded') ORDER BY created_at DESC LIMIT 1",
        )
        .bind(&row.name)
        .fetch_optional(&self.db)
        .await?;
        if last.flatten().as_deref() == Some(&format!("bundled:{}", row.name)) {
            return Ok(true);
        }
        Ok(row.content_hash.as_ref().is_some_and(|h| {
            hash_package_content(dir, &row.name, &row.version, false).is_ok_and(|now| &now == h)
        }))
    }

    /// `listBundled`.
    ///
    /// # Errors
    /// A database failure.
    pub async fn list_bundled(&self) -> Res<Vec<Value>> {
        let Some(root) = &self.cfg.bundled_root else {
            return Ok(Vec::new());
        };
        let mut names: Vec<String> = std::fs::read_dir(root)
            .map(|r| {
                r.flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        let mut out = Vec::new();
        for name in names {
            let Some(dir) = self.bundled_dir(&name) else {
                continue;
            };
            let row = self.find_row(&name).await?;
            let ours = match &row {
                Some(r) => self.installed_from_bundle(r, &dir).await?,
                None => false,
            };
            let mut state = Map::new();
            state.insert(
                "installed".into(),
                row.as_ref()
                    .filter(|_| ours)
                    .map_or(Value::Null, |r| r.version.clone().into()),
            );
            if row.is_some() && !ours {
                state.insert("taken".into(), Value::Bool(true));
            }
            let mut view = match Self::read_manifest(&dir) {
                Ok(m) => {
                    json!({ "name": m["name"], "version": m["version"], "title": m["title"], "description": m["description"], "host": m.get("host").cloned().unwrap_or_else(|| json!([])), "network": m.get("network").cloned().unwrap_or_else(|| json!([])) })
                }
                Err(e) => {
                    json!({ "name": name, "version": "", "title": name, "description": "", "host": [], "network": [], "problem": e.message })
                }
            };
            if let Some(o) = view.as_object_mut() {
                o.extend(state);
            }
            out.push(view);
        }
        Ok(out)
    }

    /// `installBundled`.
    ///
    /// # Errors
    /// `not_found` for a name Octipus does not ship, `conflict` when another package holds the name, or an install refusal.
    pub async fn install_bundled(
        &self,
        name: &str,
        actor: &str,
        upgrade: bool,
    ) -> Res<(PackageRow, Vec<String>)> {
        let (dir, mut opts) = self.bundled_source(name).await?;
        opts.upgrade = upgrade;
        self.install_from_directory(&dir, actor, &opts).await
    }

    /// A bundled plugin's directory and install options (`resolveSource({ bundled })`).
    ///
    /// # Errors
    /// `not_found` for a name Octipus does not ship, `conflict` when another package holds the name.
    pub async fn bundled_source(&self, name: &str) -> Res<(PathBuf, InstallOptions)> {
        let Some(dir) = self.bundled_dir(name) else {
            return Err(PluginPackageError::new(
                "not_found",
                format!(
                    "No bundled plugin named {}",
                    octipus_models::js::stringify(&Value::from(name))
                ),
            ));
        };
        if let Some(row) = self.find_row(name).await?
            && !self.installed_from_bundle(&row, &dir).await?
        {
            return Err(PluginPackageError::new(
                "conflict",
                format!(
                    "The name {name} is taken by another package, not the bundled one; uninstall it first"
                ),
            ));
        }
        let opts = InstallOptions {
            expect_name: Some(name.to_owned()),
            source: Some(format!("bundled:{name}")),
            origin: Some(json!({ "source": "bundled" })),
            ..InstallOptions::default()
        };
        Ok((dir, opts))
    }
}

/// A `~/.octipus/extensions` entry as a `PluginPackageView`, disabled with [`EXTENSION_PROBLEM`].
fn extension_card(name: &str, entry: &Path) -> Value {
    let at = std::fs::metadata(entry)
        .and_then(|m| m.modified())
        .map(|t| {
            chrono::DateTime::<chrono::Utc>::from(t)
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string()
        })
        .unwrap_or_default();
    let detail = entry.display().to_string();
    json!({
        "name": name,
        "version": "",
        "manifest": { "name": name, "version": "", "apiVersion": crate::manifest::PLUGIN_PACKAGE_API_VERSION, "title": name, "description": format!("Extension {detail}"), "runtime": "in-process" },
        "enabled": false,
        "settings": {},
        "secretsSet": [],
        "problem": EXTENSION_PROBLEM,
        "network": { "state": "refused", "detail": EXTENSION_PROBLEM },
        "connected": false,
        "contentHash": null,
        "actualHash": null,
        "signedBy": null,
        "signature": null,
        "runtime": "in-process",
        "inProcess": { "approved": false, "approvedHash": null, "approvedBy": null, "approvedAt": null, "loaded": false },
        "contributions": { "hash": null, "approvedHash": null, "approved": false, "commands": [], "schedules": [], "events": [], "prompt": null, "context": null, "roles": [], "problems": [] },
        "approvedHostScopes": null,
        "modelCliTools": null,
        "authoredBy": null,
        "origin": { "source": "extension", "path": detail },
        "revocation": null,
        "declarations": [{ "id": "runtime", "kind": "runtime", "label": "Runs inside the Octipus server process", "detail": "runtime: in-process", "guidance": EXTENSION_PROBLEM }],
        "installedBy": null,
        "installedAt": at,
        "updatedAt": at,
    })
}

/// `keptSettings`: the previous settings the new version still declares and accepts.
fn kept_settings(manifest: &Value, previous: &Map<String, Value>) -> Map<String, Value> {
    let mut kept = Map::new();
    for field in arr(manifest, "settings") {
        let key = s(field, "key");
        let Some(value) = previous.get(key) else {
            continue;
        };
        let mut f = field.clone();
        f["required"] = Value::Bool(false);
        if let Ok(v) = validate_record_data(&[f], &json!({ key: value })) {
            kept.extend(v);
        }
    }
    kept
}

/// `pluginStoreRepository.deletePackage`: (entries, users).
// Not generic over `sqlx::Acquire`: its higher-ranked bound made every
// caller's future fail `Send` ("not general enough"), so no axum handler
// could await an install.
async fn delete_store(conn: &mut sqlx::PgConnection, name: &str) -> Res<(u64, usize)> {
    let users: Vec<String> = sqlx::query_scalar(
        "DELETE FROM plugin_store WHERE package_name = $1 RETURNING user_id::text",
    )
    .bind(name)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM plugin_store_usage WHERE package_name = $1")
        .bind(name)
        .execute(conn)
        .await?;
    Ok((
        users.len() as u64,
        users.iter().collect::<BTreeSet<_>>().len(),
    ))
}

/// `pluginStoreRepository.deleteAbove`: (entries, users), the usage recounted.
async fn delete_above(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    name: &str,
    level: u8,
) -> Res<(u64, usize)> {
    let users: Vec<String> = sqlx::query_scalar("DELETE FROM plugin_store WHERE package_name = $1 AND protection_level > $2 RETURNING user_id::text")
        .bind(name)
        .bind(i16::from(level))
        .fetch_all(&mut **tx)
        .await?;
    if !users.is_empty() {
        sqlx::query("DELETE FROM plugin_store_usage WHERE package_name = $1")
            .bind(name)
            .execute(&mut **tx)
            .await?;
        sqlx::query(
            "INSERT INTO plugin_store_usage (package_name, user_id, workspace_id, bytes, entries)
             SELECT package_name, user_id, workspace_id, coalesce(sum(size_bytes), 0), count(*)::int
             FROM plugin_store WHERE package_name = $1 GROUP BY package_name, user_id, workspace_id",
        )
        .bind(name)
        .execute(&mut **tx)
        .await?;
    }
    Ok((
        users.len() as u64,
        users.iter().collect::<BTreeSet<_>>().len(),
    ))
}

/// `upgradeStore`: what the store of an upgraded package keeps, in the upgrade's transaction.
async fn upgrade_store(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    name: &str,
    manifest: &Value,
    handover: Option<&str>,
) -> Res<Map<String, Value>> {
    let mut out = Map::new();
    if handover == Some("delete") || manifest.get("store").is_none() {
        let (entries, users) = delete_store(tx, name).await?;
        if entries > 0 {
            let reason = if handover == Some("delete") {
                "publisher_changed"
            } else {
                "store_removed"
            };
            out.insert(
                "storeDeleted".into(),
                json!({ "reason": reason, "entries": entries, "users": users }),
            );
        }
        return Ok(out);
    }
    let approval: Option<String> = sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1")
        .bind(format!("plugin-protection:{name}"))
        .fetch_optional(&mut **tx)
        .await?;
    let row_text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(row_sql("WHERE name = $1")))
        .bind(name)
        .fetch_one(&mut **tx)
        .await?;
    let row: PackageRow = serde_json::from_str(&row_text)
        .map_err(|e| PluginPackageError::new("internal", e.to_string()))?;
    let approval: Option<Value> = approval.and_then(|t| serde_json::from_str(&t).ok());
    let cap = approved_protection_level(&row, approval.as_ref());
    if approval.is_none() {
        let (entries, users) = delete_above(tx, name, cap).await?;
        if entries > 0 {
            out.insert("storeDeleted".into(), json!({ "reason": "above_max_protection", "maxProtection": cap, "entries": entries, "users": users }));
        }
    }
    if handover == Some("keep") {
        let (bytes, entries, users): (i64, i64, i64) = sqlx::query_as(
            "SELECT coalesce(sum(bytes), 0)::bigint, coalesce(sum(entries), 0)::bigint, count(DISTINCT user_id) FROM plugin_store_usage WHERE package_name = $1 AND entries > 0",
        )
        .bind(name)
        .fetch_one(&mut **tx)
        .await?;
        out.insert(
            "storeHandedOver".into(),
            json!({ "entries": entries, "users": users, "bytes": bytes }),
        );
    }
    Ok(out)
}

/// The status word of a check (`SignatureCheck['status']`).
fn check_status(check: &SignatureCheck) -> String {
    status_view(check)
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("invalid")
        .to_owned()
}

impl<H: HostState, V: PluginVault> PluginPackages<H, V> {
    /// An audit row by the host itself; failing to write it is logged, never
    /// a reason to refuse or allow a start (`auditQuietly`).
    async fn audit_quietly(&self, op: &str, name: &str, details: Value) {
        if let Err(err) = self.audit(SYSTEM_USER_ID, op, name, details).await {
            tracing::error!(pkg = name, op, %err, "Plugin package audit row could not be written");
        }
    }

    /// `auditOnce`: a refused start is audited once per `key` (which starts
    /// with `<package>\n`), so a crash-looping restart does not flood the log.
    async fn audit_once(&self, key: String, op: &str, name: &str, details: Value) {
        {
            let mut seen = self
                .audited
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if seen.contains(&key) {
                return;
            }
            if seen.len() >= MAX_AUDITED {
                seen.clear();
            }
            seen.insert(key);
        }
        self.audit_quietly(op, name, details).await;
    }

    /// `forgetMismatches`: let a package's next refused start be audited again.
    pub fn forget_refusals(&self, name: &str) {
        let prefix = format!("{name}\n");
        self.audited
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|k| !k.starts_with(&prefix));
    }

    /// `checkPackageBeforeStart`: why `name` may not start now, or `None`.
    /// Its sandbox, its files against the approved hash (pinned on first
    /// use), a marketplace revocation of its version, a revoked key, its
    /// signature. A `wasm` package runs in wasmtime here, so it takes the same
    /// checks without an OS runner; an `in-process` one never starts (D14).
    ///
    /// # Errors
    /// A database failure reading the row.
    #[allow(clippy::too_many_lines)] // Node's checkPackageBeforeStart, step by step
    pub async fn check_before_start(&self, name: &str) -> Res<Option<String>> {
        let Some(mut row) = self.find_row(name).await? else {
            return Ok(Some(format!("Plugin package {name} is not installed")));
        };
        let m = row.manifest.clone();
        let version = row.version.clone();
        match runtime_of(&m) {
            "in-process" if !crate::in_process::is_wasm_in_process(&m) => {
                return Ok(Some(IN_PROCESS_RUST_PROBLEM.to_owned()));
            }
            "package" => {
                if let Some(problem) = node_server_problem(&m, Some(&self.package_dir(name))) {
                    return Ok(Some(problem.to_owned()));
                }
                let (_, runner, problem) = sandbox_plan(&m, row.origin.as_ref(), &self.cfg.sandbox);
                if let Some(problem) = problem {
                    tracing::warn!(pkg = name, %problem, "Plugin package needs a sandbox and none works here; not started");
                    self.audit_once(
                        format!("{name}\nsandbox\n{problem}"),
                        "sandbox_unavailable",
                        name,
                        json!({ "version": version, "problem": problem }),
                    )
                    .await;
                    return Ok(Some(problem));
                }
                if runner.is_none() {
                    tracing::warn!(
                        pkg = name,
                        "Plugin package starts NOT sandboxed (plugins.sandbox is off): it runs as the Octipus server user"
                    );
                }
            }
            _ => {}
        }
        let dir = self.package_dir(name);
        let actual = match hash_package_content(&dir, name, &version, false) {
            Ok(h) => h,
            Err(e) => {
                tracing::error!(pkg = name, err = %e, "Plugin package content could not be hashed; not started");
                return Ok(Some(format!("Could not check the package files: {e}")));
            }
        };
        match row.content_hash.clone() {
            None => {
                // Trust on first use; the signature file is pinned with it.
                let signature_hash = signature_on_disk(&dir).ok().flatten().map(|(_, h)| h);
                let pinned = sqlx::query("UPDATE plugin_packages SET content_hash = $2, signature_hash = $3 WHERE name = $1 AND content_hash IS NULL")
                    .bind(name)
                    .bind(&actual)
                    .bind(&signature_hash)
                    .execute(&self.db)
                    .await?
                    .rows_affected();
                // Only the start that actually pinned it is audited.
                if pinned > 0 {
                    self.audit_quietly(
                        "content_pinned_first_use",
                        name,
                        json!({ "version": version, "hash": actual }),
                    )
                    .await;
                }
                row.signature_hash = signature_hash;
                tracing::info!(pkg = name, %version, hash = %actual, "Plugin package had no content hash; recorded it on first start (trust on first use)");
            }
            Some(recorded) if recorded != actual => {
                tracing::warn!(pkg = name, %version, %recorded, %actual, "Plugin package modified since it was approved (hash mismatch); not started");
                self.audit_once(
                    format!("{name}\n{recorded}\n{actual}"),
                    "content_mismatch",
                    name,
                    json!({ "version": version, "recorded": recorded, "actual": actual }),
                )
                .await;
                return Ok(Some(CONTENT_MISMATCH_PROBLEM.to_owned()));
            }
            Some(_) => {}
        }
        let marketplace = row.origin.as_ref().map(|o| s(o, "source")) == Some("marketplace");
        if marketplace {
            let revoked = match self.host.package_revocation(name, &version).await {
                Ok(r) => r,
                Err(e) => {
                    return Ok(Some(format!(
                        "Could not check whether the package is revoked: {}",
                        e.message
                    )));
                }
            };
            if let Some(r) = revoked {
                tracing::warn!(pkg = name, %version, reason = %r.reason, "Plugin package version is revoked; not started");
                self.audit_once(
                    format!("{name}\npackage-revoked\n{version}"),
                    "package_revoked",
                    name,
                    json!({ "version": version, "reason": r.reason }),
                )
                .await;
                let reason = if r.reason.is_empty() {
                    "no reason given"
                } else {
                    &r.reason
                };
                return Ok(Some(format!(
                    "{name} {version} is revoked by the marketplace ({reason}); it does not start. Upgrade to a version that is not revoked"
                )));
            }
        }
        let sig = match self
            .signature_state(&dir, &actual, row.origin.as_ref())
            .await
        {
            Ok(sig) => sig,
            Err(e) => {
                return Ok(Some(format!(
                    "Could not check the package signature: {}",
                    e.message
                )));
            }
        };
        // Whatever requireSignature says: the one unhashed file must be the canonical signature that was approved.
        if let Some(bad) = &sig.malformed {
            self.audit_once(
                format!("{name}\nsignature-file\n{bad}"),
                "signature_file_refused",
                name,
                json!({ "version": version, "reason": bad }),
            )
            .await;
            return Ok(Some(format!(
                "{bad}; remove it or sign the package again, then approve its content"
            )));
        }
        if sig.sha256 != row.signature_hash {
            let shown = |h: &Option<String>| h.clone().unwrap_or_else(|| "null".into());
            self.audit_once(
                format!(
                    "{name}\nsignature-hash\n{}\n{}",
                    shown(&row.signature_hash),
                    shown(&sig.sha256)
                ),
                "signature_file_mismatch",
                name,
                json!({ "version": version, "recorded": row.signature_hash, "actual": sig.sha256 }),
            )
            .await;
            return Ok(Some(SIGNATURE_FILE_CHANGED_PROBLEM.to_owned()));
        }
        let status = check_status(&sig.check);
        // A revoked key stops it whatever requireSignature says.
        if let SignatureCheck::Untrusted {
            status: "revoked",
            key_id,
            publisher,
            ..
        } = &sig.check
        {
            self.audit_once(
                format!("{name}\nrevoked\n{key_id}"),
                "signature_revoked",
                name,
                json!({ "version": version, "hash": actual, "keyId": key_id, "publisher": publisher }),
            )
            .await;
            return Ok(Some(format!(
                "{}; it does not start until it is signed again by a trusted key (or its signature file is removed and its content approved)",
                shortfall(name, &sig.check)
            )));
        }
        let valid = matches!(sig.check, SignatureCheck::Valid { .. });
        // A marketplace package runs only with a signature its keys.json endorses now.
        if marketplace && !valid {
            let short = match &sig.check {
                SignatureCheck::UnknownKey(id) => format!(
                    "{name} is signed by {id}, which is not a signing key the marketplace's keys.json endorses now"
                ),
                other => shortfall(name, other),
            };
            self.audit_once(
                format!("{name}\nmarketplace-signature\n{actual}\n{status}"),
                "signature_refused",
                name,
                json!({ "version": version, "hash": actual, "status": status, "reason": short, "origin": "marketplace" }),
            )
            .await;
            return Ok(Some(format!(
                "{short}; a package from the marketplace runs only with a valid signature by a signing key its keys.json endorses now"
            )));
        }
        if self.cfg.require_signature && !valid {
            let short = shortfall(name, &sig.check);
            self.audit_once(
                format!("{name}\nsignature\n{actual}\n{short}"),
                "signature_refused",
                name,
                json!({ "version": version, "hash": actual, "status": status, "reason": short }),
            )
            .await;
            return Ok(Some(format!(
                "{short}; plugins.requireSignature runs only packages signed by a trusted publisher"
            )));
        }
        Ok(None)
    }

    /// `serverFor`: what an installed package's server runs as. `None` for
    /// an `in-process` package (it has no server).
    ///
    /// # Errors
    /// A database or vault failure (its secrets cannot be read).
    pub async fn server_spec(&self, row: &PackageRow) -> Res<Option<ServerSpec>> {
        let m = &row.manifest;
        let runtime = runtime_of(m).to_owned();
        if runtime == "in-process" && !crate::in_process::is_wasm_in_process(m) {
            return Ok(None);
        }
        let mut env = Vec::new();
        for f in arr(m, "settings") {
            let key = s(f, "key");
            if let Some(v) = row.settings.get(key) {
                let text = match v {
                    Value::String(t) => t.clone(),
                    other => other.to_string(),
                };
                env.push((crate::manifest::setting_env_name(key), text));
            }
        }
        for sec in arr(m, "secrets") {
            let key = s(sec, "key");
            if let Some(value) = self
                .vault
                .system_secret(&Self::secret_name(&row.name, key))
                .await?
            {
                env.push((key.to_owned(), value));
            }
        }
        let tools: Vec<(String, String)> = m
            .get("tools")
            .and_then(Value::as_object)
            .map(|t| {
                t.iter()
                    .map(|(name, d)| (name.clone(), s(d, "effect").to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        let descriptions: Map<String, Value> = m
            .get("tools")
            .and_then(Value::as_object)
            .map(|t| {
                t.iter()
                    .filter_map(|(name, d)| {
                        let text = octipus_models::js::trim(s(d, "description"));
                        (!text.is_empty()).then(|| (name.clone(), Value::from(text)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let host_scopes = granted(m, row.approved_host_scopes.as_deref());
        let approval = self.protection_approval(&row.name).await?;
        let (required, _, _) = sandbox_plan(m, row.origin.as_ref(), &self.cfg.sandbox);
        let model_cli_tools = host_scopes.iter().any(|x| x == "model:complete")
            && m.get("model")
                .and_then(|x| x.get("trustedInput"))
                .and_then(Value::as_bool)
                == Some(true)
            && row
                .approved_host_scopes
                .as_ref()
                .is_some_and(|a| a.iter().any(|x| x == PLUGIN_MODEL_CLI_TOOLS_APPROVAL));
        Ok(Some(ServerSpec {
            package: row.name.clone(),
            version: row.version.clone(),
            title: s(m, "title").to_owned(),
            runtime,
            manifest: m.clone(),
            dir: self.package_dir(&row.name),
            data_dir: self.data_dir(&row.name),
            env,
            network: arr(m, "network")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            max_protection: approved_protection_level(row, approval.as_ref()),
            host_scopes,
            sandbox_required: required,
            // An in-process plugin runs only while approved for its content.
            enabled: row.enabled && (runtime_of(m) != "in-process" || in_process_approved(row)),
            tools,
            descriptions,
            model_cli_tools,
        }))
    }
}

#[cfg(test)]
mod authoring_tests {
    use super::*;

    #[test]
    fn server_files_stay_inside_the_package() {
        assert!(inside_package("server.mjs") && inside_package("a/../b.mjs"));
        assert!(
            !inside_package("../x.mjs")
                && !inside_package("/etc/x")
                && !inside_package("a/../../x")
        );
        assert!(
            names_a_file("server.mjs")
                && names_a_file("lib/x")
                && !names_a_file("--flag")
                && !names_a_file("https://x/y.js")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_wasm_packages_page_folder_may_hold_more_code() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["p.wasm", "ui/app.js", "ui/lib/a.mjs", "lib/ui/b.js"] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        let found = |pages| entry_problems(dir.path(), "p.wasm", pages).join("\n");
        assert!(found(None).contains("(found lib/ui/b.js, ui/app.js, ui/lib/a.mjs)"));
        assert!(found(Some("ui")).contains("(found lib/ui/b.js)"));
        std::fs::remove_file(dir.path().join("lib/ui/b.js")).unwrap();
        assert_eq!(found(Some("ui")), "");
    }

    #[test]
    fn versions_compare_like_node() {
        use std::cmp::Ordering::{Greater, Less};
        assert_eq!(compare_versions("1.10.0", "1.9.9"), Greater);
        assert_eq!(compare_versions("1.0.0-rc.1", "1.0.0"), Less);
        assert_eq!(compare_versions("1.0.0-rc.2", "1.0.0-rc.10"), Less);
        assert_eq!(
            source_class(Some(&json!({ "source": "registry:x" }))),
            "registry:x"
        );
        assert_eq!(source_class(None), "direct");
    }

    #[test]
    fn upgrade_order_respects_prerelease_boundaries() {
        let versions = [
            "0.9.99",
            "1.0.0-1",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.2",
            "1.0.0-alpha.10",
            "1.0.0-beta",
            "1.0.0",
            "1.0.1",
        ];
        for (i, left) in versions.iter().enumerate() {
            for (j, right) in versions.iter().enumerate() {
                assert_eq!(
                    compare_versions(left, right),
                    i.cmp(&j),
                    "{left} vs {right}"
                );
            }
        }
    }

    #[tokio::test]
    async fn extension_cards_are_disabled_with_a_reason() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let p = dir.path();
        std::fs::write(p.join("hello.ts"), "export default () => {}")
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(p.join("_skip.ts"), "").unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir(p.join("multi")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(p.join("multi/index.ts"), "").unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir(p.join("empty")).unwrap_or_else(|e| panic!("{e}"));
        let cfg = PluginConfig {
            workspace_root: p.to_path_buf(),
            bundled_root: None,
            require_signature: false,
            trusted_publishers: Vec::new(),
            revoked_keys: Vec::new(),
            sandbox: SandboxHost {
                required: true,
                runner: Some("bwrap".into()),
                unavailable: None,
            },
            extensions_dir: Some(p.to_path_buf()),
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap_or_else(|e| panic!("{e}"));
        let svc = PluginPackages::new(pool, cfg, NoHost, NoVault);
        let cards = svc.extension_cards();
        let names: Vec<&str> = cards.iter().map(|c| s(c, "name")).collect();
        assert_eq!(names, ["hello", "multi"]);
        for c in &cards {
            assert_eq!(c["enabled"], false);
            assert_eq!(c["problem"], EXTENSION_PROBLEM);
            assert_eq!(c["origin"]["source"], "extension");
        }
    }

    struct NoVault;
    impl PluginVault for NoVault {
        async fn system_secret_names(&self) -> Res<Vec<String>> {
            Ok(Vec::new())
        }
        async fn set_system_secret(&self, _: &str, _: &str, _: &str, _: &[&str]) -> Res<()> {
            Ok(())
        }
        async fn delete_system_secret(&self, _: &str) -> Res<()> {
            Ok(())
        }
        async fn system_secret(&self, _: &str) -> Res<Option<String>> {
            Ok(None)
        }
    }
}

mod consent;
pub use consent::{
    ConsentRequest, STORE_HANDOVER_CONSENT_ID, StagedPreview, check_accepted, consent_items,
    required_consent_ids, setup_configuration,
};
