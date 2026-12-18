//! `octipus import-pglite`: the one-time upgrade of a Node embedded-mode
//! `DATA_DIR` (a PGlite cluster) to the bundled Postgres (decision D1).
//!
//! PGlite stores a wasm32 cluster that no native server can open, so the data
//! moves by dump and restore:
//! 1. `DATA_DIR` is renamed to `DATA_DIR.pglite-backup-<unix time>`, untouched
//!    from then on; the dump reads a scratch copy of it.
//! 2. `pglite_bridge.mjs` opens the copy with the PGlite of the Node install
//!    being upgraded and serves it on a loopback port, to clients presenting
//!    a per-run password only; the bundled `pg_dump` dumps it from there.
//! 3. A fresh embedded cluster starts in `DATA_DIR`; `pg_restore` loads the
//!    dump as the `octipus` role, so it owns the objects as after migrations.
//! 4. Every table's row count and content digest must match the source.
//!
//! Any failure removes the new `DATA_DIR` and renames the backup back.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use tokio::io::AsyncBufReadExt as _;
use tokio::process::{Child, Command};

use octipus_core::Secret;

use crate::embedded::{self, APP_ROLE, Conn, Embedded};

const BRIDGE: &str = include_str!("pglite_bridge.mjs");
/// Environment variable carrying the bridge's per-run password.
const BRIDGE_PASSWORD_ENV: &str = "OCTIPUS_PGLITE_BRIDGE_PASSWORD";

/// Tables of non-system schemas, schema-qualified and quoted.
const TABLES_SQL: &str = "SELECT format('%I.%I', n.nspname, c.relname) FROM pg_class c \
    JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'r' \
    AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%' \
    ORDER BY 1";

/// Where the Node side of the upgrade comes from.
pub struct NodeSource {
    /// The `node` executable.
    pub node: PathBuf,
    /// The old install whose `node_modules` holds `@electric-sql/pglite`.
    pub install: PathBuf,
}

/// Convert the PGlite cluster in `data_dir`; returns the backup's path.
///
/// # Errors
/// When `data_dir` is no PGlite cluster or any step fails; `data_dir` is then
/// as before.
pub async fn run(data_dir: &Path, port: u16, node: &NodeSource) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        embedded::is_pglite(data_dir),
        "DATA_DIR {} holds no PGlite database (no PG_VERSION file)",
        data_dir.display()
    );
    let parent = data_dir.parent().unwrap_or(Path::new("."));
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut name = data_dir.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".pglite-backup-{secs}"));
    let backup = parent.join(name);
    std::fs::rename(data_dir, &backup)
        .with_context(|| format!("cannot move {} aside", data_dir.display()))?;
    let result = convert(&backup, data_dir, port, node).await;
    if let Err(err) = result {
        let restored = std::fs::remove_dir_all(data_dir)
            .or_else(|e| if data_dir.exists() { Err(e) } else { Ok(()) })
            .and_then(|()| std::fs::rename(&backup, data_dir));
        return Err(match restored {
            Ok(()) => err.context("PGlite import failed; DATA_DIR is unchanged"),
            Err(e) => err.context(format!(
                "PGlite import failed and the original could not be moved back ({e}); it is intact at {}",
                backup.display()
            )),
        });
    }
    Ok(backup)
}

async fn convert(
    backup: &Path,
    data_dir: &Path,
    port: u16,
    node: &NodeSource,
) -> anyhow::Result<()> {
    let parent = data_dir.parent().unwrap_or(Path::new("."));
    let scratch = tempfile::Builder::new()
        .prefix(".octipus-pglite-import-")
        .tempdir_in(parent)
        .context("cannot create the scratch directory")?;
    let copy = scratch.path().join("pglite");
    copy_dir(backup, &copy)?;
    let db = embedded::start(data_dir, port).await?;
    let result = async {
        let mut bridge = Bridge::start(node, &copy).await?;
        let dumped = dump(&db, &bridge, scratch.path()).await;
        bridge.stop().await;
        let (dump_file, source) = dumped?;
        restore(&db, &dump_file, scratch.path()).await?;
        let target = digests(&db.bin_dir(), &db.admin_conn()).await?;
        if target != source {
            anyhow::bail!(
                "restored data differs from the PGlite source:\n{}",
                diff(&source, &target)
            );
        }
        tracing::info!(tables = source.lines().count(), "PGlite data verified");
        anyhow::Ok(())
    }
    .await;
    let stopped = db.stop().await;
    result?;
    stopped
}

/// `pg_dump` of the bridge plus the source's table digests.
async fn dump(db: &Embedded, bridge: &Bridge, dir: &Path) -> anyhow::Result<(PathBuf, String)> {
    let file = dir.join("pglite.dump");
    let conn = bridge.conn();
    let out = pg(&db.bin_dir(), "pg_dump", &conn)
        .args(["--format=custom", "--no-owner", "--no-privileges", "--file"])
        .arg(&file)
        .output()
        .await
        .context("cannot run pg_dump")?;
    check("pg_dump", &out)?;
    let source = digests(&db.bin_dir(), &conn).await?;
    Ok((file, source))
}

/// Restore as the application role. Extensions need a superuser: they are
/// created up front and their entries skipped. `BYPASSRLS` is lent for the
/// load only, since tables with `FORCE ROW LEVEL SECURITY` reject the owner's
/// `COPY` otherwise; `embedded::start` resets it on every start as well.
async fn restore(db: &Embedded, dump: &Path, dir: &Path) -> anyhow::Result<()> {
    let bin = db.bin_dir();
    let out = Command::new(bin.join("pg_restore"))
        .arg("--list")
        .arg(dump)
        .output()
        .await
        .context("cannot run pg_restore")?;
    check("pg_restore --list", &out)?;
    let (list, extensions) = restore_list(&String::from_utf8_lossy(&out.stdout))?;
    let list_file = dir.join("restore.list");
    std::fs::write(&list_file, list)?;
    let mut setup = String::new();
    for ext in &extensions {
        let _ = write!(setup, "CREATE EXTENSION IF NOT EXISTS \"{ext}\";");
    }
    let _ = write!(setup, "ALTER ROLE {APP_ROLE} BYPASSRLS;");
    let admin = db.admin_conn();
    psql(&bin, &admin, &setup).await?;
    let out = pg(&bin, "pg_restore", &db.app_conn())
        .args([
            "--no-owner",
            "--no-privileges",
            "--exit-on-error",
            "--single-transaction",
        ])
        .arg("--use-list")
        .arg(&list_file)
        .arg(dump)
        .output()
        .await
        .context("cannot run pg_restore")?;
    let reset = psql(&bin, &admin, &format!("ALTER ROLE {APP_ROLE} NOBYPASSRLS;")).await;
    check("pg_restore", &out)?;
    reset.map(drop)
}

/// The `pg_restore --list` without extension entries (and their comments),
/// and the extension names. Names are checked: they end up in SQL.
fn restore_list(list: &str) -> anyhow::Result<(String, Vec<String>)> {
    let mut kept = String::new();
    let mut extensions = Vec::new();
    for line in list.lines() {
        // `<id>; <tableoid> <oid> <type> <schema> <name> <owner>`
        let fields: Vec<&str> = line
            .split_once("; ")
            .map(|(_, rest)| rest.split(' ').collect())
            .unwrap_or_default();
        match fields.as_slice() {
            [_, _, "EXTENSION", _, name, ..] => {
                anyhow::ensure!(
                    name.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                    "unexpected extension name {name:?}"
                );
                extensions.push((*name).to_owned());
            }
            [_, _, "COMMENT", _, "EXTENSION", ..] => {}
            _ => {
                kept.push_str(line);
                kept.push('\n');
            }
        }
    }
    Ok((kept, extensions))
}

/// One `<table> <rows>:<digest>` line per table, digest over the rows' text
/// in UTC, order-independent.
async fn digests(bin: &Path, conn: &Conn) -> anyhow::Result<String> {
    let tables = psql(bin, conn, TABLES_SQL).await?;
    let mut sql = String::from("SET TimeZone = 'UTC';\n");
    for t in tables.lines().filter(|t| !t.is_empty()) {
        let label = t.replace('\'', "''");
        let _ = writeln!(
            sql,
            "SELECT '{label}', count(*) || ':' || coalesce(md5(string_agg(md5(x::text), '' ORDER BY md5(x::text) COLLATE \"C\")), '') FROM {t} x;"
        );
    }
    psql(bin, conn, &sql).await
}

fn diff(source: &str, target: &str) -> String {
    let mut out = String::new();
    for line in source.lines().filter(|l| !target.lines().any(|t| t == *l)) {
        let _ = writeln!(out, "  source: {line}");
    }
    for line in target.lines().filter(|l| !source.lines().any(|s| s == *l)) {
        let _ = writeln!(out, "  target: {line}");
    }
    out
}

/// A connecting client tool: the password goes in its environment, never in
/// argv (see [`Conn`]).
fn pg(bin: &Path, tool: &str, conn: &Conn) -> Command {
    let mut cmd = Command::new(bin.join(tool));
    cmd.arg("--dbname")
        .arg(&conn.info)
        .env("PGPASSWORD", conn.password.expose())
        .env_remove("PGPASSFILE");
    cmd
}

/// Run `sql` as a script (every statement's rows are printed, unlike `-c`).
async fn psql(bin: &Path, conn: &Conn, sql: &str) -> anyhow::Result<String> {
    use tokio::io::AsyncWriteExt as _;
    let mut child = pg(bin, "psql", conn)
        .args([
            "-X",
            "-q",
            "-A",
            "-t",
            "-F",
            " ",
            "-v",
            "ON_ERROR_STOP=1",
            "-f",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("cannot run psql")?;
    let mut stdin = child.stdin.take().context("no psql stdin")?;
    stdin.write_all(sql.as_bytes()).await?;
    drop(stdin);
    let out = child.wait_with_output().await.context("psql failed")?;
    check("psql", &out)?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn check(what: &str, out: &std::process::Output) -> anyhow::Result<()> {
    anyhow::ensure!(
        out.status.success(),
        "{what} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// The Node process serving the PGlite copy. Any local user can reach a
/// loopback port, so the bridge asks for `password`, random per run and handed
/// over in its environment.
struct Bridge {
    child: Child,
    port: u16,
    password: Secret,
}

impl Bridge {
    async fn start(node: &NodeSource, dir: &Path) -> anyhow::Result<Self> {
        let password = Secret::new(uuid::Uuid::new_v4().simple().to_string());
        let mut child = Command::new(&node.node)
            .args(["--input-type=module", "-e", BRIDGE, "--"])
            .arg(dir)
            .env(BRIDGE_PASSWORD_ENV, password.expose())
            .current_dir(&node.install)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("cannot run {}", node.node.display()))?;
        let stdout = child.stdout.take().context("no bridge stdout")?;
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        let first = tokio::time::timeout(Duration::from_mins(2), lines.next_line())
            .await
            .context("the PGlite bridge did not start within 2 minutes")??;
        let port = first
            .as_deref()
            .and_then(|l| l.strip_prefix("PORT "))
            .and_then(|p| p.trim().parse().ok())
            .with_context(|| {
                format!(
                    "the PGlite bridge did not start (is {} an Octipus Node install with node_modules?)",
                    node.install.display()
                )
            })?;
        Ok(Self {
            child,
            port,
            password,
        })
    }

    fn conn(&self) -> Conn {
        Conn {
            info: format!(
                "host=127.0.0.1 port={} user=postgres dbname=postgres sslmode=disable",
                self.port
            ),
            password: Secret::new(self.password.expose()),
        }
    }

    async fn stop(&mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

/// Recursive copy of a PGlite directory (plain files and directories only).
fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let dest = to.join(entry.file_name());
        if kind.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &dest)
                .with_context(|| format!("cannot copy {}", entry.path().display()))?;
        } else {
            anyhow::bail!(
                "unexpected non-file {} in the PGlite directory",
                entry.path().display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;

    #[test]
    fn client_tools_get_the_password_in_their_environment_not_argv() {
        let conn = Conn {
            info: "host=127.0.0.1 port=1 user=postgres dbname=octipus".into(),
            password: Secret::new("pw-4f1c9e"),
        };
        for tool in ["psql", "pg_dump", "pg_restore"] {
            let cmd = pg(Path::new("/bin"), tool, &conn);
            let cmd = cmd.as_std();
            assert!(
                cmd.get_args()
                    .all(|a| !a.to_string_lossy().contains("pw-4f1c9e")),
                "{tool} argv carries the password"
            );
            assert!(
                cmd.get_envs()
                    .any(|(k, v)| k == "PGPASSWORD" && v.is_some_and(|v| v == "pw-4f1c9e"))
            );
            assert!(
                cmd.get_envs()
                    .any(|(k, v)| k == "PGPASSFILE" && v.is_none())
            );
        }
    }

    /// The frozen Node reference (conformance/scripts/node-reference.sh), the
    /// stand-in for an old Node install.
    fn node_install() -> std::path::PathBuf {
        std::env::var_os("OCTIPUS_NODE_REFERENCE").map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../conformance/node-reference"),
            std::path::PathBuf::from,
        )
    }

    fn node_ready() -> bool {
        node_install()
            .join("node_modules/@electric-sql/pglite/package.json")
            .is_file()
            && std::process::Command::new("node")
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
    }

    fn startup() -> Vec<u8> {
        let body = b"user\0postgres\0database\0postgres\0\0";
        let mut out = i32::try_from(8 + body.len())
            .unwrap()
            .to_be_bytes()
            .to_vec();
        out.extend(196_608_i32.to_be_bytes());
        out.extend(body);
        out
    }

    fn typed(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![kind];
        out.extend(i32::try_from(4 + body.len()).unwrap().to_be_bytes());
        out.extend(body);
        out
    }

    /// Messages the bridge sends until it closes the connection.
    async fn until_closed(sock: &mut TcpStream) -> Vec<u8> {
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), sock.read_to_end(&mut out))
            .await
            .expect("the bridge kept a rejected client open")
            .unwrap();
        out
    }

    #[tokio::test]
    async fn bridge_serves_only_clients_with_the_run_password() {
        assert!(
            node_ready(),
            "PGlite bridge test requires node and node_modules/@electric-sql/pglite"
        );
        let tmp = tempfile::tempdir().unwrap();
        let node = NodeSource {
            node: "node".into(),
            install: node_install(),
        };
        let mut bridge = Bridge::start(&node, &tmp.path().join("pglite"))
            .await
            .unwrap();
        let auth_request = typed(b'R', &3_i32.to_be_bytes());
        let query = typed(b'Q', b"SELECT 4242\0");
        let rejected = |out: &[u8]| {
            out.starts_with(&auth_request)
                && out.windows(6).any(|w| w == b"C28P01")
                && !out.windows(4).any(|w| w == b"4242")
        };

        // A query without any password.
        let mut sock = TcpStream::connect(("127.0.0.1", bridge.port))
            .await
            .unwrap();
        sock.write_all(&[startup(), query.clone()].concat())
            .await
            .unwrap();
        assert!(rejected(&until_closed(&mut sock).await));

        // A wrong password, then a query.
        let mut sock = TcpStream::connect(("127.0.0.1", bridge.port))
            .await
            .unwrap();
        let wrong = typed(b'p', b"not-the-password\0");
        sock.write_all(&[startup(), wrong, query.clone()].concat())
            .await
            .unwrap();
        assert!(rejected(&until_closed(&mut sock).await));

        // The run password gets the query answered.
        let mut sock = TcpStream::connect(("127.0.0.1", bridge.port))
            .await
            .unwrap();
        let right = typed(b'p', format!("{}\0", bridge.password.expose()).as_bytes());
        let terminate = typed(b'X', b"");
        sock.write_all(&[startup(), right, query, terminate].concat())
            .await
            .unwrap();
        let out = until_closed(&mut sock).await;
        bridge.stop().await;
        assert!(out.starts_with(&auth_request));
        assert!(out.windows(4).any(|w| w == b"4242"), "no query result");
        assert!(!out.windows(6).any(|w| w == b"C28P01"));
    }

    #[test]
    fn restore_list_preserves_empty_archives_and_non_extension_comments() {
        assert_eq!(restore_list("").unwrap(), (String::new(), vec![]));
        let list = "; archive\n230; 1259 16400 TABLE public t postgres\n\
                    231; 0 0 COMMENT public TABLE t postgres\n";
        assert_eq!(restore_list(list).unwrap(), (list.to_owned(), vec![]));
        assert!(restore_list("2; 3079 1 EXTENSION - ünïcödé \n").is_err());
    }

    #[test]
    fn digest_diff_ignores_table_order_but_reports_missing_extra_and_changed_rows() {
        let source = "public.a 2:abc\npublic.b 0:\n";
        assert!(diff(source, "public.b 0:\npublic.a 2:abc\n").is_empty());
        assert_eq!(
            diff(source, "public.a 3:def\npublic.c 1:xyz\n"),
            concat!(
                "  source: public.a 2:abc\n",
                "  source: public.b 0:\n",
                "  target: public.a 3:def\n",
                "  target: public.c 1:xyz\n"
            )
        );
        assert!(diff("", "").is_empty());
    }

    #[test]
    fn copy_preserves_nested_binary_files_empty_dirs_and_source() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source with spaces");
        let target = tmp.path().join("target with spaces");
        std::fs::create_dir_all(source.join("ünïcödé/empty")).unwrap();
        let bytes = [0, 10, 128, 255];
        std::fs::write(source.join("ünïcödé/rows.bin"), bytes).unwrap();
        copy_dir(&source, &target).unwrap();
        assert!(target.join("ünïcödé/empty").is_dir());
        assert_eq!(
            std::fs::read(target.join("ünïcödé/rows.bin")).unwrap(),
            bytes
        );
        std::fs::write(target.join("ünïcödé/rows.bin"), b"changed").unwrap();
        assert_eq!(
            std::fs::read(source.join("ünïcödé/rows.bin")).unwrap(),
            bytes
        );
    }

    #[test]
    fn restore_list_drops_extension_entries() {
        let list = ";\n; Archive created\n2; 3079 16385 EXTENSION - vector \n3; 0 0 COMMENT - EXTENSION vector \n\
                    230; 1259 16400 TABLE public t postgres\n4; 3079 1 EXTENSION - uuid-ossp \n";
        let (kept, ext) = restore_list(list).unwrap();
        assert_eq!(ext, ["vector", "uuid-ossp"]);
        assert_eq!(
            kept,
            ";\n; Archive created\n230; 1259 16400 TABLE public t postgres\n"
        );
        assert!(restore_list("2; 3079 1 EXTENSION - x\";drop \n").is_err());
    }
}
