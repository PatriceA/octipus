//! `octipus plugin new|validate|pack|test`: author a `wasm` plugin from the
//! cargo-generate template in `octipus-plugin-sdk/template`, check it,
//! build it reproducibly and pack it, and run the contract check.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::PluginError;
use crate::pack::{self, Entry, MANIFEST_FILE};

/// The template files, as `cargo generate` would read them.
const TEMPLATE: [(&str, &str); 5] = [
    (
        "Cargo.toml",
        include_str!("../../octipus-plugin-sdk/template/Cargo.toml"),
    ),
    (
        MANIFEST_FILE,
        include_str!("../../octipus-plugin-sdk/template/octipus-plugin.json"),
    ),
    (
        "src/main.rs",
        include_str!("../../octipus-plugin-sdk/template/src/main.rs"),
    ),
    (
        ".gitignore",
        include_str!("../../octipus-plugin-sdk/template/.gitignore"),
    ),
    ("cargo-generate.toml", ""),
];

/// A plugin name install accepts (`^[a-z][a-z0-9-]{1,49}$`).
#[must_use]
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && (2..=50).contains(&name.len())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Render the template for plugin `name` into `dir` (which must not exist),
/// the SDK dependency pointing at `sdk`.
///
/// # Errors
/// A name install would refuse, an existing `dir`, or a write that failed.
pub fn new_plugin(name: &str, dir: &Path, sdk: &Path) -> Result<(), PluginError> {
    if !valid_name(name) {
        return Err(PluginError::Manifest(format!(
            "\"{name}\" is not a plugin name: lowercase letters, digits and dashes, starting with a letter, 2 to 50 characters"
        )));
    }
    if dir.exists() {
        return Err(PluginError::Load(format!(
            "{} already exists",
            dir.display()
        )));
    }
    let sdk = sdk.to_string_lossy().replace('\\', "/");
    for (rel, body) in TEMPLATE {
        if body.is_empty() {
            continue;
        }
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| PluginError::Load(format!("{}: {e}", parent.display())))?;
        }
        let text = body
            .replace("{{project-name}}", name)
            .replace("{{sdk_path}}", &sdk);
        std::fs::write(&path, text)
            .map_err(|e| PluginError::Load(format!("{}: {e}", path.display())))?;
    }
    Ok(())
}

/// The manifest in `dir`.
///
/// # Errors
/// A missing or malformed manifest.
pub fn read_manifest(dir: &Path) -> Result<Value, PluginError> {
    let path = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| PluginError::Manifest(format!("{}: {e}", path.display())))?;
    serde_json::from_str(&text)
        .map_err(|e| PluginError::Manifest(format!("{MANIFEST_FILE} is not valid JSON: {e}")))
}

/// Whether `dir` is a Rust source package (a crate whose build gives the entry).
fn is_crate(dir: &Path) -> bool {
    dir.join("Cargo.toml").is_file()
}

/// The problems install would find in the package source in `dir`:
/// name, version, the runtime rules, the tree limits, and for `wasm` an
/// entry that is there or built from the crate (`<bin>.wasm`).
#[must_use]
pub fn validate(dir: &Path) -> Vec<String> {
    let manifest = match read_manifest(dir) {
        Ok(m) => m,
        Err(e) => return vec![e.to_string()],
    };
    let mut problems = Vec::new();
    let name = manifest.get("name").and_then(Value::as_str).unwrap_or("");
    if !valid_name(name) {
        problems.push(format!(
            "name \"{name}\" is not a plugin name (^[a-z][a-z0-9-]{{1,49}}$)"
        ));
    }
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !valid_version(version) {
        problems.push(format!(
            "version \"{version}\" is not a semantic version (1.2.3)"
        ));
    }
    problems.extend(octipus_core::plugin_runtime::runtime_problems(&manifest));
    if manifest.get("runtime").and_then(Value::as_str) == Some("wasm")
        && let Some(entry) = manifest.get("entry").and_then(Value::as_str)
        && !dir.join(entry).is_file()
        && !is_crate(dir)
    {
        problems.push(format!(
            "entry \"{entry}\" is missing and there is no Cargo.toml to build it from"
        ));
    }
    if let Some(problem) = crate::declarations::node_server_problem(&manifest, Some(dir)) {
        problems.push(format!("server.command: {problem}"));
    }
    if let Err(e) = source_entries(dir) {
        problems.push(e.to_string());
    }
    problems
}

/// `MAJOR.MINOR.PATCH[-pre][+build]`, pre/build identifiers `[0-9A-Za-z-]+`.
/// The whole string is checked: it names the archive file `pack_dir` removes.
fn valid_version(version: &str) -> bool {
    let (rest, build) = version
        .split_once('+')
        .map_or((version, None), |(a, b)| (a, Some(b)));
    let (core, pre) = rest
        .split_once('-')
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    let idents = |s: &str| {
        s.split('.')
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
    };
    let core = core.split('.').collect::<Vec<_>>();
    core.len() == 3
        && core
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        && pre.is_none_or(idents)
        && build.is_none_or(idents)
}

/// The package files of a source directory, build output (`target/`) left out.
fn source_entries(dir: &Path) -> Result<Vec<Entry>, PluginError> {
    let staging = tempfile::tempdir().map_err(|e| PluginError::Load(e.to_string()))?;
    copy_tree(dir, staging.path())?;
    pack::entries(staging.path())
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), PluginError> {
    let io = |p: &Path, e: std::io::Error| PluginError::Load(format!("{}: {e}", p.display()));
    for item in std::fs::read_dir(from).map_err(|e| io(from, e))? {
        let item = item.map_err(|e| io(from, e))?;
        let src = item.path();
        if item.file_name() == "target" && from.join("Cargo.toml").is_file() {
            continue;
        }
        let dst = to.join(item.file_name());
        let kind = std::fs::symlink_metadata(&src)
            .map_err(|e| io(&src, e))?
            .file_type();
        if kind.is_dir() {
            std::fs::create_dir_all(&dst).map_err(|e| io(&dst, e))?;
            copy_tree(&src, &dst)?;
        } else if kind.is_file() {
            std::fs::copy(&src, &dst).map_err(|e| io(&src, e))?;
        } else {
            // Links and special files are refused by the tree check of the copy.
            return Err(PluginError::Load(format!(
                "The package contains a link or special file ({})",
                src.display()
            )));
        }
    }
    Ok(())
}

/// Build the entry of a `wasm` crate in `dir` (binary = the entry's stem);
/// the `.wasm` path. A package without a crate uses its own entry file.
///
/// # Errors
/// A manifest without a `.wasm` entry, or a failed build.
pub fn build_entry(dir: &Path, target_dir: &Path) -> Result<PathBuf, PluginError> {
    let manifest = read_manifest(dir)?;
    let entry = manifest
        .get("entry")
        .and_then(Value::as_str)
        .filter(|e| Path::new(e).extension().is_some_and(|x| x == "wasm"))
        .ok_or_else(|| {
            PluginError::Manifest("a wasm plugin needs an entry ending in .wasm".into())
        })?;
    if !is_crate(dir) {
        return Ok(dir.join(entry));
    }
    let bin = Path::new(entry)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(entry);
    crate::build::build(dir, bin, target_dir)
}

/// Pack the package in `dir`: a crate is built first and its component
/// placed at `entry`; the build output (`target/`) is left out.
///
/// # Errors
/// Validation problems, a failed build or an unreadable tree.
pub fn pack_dir(dir: &Path, target_dir: &Path) -> Result<pack::Packed, PluginError> {
    pack_with(dir, Some(target_dir))
}

/// Pack the package in `dir` as it is, without building: a wasm package ships
/// the entry it has. What a store packs after `build --check` proved the
/// shipped component is the source's build, so no submission build script runs.
///
/// # Errors
/// Validation problems, a missing wasm entry or an unreadable tree.
pub fn pack_prebuilt(dir: &Path) -> Result<pack::Packed, PluginError> {
    pack_with(dir, None)
}

fn pack_with(dir: &Path, target_dir: Option<&Path>) -> Result<pack::Packed, PluginError> {
    let problems = validate(dir);
    if !problems.is_empty() {
        return Err(PluginError::Manifest(problems.join("; ")));
    }
    let manifest = read_manifest(dir)?;
    let wasm = manifest.get("runtime").and_then(Value::as_str) == Some("wasm");
    // Build first: a first build writes Cargo.lock, which belongs in the package.
    let built = match target_dir {
        Some(t) if wasm && is_crate(dir) => Some(build_entry(dir, t)?),
        Some(_) => None,
        None => {
            let entry = manifest
                .get("entry")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if wasm && !dir.join(entry).is_file() {
                return Err(PluginError::Manifest(format!(
                    "--prebuilt: the entry {entry} is not in the package"
                )));
            }
            None
        }
    };
    let name = manifest
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let staging = tempfile::tempdir().map_err(|e| PluginError::Load(e.to_string()))?;
    copy_tree(dir, staging.path())?;
    // `octipus plugin pack` run inside the package writes `<name>-<version>.tgz`
    // there; a later pack must not include its own previous archive.
    // Validated name and version keep this one plain file name; refuse
    // anything else rather than join a path that could leave staging.
    let archive = format!("{name}-{version}.tgz");
    if Path::new(&archive)
        .file_name()
        .is_none_or(|f| f != archive.as_str())
    {
        return Err(PluginError::Manifest(format!(
            "archive name \"{archive}\" is not a single file name"
        )));
    }
    let previous = staging.path().join(&archive);
    match std::fs::remove_file(&previous) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(PluginError::Load(format!("{}: {e}", previous.display()))),
    }
    if let Some(wasm) = built {
        let entry = manifest
            .get("entry")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let dst = staging.path().join(entry);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| PluginError::Load(format!("{entry}: {e}")))?;
        }
        std::fs::copy(&wasm, &dst)
            .map_err(|e| PluginError::Load(format!("{} -> {entry}: {e}", wasm.display())))?;
    }
    let entries = pack::entries(staging.path())?;
    pack::pack(&entries, name, version)
}

/// What [`check_build`] found: the entry rebuilt from the package's source
/// against the shipped one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildCheck {
    /// The manifest's `entry`.
    pub entry: String,
    /// `sha256:<hex>` of the shipped entry.
    pub shipped: String,
    /// `sha256:<hex>` of the rebuilt entry.
    pub built: String,
}

impl BuildCheck {
    /// Whether the shipped component is exactly what the source builds to.
    #[must_use]
    pub fn identical(&self) -> bool {
        self.shipped == self.built
    }
}

fn sha256_file(path: &Path) -> Result<String, PluginError> {
    use sha2::{Digest, Sha256};
    let bytes =
        std::fs::read(path).map_err(|e| PluginError::Load(format!("{}: {e}", path.display())))?;
    Ok(format!("sha256:{:x}", Sha256::digest(&bytes)))
}

/// Point the `octipus-plugin-sdk` dependency of the manifest text at `sdk`.
/// The lockfile does not record path dependencies' locations, so a store can
/// build a submission against the SDK pinned with its CLI.
fn with_sdk(cargo_toml: &str, sdk: &Path) -> Result<String, PluginError> {
    let mut doc: toml::Table = cargo_toml
        .parse()
        .map_err(|e| PluginError::Manifest(format!("Cargo.toml: {e}")))?;
    let dep = doc
        .get_mut("dependencies")
        .and_then(toml::Value::as_table_mut)
        .and_then(|d| d.get_mut("octipus-plugin-sdk"))
        .ok_or_else(|| {
            PluginError::Manifest("Cargo.toml: no [dependencies] octipus-plugin-sdk".into())
        })?;
    let mut table = toml::Table::new();
    table.insert(
        "path".into(),
        toml::Value::String(sdk.to_string_lossy().into_owned()),
    );
    *dep = toml::Value::Table(table);
    Ok(doc.to_string())
}

/// Where [`stage_with_sdk`] puts the SDK, relative to the staged crate.
const STAGED_SDK: &str = ".octipus-plugin-sdk";

/// `inherited` with the keys `own` sets next to `workspace = true`.
fn inherit(own: &toml::Table, inherited: &toml::Value) -> toml::Value {
    let mut table = match inherited {
        toml::Value::Table(t) => t.clone(),
        version => toml::Table::from_iter([("version".to_owned(), version.clone())]),
    };
    for (k, v) in own.iter().filter(|(k, _)| *k != "workspace") {
        table.insert(k.clone(), v.clone());
    }
    toml::Value::Table(table)
}

/// The SDK's manifest `sdk` without its workspace: the keys it inherits
/// from `root` written out; lints and dev-dependencies (not part of a
/// plugin's build) left out.
fn standalone_manifest(sdk: &str, root: &str) -> Result<String, PluginError> {
    let parse = |text: &str| {
        text.parse::<toml::Table>()
            .map_err(|e| PluginError::Load(format!("the plugin SDK's Cargo.toml: {e}")))
    };
    let (mut doc, root) = (parse(sdk)?, parse(root)?);
    let inherits =
        |v: &toml::Value| v.get("workspace").and_then(toml::Value::as_bool) == Some(true);
    let shared = |table: &str, key: &str| {
        root.get("workspace")
            .and_then(|w| w.get(table))
            .and_then(|t| t.get(key))
            .ok_or_else(|| {
                PluginError::Load(format!(
                    "the plugin SDK inherits {key}, which its workspace does not set"
                ))
            })
    };
    doc.remove("lints");
    doc.remove("dev-dependencies");
    if let Some(package) = doc.get_mut("package").and_then(toml::Value::as_table_mut) {
        for (key, value) in package.iter_mut().filter(|(_, v)| inherits(v)) {
            *value = shared("package", key)?.clone();
        }
    }
    let (mut top, mut targets) = (Vec::new(), Vec::new());
    for (key, value) in &mut doc {
        match key.as_str() {
            "dependencies" => top.extend(value.as_table_mut()),
            "target" => targets.extend(value.as_table_mut()),
            _ => {}
        }
    }
    let per_target = targets
        .into_iter()
        .flat_map(|t| t.iter_mut())
        .filter_map(|(_, t)| t.get_mut("dependencies")?.as_table_mut());
    for deps in top.into_iter().chain(per_target) {
        for (key, value) in deps.iter_mut().filter(|(_, v)| inherits(v)) {
            let own = value.as_table().cloned().unwrap_or_default();
            *value = inherit(&own, shared("dependencies", key)?);
        }
    }
    Ok(doc.to_string())
}

/// A copy of the crate in `dir` (without `target/`) that depends on a copy
/// of `sdk` inside it: the scratch directory, the crate and its SDK.
///
/// Inside, because cargo derives a path dependency's crate id from its path:
/// relative within the workspace, absolute outside. With the SDK outside,
/// the ids, and with them the order of the code in the component, differed
/// between machines; `--remap-path-prefix` does not reach them.
fn stage_with_sdk(
    dir: &Path,
    sdk: &Path,
) -> Result<(tempfile::TempDir, PathBuf, PathBuf), PluginError> {
    let io = |p: &Path, e: std::io::Error| PluginError::Load(format!("{}: {e}", p.display()));
    let scratch = tempfile::tempdir().map_err(|e| PluginError::Load(e.to_string()))?;
    // Canonical: rustc gets this path, and must see it start with the remapped prefix.
    let root = scratch
        .path()
        .canonicalize()
        .map_err(|e| io(scratch.path(), e))?;
    let staged = root.join("plugin");
    std::fs::create_dir_all(&staged).map_err(|e| io(&staged, e))?;
    copy_tree(dir, &staged)?;

    let staged_sdk = staged.join(STAGED_SDK);
    if staged_sdk.exists() {
        return Err(PluginError::Manifest(format!(
            "{STAGED_SDK} is reserved for the build: remove it from the package"
        )));
    }
    let src = staged_sdk.join("src");
    std::fs::create_dir_all(&src).map_err(|e| io(&src, e))?;
    copy_tree(&sdk.join("src"), &src)?;
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let read = |p: &Path| std::fs::read_to_string(p).map_err(|e| io(p, e));
    let manifest = standalone_manifest(
        &read(&sdk.join("Cargo.toml"))?,
        &read(&crate::build::workspace_manifest(&cargo, sdk)?)?,
    )?;
    let sdk_toml = staged_sdk.join("Cargo.toml");
    std::fs::write(&sdk_toml, manifest).map_err(|e| io(&sdk_toml, e))?;

    let cargo_toml = staged.join("Cargo.toml");
    let text = with_sdk(&read(&cargo_toml)?, Path::new(STAGED_SDK))?;
    std::fs::write(&cargo_toml, text).map_err(|e| io(&cargo_toml, e))?;
    Ok((scratch, staged, staged_sdk))
}

/// Rebuild the `wasm` entry of the package source in `dir` the way a store
/// does before it signs (plan 5a): a copy of the source, built against
/// `sdk` (default the SDK this CLI was built with) with its committed
/// `Cargo.lock`; the dependencies fetched into a fresh cargo home, then
/// `cargo build` offline in the OS sandbox ([`crate::build::BuildOptions::sandboxed`]).
/// The source is never trusted: nothing of it runs outside the sandbox.
///
/// # Errors
/// Not a `wasm` package with `Cargo.toml`, `Cargo.lock` and the shipped
/// entry; no sandbox runner; fetch or build failing.
pub fn check_build(
    dir: &Path,
    target_dir: &Path,
    sdk: Option<&Path>,
) -> Result<BuildCheck, PluginError> {
    let manifest = read_manifest(dir)?;
    if manifest.get("runtime").and_then(Value::as_str) != Some("wasm") {
        return Err(PluginError::Manifest(
            "not a runtime \"wasm\" package: nothing to rebuild".into(),
        ));
    }
    let entry = manifest
        .get("entry")
        .and_then(Value::as_str)
        .filter(|e| Path::new(e).extension().is_some_and(|x| x == "wasm"))
        .ok_or_else(|| {
            PluginError::Manifest("a wasm plugin needs an entry ending in .wasm".into())
        })?;
    for need in ["Cargo.toml", "Cargo.lock", entry] {
        if !dir.join(need).is_file() {
            return Err(PluginError::Manifest(format!(
                "{need} is missing: a store rebuilds the component from the source and its lockfile"
            )));
        }
    }
    let shipped = sha256_file(&dir.join(entry))?;
    let sdk = sdk.map_or_else(crate::build::sdk_dir, Path::to_path_buf);
    let (scratch, staged, sdk) = stage_with_sdk(dir, &sdk)?;
    let cargo_home = scratch.path().join("cargo");
    std::fs::create_dir_all(&cargo_home).map_err(|e| PluginError::Load(e.to_string()))?;
    crate::build::fetch(&staged, &cargo_home)?;
    let bin = Path::new(entry)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(entry);
    let built = crate::build::build_with(
        &staged,
        bin,
        target_dir,
        &crate::build::BuildOptions {
            sdk: Some(sdk),
            sandboxed: true,
            cargo_home: Some(cargo_home),
        },
    )?;
    Ok(BuildCheck {
        entry: entry.to_owned(),
        shipped,
        built: sha256_file(&built)?,
    })
}

/// Build the `wasm` entry of the crate in `dir` (reproducibly, against the
/// SDK this CLI was built with, like [`check_build`]) and write it to the
/// manifest's `entry` in `dir`: what an author commits next to the source
/// for a store, which rebuilds and compares it. A crate without a
/// `Cargo.lock` gets the one its build resolved.
///
/// # Errors
/// As [`build_entry`]; the entry not writable.
pub fn write_entry(dir: &Path, target_dir: &Path) -> Result<PathBuf, PluginError> {
    let manifest = read_manifest(dir)?;
    let entry = manifest
        .get("entry")
        .and_then(Value::as_str)
        .filter(|e| Path::new(e).extension().is_some_and(|x| x == "wasm"))
        .ok_or_else(|| {
            PluginError::Manifest("a wasm plugin needs an entry ending in .wasm".into())
        })?
        .to_owned();
    if !is_crate(dir) {
        return Err(PluginError::Manifest(
            "no Cargo.toml: nothing to build the entry from".into(),
        ));
    }
    let (_scratch, staged, sdk) = stage_with_sdk(dir, &crate::build::sdk_dir())?;
    let bin = Path::new(&entry)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&entry)
        .to_owned();
    let built = crate::build::build_with(
        &staged,
        &bin,
        target_dir,
        &crate::build::BuildOptions {
            sdk: Some(sdk),
            ..crate::build::BuildOptions::default()
        },
    )?;
    let lock = dir.join("Cargo.lock");
    if !lock.is_file() {
        std::fs::copy(staged.join("Cargo.lock"), &lock)
            .map_err(|e| PluginError::Load(format!("Cargo.lock: {e}")))?;
    }
    let dst = dir.join(&entry);
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| PluginError::Load(format!("{entry}: {e}")))?;
    }
    std::fs::copy(&built, &dst)
        .map_err(|e| PluginError::Load(format!("{} -> {entry}: {e}", built.display())))?;
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("my-plugin2"));
        for bad in ["a", "My", "1abc", "a_b", &"a".repeat(51)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn new_renders_a_valid_source_package() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("hello-world");
        new_plugin("hello-world", &dir, Path::new("/sdk")).unwrap();
        assert_eq!(validate(&dir), Vec::<String>::new());
        let cargo = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
        assert!(cargo.contains("name = \"hello-world\"") && cargo.contains("path = \"/sdk\""));
        assert!(
            !std::fs::read_to_string(dir.join("src/main.rs"))
                .unwrap()
                .contains("{{")
        );
        assert!(
            new_plugin("hello-world", &dir, Path::new("/sdk")).is_err(),
            "never overwrites"
        );
        assert!(new_plugin("Bad", &root.path().join("b"), Path::new("/sdk")).is_err());
    }

    #[test]
    fn validate_reports_what_install_refuses() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            r#"{"name":"X","version":"1","runtime":"wasm","entry":"x.wasm","tools":{}}"#,
        )
        .unwrap();
        let p = validate(dir.path());
        assert!(p.iter().any(|m| m.contains("not a plugin name")), "{p:?}");
        assert!(p.iter().any(|m| m.contains("semantic version")), "{p:?}");
        assert!(p.iter().any(|m| m.contains("no Cargo.toml")), "{p:?}");
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            r#"{"name":"xy","version":"1.0.0","server":{"command":"node"},"tools":{}}"#,
        )
        .unwrap();
        let p = validate(dir.path());
        assert!(p.iter().any(|m| m.contains("Node.js")), "{p:?}");
    }
}
