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
    let problems = validate(dir);
    if !problems.is_empty() {
        return Err(PluginError::Manifest(problems.join("; ")));
    }
    let manifest = read_manifest(dir)?;
    // Build first: a first build writes Cargo.lock, which belongs in the package.
    let built = if manifest.get("runtime").and_then(Value::as_str) == Some("wasm") && is_crate(dir)
    {
        Some(build_entry(dir, target_dir)?)
    } else {
        None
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
    }
}
