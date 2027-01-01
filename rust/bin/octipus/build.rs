//! Stages the Postgres + pgvector bundle that `STORAGE_MODE=embedded` runs
//! (decision D1: shipped inside the binary, never downloaded at first start).
//!
//! The bundle is the `theseus-rs` `PostgreSQL` build for the target plus the
//! pgvector extension from the PGDG Debian package for the same major
//! version, re-packed as one `tar.gz` that `src/embedded.rs` includes. The PGDG
//! build, not one compiled here: it is the build the `pgvector/pgvector` images
//! (the external-mode reference) run, and float32 distance sums differ in the
//! last bits between compilers. Both downloads are pinned by SHA-256. The
//! result is cached in `OCTIPUS_PG_BUNDLE_CACHE` (default
//! `~/.cache/octipus/pg-bundle`), so only the first build on a machine needs
//! the network, `curl` and `tar` with xz support. `OCTIPUS_PG_BUNDLE=off`, or a
//! target without a pinned
//! archive, builds an empty bundle: embedded mode then fails at start with a
//! message, everything else works.
//!
//! A second, server-only bundle (`pg17-bundle.tar.gz`, Postgres 17 + the same
//! pgvector) serves `import-pglite` alone: Octipus v0.1 and v0.2 shipped
//! PGlite 0.3.x, whose clusters are Postgres 17 and which Postgres 18 cannot
//! open. Client tools, headers and PL/Python are left out of it. It is staged
//! only with the `legacy-pglite-import` feature (29 MB per binary); without it
//! the file is empty and such an import fails with a message.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

const POSTGRES: &str = "18.7.0";
const PGVECTOR: &str = "0.8.7";
/// Postgres 17 for `import-pglite` of v0.1/v0.2 PGlite directories.
const LEGACY_POSTGRES: &str = "17.12.0";
/// Per target: the `theseus-rs/postgresql-binaries` archive's SHA-256, and the
/// PGDG pgvector package (`apt.postgresql.org` pool) with its SHA-256.
// ponytail: Linux x86_64 only, the platform the gates run on. Add a target by
// pinning both downloads here.
const PINS: &[Pin] = &[Pin {
    target: "x86_64-unknown-linux-gnu",
    postgres_sha256: "53ca01952cb581145e4fb16b6b3b675da345a82879f350707b9f65863a0642f4",
    pgvector_deb: "postgresql-18-pgvector_0.8.7-2.pgdg12%2B1_amd64.deb",
    pgvector_sha256: "56e7146204f5b12be0270fbb4555a5d3d1519f85227c102861e66f893cb62962",
    legacy_postgres_sha256: "af316b6e42266ec0a153bdc9194e0b1b5f12c9ce4f0b13d9a96dfca77d9aaecc",
    legacy_pgvector_deb: "postgresql-17-pgvector_0.8.7-2.pgdg12%2B1_amd64.deb",
    legacy_pgvector_sha256: "e213e55cd6c9a91d285b79c63f6b2fdd619cffbca29ceb5355ecff93e625858a",
}];

struct Pin {
    target: &'static str,
    postgres_sha256: &'static str,
    pgvector_deb: &'static str,
    pgvector_sha256: &'static str,
    legacy_postgres_sha256: &'static str,
    legacy_pgvector_deb: &'static str,
    legacy_pgvector_sha256: &'static str,
}

/// One bundle to build: a Postgres release plus pgvector.
struct Bundle<'a> {
    postgres: &'a str,
    postgres_sha256: &'a str,
    pgvector_deb: &'a str,
    pgvector_sha256: &'a str,
    /// Server only (`postgres`, `pg_ctl`, `pg_isready`, libraries, `share`).
    server_only: bool,
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=OCTIPUS_PG_BUNDLE");
    println!("cargo:rerun-if-env-changed=OCTIPUS_PG_BUNDLE_CACHE");
    let id = format!("postgresql-{POSTGRES}-pgvector-{PGVECTOR}");
    println!("cargo:rustc-env=OCTIPUS_PG_BUNDLE_ID={id}");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap_or_default());
    let out = out_dir.join("pg-bundle.tar.gz");
    let legacy_out = out_dir.join("pg17-bundle.tar.gz");
    let target = env::var("TARGET").unwrap_or_default();
    let pinned = PINS.iter().find(|p| p.target == target);
    let off = env::var("OCTIPUS_PG_BUNDLE").is_ok_and(|v| v == "off");
    let Some(pin) = pinned.filter(|_| !off) else {
        write(&out, b"");
        write(&legacy_out, b"");
        return;
    };
    let cache = env::var_os("OCTIPUS_PG_BUNDLE_CACHE").map_or_else(
        || {
            env::home_dir()
                .unwrap_or_default()
                .join(".cache/octipus/pg-bundle")
        },
        PathBuf::from,
    );
    let main = Bundle {
        postgres: POSTGRES,
        postgres_sha256: pin.postgres_sha256,
        pgvector_deb: pin.pgvector_deb,
        pgvector_sha256: pin.pgvector_sha256,
        server_only: false,
    };
    stage(
        &cache.join(format!("{id}-pgdg-{target}.tar.gz")),
        &out,
        &main,
        &target,
    );
    if env::var_os("CARGO_FEATURE_LEGACY_PGLITE_IMPORT").is_none() {
        write(&legacy_out, b"");
        return;
    }
    let legacy = Bundle {
        postgres: LEGACY_POSTGRES,
        postgres_sha256: pin.legacy_postgres_sha256,
        pgvector_deb: pin.legacy_pgvector_deb,
        pgvector_sha256: pin.legacy_pgvector_sha256,
        server_only: true,
    };
    let legacy_id = format!("postgresql-{LEGACY_POSTGRES}-pgvector-{PGVECTOR}-server");
    stage(
        &cache.join(format!("{legacy_id}-pgdg-{target}.tar.gz")),
        &legacy_out,
        &legacy,
        &target,
    );
}

/// Build `bundle` into the cache unless there, then link it to `out`.
fn stage(cached: &Path, out: &Path, bundle: &Bundle, target: &str) {
    // Empty: emptied by a build before `write` unlinked its target.
    if !fs::metadata(cached).is_ok_and(|m| m.len() > 0) {
        build_bundle(cached, bundle, target);
    }
    if fs::hard_link(cached, out).is_err() {
        let _ = fs::remove_file(out);
        if let Err(err) = fs::copy(cached, out) {
            fail(&format!("cannot copy {}: {err}", cached.display()));
        }
    }
}

fn build_bundle(cached: &Path, bundle: &Bundle, target: &str) {
    let postgres = bundle.postgres;
    let work = PathBuf::from(env::var("OUT_DIR").unwrap_or_default())
        .join(format!("pg-bundle-work-{postgres}"));
    let _ = fs::remove_dir_all(&work);
    mkdir(&work);
    let pg_name = format!("postgresql-{postgres}-{target}");
    let pg_tgz = work.join("postgres.tar.gz");
    download(
        &format!(
            "https://github.com/theseus-rs/postgresql-binaries/releases/download/{postgres}/{pg_name}.tar.gz"
        ),
        &pg_tgz,
        bundle.postgres_sha256,
    );
    let deb = work.join("pgvector.deb");
    download(
        &format!(
            "https://apt.postgresql.org/pub/repos/apt/pool/main/p/pgvector/{}",
            bundle.pgvector_deb
        ),
        &deb,
        bundle.pgvector_sha256,
    );
    run(Command::new("tar")
        .arg("xzf")
        .arg(&pg_tgz)
        .arg("-C")
        .arg(&work));
    let pg_dir = work.join(&pg_name);
    // A .deb is an ar archive; its `data.tar.*` holds the files.
    let data = work.join("data.tar");
    write(
        &data,
        &ar_member(&fs::read(&deb).unwrap_or_default(), "data.tar"),
    );
    let deb_dir = work.join("deb");
    mkdir(&deb_dir);
    run(Command::new("tar")
        .arg("xf")
        .arg(&data)
        .arg("-C")
        .arg(&deb_dir));
    let major = postgres.split('.').next().unwrap_or_default();
    copy(
        &deb_dir.join(format!("usr/lib/postgresql/{major}/lib/vector.so")),
        &pg_dir.join("lib/vector.so"),
    );
    let ext = deb_dir.join(format!("usr/share/postgresql/{major}/extension"));
    for entry in fs::read_dir(&ext).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("vector") {
            copy(&entry.path(), &pg_dir.join("share/extension").join(name));
        }
    }
    if !pg_dir.join("share/extension/vector.control").is_file() {
        fail("the pgvector package has no vector.control");
    }
    if bundle.server_only {
        server_only(&pg_dir);
    }
    mkdir(cached.parent().unwrap_or(Path::new(".")));
    // Written next to the cache entry, then renamed: concurrent builds (lanes)
    // never see a half-written bundle.
    let tmp = cached.with_extension(format!("tmp{}", std::process::id()));
    run(Command::new("tar")
        .arg("czf")
        .arg(&tmp)
        .arg("-C")
        .arg(&pg_dir)
        .arg("."));
    if let Err(err) = fs::rename(&tmp, cached) {
        fail(&format!(
            "cannot move the bundle to {}: {err}",
            cached.display()
        ));
    }
    let _ = fs::remove_dir_all(&work);
}

/// Drop what a server never loads: client tools, headers, PL/Python and its
/// interpreter, static and build files. Licences stay.
fn server_only(pg_dir: &Path) {
    let keep = ["postgres", "pg_ctl", "pg_isready"];
    for entry in fs::read_dir(pg_dir.join("bin"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if !keep.iter().any(|k| entry.file_name() == *k) {
            remove(&entry.path());
        }
    }
    remove(&pg_dir.join("include"));
    for entry in fs::read_dir(pg_dir.join("lib"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if ["python", "libpython", "plpython", "pgxs", "pkgconfig"]
            .iter()
            .any(|p| name.starts_with(p))
            || entry.path().extension().is_some_and(|e| e == "a")
        {
            remove(&entry.path());
        }
    }
}

fn remove(path: &Path) {
    let gone = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    if let Err(err) = gone
        && err.kind() != std::io::ErrorKind::NotFound
    {
        fail(&format!("cannot remove {}: {err}", path.display()));
    }
}

/// The first member of the ar archive `bytes` whose name starts with `prefix`.
fn ar_member(bytes: &[u8], prefix: &str) -> Vec<u8> {
    let mut at = 8; // "!<arch>\n"
    while at + 60 <= bytes.len() {
        let header = &bytes[at..at + 60];
        let name = String::from_utf8_lossy(&header[..16]);
        let size: usize = String::from_utf8_lossy(&header[48..58])
            .trim()
            .parse()
            .unwrap_or_else(|_| fail("malformed .deb"));
        let start = at + 60;
        let end = start + size;
        if end > bytes.len() {
            fail("truncated .deb");
        }
        if name.starts_with(prefix) {
            return bytes[start..end].to_vec();
        }
        at = end + size % 2;
    }
    fail(&format!("no {prefix}* in the .deb"))
}

fn copy(from: &Path, to: &Path) {
    if let Err(err) = fs::copy(from, to) {
        fail(&format!("cannot copy {}: {err}", from.display()));
    }
}

fn download(url: &str, to: &Path, sha256: &str) {
    run(Command::new("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(to)
        .arg(url));
    let bytes = fs::read(to).unwrap_or_default();
    let got = format!("{:x}", Sha256::digest(&bytes));
    if got != sha256 {
        fail(&format!("{url}: SHA-256 {got}, expected {sha256}"));
    }
}

fn run(cmd: &mut Command) {
    match cmd.status() {
        Ok(s) if s.success() => {}
        Ok(s) => fail(&format!("{cmd:?} exited with {s}")),
        Err(err) => fail(&format!("cannot run {cmd:?}: {err}")),
    }
}

fn mkdir(dir: &Path) {
    if let Err(err) = fs::create_dir_all(dir) {
        fail(&format!("cannot create {}: {err}", dir.display()));
    }
}

fn write(path: &Path, bytes: &[u8]) {
    // A bundle in `OUT_DIR` is a hard link to the cache (`stage`): writing
    // through it would change the cached file too.
    let _ = fs::remove_file(path);
    if let Err(err) = fs::write(path, bytes) {
        fail(&format!("cannot write {}: {err}", path.display()));
    }
}

fn fail(msg: &str) -> ! {
    // Build scripts report through a panic; this is not runtime code.
    #[allow(clippy::panic)]
    {
        panic!(
            "embedded Postgres bundle: {msg}. Set OCTIPUS_PG_BUNDLE=off to build without embedded mode."
        );
    }
}
