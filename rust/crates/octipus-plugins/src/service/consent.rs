//! One install consent, item by item, bound to the content (`consent.ts`):
//! the staged preview and its declarations, the consent to an installed
//! package, and what an install with consent records. The previews
//! themselves (single use, per admin, expiring) are held by the front.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::{
    Approvals, Change, InstallConsent, InstallOptions, PackageRow, PluginPackageError,
    PluginPackages, Res, approved_protection_level, arr, compare_versions, declares_trusted_input,
    describe_source, effective_max_protection, has_contributions, in_process_approved,
    model_trust_warnings, read_contributions, s, source_class,
};
use crate::declarations::{declaration_items, sandbox_plan};
use crate::integrity::hash_package_content;
use crate::manifest::{PLUGIN_MODEL_CLI_TOOLS_APPROVAL, runtime_of, validate_record_data};
use crate::marketplace::permissions::{diff_permissions, permissions_guidance};
use crate::service::{HostState, PluginVault};
use crate::signing::package_permissions;

/// `MAX_PLUGIN_SECRET_LENGTH`.
pub const MAX_PLUGIN_SECRET_LENGTH: usize = 10_000;
/// `STORE_HANDOVER_CONSENT_ID`.
pub const STORE_HANDOVER_CONSENT_ID: &str = "change:store-handover";

/// `consentItems(after, before, covered)`.
#[must_use]
pub fn consent_items(
    after: &[Value],
    before: Option<&[Value]>,
    covered: &dyn Fn(&str) -> bool,
) -> Vec<Value> {
    after
        .iter()
        .map(|item| {
            let id = s(item, "id");
            let old = before.and_then(|b| b.iter().find(|x| s(x, "id") == id));
            let g = |v: &Value| {
                v.get("guidance")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let same = old.is_some_and(|o| {
                s(o, "label") == s(item, "label")
                    && s(o, "detail") == s(item, "detail")
                    && s(o, "kind") == s(item, "kind")
                    && g(o) == g(item)
            });
            let status = match (old, same) {
                (None, _) => "new",
                (Some(_), true) => "unchanged",
                (Some(_), false) => "changed",
            };
            let mut out = item.as_object().cloned().unwrap_or_default();
            out.insert("status".into(), status.into());
            out.insert(
                "carried".into(),
                Value::Bool(same && s(item, "kind") != "change" && covered(id)),
            );
            Value::Object(out)
        })
        .collect()
}

/// `requiredConsentIds`: every item not carried, except the optional ones.
#[must_use]
pub fn required_consent_ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter(|i| {
            i.get("carried") != Some(&Value::Bool(true))
                && i.get("optional") != Some(&Value::Bool(true))
        })
        .map(|i| s(i, "id").to_owned())
        .collect()
}

/// Strip what a client's copy of an item may differ in (`comparable`).
fn comparable(items: &[Value]) -> String {
    Value::Array(
        items
            .iter()
            .map(|i| json!({ "id": i.get("id"), "kind": i.get("kind"), "label": i.get("label"), "detail": i.get("detail"), "guidance": i.get("guidance").cloned().unwrap_or(Value::Null) }))
            .collect(),
    )
    .to_string()
}

fn change_item(id: &str, label: &str, detail: &str, guidance: &str) -> Value {
    json!({ "id": format!("change:{id}"), "kind": "change", "label": label, "detail": detail, "guidance": guidance })
}

/// `encodeURIComponent`.
fn encode_component(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `checkAccepted`.
///
/// # Errors
/// `incomplete` naming what is not agreed.
pub fn check_accepted(required: &[String], accepted: &[String]) -> Res<()> {
    let agreed: HashSet<&str> = accepted.iter().map(String::as_str).collect();
    let missing: Vec<&String> = required
        .iter()
        .filter(|id| !agreed.contains(id.as_str()))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(PluginPackageError::new(
        "incomplete",
        format!(
            "Agree to every item before installing: {} not agreed",
            missing
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
    .with(
        missing
            .iter()
            .map(|id| format!("{id}: not agreed"))
            .collect(),
        Value::Null,
    ))
}

/// What the installed version's consent covered (`coveredBy`).
#[allow(clippy::struct_excessive_bools)] // one per kind of approval
#[derive(Debug, Default)]
pub struct Covered {
    valid: bool,
    scopes: HashSet<String>,
    contributions: bool,
    in_process: bool,
    agreed: bool,
}

impl Covered {
    /// Whether `id` is covered.
    #[must_use]
    pub fn covers(&self, id: &str) -> bool {
        if !self.valid {
            return false;
        }
        if let Some(scope) = id.strip_prefix("host:") {
            return self.scopes.contains(scope);
        }
        if id == PLUGIN_MODEL_CLI_TOOLS_APPROVAL {
            return self.scopes.contains(id);
        }
        if id == "prompt"
            || id == "context"
            || id.starts_with("command:")
            || id.starts_with("schedule:")
            || id.starts_with("event:")
        {
            return self.contributions;
        }
        if id == "in-process" {
            return self.in_process;
        }
        self.agreed
    }
}

/// A package staged for consent, not installed.
#[derive(Debug, Clone)]
pub struct StagedPreview {
    pub dir: PathBuf,
    pub manifest: Value,
    pub content_hash: String,
    /// The install options, name and version pinned to what was staged.
    pub options: InstallOptions,
    /// The base declarations, as shown (without `change:*` items).
    pub base: Vec<Value>,
    pub items: Vec<Value>,
    /// The installed version compared against: `Some(content hash)`, or `None`.
    pub baseline: Option<Option<String>>,
    /// The `PluginInstallPreview` without `previewId` and `expiresAt`.
    pub view: Map<String, Value>,
}

/// The settings and secrets of a consent (`SetupConsentRequest`).
#[derive(Debug, Clone, Default)]
pub struct ConsentRequest {
    pub content_hash: String,
    pub accepted: Vec<String>,
    pub enable: bool,
    pub settings: Option<Value>,
    pub secrets: Map<String, Value>,
}

impl<H: HostState, V: PluginVault> PluginPackages<H, V> {
    /// The host enforcement a package of `origin` gets (`hostEnforcement`), as `declarationItems` takes it.
    fn enforcement(
        &self,
        manifest: &Value,
        origin: Option<&Value>,
    ) -> (Option<String>, Option<String>) {
        let (_, runner, problem) = sandbox_plan(manifest, origin, &self.cfg.sandbox);
        (runner, problem)
    }

    /// `baseItems`: the declarations of a package directory as this host runs a package of `origin`.
    #[must_use]
    pub fn base_items(&self, manifest: &Value, dir: &Path, origin: Option<&Value>) -> Vec<Value> {
        let (runner, refused) = self.enforcement(manifest, origin);
        declaration_items(
            &package_permissions(manifest, dir),
            manifest,
            Some((runner.as_deref(), refused.as_deref())),
        )
    }

    /// The declarations of a listing's permissions as this host would run a package of `origin` (`declarationItems(p, null, hostEnforcement)`).
    #[must_use]
    pub fn listing_items(&self, permissions: &Value, origin: &Value) -> Vec<Value> {
        let (runner, refused) = self.enforcement(&json!({}), Some(origin));
        declaration_items(
            permissions,
            &Value::Null,
            Some((runner.as_deref(), refused.as_deref())),
        )
    }

    /// Why this host refuses a package of `origin` for want of a sandbox (`hostEnforcement(origin).refused`).
    #[must_use]
    pub fn sandbox_refused(&self, origin: &Value) -> Option<String> {
        self.enforcement(&json!({}), Some(origin)).1
    }

    /// `refuseWithoutSandbox`.
    fn refuse_without_sandbox(&self, manifest: &Value, origin: Option<&Value>) -> Res<()> {
        if runtime_of(manifest) != "package" {
            return Ok(());
        }
        if let (_, _, Some(problem)) = sandbox_plan(manifest, origin, &self.cfg.sandbox) {
            return Err(PluginPackageError::new(
                "incomplete",
                format!(
                    "{} cannot be installed or agreed to here. {problem}",
                    s(manifest, "name")
                ),
            ));
        }
        Ok(())
    }

    /// `coveredBy(row)`.
    fn covered_by(&self, row: &PackageRow) -> Covered {
        let now =
            hash_package_content(&self.package_dir(&row.name), &row.name, &row.version, false).ok();
        if row.content_hash.is_none() || now != row.content_hash {
            return Covered::default();
        }
        Covered {
            valid: true,
            scopes: row.approved_host_scopes.iter().flatten().cloned().collect(),
            contributions: row.approved_contributions_hash.is_some(),
            in_process: in_process_approved(row),
            agreed: row.enabled
                || row.approved_host_scopes.is_some()
                || row.approved_contributions_hash.is_some()
                || in_process_approved(row),
        }
    }

    /// `packageProtectionLevel(row)` and whether a data approval exists.
    async fn protection(&self, row: &PackageRow) -> Res<(u8, bool)> {
        let approval = self.protection_approval(&row.name).await?;
        Ok((
            approved_protection_level(row, approval.as_ref()),
            approval.is_some(),
        ))
    }
}

/// `setupConfiguration`.
#[must_use]
#[allow(clippy::fn_params_excessive_bools)] // Node's parameters
pub fn setup_configuration(
    m: &Value,
    settings: &Map<String, Value>,
    secrets: &[String],
    installed: bool,
    enabled: bool,
    approved_level: Option<u8>,
    protected_view: bool,
) -> Value {
    let setup = m.get("setup").cloned().unwrap_or(Value::Null);
    let mut merged = setup
        .get("defaults")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    merged.extend(settings.clone());
    let host: Vec<String> = arr(m, "host")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let name = encode_component(s(m, "name"));
    let first_page = m.get("ui").map(|u| arr(u, "pages")).and_then(|p| p.first());
    let open = if protected_view {
        json!({ "href": format!("/plugins/{name}/_protected"), "label": "Open protected view" })
    } else if let Some(p) = first_page {
        json!({ "href": format!("/plugins/{name}/{}", encode_component(s(p, "path"))), "label": "Open plugin" })
    } else if !arr(m, "dashboards").is_empty() {
        json!({ "href": "/dashboards", "label": "Open dashboards" })
    } else {
        json!({ "href": "/agents", "label": "Use in a session" })
    };
    let mut out = Map::new();
    out.insert(
        "fields".into(),
        m.get("settings").cloned().unwrap_or(json!([])),
    );
    out.insert(
        "secrets".into(),
        Value::Array(
            arr(m, "secrets")
                .iter()
                .map(|x| {
                    let mut o = x.as_object().cloned().unwrap_or_default();
                    o.insert(
                        "configured".into(),
                        Value::Bool(secrets.iter().any(|k| k == s(x, "key"))),
                    );
                    Value::Object(o)
                })
                .collect(),
        ),
    );
    out.insert(
        "resources".into(),
        setup.get("resources").cloned().unwrap_or(json!([])),
    );
    out.insert("settings".into(), Value::Object(merged));
    out.insert(
        "maxProtection".into(),
        approved_level
            .unwrap_or_else(|| effective_max_protection(m, &host))
            .into(),
    );
    if host.iter().any(|h| h == "repos:collect") {
        out.insert("environmentBackends".into(), json!(["host"]));
    }
    out.insert("open".into(), open);
    out.insert(
        "check".into(),
        setup.get("check").cloned().unwrap_or(Value::Null),
    );
    if let Some(c) = m.get("companions") {
        out.insert("companions".into(), c.clone());
    }
    out.insert("installed".into(), Value::Bool(installed));
    out.insert("enabled".into(), Value::Bool(enabled));
    Value::Object(out)
}

impl<H: HostState, V: PluginVault> PluginPackages<H, V> {
    /// What a package keeps in its store: `(users, bytes, entries)`.
    async fn store_usage(&self, name: &str) -> Res<(i64, i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT count(DISTINCT user_id)::bigint, coalesce(sum(bytes), 0)::bigint, coalesce(sum(entries), 0)::bigint
             FROM plugin_store_usage WHERE package_name = $1 AND entries > 0",
        )
        .bind(name)
        .fetch_one(&self.db)
        .await?)
    }

    /// `previewInstall` after the source is resolved: stage `root` in `area`
    /// as an install does, and list what it declares, item by item.
    /// `guidance` is the registry's (empty: from the permissions);
    /// `incompatible` a version that asks for a newer Octipus.
    ///
    /// # Errors
    /// Everything an install refuses, the same way.
    #[allow(clippy::too_many_lines)] // Node's steps, in Node's order
    pub async fn stage_preview(
        &self,
        root: &Path,
        actor: &str,
        options: &InstallOptions,
        area: &Path,
        guidance: Vec<Value>,
        incompatible: Option<&str>,
    ) -> Res<StagedPreview> {
        let origin = options
            .origin
            .clone()
            .unwrap_or_else(|| json!({ "source": "directory" }));
        let staged = self.stage_into(root, actor, options, &origin, area).await?;
        let mut options = options.clone();
        options.expect_name = Some(s(&staged.manifest, "name").to_owned());
        options.expect_version = Some(s(&staged.manifest, "version").to_owned());
        let manifest = staged.manifest.clone();
        let name = s(&manifest, "name").to_owned();
        let permissions = package_permissions(&manifest, &staged.dir);
        let base = self.base_items(&manifest, &staged.dir, Some(&origin));
        let current = self.find_row(&name).await?;
        let mut changes = Vec::new();
        let mut before = None;
        let mut covered = Covered::default();
        let mut diff = Value::Null;
        if let Some(cur) = &current {
            let dir = self.package_dir(&cur.name);
            before = Some(self.base_items(&cur.manifest, &dir, cur.origin.as_ref()));
            covered = self.covered_by(cur);
            diff = diff_permissions(&package_permissions(&cur.manifest, &dir), &permissions);
            let downgrade = compare_versions(s(&manifest, "version"), &cur.version).is_lt();
            let (from, to) = (
                source_class(cur.origin.as_ref()),
                source_class(Some(&origin)),
            );
            let signer =
                self.signer_change(cur, staged.signed_by.as_deref(), staged.key_id.as_deref());
            if from != to {
                let said = format!(
                    "{name} {} came from {}; this version comes from {}",
                    cur.version,
                    describe_source(cur.origin.as_ref()),
                    describe_source(Some(&origin))
                );
                changes.push(change_item("source", "Comes from another source", &said, "Another registry, or the marketplace, takes over this package. Recorded in the audit log."));
            }
            if let Some(c) = &signer {
                let to = c.get("to").and_then(Value::as_str).map_or_else(
                    || "is not signed by a trusted publisher".to_owned(),
                    |t| format!("by {t}"),
                );
                let said = format!(
                    "{name} {} is signed by {}, this upgrade {to}",
                    cur.version,
                    s(c, "from")
                );
                changes.push(change_item(
                    "signer",
                    "Signed by another publisher",
                    &said,
                    "Who vouches for these bytes changes. Recorded in the audit log.",
                ));
            }
            if downgrade {
                let said = format!(
                    "{name} {} is older than the installed {}",
                    s(&manifest, "version"),
                    cur.version
                );
                changes.push(change_item("downgrade", "Installs an older version", &said, "An older version may lack fixes the installed one has. Recorded in the audit log."));
            }
            if (signer.is_some() || from != to)
                && manifest.get("store").is_some_and(|v| !v.is_null())
            {
                let (users, bytes, entries) = self.store_usage(&name).await?;
                if entries > 0 {
                    #[allow(clippy::cast_precision_loss)] // store sizes are far below 2^53
                    let mb = ((bytes as f64 / 1_048_576.0) * 100.0).round() / 100.0;
                    let mb = octipus_models::js::number_to_string(mb.max(0.01));
                    let mut item = change_item(
                        "store-handover",
                        &format!(
                            "Hands the stored data of {users} {} ({mb} MB) to the new publisher",
                            if users == 1 { "user" } else { "users" }
                        ),
                        &format!(
                            "{STORE_HANDOVER_CONSENT_ID}: keep what the package stored for its users; unticked, it is deleted at install"
                        ),
                        "The new publisher's code reads everything the previous one kept for each user. Leave it unticked to start the store empty. Recorded in the audit log.",
                    );
                    item["optional"] = Value::Bool(true);
                    changes.push(item);
                }
            }
        }
        if let Some(why) = incompatible {
            changes.push(change_item(
                "incompatible",
                "Asks for a newer Octipus",
                why,
                "It may not work here as its publisher intends.",
            ));
        }
        let all: Vec<Value> = base.iter().cloned().chain(changes).collect();
        let items = consent_items(&all, before.as_deref(), &|id| covered.covers(id));
        let mut guidance = if guidance.is_empty() {
            permissions_guidance(&permissions)
        } else {
            guidance
        };
        guidance.extend(
            staged
                .warnings
                .iter()
                .map(|m| json!({ "code": "signature", "message": m })),
        );
        guidance.extend(
            model_trust_warnings(&manifest)
                .into_iter()
                .map(|m| json!({ "code": "model_cli_tools", "message": m })),
        );
        let same = current
            .as_ref()
            .is_some_and(|c| c.content_hash.as_deref() == Some(staged.content_hash.as_str()));
        let (level, protected) = match &current {
            Some(c) => {
                let (l, p) = self.protection(c).await?;
                (same.then_some(l), p)
            }
            None => (None, false),
        };
        let secrets = match &current {
            Some(c) => self.secrets_set(c, None).await?,
            None => Vec::new(),
        };
        let configuration = setup_configuration(
            &manifest,
            &current
                .as_ref()
                .map(|c| c.settings.clone())
                .unwrap_or_default(),
            &secrets,
            same,
            current.as_ref().is_some_and(|c| c.enabled),
            level,
            protected,
        );
        let mut view = Map::new();
        view.insert("configuration".into(), configuration);
        view.insert("previewId".into(), Value::Null);
        view.insert("name".into(), name.clone().into());
        view.insert(
            "version".into(),
            manifest.get("version").cloned().unwrap_or(Value::Null),
        );
        view.insert(
            "title".into(),
            manifest.get("title").cloned().unwrap_or(Value::Null),
        );
        view.insert("contentHash".into(), staged.content_hash.clone().into());
        view.insert("signedBy".into(), staged.signed_by.clone().into());
        view.insert("origin".into(), origin);
        view.insert("declarations".into(), Value::Array(items.clone()));
        view.insert("guidance".into(), Value::Array(guidance));
        view.insert("diff".into(), diff);
        view.insert(
            "upgradeFrom".into(),
            current
                .as_ref()
                .map_or(Value::Null, |c| c.version.clone().into()),
        );
        view.insert("expiresAt".into(), Value::Null);
        Ok(StagedPreview {
            dir: staged.dir,
            manifest,
            content_hash: staged.content_hash,
            options,
            base,
            items,
            baseline: current.map(|c| c.content_hash),
            view,
        })
    }

    /// `opts.consent` in `installFromDirectory`: these bytes, these
    /// declarations, over this installed version; the approvals to record.
    pub(super) async fn consent_check(
        &self,
        staged: &super::Staged,
        c: &InstallConsent,
        actor: &str,
        origin: &Value,
    ) -> Res<Approvals> {
        let m = &staged.manifest;
        let (name, version) = (s(m, "name"), s(m, "version"));
        if c.content_hash != staged.content_hash {
            self.audit_quietly("consent_refused", name, json!({ "version": version, "actor": actor, "what": "contentHash", "agreed": c.content_hash, "actual": staged.content_hash })).await;
            return Err(PluginPackageError::new(
                "conflict",
                format!(
                    "{name} {version} hashes to {}, not to the {} you agreed to; not installed. Preview it again",
                    staged.content_hash, c.content_hash
                ),
            ));
        }
        let installed = self.find_row(name).await?;
        let moved = match (&c.baseline, &installed) {
            (None, i) => i.is_some(),
            (Some(_), None) => true,
            (Some(h), Some(i)) => &i.content_hash != h,
        };
        if moved {
            return Err(PluginPackageError::new(
                "conflict",
                format!(
                    "The installed {name} changed since the preview; not installed. Preview it again"
                ),
            ));
        }
        if comparable(&self.base_items(m, &staged.dir, Some(origin))) != comparable(&c.base) {
            return Err(PluginPackageError::new(
                "conflict",
                format!(
                    "What {name} declares is not what you agreed to; not installed. Preview it again"
                ),
            ));
        }
        Ok(approvals_of(m, &staged.dir, &staged.content_hash))
    }

    /// `checkSecrets` + `validateSetupSettings` (fields only).
    fn check_setup(m: &Value, req: &mut ConsentRequest) -> Res<()> {
        if let Some(settings) = &req.settings {
            // ponytail: validates the declared fields only; the resource checks
            // of validateSetupSettings (environments, folders, connections,
            // protection, http grants) need the front's resource discovery
            // (owner: N1 all-native item). They are re-checked at execution.
            let values = validate_record_data(arr(m, "settings"), settings).map_err(|e| {
                PluginPackageError::new(
                    "internal",
                    format!("RecordValidationError: {}", e.join("; ")),
                )
            })?;
            req.settings = Some(Value::Object(values));
        }
        for (key, value) in &req.secrets {
            let declared = arr(m, "secrets").iter().any(|x| s(x, "key") == key);
            if !declared
                || value
                    .as_str()
                    .is_none_or(|v| v.encode_utf16().count() > MAX_PLUGIN_SECRET_LENGTH)
            {
                return Err(PluginPackageError::new(
                    "invalid",
                    "A secret field is invalid; use the fields declared by this plugin.",
                ));
            }
        }
        Ok(())
    }

    /// `finishConfiguration`: the configuration problem, or `None`.
    async fn finish_configuration(
        &self,
        name: &str,
        req: &ConsentRequest,
        actor: &str,
    ) -> Option<String> {
        let result: Res<()> = async {
            if let Some(settings) = &req.settings {
                self.configure(
                    name,
                    &Change {
                        settings: Some(settings.clone()),
                        ..Change::default()
                    },
                    actor,
                )
                .await?;
            }
            for (key, value) in &req.secrets {
                if let Some(v) = value.as_str().filter(|v| !v.trim().is_empty()) {
                    self.set_secret(name, key, Some(v), actor).await?;
                }
            }
            Ok(())
        }
        .await;
        result.err().map(|e| {
            tracing::warn!(plugin = name, code = e.code, "Plugin installed; configuration needs attention");
            "The package is installed, but configuration could not be completed. Resume setup; do not reinstall it.".to_owned()
        })
    }

    /// `enableAfter`.
    async fn enable_after(
        &self,
        name: &str,
        enable: bool,
        actor: &str,
    ) -> Res<(bool, Option<String>)> {
        if !enable {
            return Ok((false, None));
        }
        let Some(row) = self.find_row(name).await? else {
            return Ok((false, Some("Not installed".into())));
        };
        let secrets = self.secrets_set(&row, None).await?;
        let missing = Self::missing_configuration(&row, &row.settings, &secrets);
        if !missing.is_empty() {
            return Ok((
                false,
                Some(format!("Set {} before enabling it", missing.join(", "))),
            ));
        }
        match self
            .configure(
                name,
                &Change {
                    enabled: Some(true),
                    ..Change::default()
                },
                actor,
            )
            .await
        {
            Ok(_) => Ok((true, None)),
            Err(e) if e.code != "internal" => Ok((false, Some(e.message))),
            Err(e) => Err(e),
        }
    }

    /// `installPreview`'s checks before the preview is spent: the hash shown,
    /// every item agreed, the settings and secrets, a working sandbox. A
    /// refusal here leaves the preview usable (as Node).
    ///
    /// # Errors
    /// Node's refusals.
    pub fn check_staged(&self, preview: &StagedPreview, req: &mut ConsentRequest) -> Res<()> {
        if req.content_hash != preview.content_hash {
            return Err(PluginPackageError::new(
                "conflict",
                format!(
                    "You agreed to {}, but this preview is {}; preview the package again",
                    req.content_hash, preview.content_hash
                ),
            ));
        }
        check_accepted(&required_consent_ids(&preview.items), &req.accepted)?;
        Self::check_setup(&preview.manifest, req)?;
        self.refuse_without_sandbox(&preview.manifest, preview.options.origin.as_ref())
    }

    /// `installPreview` once [`Self::check_staged`] passed and the front spent
    /// the preview: install the staged copy with the admin's consent.
    ///
    /// # Errors
    /// Node's refusals.
    pub async fn install_staged(
        &self,
        preview: &StagedPreview,
        req: ConsentRequest,
        actor: &str,
        preview_id: &str,
    ) -> Res<Value> {
        let accepted: HashSet<&str> = req.accepted.iter().map(String::as_str).collect();
        let mut opts = preview.options.clone();
        opts.upgrade = preview.baseline.is_some();
        opts.allow_source_change = accepted.contains("change:source");
        opts.allow_signer_change = accepted.contains("change:signer");
        opts.allow_downgrade = accepted.contains("change:downgrade");
        opts.keep_store_data = accepted.contains(STORE_HANDOVER_CONSENT_ID)
            && preview
                .items
                .iter()
                .any(|i| s(i, "id") == STORE_HANDOVER_CONSENT_ID);
        opts.consent = Some(InstallConsent {
            content_hash: preview.content_hash.clone(),
            baseline: preview.baseline.clone(),
            base: preview.base.clone(),
        });
        let (row, warnings) = self
            .install_from_directory(&preview.dir, actor, &opts)
            .await?;
        let mut sorted: Vec<&str> = accepted.iter().copied().collect();
        sorted.sort_unstable();
        let carried: Vec<&str> = preview
            .items
            .iter()
            .filter(|i| i.get("carried") == Some(&Value::Bool(true)))
            .map(|i| s(i, "id"))
            .collect();
        self.audit(actor, "consent", &row.name, json!({
            "version": row.version, "contentHash": row.content_hash, "previewId": preview_id, "accepted": sorted,
            "carried": carried, "upgradeFrom": preview.view.get("upgradeFrom"),
        }))
        .await?;
        let problem = self.finish_configuration(&row.name, &req, actor).await;
        let (enabled, enable_problem) = self
            .enable_after(&row.name, req.enable && problem.is_none(), actor)
            .await?;
        Ok(json!({
            "name": row.name, "version": row.version,
            "contentHash": row.content_hash.clone().unwrap_or_else(|| preview.content_hash.clone()),
            "enabled": enabled, "enableProblem": problem.or(enable_problem), "warnings": warnings,
        }))
    }

    /// `consentView(name)`.
    ///
    /// # Errors
    /// `not_found`, or a database or I/O failure.
    pub async fn consent_view(&self, name: &str) -> Res<Value> {
        let row = self.find_row(name).await?.ok_or_else(|| {
            PluginPackageError::new("not_found", format!("Plugin package not found: {name}"))
        })?;
        let dir = self.package_dir(name);
        let content_hash = hash_package_content(&dir, &row.name, &row.version, false)
            .map_err(|e| PluginPackageError::new("internal", e.to_string()))?;
        let permissions = package_permissions(&row.manifest, &dir);
        let covered = if Some(&content_hash) == row.content_hash.as_ref() {
            self.covered_by(&row)
        } else {
            Covered::default()
        };
        let (level, protected) = self.protection(&row).await?;
        let secrets = self.secrets_set(&row, None).await?;
        let items = self.base_items(&row.manifest, &dir, row.origin.as_ref());
        let mut guidance = permissions_guidance(&permissions);
        guidance.extend(
            model_trust_warnings(&row.manifest)
                .into_iter()
                .map(|m| json!({ "code": "model_cli_tools", "message": m })),
        );
        Ok(json!({
            "configuration": setup_configuration(&row.manifest, &row.settings, &secrets, true, row.enabled, Some(level), protected),
            "name": name, "version": row.version, "title": row.manifest.get("title"), "contentHash": content_hash,
            "signedBy": row.signed_by, "origin": row.origin, "enabled": row.enabled,
            "declarations": consent_items(&items, Some(&items), &|id| covered.covers(id)),
            "guidance": guidance,
        }))
    }

    /// `consentToInstalled(name, req, actor)`.
    ///
    /// # Errors
    /// Node's refusals (409 on a content hash the files no longer have).
    pub async fn consent_to_installed(
        &self,
        name: &str,
        mut req: ConsentRequest,
        actor: &str,
    ) -> Res<Value> {
        let view = self.consent_view(name).await?;
        let actual = s(&view, "contentHash").to_owned();
        if actual != req.content_hash {
            return Err(PluginPackageError::new(
                "conflict",
                format!("The files of {name} hash to {actual}, not to the {} you agreed to: they changed; review them again", req.content_hash),
            )
            .with(Vec::new(), json!({ "actualHash": actual })));
        }
        check_accepted(
            &required_consent_ids(arr(&view, "declarations")),
            &req.accepted,
        )?;
        let row = self.find_row(name).await?.ok_or_else(|| {
            PluginPackageError::new("not_found", format!("Plugin package not found: {name}"))
        })?;
        self.refuse_without_sandbox(&row.manifest, row.origin.as_ref())?;
        let m = row.manifest.clone();
        Self::check_setup(&m, &mut req)?;
        let problem = self.finish_configuration(name, &req, actor).await;
        let missing = match (req.enable, self.find_row(name).await?) {
            (true, Some(r)) => {
                let secrets = self.secrets_set(&r, None).await?;
                Self::missing_configuration(&r, &r.settings, &secrets)
            }
            _ => Vec::new(),
        };
        let enable = req.enable && missing.is_empty() && problem.is_none();
        let a = approvals_of(&m, &self.package_dir(name), &req.content_hash);
        let change = Change {
            approve_content: Some(Value::from(req.content_hash.clone())),
            approve_host_scopes: Some(json!(a.host_scopes)),
            approve_contributions: a.contributions_hash.map(Value::from),
            approve_in_process: a.in_process_hash.map(Value::from),
            enabled: enable.then_some(true),
            ..Change::default()
        };
        self.configure(name, &change, actor).await?;
        let mut accepted = super::super::marketplace::dedup(req.accepted.iter().cloned());
        accepted.sort();
        self.audit(actor, "consent", name, json!({ "version": row.version, "contentHash": req.content_hash, "accepted": accepted, "carried": [], "installed": true })).await?;
        let after = self.find_row(name).await?;
        let enable_problem = problem.or_else(|| {
            (req.enable && !missing.is_empty())
                .then(|| format!("Set {} before enabling it", missing.join(", ")))
        });
        Ok(json!({
            "name": name, "version": row.version, "contentHash": req.content_hash,
            "enabled": after.is_some_and(|r| r.enabled), "enableProblem": enable_problem, "warnings": [],
        }))
    }
}

/// `approvalsOf`: what every item stands for, read from the staged copy.
fn approvals_of(m: &Value, dir: &Path, content_hash: &str) -> Approvals {
    let mut host_scopes: Vec<String> = arr(m, "host")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if declares_trusted_input(m) {
        host_scopes.push(PLUGIN_MODEL_CLI_TOOLS_APPROVAL.to_owned());
    }
    Approvals {
        host_scopes,
        contributions_hash: if has_contributions(m) {
            read_contributions(m, dir).ok().and_then(|c| c.0)
        } else {
            None
        },
        in_process_hash: (runtime_of(m) == "in-process").then(|| content_hash.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_items_carry_only_what_was_covered_and_unchanged() {
        let item = |id: &str, label: &str| json!({ "id": id, "kind": "host", "label": label, "detail": id });
        let before = vec![item("host:a", "A"), item("host:b", "B")];
        let after = vec![
            item("host:a", "A"),
            item("host:b", "B2"),
            item("host:c", "C"),
            change_item("signer", "S", "d", "g"),
        ];
        let items = consent_items(&after, Some(&before), &|id| id != "host:x");
        let st: Vec<(&str, bool)> = items
            .iter()
            .map(|i| (s(i, "status"), i["carried"] == true))
            .collect();
        assert_eq!(
            st,
            vec![
                ("unchanged", true),
                ("changed", false),
                ("new", false),
                ("new", false)
            ]
        );
        assert_eq!(
            required_consent_ids(&items),
            vec!["host:b", "host:c", "change:signer"]
        );
        let err = check_accepted(&required_consent_ids(&items), &["host:b".into()]).unwrap_err();
        assert_eq!(err.code, "incomplete");
        assert_eq!(
            err.message,
            "Agree to every item before installing: host:c, change:signer not agreed"
        );
        assert!(check_accepted(&["a".into()], &["a".into(), "b".into()]).is_ok());
    }

    #[test]
    fn covered_follows_the_recorded_approvals() {
        let c = Covered {
            valid: true,
            scopes: ["notes:read".to_owned()].into(),
            contributions: false,
            in_process: false,
            agreed: true,
        };
        assert!(c.covers("host:notes:read"));
        assert!(!c.covers("host:web:read"));
        assert!(!c.covers("command:x"));
        assert!(c.covers("runtime"));
        assert!(!Covered::default().covers("runtime"));
        assert_eq!(encode_component("a b/é"), "a%20b%2F%C3%A9");
    }

    #[test]
    fn setup_configuration_opens_the_first_page() {
        let m = json!({ "name": "reader", "host": ["web:read"], "ui": { "pages": [{ "path": "read" }] } });
        let c = setup_configuration(&m, &Map::new(), &[], false, false, None, false);
        assert_eq!(
            c["open"],
            json!({ "href": "/plugins/reader/read", "label": "Open plugin" })
        );
        assert_eq!(c["maxProtection"], 1);
        assert_eq!(c["check"], Value::Null);
    }
}
