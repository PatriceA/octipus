//! A package directory as install sees it: the tree check, the content hash
//! (`src/plugins/packages/integrity.ts`, same listing and so the same hash)
//! and the reproducible `.tar.gz` (`pack.ts`: same entries, order, headers
//! and gzip header).
//!
//! Deviation: the deflate stream comes from `miniz_oxide` (flate2), not zlib,
//! so a Rust pack and a Node pack of the same tree differ in bytes. Each is
//! reproducible on its own; the store compares packs made by one CLI.

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use flate2::{Compression, GzBuilder};
use sha2::{Digest, Sha256};

use crate::PluginError;

/// The manifest file in the package root.
pub const MANIFEST_FILE: &str = "octipus-plugin.json";
/// The signature file, left out of the content hash.
pub const SIGNATURE_FILE: &str = "octipus-plugin.sig";
/// The listing file, left out of a source hash and of a pack.
pub const LISTING_FILE: &str = "marketplace.json";
/// Install refuses a larger package.
pub const MAX_PACKAGE_BYTES: u64 = 200 * 1024 * 1024;
/// Install refuses a package with more files.
pub const MAX_PACKAGE_FILES: usize = 20_000;

const BLOCK: usize = 512;

/// One entry of a package tree, by its `/`-separated relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A directory.
    Dir(String),
    /// A regular file, its bytes and whether any execute bit is set.
    File(String, Vec<u8>, bool),
}

impl Entry {
    fn rel(&self) -> &str {
        match self {
            Self::Dir(r) | Self::File(r, ..) => r,
        }
    }
}

fn io(path: &Path, e: &std::io::Error) -> PluginError {
    PluginError::Load(format!("{}: {e}", path.display()))
}

/// Every entry under `dir`, sorted by path (byte order, as code-unit order
/// for the paths install accepts), refusing what install refuses: links,
/// special files, more than [`MAX_PACKAGE_FILES`] files or [`MAX_PACKAGE_BYTES`].
///
/// # Errors
/// A tree install would refuse, or one that cannot be read.
pub fn entries(dir: &Path) -> Result<Vec<Entry>, PluginError> {
    fn walk(
        abs: &Path,
        rel: &str,
        out: &mut Vec<Entry>,
        bytes: &mut u64,
    ) -> Result<(), PluginError> {
        for item in std::fs::read_dir(abs).map_err(|e| io(abs, &e))? {
            let item = item.map_err(|e| io(abs, &e))?;
            let path = item.path();
            let name = item.file_name().into_string().map_err(|_| {
                PluginError::Load(format!("{}: the name is not UTF-8", path.display()))
            })?;
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let meta = std::fs::symlink_metadata(&path).map_err(|e| io(&path, &e))?;
            let kind = meta.file_type();
            if kind.is_symlink() {
                return Err(PluginError::Load(format!(
                    "The package contains a symbolic link ({}); copy real files instead",
                    path.display()
                )));
            } else if kind.is_dir() {
                out.push(Entry::Dir(child.clone()));
                walk(&path, &child, out, bytes)?;
            } else if kind.is_file() {
                *bytes += meta.len();
                let files = out.iter().filter(|e| matches!(e, Entry::File(..))).count() + 1;
                if files > MAX_PACKAGE_FILES {
                    return Err(PluginError::Load(format!(
                        "The package has more than {MAX_PACKAGE_FILES} files"
                    )));
                }
                if *bytes > MAX_PACKAGE_BYTES {
                    return Err(PluginError::Load(format!(
                        "The package is larger than {} MB",
                        MAX_PACKAGE_BYTES / 1024 / 1024
                    )));
                }
                let data = std::fs::read(&path).map_err(|e| io(&path, &e))?;
                out.push(Entry::File(child, data, executable(&meta)));
            } else {
                return Err(PluginError::Load(format!(
                    "The package contains a special file ({})",
                    path.display()
                )));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out, &mut 0)?;
    out.sort_by(|a, b| crate::integrity::code_unit_cmp(a.rel(), b.rel()));
    Ok(out)
}

#[cfg(unix)]
fn executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_meta: &std::fs::Metadata) -> bool {
    false
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The content hash of a package (`sha256:<hex>`), as Node's
/// `hashPackageContent`: `source` leaves the listing file out.
#[must_use]
pub fn content_hash(entries: &[Entry], name: &str, version: &str, source: bool) -> String {
    let mut listing = format!("octipus-plugin-content/v1\nname {name}\nversion {version}\n");
    for entry in entries {
        if let Entry::File(rel, data, _) = entry {
            if rel == SIGNATURE_FILE || (source && rel == LISTING_FILE) {
                continue;
            }
            // JSON-quoted, as JSON.stringify: a newline in a name cannot forge a line.
            let quoted = serde_json::to_string(rel).unwrap_or_default();
            let _ = writeln!(listing, "file {} {quoted}", hex(&Sha256::digest(data)));
        }
    }
    format!("sha256:{}", hex(&Sha256::digest(listing.as_bytes())))
}

fn octal(block: &mut [u8], value: u64, offset: usize, len: usize) {
    let s = format!("{value:0width$o}\0", width = len - 1);
    block[offset..offset + len].copy_from_slice(s.as_bytes());
}

fn put(block: &mut [u8], text: &str, offset: usize, len: usize) {
    let b = text.as_bytes();
    let n = b.len().min(len);
    block[offset..offset + n].copy_from_slice(&b[..n]);
}

fn header(name: &str, prefix: &str, mode: u64, size: u64, kind: u8) -> [u8; BLOCK] {
    let mut block = [0u8; BLOCK];
    put(&mut block, name, 0, 100);
    octal(&mut block, mode, 100, 8);
    octal(&mut block, 0, 108, 8);
    octal(&mut block, 0, 116, 8);
    octal(&mut block, size, 124, 12);
    octal(&mut block, 0, 136, 12);
    block[148..156].fill(b' ');
    block[156] = kind;
    put(&mut block, "ustar\0", 257, 6);
    put(&mut block, "00", 263, 2);
    octal(&mut block, 0, 329, 8);
    octal(&mut block, 0, 337, 8);
    put(&mut block, prefix, 345, 155);
    let sum: u64 = block.iter().map(|b| u64::from(*b)).sum();
    let s = format!("{sum:06o}\0 ");
    block[148..156].copy_from_slice(s.as_bytes());
    block
}

/// ustar's prefix (155 bytes) and name (100 bytes), split at a `/`.
fn ustar_split(path: &str) -> Option<(&str, &str)> {
    if path.len() <= 100 {
        return Some(("", path));
    }
    path.match_indices('/')
        .map(|(i, _)| (&path[..i], &path[i + 1..]))
        .find(|(p, n)| p.len() <= 155 && n.len() <= 100 && !n.is_empty())
}

fn pax_record(key: &str, value: &str) -> String {
    let body = format!(" {key}={value}\n");
    let mut len = body.len();
    while format!("{len}{body}").len() != len {
        len = format!("{len}{body}").len();
    }
    format!("{len}{body}")
}

fn padded(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data);
    let rest = data.len() % BLOCK;
    if rest != 0 {
        out.resize(out.len() + BLOCK - rest, 0);
    }
}

fn entry_blocks(out: &mut Vec<u8>, path: &str, mode: u64, kind: u8, data: &[u8]) {
    let (prefix, name) = if let Some(split) = ustar_split(path) {
        (split.0.to_owned(), split.1.to_owned())
    } else {
        let pax = pax_record("path", path);
        out.extend_from_slice(&header("PaxHeader", "", 0o644, pax.len() as u64, b'x'));
        padded(out, pax.as_bytes());
        // The tail a pax-unaware reader sees, cut on a character boundary.
        let mut tail = path;
        while tail.len() > 100 {
            let mut chars = tail.chars();
            chars.next();
            tail = chars.as_str();
        }
        (String::new(), tail.to_owned())
    };
    out.extend_from_slice(&header(&name, &prefix, mode, data.len() as u64, kind));
    if !data.is_empty() {
        padded(out, data);
    }
}

/// What [`pack`] made.
#[derive(Debug, Clone)]
pub struct Packed {
    /// The `.tar.gz` bytes.
    pub tarball: Vec<u8>,
    /// Hex sha256 of the tarball.
    pub sha256: String,
    /// The source content hash (`sha256:<hex>`, what `sign` signs).
    pub content_hash: String,
    /// The top-level directory, `<name>-<version>`.
    pub root: String,
}

/// Pack `entries` (from [`entries`]) of package `name`@`version`: the
/// listing file left out, under `<name>-<version>/`, mtime 0, uid/gid 0,
/// modes 0644/0755, gzip with mtime 0, no name, OS 255, level 9.
///
/// # Errors
/// Only when compression fails (it writes to memory).
pub fn pack(entries: &[Entry], name: &str, version: &str) -> Result<Packed, PluginError> {
    let root = format!("{name}-{version}");
    let mut tar = Vec::new();
    entry_blocks(&mut tar, &format!("{root}/"), 0o755, b'5', &[]);
    for entry in entries {
        match entry {
            Entry::Dir(rel) => entry_blocks(&mut tar, &format!("{root}/{rel}/"), 0o755, b'5', &[]),
            Entry::File(rel, _, _) if rel == LISTING_FILE => {}
            Entry::File(rel, data, exec) => {
                entry_blocks(
                    &mut tar,
                    &format!("{root}/{rel}"),
                    if *exec { 0o755 } else { 0o644 },
                    b'0',
                    data,
                );
            }
        }
    }
    tar.resize(tar.len() + 2 * BLOCK, 0);
    let mut gz = GzBuilder::new()
        .mtime(0)
        .operating_system(255)
        .write(Vec::new(), Compression::best());
    gz.write_all(&tar)
        .map_err(|e| PluginError::Load(format!("gzip: {e}")))?;
    let tarball = gz
        .finish()
        .map_err(|e| PluginError::Load(format!("gzip: {e}")))?;
    Ok(Packed {
        sha256: hex(&Sha256::digest(&tarball)),
        content_hash: content_hash(entries, name, version, true),
        tarball,
        root,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_listing_matches_node_format() {
        let e = vec![
            Entry::Dir("ui".into()),
            Entry::File(MANIFEST_FILE.into(), b"{}".to_vec(), false),
            Entry::File(LISTING_FILE.into(), b"x".to_vec(), false),
            Entry::File(SIGNATURE_FILE.into(), b"s".to_vec(), false),
        ];
        // sha256 of "octipus-plugin-content/v1\nname n\nversion 1.0.0\nfile <sha256("{}")> "octipus-plugin.json"\n"
        let listing = format!(
            "octipus-plugin-content/v1\nname n\nversion 1.0.0\nfile {} \"octipus-plugin.json\"\n",
            hex(&Sha256::digest(b"{}"))
        );
        assert_eq!(
            content_hash(&e, "n", "1.0.0", true),
            format!("sha256:{}", hex(&Sha256::digest(listing.as_bytes())))
        );
        assert_ne!(
            content_hash(&e, "n", "1.0.0", false),
            content_hash(&e, "n", "1.0.0", true)
        );
    }

    #[test]
    fn tar_layout_and_reproducible() {
        let long = format!("{}/{}", "d".repeat(150), "f".repeat(120));
        let e = vec![
            Entry::File("a.txt".into(), b"hello".to_vec(), false),
            Entry::File("run".into(), vec![], true),
            Entry::File(long.clone(), b"x".to_vec(), false),
            Entry::File(LISTING_FILE.into(), b"{}".to_vec(), false),
        ];
        let a = pack(&e, "p", "1.0.0").unwrap();
        assert_eq!(a.tarball, pack(&e, "p", "1.0.0").unwrap().tarball);
        assert_eq!(a.root, "p-1.0.0");
        assert_eq!(&a.tarball[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 2, 0xff]);
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&a.tarball[..]), &mut raw)
            .unwrap();
        let names: Vec<String> = raw
            .chunks(BLOCK)
            .filter(|b| &b[257..262] == b"ustar")
            .map(|b| {
                String::from_utf8_lossy(&b[..100])
                    .trim_end_matches('\0')
                    .to_owned()
            })
            .collect();
        assert_eq!(names[..3], ["p-1.0.0/", "p-1.0.0/a.txt", "p-1.0.0/run"]);
        assert!(
            names.contains(&"PaxHeader".to_owned()),
            "a long path gets a pax header"
        );
        assert!(
            !names.iter().any(|n| n.ends_with(LISTING_FILE)),
            "the listing file is not packed"
        );
        assert!(String::from_utf8_lossy(&raw).contains(&format!(" path=p-1.0.0/{long}\n")));
    }
}
