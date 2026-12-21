//! `octipus plugin new|validate|build|pack|test` (replaces `octi plugin` and the JS
//! templates in `src/plugins/templates/` for runtime `wasm`), and the offline
//! store commands of Node's `scripts/plugin-offline.ts`: `hash`, `permissions`,
//! `verify`, `verify-index`, `sign`, `sign-index`, `sign-keys`, `keygen`, with the same
//! arguments and `--json` shapes. Exit codes: 0 success, 1 the plugin has
//! problems, 2 the command could not run (a usage error).

use std::io::{IsTerminal as _, Read as _};
use std::path::{Component, Path, PathBuf};

use clap::Subcommand;
use octipus_plugins::signing::{self, SignatureError, SigningKey};
use octipus_plugins::{authoring, build, testing};
use serde_json::{Value, json};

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
    /// Check a package source as install would. `--json` prints
    /// `{"ok","problems","warnings"}`; exit 1 when not ok.
    Validate {
        #[arg(default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// The package's content hash, as install records it (`octipus-plugin.sig`
    /// and `marketplace.json` left out). `--json`: `{"name","version","contentHash"}`.
    Hash {
        dir: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// What the package asks for, from its manifest (the permissions summary).
    Permissions {
        dir: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Check `<dir>/octipus-plugin.sig` against the key(s) and the current
    /// content hash; exit 1 unless valid. `--json`: `{"valid","keyId","contentHash","error"?}`.
    Verify {
        dir: PathBuf,
        #[arg(long = "pub", required = true)]
        pubs: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Check `<index.json>.sig` over the exact index bytes; passes when any
    /// one `--pub` verifies it. `--json`: `{"valid","keyId","pub","sha256","error"?}`.
    VerifyIndex {
        file: PathBuf,
        #[arg(long = "pub", required = true)]
        pubs: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Sign a plugin package: writes `<dir>/octipus-plugin.sig` over its content hash.
    /// `--json`: `{"file","contentHash","keyId"}`.
    Sign {
        dir: PathBuf,
        #[arg(long, short = 'k')]
        key: String,
        /// The passphrase of an encrypted key, in a file or on stdin (`-`).
        #[arg(long)]
        passphrase_file: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Sign a registry index: writes `<index.json>.sig` over its exact bytes.
    /// `--json`: `{"sigFile","sha256","keyId"}`.
    SignIndex {
        file: PathBuf,
        #[arg(long, short = 'k')]
        key: String,
        /// The passphrase of an encrypted key, in a file or on stdin (`-`).
        #[arg(long)]
        passphrase_file: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Sign a marketplace keys file with a ROOT key: writes `<keys.json>.sig`,
    /// after checking the file as a host reads it (schema, no root among the
    /// signing keys, not expired). `--json`: `{"sigFile","sha256","keyId"}`.
    SignKeys {
        file: PathBuf,
        #[arg(long, short = 'k')]
        key: String,
        /// Another root's public key: refused as a signing key too.
        #[arg(long = "root-pub")]
        root_pubs: Vec<String>,
        /// The passphrase of an encrypted key, in a file or on stdin (`-`).
        #[arg(long)]
        passphrase_file: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Make an Ed25519 key pair: `<prefix>.key` (0600) and `<prefix>.pub`.
    /// Never overwrites a file. `--json`: `{"key","pub","keyId","encrypted"}`.
    Keygen {
        prefix: PathBuf,
        /// Encrypt the private key (PKCS#8, AES-256-CBC) with the passphrase
        /// in this file, or on stdin (`-`).
        #[arg(long)]
        passphrase_file: Option<String>,
        #[arg(long)]
        json: bool,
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
        /// Pack the shipped entry as it is, without building (after `build --check`).
        #[arg(long)]
        prebuilt: bool,
        /// Print `{"file","sha256","contentHash","name","version"}`.
        #[arg(long)]
        json: bool,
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
#[allow(clippy::too_many_lines)] // one arm per subcommand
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
        PluginCommand::Validate { dir, json } => {
            let problems = authoring::validate(&dir);
            if json {
                print_json(
                    &json!({ "ok": problems.is_empty(), "problems": problems, "warnings": [] }),
                );
                for p in &problems {
                    eprintln!("  ✗ {p}");
                }
                return i32::from(!problems.is_empty());
            }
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
            prebuilt,
            json,
        } => {
            let packed = if prebuilt {
                authoring::pack_prebuilt(&dir)
            } else {
                authoring::pack_dir(&dir, &target_dir(t, &dir))
            };
            match packed {
                Ok(packed) => {
                    let out = out.unwrap_or_else(|| PathBuf::from(format!("{}.tgz", packed.root)));
                    if let Err(e) = std::fs::write(&out, &packed.tarball) {
                        eprintln!("{}: {e}", out.display());
                        return 2;
                    }
                    if json {
                        let (name, version) =
                            packed.root.rsplit_once('-').unwrap_or((&packed.root, ""));
                        print_json(&json!({
                            "file": resolve(&out), "sha256": packed.sha256, "contentHash": packed.content_hash,
                            "name": name, "version": version,
                        }));
                        return 0;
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
        PluginCommand::Hash { dir, json } => {
            let dir = resolve(&dir);
            let what = format!("{} cannot be hashed.", dir.display());
            outcome(
                signing::source_hash(&dir).map(|(name, version, hash)| {
                    if json {
                        print_json(
                            &json!({ "name": name, "version": version, "contentHash": hash }),
                        );
                    } else {
                        println!("{hash}");
                    }
                }),
                &what,
            )
        }
        PluginCommand::Permissions { dir, json } => {
            let dir = resolve(&dir);
            let what = format!("{}: no permissions computed.", dir.display());
            outcome(
                signing::read_source_manifest(&dir).map(|m| {
                    let p = signing::package_permissions(&m, &dir);
                    // ponytail: text mode prints the summary as indented JSON, not
                    // Node's prose lines; the store reads --json only.
                    if json {
                        print_json(&p);
                    } else {
                        println!("{}", serde_json::to_string_pretty(&p).unwrap_or_default());
                    }
                }),
                &what,
            )
        }
        PluginCommand::Verify { dir, pubs, json } => verify(&resolve(&dir), &pubs, json),
        PluginCommand::VerifyIndex { file, pubs, json } => {
            verify_index(&resolve(&file), &pubs, json)
        }
        PluginCommand::Sign {
            dir,
            key,
            passphrase_file,
            json,
        } => {
            let dir = resolve(&dir);
            let what = format!("{} was not signed.", dir.display());
            let signed = load_signing_key(&key, passphrase_file.as_deref())
                .and_then(|k| signing::sign_package(&dir, &k));
            outcome(signed.map(|(hash, key_id, file)| {
                if json {
                    print_json(&json!({ "file": file, "contentHash": hash, "keyId": key_id }));
                } else {
                    println!("✅ Signed {}\n   content hash: {hash}\n   key id: {key_id}\n   wrote {}", dir.display(), file.display());
                }
            }), &what)
        }
        PluginCommand::SignIndex {
            file,
            key,
            passphrase_file,
            json,
        } => {
            let file = resolve(&file);
            let what = format!("{} was not signed.", file.display());
            let signed = load_signing_key(&key, passphrase_file.as_deref())
                .and_then(|k| signing::sign_registry_index_file(&file, &k));
            outcome(signed.map(|(sig_file, sha256, key_id)| {
                if json {
                    print_json(&json!({ "sigFile": sig_file, "sha256": sha256, "keyId": key_id }));
                } else {
                    println!("✅ Signed {}\n   index hash: {sha256}\n   key id: {key_id}\n   wrote {}", file.display(), sig_file.display());
                    println!("   Publish both files unchanged: any change to the index bytes invalidates the signature.");
                }
            }), &what)
        }
        PluginCommand::SignKeys {
            file,
            key,
            root_pubs,
            passphrase_file,
            json,
        } => {
            let file = resolve(&file);
            let what = format!("{} was not signed.", file.display());
            let signed = load_signing_key(&key, passphrase_file.as_deref()).and_then(|k| {
                let roots = read_public_keys(&root_pubs)?
                    .iter()
                    .map(|(_, pk)| signing::key_id(pk))
                    .collect();
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
                octipus_plugins::marketplace::keys::sign_keys_file(&file, &k, &roots, now)
            });
            outcome(signed.map(|(sig_file, sha256, key_id)| {
                if json {
                    print_json(&json!({ "sigFile": sig_file, "sha256": sha256, "keyId": key_id }));
                } else {
                    println!("✅ Signed {}\n   keys file hash: {sha256}\n   root key id: {key_id}\n   wrote {}", file.display(), sig_file.display());
                    println!("   Publish both files unchanged, at <marketplace origin>/keys.json and keys.json.sig.");
                }
            }), &what)
        }
        PluginCommand::Keygen {
            prefix,
            passphrase_file,
            json,
        } => keygen(&resolve(&prefix), passphrase_file.as_deref(), json),
    }
}

fn print_json(value: &Value) {
    println!("{value}");
}

/// Node's `path.resolve`: absolute, `.` and `..` folded, links not followed.
fn resolve(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Exit 0, or 1 with the refusal on stderr in Node's form.
fn outcome(result: Result<(), SignatureError>, what: &str) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("  ✗ {e}\n\n❌ {what}");
            1
        }
    }
}

/// The longest passphrase read (bytes).
const MAX_PASSPHRASE_BYTES: u64 = 4096;

/// The passphrase in a file, or on stdin for `-`, without one trailing
/// newline; an empty one is refused. Messages never carry it.
fn read_passphrase_file(source: &str) -> Result<String, SignatureError> {
    let refuse = |m: String| Err(SignatureError(m));
    let mut bytes = Vec::new();
    if source == "-" {
        std::io::stdin()
            .take(MAX_PASSPHRASE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| SignatureError(format!("stdin: {e}")))?;
        if bytes.len() as u64 > MAX_PASSPHRASE_BYTES {
            return refuse(format!(
                "the passphrase is longer than {MAX_PASSPHRASE_BYTES} bytes"
            ));
        }
    } else {
        let path = resolve(Path::new(source));
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return refuse(format!("cannot read the passphrase file {source}"));
        };
        if !meta.is_file() {
            return refuse(format!(
                "the passphrase file {source} is not a regular file"
            ));
        }
        if meta.len() > MAX_PASSPHRASE_BYTES {
            return refuse(format!(
                "the passphrase file {source} is longer than {MAX_PASSPHRASE_BYTES} bytes"
            ));
        }
        bytes = std::fs::read(&path).map_err(|e| SignatureError(format!("{source}: {e}")))?;
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text
        .strip_suffix('\n')
        .map_or(&*text, |t| t.strip_suffix('\r').unwrap_or(t));
    if text.is_empty() {
        let at = if source == "-" {
            "on stdin".to_owned()
        } else {
            format!("in {source}")
        };
        return refuse(format!(
            "the passphrase {at} is empty; an empty passphrase is refused"
        ));
    }
    Ok(text.to_owned())
}

/// One line typed at the terminal without echo.
// ponytail: `stty -echo` instead of a termios dependency; Unix terminals only.
fn read_hidden(prompt: &str) -> Option<String> {
    eprint!("{prompt}");
    let quiet = std::process::Command::new("stty")
        .arg("-echo")
        .status()
        .is_ok_and(|s| s.success());
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    if quiet {
        let _ = std::process::Command::new("stty").arg("echo").status();
    }
    eprintln!();
    read.ok()
        .filter(|n| *n > 0)
        .map(|_| line.trim_end_matches(['\r', '\n']).to_owned())
}

/// The signing key in `key_file`, decrypted with the passphrase from
/// `--passphrase-file`, else asked at the terminal, else refused.
fn load_signing_key(
    key_file: &str,
    passphrase_file: Option<&str>,
) -> Result<SigningKey, SignatureError> {
    let pem = std::fs::read_to_string(resolve(Path::new(key_file)))
        .map_err(|e| SignatureError(format!("{key_file}: {e}")))?;
    if !signing::is_encrypted_private_key(&pem) {
        if passphrase_file.is_some() {
            eprintln!("  ⚠ {key_file} is not encrypted; --passphrase-file is not needed");
        }
        return signing::read_private_key(&pem, None);
    }
    let passphrase = if let Some(source) = passphrase_file {
        read_passphrase_file(source)?
    } else if std::io::stdin().is_terminal() {
        let typed = read_hidden(&format!("Passphrase for {key_file}: "))
            .ok_or_else(|| SignatureError("no passphrase given (cancelled)".into()))?;
        if typed.is_empty() {
            return Err(SignatureError(
                "no passphrase given; an empty passphrase is refused".into(),
            ));
        }
        typed
    } else {
        return Err(SignatureError(format!(
            "{key_file} is encrypted and there is no terminal to ask for its passphrase; pass --passphrase-file <path|->"
        )));
    };
    signing::read_private_key(&pem, Some(&passphrase))
}

fn keygen(prefix: &Path, passphrase_file: Option<&str>, json: bool) -> i32 {
    let made = passphrase_file.map(read_passphrase_file).transpose().and_then(|pass| {
        if pass.is_none() {
            eprintln!("⚠ WARNING: the private key is written UNENCRYPTED. Anyone who reads the .key file can sign as you.\n  Pass --passphrase-file <path|-> to encrypt it; a marketplace ROOT key must always be encrypted and kept offline.");
        }
        let encrypted = pass.is_some();
        signing::keygen(prefix, pass.as_deref()).map(|r| (r, encrypted))
    });
    outcome(
        made.map(|((key_id, key, public), encrypted)| {
            if json {
                print_json(
                    &json!({ "key": key, "pub": public, "keyId": key_id, "encrypted": encrypted }),
                );
                return;
            }
            let note = if encrypted {
                ", encrypted with the passphrase"
            } else {
                ""
            };
            println!(
                "✅ Wrote {} (private{note}: keep it secret) and {}\n   key id: {key_id}\n",
                key.display(),
                public.display()
            );
            println!("Trust it on a host with plugins.trustedPublishers:");
            let pem = std::fs::read_to_string(&public).unwrap_or_default();
            let entry = json!([{ "name": "<publisher name>", "publicKey": pem.trim() }]);
            println!(
                "{}",
                serde_json::to_string_pretty(&entry).unwrap_or_default()
            );
        }),
        "No key was written.",
    )
}

/// The public keys given with `--pub`: `(path as given, raw key)`.
fn read_public_keys(files: &[String]) -> Result<Vec<(String, [u8; 32])>, SignatureError> {
    files
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(resolve(Path::new(path)))
                .map_err(|e| SignatureError(format!("{path}: {e}")))?;
            signing::parse_public_key(&text)
                .map(|k| (path.clone(), k))
                .map_err(|e| SignatureError(format!("{path}: {e}")))
        })
        .collect()
}

fn verify(dir: &Path, pubs: &[String], json: bool) -> i32 {
    let mut key_id: Option<String> = None;
    let mut content_hash: Option<String> = None;
    let result = (|| -> Result<Result<(), String>, SignatureError> {
        let (_, _, hash) = signing::source_hash(dir)?;
        content_hash = Some(hash.clone());
        let Some(sig) = signing::read_signature_file(dir)? else {
            return Ok(Err(format!(
                "{} is not signed (no octipus-plugin.sig)",
                dir.display()
            )));
        };
        key_id = Some(sig.key_id.clone());
        let keys = read_public_keys(pubs)?;
        let Some((name, key)) = keys.iter().find(|(_, k)| signing::key_id(k) == sig.key_id) else {
            return Ok(Err(format!(
                "signed by {}, which is not the key in {}",
                sig.key_id,
                pubs.join(", ")
            )));
        };
        if signing::verify_content_hash(&hash, &sig, key) {
            Ok(Ok(()))
        } else {
            Ok(Err(format!(
                "The signature by {name} ({}) does not match the package content",
                sig.key_id
            )))
        }
    })();
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e),
        Err(e) => Some(e.0),
    };
    if json {
        let mut body =
            json!({ "valid": error.is_none(), "keyId": key_id, "contentHash": content_hash });
        if let Some(e) = &error {
            body["error"] = Value::from(e.as_str());
        }
        print_json(&body);
    }
    if let Some(e) = error {
        eprintln!(
            "  ✗ {e}\n\n❌ The signature of {} does not verify.",
            dir.display()
        );
        return 1;
    }
    if !json {
        println!(
            "✅ {} is signed by {}\n   content hash: {}",
            dir.display(),
            key_id.unwrap_or_default(),
            content_hash.unwrap_or_default()
        );
    }
    0
}

fn verify_index(file: &Path, pubs: &[String], json: bool) -> i32 {
    let mut sig_file = file.as_os_str().to_owned();
    sig_file.push(signing::REGISTRY_INDEX_SIGNATURE_SUFFIX);
    let sig_file = PathBuf::from(sig_file);
    let (mut key_id, mut sha256, mut public): (Option<String>, Option<String>, Option<String>) =
        (None, None, None);
    let result = (|| -> Result<Result<(), String>, SignatureError> {
        let bytes =
            std::fs::read(file).map_err(|e| SignatureError(format!("{}: {e}", file.display())))?;
        sha256 = Some(format!("sha256:{}", signing::sha256_hex(&bytes)));
        let text = match std::fs::read(&sig_file) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Err(format!(
                    "{} is not signed (no {})",
                    file.display(),
                    sig_file.display()
                )));
            }
            Err(e) => return Err(SignatureError(format!("{}: {e}", sig_file.display()))),
        };
        let keys = read_public_keys(pubs)?;
        let sig = match signing::parse_signature_file(&text, "The index signature (.sig)") {
            Ok(s) => s,
            Err(e) => return Ok(Err(e.0)),
        };
        let Some((path, key)) = keys.iter().find(|(_, k)| signing::key_id(k) == sig.key_id) else {
            key_id = Some(sig.key_id.clone());
            return Ok(Err(format!(
                "signed by {}, which is none of the keys in {}",
                sig.key_id,
                pubs.join(", ")
            )));
        };
        if !signing::verify_registry_index(&bytes, &sig, key) {
            // As Node: an invalid signature names no key id.
            return Ok(Err(format!(
                "The signature by verify-index ({}) does not match the registry index",
                sig.key_id
            )));
        }
        key_id = Some(sig.key_id);
        public = Some(path.clone());
        Ok(Ok(()))
    })();
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e),
        Err(e) => Some(e.0),
    };
    if json {
        let mut body =
            json!({ "valid": error.is_none(), "keyId": key_id, "pub": public, "sha256": sha256 });
        if let Some(e) = &error {
            body["error"] = Value::from(e.as_str());
        }
        print_json(&body);
    }
    if let Some(e) = error {
        eprintln!("  ✗ {e}\n\n❌ {} does not verify.", sig_file.display());
        return 1;
    }
    if !json {
        println!(
            "✅ {} is signed by {} ({})\n   index hash: {}",
            file.display(),
            key_id.unwrap_or_default(),
            public.unwrap_or_default(),
            sha256.unwrap_or_default()
        );
    }
    0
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
