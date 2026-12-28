//! `STORAGE_MODE=embedded` (decision D1): the bundled Postgres + pgvector,
//! run through `postgresql_embedded`, in place of Node's in-process PGlite.
//!
//! Layout under `DATA_DIR`:
//! - `postgresql-<version>-pgvector-<version>/`: the binaries, extracted from
//!   the bundle compiled into this binary (`build.rs`) on first start. No
//!   network access, ever.
//! - `postgres/`: the cluster (`initdb` on first start).
//! - `postgres.credentials` (0600): the generated passwords of the `postgres`
//!   superuser, the `octipus` application role and the `octipus_scratch`
//!   role.
//! - `octipus.lock`: locked while a process runs the cluster, so a Postgres
//!   found running by the next one was left by a killed process.
//! - `postgres.json` (0600, while running): port, URLs and binary directory,
//!   for the Node backend behind the strangler front and for tooling.
//!
//! The backend connects as `octipus`, a non-superuser without `BYPASSRLS`
//! that owns the `octipus` database, so the row-level security policies apply
//! as with an external server. (Node's PGlite runs as a superuser.)
//!
//! `csv_query` runs its SQL on the `octipus_scratch` database as the
//! `octipus_scratch` role ([`Embedded::scratch_url`]), Node's throwaway PGlite
//! per call: that role may connect to nothing else and create nothing but
//! temporary tables, so a query never reaches an application table.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use octipus_core::Secret;
use postgresql_embedded::{PostgreSQL, Settings, VersionReq};
use serde_json::json;

static BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pg-bundle.tar.gz"));
const BUNDLE_ID: &str = env!("OCTIPUS_PG_BUNDLE_ID");
/// Postgres 17, server only (`build.rs`): `import-pglite` of the PGlite 0.3
/// clusters Octipus v0.1 and v0.2 left. Empty without the
/// `legacy-pglite-import` feature.
static LEGACY_BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pg17-bundle.tar.gz"));
pub const APP_ROLE: &str = "octipus";
pub const APP_DB: &str = "octipus";
pub const SCRATCH: &str = "octipus_scratch";
const SUPERUSER: &str = "postgres";

/// The running bundled server. Stop it with [`Embedded::stop`]; dropping it
/// also stops the server (blocking), e.g. on an error path.
pub struct Embedded {
    pg: PostgreSQL,
    info_file: PathBuf,
    passwords: Passwords,
    /// Freed last, once the server is down; the kernel frees it after a kill.
    _lock: fs::File,
}

/// A libpq connection for `psql`/`pg_dump`/`pg_restore`: `info` (no password)
/// goes in argv, `password` in the child's `PGPASSWORD`. argv is world-readable
/// (`/proc/<pid>/cmdline`, `ps`); the environment is owner-only.
pub struct Conn {
    pub info: String,
    pub password: Secret,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Passwords {
    superuser: String,
    app: String,
    /// Absent in a credentials file written before the scratch database.
    #[serde(default)]
    scratch: String,
}

impl Embedded {
    /// `postgres://octipus:…@127.0.0.1:<port>/octipus`, what the backend uses.
    pub fn app_url(&self) -> Secret {
        Secret::new(self.url(APP_ROLE, &self.passwords.app))
    }

    /// The superuser URL, for the PGlite import only.
    pub fn admin_url(&self) -> Secret {
        Secret::new(self.url(SUPERUSER, &self.passwords.superuser))
    }

    /// `postgres://octipus_scratch:…@127.0.0.1:<port>/octipus_scratch`, where
    /// `csv_query` runs (never the application database).
    pub fn scratch_url(&self) -> Secret {
        Secret::new(format!(
            "postgres://{SCRATCH}:{}@127.0.0.1:{}/{SCRATCH}",
            self.passwords.scratch,
            self.pg.settings().port
        ))
    }

    /// [`Embedded::app_url`] for a child process, see [`Conn`].
    pub fn app_conn(&self) -> Conn {
        self.conn(APP_ROLE, &self.passwords.app)
    }

    /// [`Embedded::admin_url`] for a child process, see [`Conn`].
    pub fn admin_conn(&self) -> Conn {
        self.conn(SUPERUSER, &self.passwords.superuser)
    }

    fn conn(&self, user: &str, password: &str) -> Conn {
        Conn {
            info: format!(
                "host=127.0.0.1 port={} user={user} dbname={APP_DB} sslmode=disable",
                self.pg.settings().port
            ),
            password: Secret::new(password),
        }
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.pg.settings().binary_dir()
    }

    fn url(&self, user: &str, password: &str) -> String {
        format!(
            "postgres://{user}:{password}@127.0.0.1:{}/{APP_DB}",
            self.pg.settings().port
        )
    }

    /// Stop the server (fast shutdown) and remove `postgres.json`.
    ///
    /// # Errors
    /// When `pg_ctl stop` fails.
    pub async fn stop(self) -> anyhow::Result<()> {
        let _ = fs::remove_file(&self.info_file);
        self.pg
            .stop()
            .await
            .context("cannot stop the embedded Postgres")
    }
}

/// `DATA_DIR` with a leading `~` replaced by `HOME`, as Node does.
pub fn data_dir(raw: &str, home: Option<&str>) -> PathBuf {
    match (raw.strip_prefix('~'), home) {
        (Some(rest), Some(home)) => PathBuf::from(format!("{home}{rest}")),
        _ => PathBuf::from(raw),
    }
}

/// True when `dir` is a PGlite data directory left by the Node backend (its
/// cluster files sit directly in `DATA_DIR`).
pub fn is_pglite(dir: &Path) -> bool {
    dir.join("PG_VERSION").is_file()
}

/// Start the bundled server for `data_dir` on `127.0.0.1:port` (`0`: any
/// free port), installing and initialising it on first use.
///
/// # Errors
/// When `data_dir` holds a PGlite database (run `octipus import-pglite`),
/// this binary was built without the bundle, or the server cannot start.
pub async fn start(data_dir: &Path, port: u16) -> anyhow::Result<Embedded> {
    anyhow::ensure!(
        !is_pglite(data_dir),
        "DATA_DIR {} holds a PGlite database from the Node backend; convert it once with `octipus import-pglite`",
        data_dir.display()
    );
    anyhow::ensure!(
        !BUNDLE.is_empty(),
        "this octipus binary was built without the embedded Postgres bundle (OCTIPUS_PG_BUNDLE=off or an unsupported target); use STORAGE_MODE=external"
    );
    create_private_dir(data_dir)?;
    let lock = lock(data_dir).await?;
    let installation_dir = install(data_dir)?;
    let passwords = passwords(&data_dir.join("postgres.credentials"))?;
    // Read by `initdb --pwfile` only, then removed.
    let password_file = data_dir.join("postgres.pwfile");
    let settings = Settings {
        releases_url: String::new(),
        version: VersionReq::STAR,
        installation_dir,
        password_file: password_file.clone(),
        data_dir: data_dir.join("postgres"),
        host: "127.0.0.1".into(),
        port,
        username: SUPERUSER.into(),
        password: passwords.superuser.clone(),
        temporary: false,
        timeout: Some(Duration::from_mins(2)),
        configuration: HashMap::from([
            ("listen_addresses".into(), "127.0.0.1".into()),
            // `postgresql_embedded` starts with `-F`, for tests: a power cut
            // could then break the cluster. The later option wins.
            ("fsync".into(), "on".into()),
        ]),
        trust_installation_dir: true,
        socket_dir: None,
    };
    let pgdata = settings.data_dir.clone();
    let bin = settings.binary_dir();
    let mut pg = PostgreSQL::new(settings);
    if !pgdata.join("postgresql.conf").is_file() {
        initdb(&bin, &pgdata, &password_file, &passwords.superuser).await?;
    }
    pg.setup()
        .await
        .context("cannot set up the embedded Postgres")?;
    clear_leftover(&pg, &pgdata).await?;
    pg.start().await.with_context(|| {
        format!(
            "cannot start the embedded Postgres (log: {})",
            data_dir.join("postgres/start.log").display()
        )
    })?;
    let embedded = Embedded {
        pg,
        info_file: data_dir.join("postgres.json"),
        passwords,
        _lock: lock,
    };
    provision(&embedded).await?;
    let info = json!({
        "port": embedded.pg.settings().port,
        "url": embedded.app_url().expose(),
        "adminUrl": embedded.admin_url().expose(),
        "binDir": embedded.bin_dir(),
    });
    write_private(&embedded.info_file, format!("{info:#}\n").as_bytes())?;
    tracing::info!(
        port = embedded.pg.settings().port,
        data_dir = %data_dir.display(),
        bundle = BUNDLE_ID,
        "embedded Postgres started"
    );
    Ok(embedded)
}

/// How long a start waits for the process before it to finish stopping.
const LOCK_WAIT: Duration = Duration::from_secs(15);

/// The lock on `data_dir`, held as long as its cluster runs.
async fn lock(data_dir: &Path) -> anyhow::Result<fs::File> {
    let path = data_dir.join("octipus.lock");
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let end = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("cannot lock {}", path.display()));
            }
            Err(fs::TryLockError::WouldBlock) => {}
        }
        anyhow::ensure!(
            std::time::Instant::now() < end,
            "another Octipus process uses DATA_DIR {}; stop it first",
            data_dir.display()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// With the lock held, a Postgres on `pgdata` belongs to a killed process:
/// stop it. Without one, a pid file is a leftover too, and its number may by
/// now be another process, which Postgres would take for itself.
async fn clear_leftover(pg: &PostgreSQL, pgdata: &Path) -> anyhow::Result<()> {
    let pid_file = pgdata.join("postmaster.pid");
    // ponytail: Linux `/proc`, the only target with a bundle.
    if !pid_file.exists() || !Path::new("/proc/self/cwd").exists() {
        return Ok(());
    }
    let postmaster = fs::read_to_string(&pid_file)
        .ok()
        .and_then(|text| text.lines().next()?.trim().parse::<u32>().ok());
    if postmaster.is_some_and(|pid| processes(pgdata).contains(&pid)) {
        tracing::warn!("Octipus was killed and left its Postgres running; stopping that first");
        return pg
            .stop()
            .await
            .context("cannot stop the embedded Postgres a killed Octipus left running");
    }
    // Another user's Postgres hides where it works: it may be this one.
    if let Some(pid) = postmaster {
        let proc = Path::new("/proc").join(pid.to_string());
        let postgres = fs::read_to_string(proc.join("comm")).is_ok_and(|c| c.trim() == "postgres");
        let hidden = fs::read_link(proc.join("cwd"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
        anyhow::ensure!(
            !(postgres && hidden),
            "a Postgres of another user (process {pid}) may be using {}; stop it first, or delete {} if it is not",
            pgdata.display(),
            pid_file.display()
        );
    }
    // Without the postmaster, its other processes end by themselves.
    let end = std::time::Instant::now() + LOCK_WAIT;
    while !processes(pgdata).is_empty() {
        anyhow::ensure!(
            std::time::Instant::now() < end,
            "processes of a killed Postgres still use {}",
            pgdata.display()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    fs::remove_file(&pid_file).with_context(|| format!("cannot remove {}", pid_file.display()))
}

/// The Postgres processes that work in `pgdata`, as all of its cluster do.
fn processes(pgdata: &Path) -> Vec<u32> {
    let Ok(pgdata) = pgdata.canonicalize() else {
        return Vec::new();
    };
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let p = p.ok()?;
            let pid = p.file_name().to_str()?.parse().ok()?;
            let postgres = fs::read_to_string(p.path().join("comm")).ok()?.trim() == "postgres";
            (postgres && fs::read_link(p.path().join("cwd")).ok()? == pgdata).then_some(pid)
        })
        .collect()
}

/// `initdb` with a fixed locale, whatever the host's (`postgresql_embedded`
/// would take it from the environment):
/// - Text sorts like an external Postgres in `en_US.UTF-8` (the reference
///   deployments and the conformance baseline): ICU `en-US` from the bundled
///   ICU, with punctuation ignored at the first level (`ka-shifted`) as glibc
///   does. Only ties between strings that differ in punctuation alone may
///   order differently (`a1`/`a_1`). PGlite's `C` order is not kept.
/// - Character classes are PGlite's `C.UTF-8`, so the generated `tsvector`
///   columns of an imported PGlite database come out the same.
async fn initdb(bin: &Path, pgdata: &Path, pwfile: &Path, password: &str) -> anyhow::Result<()> {
    write_private(pwfile, password.as_bytes())?;
    let out = tokio::process::Command::new(bin.join("initdb"))
        .arg("--pgdata")
        .arg(pgdata)
        .args([
            "--username",
            SUPERUSER,
            "--auth=password",
            "--encoding=UTF8",
        ])
        .args(["--locale-provider=icu", "--icu-locale=en-US-u-ka-shifted"])
        .args(["--locale=C", "--lc-ctype=C.UTF-8"])
        .arg("--pwfile")
        .arg(pwfile)
        .output()
        .await;
    let _ = fs::remove_file(pwfile);
    let out = out.context("cannot run initdb")?;
    anyhow::ensure!(
        out.status.success(),
        "initdb failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// Role, database and extensions, idempotent on every start. The role is
/// reset to `NOBYPASSRLS` here too, so an interrupted import cannot leave it
/// privileged.
async fn provision(embedded: &Embedded) -> anyhow::Result<()> {
    use sqlx::Connection as _;
    let admin = embedded.admin_url();
    let bootstrap = admin
        .expose()
        .replace(&format!("/{APP_DB}"), &format!("/{SUPERUSER}"));
    let mut conn = sqlx::PgConnection::connect(&bootstrap)
        .await
        .context("cannot connect to the embedded Postgres as superuser")?;
    // The password is generated hex (see `passwords`): safe to inline.
    let app = &embedded.passwords.app;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DO $$BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '{APP_ROLE}') THEN \
         CREATE ROLE {APP_ROLE} LOGIN; END IF; END$$; \
         ALTER ROLE {APP_ROLE} LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE PASSWORD '{app}';"
    )))
    .execute(&mut conn)
    .await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_database WHERE datname = $1)")
            .bind(APP_DB)
            .fetch_one(&mut conn)
            .await?;
    if !exists {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {APP_DB} OWNER {APP_ROLE}"
        )))
        .execute(&mut conn)
        .await?;
    }
    provision_scratch(&mut conn, &embedded.passwords.scratch).await?;
    conn.close().await?;
    // Extensions need a superuser; migrations only `CREATE EXTENSION IF NOT EXISTS`.
    let mut conn = sqlx::PgConnection::connect(admin.expose()).await?;
    sqlx::raw_sql(
        "CREATE EXTENSION IF NOT EXISTS vector; CREATE EXTENSION IF NOT EXISTS \"uuid-ossp\";",
    )
    .execute(&mut conn)
    .await?;
    conn.close().await?;
    Ok(())
}

/// The `csv_query` scratch database and its role, idempotent: PUBLIC loses
/// `CONNECT` on the application database, so the role reaches its own
/// database (and the empty maintenance ones) and creates temporary tables
/// there, nothing else.
async fn provision_scratch(conn: &mut sqlx::PgConnection, password: &str) -> anyhow::Result<()> {
    // The password is generated hex (see `passwords`): safe to inline.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DO $$BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '{SCRATCH}') THEN \
         CREATE ROLE {SCRATCH} LOGIN; END IF; END$$; \
         ALTER ROLE {SCRATCH} LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOINHERIT \
         CONNECTION LIMIT 20 PASSWORD '{password}';"
    )))
    .execute(&mut *conn)
    .await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_database WHERE datname = $1)")
            .bind(SCRATCH)
            .fetch_one(&mut *conn)
            .await?;
    if !exists {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {SCRATCH} OWNER {SUPERUSER}"
        )))
        .execute(&mut *conn)
        .await?;
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REVOKE ALL ON DATABASE {SCRATCH} FROM PUBLIC; \
         GRANT CONNECT, TEMPORARY ON DATABASE {SCRATCH} TO {SCRATCH}; \
         REVOKE CONNECT, TEMPORARY ON DATABASE {APP_DB} FROM PUBLIC;"
    )))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Unpack the Postgres 17 server into the new directory `dir`; returns its
/// `bin` directory.
///
/// # Errors
/// When this binary was built without the bundle or unpacking fails.
pub fn install_legacy(dir: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        !LEGACY_BUNDLE.is_empty(),
        "this PGlite database is from Octipus v0.1/v0.2 (Postgres 17) and this octipus binary was built without the Postgres 17 import bundle. Rebuild with `cargo build --release --features legacy-pglite-import` (and without OCTIPUS_PG_BUNDLE=off), or import it with an Octipus release from before 2026-12-28 first"
    );
    tar::Archive::new(flate2::read::GzDecoder::new(LEGACY_BUNDLE))
        .unpack(dir)
        .with_context(|| format!("cannot unpack Postgres 17 into {}", dir.display()))?;
    Ok(dir.join("bin"))
}

/// Extract the bundle to `DATA_DIR/<bundle id>` unless already there.
fn install(data_dir: &Path) -> anyhow::Result<PathBuf> {
    let dir = data_dir.join(BUNDLE_ID);
    if dir.join("bin/postgres").is_file() {
        return Ok(dir);
    }
    // Unpacked beside the target and renamed: an interrupted extraction never
    // leaves a half-installed directory behind under the final name.
    let tmp = data_dir.join(format!(".{BUNDLE_ID}.tmp{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let unpacked = tar::Archive::new(flate2::read::GzDecoder::new(BUNDLE)).unpack(&tmp);
    let renamed = unpacked.and_then(|()| fs::rename(&tmp, &dir));
    if let Err(err) = renamed {
        let _ = fs::remove_dir_all(&tmp);
        return Err(err).with_context(|| format!("cannot install Postgres into {}", dir.display()));
    }
    Ok(dir)
}

fn passwords(file: &Path) -> anyhow::Result<Passwords> {
    if file.is_file() {
        let raw =
            fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
        let mut stored: Passwords = serde_json::from_str(&raw)
            .with_context(|| format!("{} is not valid", file.display()))?;
        if stored.scratch.is_empty() {
            stored.scratch = uuid::Uuid::new_v4().simple().to_string();
            write_private(file, serde_json::to_string(&stored)?.as_bytes())?;
        }
        return Ok(stored);
    }
    let new = Passwords {
        superuser: uuid::Uuid::new_v4().simple().to_string(),
        app: uuid::Uuid::new_v4().simple().to_string(),
        scratch: uuid::Uuid::new_v4().simple().to_string(),
    };
    write_private(file, serde_json::to_string(&new)?.as_bytes())?;
    Ok(new)
}

fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("cannot create DATA_DIR {}", dir.display()))
}

/// Write `bytes` to `path`, readable by the owner only.
fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_expands_home_like_node() {
        assert_eq!(
            data_dir("~/.octipus/data", Some("/h")),
            PathBuf::from("/h/.octipus/data")
        );
        assert_eq!(
            data_dir("/srv/data", Some("/h")),
            PathBuf::from("/srv/data")
        );
        assert_eq!(data_dir("~/x", None), PathBuf::from("~/x"));
    }
}
