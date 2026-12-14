//! `octipus plugin new|validate|build|pack|test` (replaces `octi plugin` and the JS
//! templates in `src/plugins/templates/` for runtime `wasm`). Exit codes:
//! 0 success, 1 the plugin has problems, 2 the command could not run.

use std::path::PathBuf;

use clap::Subcommand;
use octipus_plugins::{authoring, build, testing};

#[derive(Subcommand)]
pub enum PluginCommand {
    /// Create a plugin crate from the template (`cargo generate` layout).
    New {
        /// The plugin name (`^[a-z][a-z0-9-]{1,49}$`).
        name: String,
        /// Where to create it (default: `./<name>`).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The `octipus-plugin-sdk` crate the plugin depends on.
        #[arg(long)]
        sdk: Option<PathBuf>,
    },
    /// Check a package source as install would.
    Validate {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Build the wasm entry (reproducibly) into the package directory; with
    /// `--check`, rebuild it from the source in the OS sandbox instead and
    /// compare it with the shipped one (what a store runs before it signs).
    /// `--check` prints JSON: `{ ok, identical, entry, shipped, built }`, or
    /// `{ ok: false, error }`; exit 1 unless identical.
    Build {
        #[arg(default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        check: bool,
        /// The `octipus-plugin-sdk` crate to build against (`--check`;
        /// default the SDK this binary was built with).
        #[arg(long)]
        sdk: Option<PathBuf>,
        /// Cargo target directory for the build.
        #[arg(long)]
        target_dir: Option<PathBuf>,
    },
    /// Build (reproducibly) and pack into `<name>-<version>.tgz`.
    Pack {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// The tarball to write (default: `<name>-<version>.tgz` in the current directory).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Cargo target directory for the build.
        #[arg(long)]
        target_dir: Option<PathBuf>,
    },
    /// Build and run the contract check: initialize, tools/list against the
    /// manifest, a dry run of every tool against a fake host API.
    Test {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Cargo target directory for the build.
        #[arg(long)]
        target_dir: Option<PathBuf>,
        /// Run the shipped entry as installed, without building it.
        #[arg(long)]
        prebuilt: bool,
    },
}

fn target_dir(given: Option<PathBuf>, dir: &std::path::Path) -> PathBuf {
    given.unwrap_or_else(|| dir.join("target"))
}

/// Run one subcommand; its exit code.
pub async fn run(cmd: PluginCommand) -> i32 {
    match cmd {
        PluginCommand::New { name, dir, sdk } => {
            let dir = dir.unwrap_or_else(|| PathBuf::from(&name));
            let sdk = sdk.unwrap_or_else(build::sdk_dir);
            match authoring::new_plugin(&name, &dir, &sdk) {
                Ok(()) => {
                    println!(
                        "Created {} (runtime wasm). Next: octipus plugin test {}",
                        dir.display(),
                        dir.display()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        PluginCommand::Validate { dir } => {
            let problems = authoring::validate(&dir);
            if problems.is_empty() {
                println!("✓ {} is a valid plugin package source", dir.display());
                0
            } else {
                for p in &problems {
                    eprintln!("✗ {p}");
                }
                1
            }
        }
        PluginCommand::Pack {
            dir,
            out,
            target_dir: t,
        } => {
            let target = target_dir(t, &dir);
            match authoring::pack_dir(&dir, &target) {
                Ok(packed) => {
                    let out = out.unwrap_or_else(|| PathBuf::from(format!("{}.tgz", packed.root)));
                    if let Err(e) = std::fs::write(&out, &packed.tarball) {
                        eprintln!("{}: {e}", out.display());
                        return 2;
                    }
                    println!(
                        "{}\nsha256 {}\ncontent {}",
                        out.display(),
                        packed.sha256,
                        packed.content_hash
                    );
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        PluginCommand::Build {
            dir,
            check,
            sdk,
            target_dir: t,
        } => build(&dir, check, sdk.as_deref(), &target_dir(t, &dir)),
        PluginCommand::Test {
            dir,
            target_dir: t,
            prebuilt,
        } => test(&dir, prebuilt, &target_dir(t, &dir)).await,
    }
}

fn build(
    dir: &std::path::Path,
    check: bool,
    sdk: Option<&std::path::Path>,
    target: &std::path::Path,
) -> i32 {
    if !check {
        return match authoring::write_entry(dir, target) {
            Ok(path) => {
                println!("{}", path.display());
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        };
    }
    let (code, out) = match authoring::check_build(dir, target, sdk) {
        Ok(c) => (
            i32::from(!c.identical()),
            serde_json::json!({ "ok": true, "identical": c.identical(), "entry": c.entry, "shipped": c.shipped, "built": c.built }),
        ),
        Err(e) => (
            1,
            serde_json::json!({ "ok": false, "error": e.to_string() }),
        ),
    };
    println!("{out}");
    code
}

async fn test(dir: &std::path::Path, prebuilt: bool, target: &std::path::Path) -> i32 {
    let problems = authoring::validate(dir);
    if !problems.is_empty() {
        for p in &problems {
            eprintln!("✗ {p}");
        }
        return 1;
    }
    let built = if prebuilt {
        authoring::read_manifest(dir).and_then(|m| {
            m.get("entry")
                .and_then(serde_json::Value::as_str)
                .map(|e| dir.join(e))
                .ok_or_else(|| {
                    octipus_plugins::PluginError::Manifest("the manifest has no entry".into())
                })
        })
    } else {
        authoring::build_entry(dir, target)
    };
    let wasm = match built {
        Ok(w) => w,
        Err(e) => {
            eprintln!("✗ {e}");
            return 1;
        }
    };
    let report = testing::check_plugin(dir, &wasm).await;
    for p in &report.passed {
        println!("✓ {p}");
    }
    for w in &report.warnings {
        println!("! {w}");
    }
    for e in &report.errors {
        eprintln!("✗ {e}");
    }
    i32::from(!report.ok())
}
