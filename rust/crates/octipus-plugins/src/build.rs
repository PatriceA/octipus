//! Reproducible `wasm32-wasip2` builds of a plugin crate: the same source
//! gives the same `.wasm` bytes wherever it is checked out, so a store can
//! rebuild a submitted package and compare it with the signed one.
//!
//! Absolute paths that end up in the binary (panic locations) are remapped:
//! the crate's own directory to `/plugin`, the SDK to `/octipus-plugin-sdk`,
//! the cargo home to `/cargo`; the standard library already appears under
//! `/rustc/<commit>`. What a store compares is built with a copy of the SDK
//! inside the crate (`authoring::write_entry`, `authoring::check_build`):
//! cargo puts the location of an SDK outside it into the crate ids. The crate's `[profile.release]` should set
//! `codegen-units = 1` (the templates do).

use std::path::{Path, PathBuf};
use std::process::Command;

use octipus_tools::shell::sandbox::{SandboxMode, WrapOptions, wrap_command};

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

/// How [`build_with`] runs cargo.
#[derive(Debug, Default, Clone)]
pub struct BuildOptions {
    /// The SDK the crate depends on (default [`sdk_dir`]), remapped to
    /// `/octipus-plugin-sdk`.
    pub sdk: Option<PathBuf>,
    /// For source nobody trusts yet (a store submission): `cargo build`
    /// runs offline in the OS sandbox the shell tool uses (no network;
    /// writable only the crate, the target and the cargo home), so the
    /// crate's build scripts and proc macros cannot reach anything else.
    /// Refused where no sandbox runner exists. Fetch first
    /// ([`fetch`]): the sandbox has no network.
    pub sandboxed: bool,
    /// `CARGO_HOME` of the build (default: the environment's), remapped to `/cargo`.
    pub cargo_home: Option<PathBuf>,
}

/// Build the binary `bin` of the crate in `crate_dir` for [`TARGET`]
/// (release) into `target_dir`; the path of the `.wasm` it wrote.
///
/// # Errors
/// `cargo` missing or failing (its stderr is in the message), e.g. when
/// the `wasm32-wasip2` target is not installed (`rustup target add wasm32-wasip2`).
pub fn build(crate_dir: &Path, bin: &str, target_dir: &Path) -> Result<PathBuf, PluginError> {
    build_with(crate_dir, bin, target_dir, &BuildOptions::default())
}

/// The toolchain's own `cargo` and `rustc` (`<sysroot>/bin`), not rustup's
/// proxies: inside the sandbox there is no rustup home to resolve them.
fn toolchain() -> Result<(PathBuf, PathBuf, PathBuf), PluginError> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = Command::new(&rustc)
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| PluginError::Load(format!("cannot run rustc: {e}")))?;
    if !out.status.success() {
        return Err(PluginError::Load(format!(
            "rustc --print sysroot failed ({})",
            out.status
        )));
    }
    let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let bin = sysroot.join("bin");
    Ok((bin.join("cargo"), bin.join("rustc"), sysroot))
}

/// Download the locked dependencies of the crate in `crate_dir` into
/// `cargo_home` for [`TARGET`]. Runs no code of the crate or its
/// dependencies (no build script, no proc macro), so it needs no sandbox.
///
/// # Errors
/// `cargo fetch` failing, e.g. without a `Cargo.lock` matching `Cargo.toml`.
pub fn fetch(crate_dir: &Path, cargo_home: &Path) -> Result<(), PluginError> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .args(["fetch", "--locked", "--target", TARGET, "--manifest-path"])
        .arg(crate_dir.join("Cargo.toml"))
        .env("CARGO_HOME", cargo_home)
        .output()
        .map_err(|e| PluginError::Load(format!("cannot run cargo: {e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(PluginError::Load(format!(
            "cargo fetch --locked failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// The root manifest of the workspace that owns the crate in `crate_dir`.
pub(crate) fn workspace_manifest(
    cargo: &std::ffi::OsStr,
    crate_dir: &Path,
) -> Result<PathBuf, PluginError> {
    // An ancestor may have an unrelated lockfile: templates declare their
    // own workspace even when created inside another checkout. Ask Cargo
    // which workspace owns this manifest instead of scanning ancestors.
    let workspace = Command::new(cargo)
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
    Ok(PathBuf::from(
        String::from_utf8_lossy(&workspace.stdout).trim(),
    ))
}

/// The `--remap-path-prefix` flags that keep build paths out of the component.
fn remap_flags(crate_dir: &Path, sdk: &Path, home: Option<&Path>) -> Vec<String> {
    let mut flags = vec![
        format!("--remap-path-prefix={}=/plugin", crate_dir.display()),
        format!("--remap-path-prefix={}=/octipus-plugin-sdk", sdk.display()),
    ];
    if let Some(home) = home {
        flags.push(format!("--remap-path-prefix={}=/cargo", home.display()));
    }
    flags
}

/// Keep only what a sandboxed build needs: the submission's build scripts
/// run under this environment, so never the caller's tokens or secrets.
fn clear_env(cmd: &mut Command) {
    cmd.env_clear().envs(
        ["PATH", "LANG", "LC_ALL"]
            .into_iter()
            .filter_map(|k| std::env::var(k).ok().map(|v| (k, v))),
    );
}

/// [`build`] with [`BuildOptions`].
///
/// # Errors
/// As [`build`]; with `sandboxed`, also no sandbox runner.
pub fn build_with(
    crate_dir: &Path,
    bin: &str,
    target_dir: &Path,
    options: &BuildOptions,
) -> Result<PathBuf, PluginError> {
    let crate_dir = crate_dir
        .canonicalize()
        .map_err(|e| PluginError::Load(format!("{}: {e}", crate_dir.display())))?;
    // Absolute: the sandbox runs cargo in another directory, and the returned
    // path must name the same file for the caller.
    let target_dir = &std::path::absolute(target_dir)
        .map_err(|e| PluginError::Load(format!("{}: {e}", target_dir.display())))?;
    let sdk = options.sdk.clone().unwrap_or_else(sdk_dir);
    let home = options.cargo_home.clone().or_else(cargo_home);
    let flags = remap_flags(&crate_dir, &sdk, home.as_deref());
    let toolchain = options.sandboxed.then(toolchain).transpose()?;
    let cargo = toolchain.as_ref().map_or_else(
        || std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
        |(cargo, _, _)| cargo.clone().into_os_string(),
    );
    let mut argv: Vec<String> = [
        cargo.to_string_lossy().as_ref(),
        "build",
        "--release",
        "--target",
        TARGET,
        "--bin",
        bin,
    ]
    .map(str::to_owned)
    .to_vec();
    // A committed lockfile pins the dependencies; a new crate gets one on its first build.
    if workspace_manifest(&cargo, &crate_dir)?
        .parent()
        .is_some_and(|d| d.join("Cargo.lock").is_file())
    {
        argv.push("--locked".into());
    }
    argv.extend([
        "--manifest-path".into(),
        crate_dir.join("Cargo.toml").to_string_lossy().into_owned(),
        "--target-dir".into(),
        target_dir.to_string_lossy().into_owned(),
    ]);
    let mut env = vec![
        // `\x1f`-separated: a path with a space stays one flag.
        ("CARGO_ENCODED_RUSTFLAGS".to_owned(), flags.join("\u{1f}")),
    ];
    // Sandboxed, the environment is cleared: name the home cargo would default to.
    if let Some(home) =
        (options.cargo_home.as_ref()).or(home.as_ref().filter(|_| options.sandboxed))
    {
        env.push(("CARGO_HOME".into(), home.to_string_lossy().into_owned()));
    }
    // Held until cargo exits: the runner's scratch lives as long as this.
    let mut wrapped = None;
    if let Some((_, rustc, sysroot)) = &toolchain {
        std::fs::create_dir_all(target_dir)
            .map_err(|e| PluginError::Load(format!("{}: {e}", target_dir.display())))?;
        env.push(("RUSTC".into(), rustc.to_string_lossy().into_owned()));
        env.push(("CARGO_NET_OFFLINE".into(), "true".into()));
        let options = WrapOptions {
            mode: SandboxMode::Required,
            workspace_root: crate_dir.to_string_lossy().into_owned(),
            extra_read_only: vec![
                sysroot.to_string_lossy().into_owned(),
                sdk.to_string_lossy().into_owned(),
                // The SDK inherits keys from its workspace's root manifest.
                workspace_manifest(&cargo, &sdk)?
                    .to_string_lossy()
                    .into_owned(),
            ],
            extra_read_write: [Some(target_dir.clone()), home.clone()]
                .into_iter()
                .flatten()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            path: Some(format!("{}:/usr/bin:/bin", sysroot.join("bin").display())),
            ..WrapOptions::default()
        };
        let w = wrap_command(std::mem::take(&mut argv), &options).map_err(PluginError::Load)?;
        argv.clone_from(&w.argv);
        wrapped = Some(w);
    }
    let (program, rest) = argv
        .split_first()
        .ok_or_else(|| PluginError::Load("empty command".into()))?;
    let mut cmd = Command::new(program);
    if toolchain.is_some() {
        clear_env(&mut cmd);
    }
    let out = cmd
        .args(rest)
        .envs(env)
        .env_remove("RUSTFLAGS")
        .output()
        .map_err(|e| PluginError::Load(format!("cannot run cargo: {e}")))?;
    drop(wrapped);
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
