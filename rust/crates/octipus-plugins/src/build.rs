//! Reproducible `wasm32-wasip2` builds of a plugin crate: the same source
//! gives the same `.wasm` bytes wherever it is checked out, so a store can
//! rebuild a submitted package and compare it with the signed one.
//!
//! Absolute paths that end up in the binary (panic locations) are remapped:
//! the crate's own directory to `/plugin`, the SDK to `/octipus-plugin-sdk`,
//! the cargo home to `/cargo`; the standard library already appears under
//! `/rustc/<commit>`. The crate's `[profile.release]` should set
//! `codegen-units = 1` (the templates do).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::PluginError;

/// The Rust target of runtime `wasm`.
pub const TARGET: &str = "wasm32-wasip2";

/// The SDK crate this binary was built next to (the templates depend on it by path).
#[must_use]
pub fn sdk_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../octipus-plugin-sdk")
        .canonicalize()
        .unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../octipus-plugin-sdk"))
}

/// The default target directory for plugin builds: `<workspace>/target/plugin-wasm`,
/// apart from the native builds (other `RUSTFLAGS` would rebuild everything).
#[must_use]
pub fn default_target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"),
            PathBuf::from,
        )
        .join("plugin-wasm")
}

fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
}

/// Build the binary `bin` of the crate in `crate_dir` for [`TARGET`]
/// (release) into `target_dir`; the path of the `.wasm` it wrote.
///
/// # Errors
/// `cargo` missing or failing (its stderr is in the message), e.g. when
/// the `wasm32-wasip2` target is not installed (`rustup target add wasm32-wasip2`).
pub fn build(crate_dir: &Path, bin: &str, target_dir: &Path) -> Result<PathBuf, PluginError> {
    let crate_dir = crate_dir
        .canonicalize()
        .map_err(|e| PluginError::Load(format!("{}: {e}", crate_dir.display())))?;
    let mut flags = vec![
        format!("--remap-path-prefix={}=/plugin", crate_dir.display()),
        format!(
            "--remap-path-prefix={}=/octipus-plugin-sdk",
            sdk_dir().display()
        ),
    ];
    if let Some(home) = cargo_home() {
        flags.push(format!("--remap-path-prefix={}=/cargo", home.display()));
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    // An ancestor may have an unrelated lockfile: templates declare their
    // own workspace even when created inside another checkout. Ask Cargo
    // which workspace owns this manifest instead of scanning ancestors.
    let workspace = Command::new(&cargo)
        .args([
            "locate-project",
            "--workspace",
            "--message-format",
            "plain",
            "--manifest-path",
        ])
        .arg(crate_dir.join("Cargo.toml"))
        .output()
        .map_err(|e| PluginError::Load(format!("cannot run cargo: {e}")))?;
    if !workspace.status.success() {
        return Err(PluginError::Load(format!(
            "cargo locate-project failed ({}): {}",
            workspace.status,
            String::from_utf8_lossy(&workspace.stderr)
        )));
    }
    let workspace_manifest = PathBuf::from(String::from_utf8_lossy(&workspace.stdout).trim());
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "--release", "--target", TARGET, "--bin", bin]);
    // A committed lockfile pins the dependencies; a new crate gets one on its first build.
    if workspace_manifest
        .parent()
        .is_some_and(|d| d.join("Cargo.lock").is_file())
    {
        cmd.arg("--locked");
    }
    let out = cmd
        .arg("--manifest-path")
        .arg(crate_dir.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(target_dir)
        // `\x1f`-separated: a path with a space stays one flag.
        .env("CARGO_ENCODED_RUSTFLAGS", flags.join("\u{1f}"))
        .env_remove("RUSTFLAGS")
        .output()
        .map_err(|e| PluginError::Load(format!("cannot run cargo: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(30).collect();
        return Err(PluginError::Load(format!(
            "cargo build --target {TARGET} failed ({}):\n{}",
            out.status,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        )));
    }
    Ok(target_dir
        .join(TARGET)
        .join("release")
        .join(format!("{bin}.wasm")))
}
