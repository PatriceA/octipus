//! The content pin of an installed package (Node's `integrity.ts` and
//! `tree.ts`): the content hash of whatever is in the directory now (links
//! and special files count, so a package changed into one no longer matches),
//! and the tree check install runs before copying.

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::pack::{LISTING_FILE, MAX_PACKAGE_BYTES, MAX_PACKAGE_FILES, SIGNATURE_FILE};

/// The problem of a package whose files changed since they were approved.
pub const CONTENT_MISMATCH_PROBLEM: &str =
    "Modified since it was approved (hash mismatch); approve its content to run it";

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// `isContentHash`: `sha256:<64 lower-case hex>`.
#[must_use]
pub fn is_content_hash(value: &str) -> bool {
    value.len() == 71
        && value.starts_with("sha256:")
        && value[7..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The sha256 hex of a file, read in chunks.
///
/// # Errors
/// The file cannot be read.
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(&hash.finalize()));
        }
        hash.update(&buf[..n]);
    }
}

/// JavaScript's `a < b` on strings: UTF-16 code-unit order. It differs from
/// byte order between U+E000..U+FFFF and astral characters, so content
/// listings sort with it to hash as Node does.
#[must_use]
pub fn code_unit_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `treeEntries`: every file, link and special file under `dir`, sorted by
/// relative path (UTF-16 order equals byte order for the names a package holds).
fn tree_entries(dir: &Path, skip: &dyn Fn(&str) -> bool) -> std::io::Result<Vec<(String, String)>> {
    fn walk(
        abs: &Path,
        rel: &str,
        skip: &dyn Fn(&str) -> bool,
        out: &mut Vec<(String, String)>,
    ) -> std::io::Result<()> {
        for item in std::fs::read_dir(abs)? {
            let item = item?;
            let name = item.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let path = item.path();
            let kind = std::fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                walk(&path, &child, skip, out)?;
            } else if kind.is_file() {
                if !skip(&child) {
                    let what = format!("file {}", file_sha256(&path)?);
                    out.push((child, what));
                }
            } else if kind.is_symlink() {
                let target = std::fs::read_link(&path)?;
                let what = format!(
                    "link {}",
                    hex(&Sha256::digest(target.to_string_lossy().as_bytes()))
                );
                out.push((child, what));
            } else {
                out.push((child, "special".to_owned()));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, "", skip, &mut out)?;
    out.sort_by(|a, b| code_unit_cmp(&a.0, &b.0));
    Ok(out)
}

/// `hashPackageContent`: `sha256:<hex>` of the content listing of `dir`
/// (`source`: the marketplace listing file is left out too).
///
/// # Errors
/// The tree cannot be read.
pub fn hash_package_content(
    dir: &Path,
    name: &str,
    version: &str,
    source: bool,
) -> std::io::Result<String> {
    let entries = tree_entries(dir, &|rel| {
        rel == SIGNATURE_FILE || (source && rel == LISTING_FILE)
    })?;
    let mut listing = format!("octipus-plugin-content/v1\nname {name}\nversion {version}\n");
    for (rel, what) in entries {
        let _ = writeln!(
            listing,
            "{what} {}",
            serde_json::to_string(&rel).unwrap_or_default()
        );
    }
    Ok(format!(
        "sha256:{}",
        hex(&Sha256::digest(listing.as_bytes()))
    ))
}

/// `checkPackageTree`: refuse links, special files, more than
/// [`MAX_PACKAGE_FILES`] files or more than [`MAX_PACKAGE_BYTES`].
///
/// # Errors
/// The refusal in Node's words, or an I/O error as text.
pub fn check_package_tree(dir: &Path) -> Result<(), String> {
    fn walk(path: &Path, files: &mut usize, bytes: &mut u64) -> Result<(), String> {
        let read = std::fs::read_dir(path).map_err(|e| e.to_string())?;
        for item in read {
            let full = item.map_err(|e| e.to_string())?.path();
            let meta = std::fs::symlink_metadata(&full).map_err(|e| e.to_string())?;
            let kind = meta.file_type();
            if kind.is_symlink() {
                return Err(format!(
                    "The package contains a symbolic link ({}); copy real files instead",
                    full.display()
                ));
            }
            if kind.is_dir() {
                walk(&full, files, bytes)?;
            } else if kind.is_file() {
                *files += 1;
                *bytes += meta.len();
                if *files > MAX_PACKAGE_FILES {
                    return Err(format!(
                        "The package has more than {MAX_PACKAGE_FILES} files"
                    ));
                }
                if *bytes > MAX_PACKAGE_BYTES {
                    return Err(format!(
                        "The package is larger than {} MB",
                        MAX_PACKAGE_BYTES / 1024 / 1024
                    ));
                }
            } else {
                return Err(format!(
                    "The package contains a special file ({})",
                    full.display()
                ));
            }
        }
        Ok(())
    }
    walk(dir, &mut 0, &mut 0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn hash_counts_links_and_skips_the_signature() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let p = dir.path();
        std::fs::write(p.join("a.txt"), "a").unwrap_or_else(|e| panic!("{e}"));
        let entries = crate::pack::entries(p).unwrap_or_else(|e| panic!("{e}"));
        let plain = hash_package_content(p, "x", "1.0.0", false).unwrap_or_else(|e| panic!("{e}"));
        // Same listing as pack's content hash for a plain tree.
        assert_eq!(
            plain,
            crate::pack::content_hash(&entries, "x", "1.0.0", false)
        );
        std::fs::write(p.join(SIGNATURE_FILE), "sig").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            hash_package_content(p, "x", "1.0.0", false).unwrap_or_else(|e| panic!("{e}")),
            plain
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("a.txt", p.join("l")).unwrap_or_else(|e| panic!("{e}"));
            assert_ne!(
                hash_package_content(p, "x", "1.0.0", false).unwrap_or_else(|e| panic!("{e}")),
                plain
            );
            assert!(check_package_tree(p).is_err_and(|e| e.contains("symbolic link")));
        }
        assert!(is_content_hash(&plain));
        assert!(!is_content_hash("sha256:ABC"));
    }

    /// A high-BMP (U+FF5E) and an astral (U+1F600) file name sort apart in
    /// UTF-8 and UTF-16; the hashes are Node's (`hashPackageContent`,
    /// `uiTreeHash`, src/plugins/packages/integrity.ts) for this tree.
    pub(crate) fn unicode_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        for (name, body) in [
            ("\u{ff5e}.txt", "a"),
            ("\u{1f600}.txt", "b"),
            ("z.txt", "c"),
        ] {
            std::fs::write(dir.path().join(name), body).unwrap_or_else(|e| panic!("{e}"));
        }
        dir
    }

    #[test]
    fn content_hash_sorts_paths_in_code_unit_order_like_node() {
        const NODE: &str =
            "sha256:762399894f364376f395d98637be6ed97afb91c7f13640005a11dbed8b7b549b";
        let dir = unicode_tree();
        let p = dir.path();
        assert_eq!(
            hash_package_content(p, "u", "1.0.0", false).unwrap_or_else(|e| panic!("{e}")),
            NODE
        );
        let entries = crate::pack::entries(p).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            crate::pack::content_hash(&entries, "u", "1.0.0", false),
            NODE
        );
    }
}
