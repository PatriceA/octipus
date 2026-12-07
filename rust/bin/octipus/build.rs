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

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

const POSTGRES: &str = "18.7.0";
const PGVECTOR: &str = "0.8.7";
/// Per target: the `theseus-rs/postgresql-binaries` archive's SHA-256, and the
/// PGDG pgvector package (`apt.postgresql.org` pool) with its SHA-256.
// ponytail: Linux x86_64 only, the platform the gates run on. Add a target by
// pinning both downloads here.
const PINS: &[Pin] = &[Pin {
    target: "x86_64-unknown-linux-gnu",
    postgres_sha256: "53ca01952cb581145e4fb16b6b3b675da345a82879f350707b9f65863a0642f4",
    pgvector_deb: "postgresql-18-pgvector_0.8.7-2.pgdg12%2B1_amd64.deb",
    pgvector_sha256: "56e7146204f5b12be0270fbb4555a5d3d1519f85227c102861e66f893cb62962",
}];

struct Pin {
    target: &'static str,
    postgres_sha256: &'static str,
    pgvector_deb: &'static str,
    pgvector_sha256: &'static str,
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=OCTIPUS_PG_BUNDLE");
    println!("cargo:rerun-if-env-changed=OCTIPUS_PG_BUNDLE_CACHE");
    let id = format!("postgresql-{POSTGRES}-pgvector-{PGVECTOR}");
    println!("cargo:rustc-env=OCTIPUS_PG_BUNDLE_ID={id}");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap_or_default()).join("pg-bundle.tar.gz");
    let target = env::var("TARGET").unwrap_or_default();
    let pinned = PINS.iter().find(|p| p.target == target);
    let off = env::var("OCTIPUS_PG_BUNDLE").is_ok_and(|v| v == "off");
    let Some(pin) = pinned.filter(|_| !off) else {
        write(&out, b"");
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
    let cached = cache.join(format!("{id}-pgdg-{target}.tar.gz"));
    if !cached.is_file() {
        build_bundle(&cached, pin);
    }
    if fs::hard_link(&cached, &out).is_err() {
        let _ = fs::remove_file(&out);
        if let Err(err) = fs::copy(&cached, &out) {
            fail(&format!("cannot copy {}: {err}", cached.display()));
        }
    }
}

fn build_bundle(cached: &Path, pin: &Pin) {
    let work = PathBuf::from(env::var("OUT_DIR").unwrap_or_default()).join("pg-bundle-work");
    let _ = fs::remove_dir_all(&work);
    mkdir(&work);
    let pg_name = format!("postgresql-{POSTGRES}-{}", pin.target);
    let pg_tgz = work.join("postgres.tar.gz");
    download(
        &format!(
            "https://github.com/theseus-rs/postgresql-binaries/releases/download/{POSTGRES}/{pg_name}.tar.gz"
        ),
        &pg_tgz,
        pin.postgres_sha256,
    );
    let deb = work.join("pgvector.deb");
    download(
        &format!(
            "https://apt.postgresql.org/pub/repos/apt/pool/main/p/pgvector/{}",
            pin.pgvector_deb
        ),
        &deb,
        pin.pgvector_sha256,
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
    let major = POSTGRES.split('.').next().unwrap_or_default();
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
