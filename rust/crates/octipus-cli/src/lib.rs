//! Operations subcommands of the `octipus` binary (plan Phase 5): what
//! `bin/octi` and the `scripts/*.ts` maintenance scripts do for the Node
//! backend. The binary parses these with clap (`#[command(flatten)]`) and
//! hands them a database when they need one.

// Row tuples of `sqlx::query_as` read better inline than behind aliases.
#![allow(clippy::type_complexity)]

pub mod backup;
pub mod doctor;
pub mod embeddings;
pub mod ops;
pub mod setup;
pub mod trajectories;
pub mod vault_rotation;

use std::path::Path;

use octipus_core::config::Env;
use sqlx::PgPool;

pub use ops::OpsCommand;
pub use trajectories::TrajectoriesCommand;

/// Subcommands that run without a database: `bin/octi`'s process control,
/// `doctor`, `setup` and `trajectories` (which only looks up one setting).
#[derive(Debug, Clone, clap::Subcommand)]
pub enum CliCommand {
    #[command(flatten)]
    Ops(OpsCommand),
    /// Environment health check (`scripts/doctor.ts`): `--json` for scripts.
    Doctor {
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// First-run setup, non-interactive (`scripts/setup-wizard.ts`):
    /// `--non-interactive`, `--remote <url>`, `OCTIPUS_SETUP_*`.
    Setup {
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Recorded runs as training data (docs/OBSERVABILITY.md).
    Trajectories {
        #[command(subcommand)]
        command: TrajectoriesCommand,
    },
}

impl CliCommand {
    /// Run in `project` (the install directory: its `.env`, `personas/`,
    /// `bin/octi`); `env` is the process environment over that `.env`.
    /// Returns the exit code.
    pub async fn run(&self, project: &Path, env: &Env) -> i32 {
        match self {
            Self::Ops(cmd) => match ops::Ctx::new(project, env) {
                Ok(ctx) => cmd.run(&ctx).await,
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            },
            Self::Doctor { args } => doctor::main(project, env, args).await,
            Self::Setup { args } => setup::main(project, env, args).await,
            Self::Trajectories { command } => command.run(env).await,
        }
    }
}

pub use backup::BackupCommand;
pub use vault_rotation::RotateArgs;

/// Subcommands that work on the database.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum DbCommand {
    /// Re-encrypt every vault row from `OLD_MASTER_KEY` to `NEW_MASTER_KEY`
    /// (`scripts/rotate-master-key.ts`).
    RotateMasterKey(RotateArgs),
    /// Rewrite key-version-1 vault rows at version 2
    /// (`scripts/rotate-vault-keys.ts`).
    RotateVaultKeys(RotateArgs),
    /// Report tables holding more than one `embedding_version`; exit 1 on
    /// drift (`scripts/check-embedding-drift.ts`).
    CheckEmbeddingDrift,
    /// Recompute `model_config.topic_roles` from priorities
    /// (`scripts/backfill-topic-roles.ts`).
    BackfillTopicRoles,
    /// Write and check a backup now, or list / verify / restore backups
    /// (`scripts/backup.ts`, docs/BACKUP.md).
    Backup {
        #[command(subcommand)]
        command: Option<BackupCommand>,
    },
}

/// The database a [`DbCommand`] runs against.
pub struct Database<'a> {
    pub pool: &'a PgPool,
    /// The connection URL (`pg_dump` / `pg_restore` connect themselves).
    pub url: &'a str,
    /// `STORAGE_MODE=embedded` (the bundled server).
    pub embedded: bool,
}

impl DbCommand {
    /// Whether the command needs [`Database`]; `backup list`, `backup
    /// verify` and `backup restore --files` (without `--database`) read the
    /// backup directory only, as `scripts/backup.ts` does.
    #[must_use]
    pub fn needs_database(&self) -> bool {
        !matches!(
            self,
            Self::Backup {
                command: Some(
                    BackupCommand::List
                        | BackupCommand::Verify { .. }
                        | BackupCommand::Restore {
                            files: true,
                            database: false,
                            ..
                        }
                )
            }
        )
    }

    /// Run the command; returns the process exit code.
    ///
    /// # Errors
    /// What the command reports as fatal (the Node script's `exit(1)`, or
    /// `exit(2)` for the drift check, which the caller maps).
    pub async fn run(&self, env: &Env, db: Option<Database<'_>>) -> anyhow::Result<i32> {
        let need = || {
            db.as_ref()
                .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is required"))
        };
        match self {
            Self::RotateMasterKey(args) => {
                vault_rotation::rotate_master_key(need()?.pool, env, args).await?;
                Ok(0)
            }
            Self::RotateVaultKeys(args) => {
                vault_rotation::rotate_vault_keys(need()?.pool, env, args).await?;
                Ok(0)
            }
            Self::CheckEmbeddingDrift => {
                let (report, drifted) = embeddings::check_embedding_drift(need()?.pool).await?;
                print!("{report}");
                Ok(i32::from(drifted))
            }
            Self::BackfillTopicRoles => {
                print!("{}", embeddings::backfill_topic_roles(need()?.pool).await?);
                Ok(0)
            }
            // `Backup failed: …` on stderr and exit 1, as scripts/backup.ts.
            Self::Backup { command } => Ok(run_backup(command.as_ref(), env, db)
                .await
                .unwrap_or_else(|e| {
                    eprintln!("Backup failed: {e}");
                    1
                })),
        }
    }
}

async fn run_backup(
    command: Option<&BackupCommand>,
    env: &Env,
    db: Option<Database<'_>>,
) -> anyhow::Result<i32> {
    let embedded = db.as_ref().is_some_and(|d| d.embedded);
    let settings = backup::Settings::from_env(env, embedded);
    let keys = || {
        octipus_security::vault::VaultKeys::new(env.get("MASTER_KEY").map_or("", String::as_str))
    };
    match command {
        None => {
            let db = db.ok_or_else(|| anyhow::anyhow!("DATABASE_URL is required"))?;
            let status =
                backup::run_backup(db.pool, db.url, &keys()?, &settings, chrono::Utc::now()).await;
            if !status.ok {
                anyhow::bail!("{}", status.error.unwrap_or_default());
            }
            let id = status.id.unwrap_or_default();
            println!(
                "Backup {id} written and checked in {}s → {}",
                (status.duration_ms + 500) / 1000,
                settings.root.join(&id).display()
            );
            Ok(0)
        }
        Some(BackupCommand::List) => {
            let backups = backup::list(&settings.root);
            if backups.is_empty() {
                println!("No backups in {}", settings.root.display());
            }
            for b in &backups {
                println!("{}", backup::list_line(b));
            }
            Ok(0)
        }
        Some(BackupCommand::Verify { backup: arg }) => {
            keys()?;
            let check = backup::verify(&backup::backup_dir(&settings.root, arg)?, false).await?;
            if check.ok {
                println!("The backup is good.");
                Ok(0)
            } else {
                println!(
                    "The backup has problems:\n- {}",
                    check.problems.join("\n- ")
                );
                Ok(1)
            }
        }
        Some(BackupCommand::Restore {
            backup: arg,
            database,
            files,
            to,
            force,
        }) => {
            keys()?;
            let dir = backup::backup_dir(&settings.root, arg)?;
            let opts = backup::RestoreOpts {
                database: *database,
                files: *files,
                to: to.clone(),
                force: *force,
            };
            backup::restore(&dir, &opts, db.as_ref().map(|d| d.url)).await?;
            Ok(0)
        }
    }
}
