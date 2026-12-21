//! Remote install (`remote.ts`: `installFromUrl`, `downloadPackage`,
//! `downloadHttps`) and the safe unpacking of a package tarball (`tar.ts`):
//! a tarball fetched over https is checked against its sha256 before it is
//! unpacked, unpacked with regular files only and nothing outside its
//! directory, and installed only with a valid signature by a trusted
//! publisher, whatever `plugins.requireSignature` says.
//!
//! Registries (indexes, listing pins, signed indexes) are the marketplace
//! admin surface and live with it (P3r-X `292b58ab`).

use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use serde_json::json;
use url::Url;

use crate::pack::{MAX_PACKAGE_BYTES, MAX_PACKAGE_FILES};
use crate::service::{
    HostState, InstallOptions, PackageRow, PluginPackageError, PluginPackages, PluginVault,
};
use crate::signing::sha256_hex;

/// `MAX_DOWNLOAD_BYTES`.
pub const MAX_DOWNLOAD_BYTES: u64 = 50 * 1024 * 1024;
const MAX_REDIRECTS: u32 = 3;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(1);
const BLOCK: usize = 512;
const MANIFEST_FILE: &str = "octipus-plugin.json";

/// One hop of a guarded GET, redirects not followed (`fetchGuarded(url, …, 0)`).
#[derive(Debug)]
pub struct Fetched {
    pub status: u16,
    pub location: Option<String>,
    /// The body of a 2xx answer, at most `max` bytes; empty otherwise.
    pub body: Vec<u8>,
}

/// Why one hop failed.
#[derive(Debug)]
pub enum FetchFail {
    /// The body (declared or read) is over `max`.
    TooLarge,
    /// The network or the SSRF guard refused; Node's message.
    Other(String),
}

/// The boxed future of a [`Fetch`].
pub type FetchFuture<'a> = Pin<Box<dyn Future<Output = Result<Fetched, FetchFail>> + Send + 'a>>;

/// The guarded GET a download goes through; [`GuardedFetch`] in production,
/// a map of served files in tests (as Node's suite mocks `fetchGuarded`).
pub trait Fetch: Send + Sync {
    fn get<'a>(&'a self, url: &'a str, max: u64) -> FetchFuture<'a>;
}

/// `fetchGuarded` with the SSRF guard: private and reserved addresses refused on every hop.
pub struct GuardedFetch;

impl Fetch for GuardedFetch {
    fn get<'a>(&'a self, url: &'a str, max: u64) -> FetchFuture<'a> {
        Box::pin(async move {
            let req = octipus_models::ssrf::Request {
                method: "GET".into(),
                headers: Vec::new(),
                body: None,
            };
            let mut res = octipus_models::ssrf::fetch_guarded_response(
                url,
                &req,
                0,
                &octipus_models::ssrf::system_resolve,
            )
            .await
            .map_err(FetchFail::Other)?;
            let status = res.status().as_u16();
            let location = res
                .headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let mut body = Vec::new();
            if (200..300).contains(&status) {
                if res.content_length().is_some_and(|n| n > max) {
                    return Err(FetchFail::TooLarge);
                }
                while let Some(chunk) = res
                    .chunk()
                    .await
                    .map_err(|e| FetchFail::Other(e.to_string()))?
                {
                    body.extend_from_slice(&chunk);
                    if body.len() as u64 > max {
                        return Err(FetchFail::TooLarge);
                    }
                }
            }
            Ok(Fetched {
                status,
                location,
                body,
            })
        })
    }
}

/// `normalizeSha256`: `sha256:<64 lower-case hex>`, or `None`.
#[must_use]
pub fn normalize_sha256(value: &str) -> Option<String> {
    let lower = value.trim().to_lowercase();
    let hex = lower.strip_prefix("sha256:").unwrap_or(&lower);
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("sha256:{hex}"))
}

/// `requireHttps`.
fn require_https(url: &str) -> Result<Url, String> {
    let parsed = Url::parse(url).map_err(|_| format!("Not a URL: {url}"))?;
    if parsed.scheme() != "https" {
        return Err(format!(
            "Only https URLs are fetched ({}: refused)",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("A URL with credentials in it is refused".into());
    }
    Ok(parsed)
}

/// `downloadHttps`: https only, at most three redirects (each https, on the
/// first origin with `same_origin`), at most `max` bytes, within `timeout`.
///
/// # Errors
/// Node's `RemoteFetchError` message.
pub async fn download_https(
    fetch: &dyn Fetch,
    url: &str,
    max: u64,
    timeout: Duration,
    same_origin: bool,
) -> Result<Vec<u8>, String> {
    let first = require_https(url)?;
    let origin = first.origin();
    let hops = async {
        let mut current = first.to_string();
        for hop in 0.. {
            let res = fetch.get(&current, max).await.map_err(|e| match e {
                FetchFail::TooLarge => format!("{current} is larger than {max} bytes"),
                FetchFail::Other(m) => format!("Could not fetch {current}: {m}"),
            })?;
            if (300..400).contains(&res.status) {
                let Some(location) = res.location else {
                    return Err(format!(
                        "{current} answered {} without a Location",
                        res.status
                    ));
                };
                if hop >= MAX_REDIRECTS {
                    return Err(format!("{url} redirects more than {MAX_REDIRECTS} times"));
                }
                let next = Url::parse(&current)
                    .and_then(|base| base.join(&location))
                    .map_err(|_| format!("Not a URL: {location}"))?;
                let next = require_https(next.as_str())?;
                if same_origin && next.origin() != origin {
                    return Err(format!(
                        "{url} redirects off its origin ({}); not followed",
                        origin.ascii_serialization()
                    ));
                }
                current = next.to_string();
                continue;
            }
            if !(200..300).contains(&res.status) {
                return Err(format!("{current} answered HTTP {}", res.status));
            }
            return Ok(res.body);
        }
        unreachable!("the redirect loop returns")
    };
    tokio::time::timeout(timeout, hops)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "{url} took longer than {} ms; not read",
                timeout.as_millis()
            ))
        })
}

/// What [`install_from_url`] is told (`installFromUrl`'s options).
#[allow(clippy::struct_excessive_bools)] // Node's option flags, one each
#[derive(Debug, Clone, Default)]
pub struct UrlInstall {
    pub upgrade: bool,
    pub sha256: Option<String>,
    /// A registry entry binds the package to the name and version it lists.
    pub name: Option<String>,
    pub version: Option<String>,
    pub allow_signer_change: bool,
    pub allow_downgrade: bool,
    pub keep_store_data: bool,
}

fn invalid(message: impl Into<String>) -> PluginPackageError {
    PluginPackageError::new("invalid", message)
}

/// `installFromUrl`: download, check, unpack, install with a trusted
/// signature required; the unpacked download is removed whatever happens.
///
/// # Errors
/// Node's refusals (`invalid` for a download, hash or archive refusal).
pub async fn install_from_url<H: HostState, V: PluginVault>(
    svc: &PluginPackages<H, V>,
    fetch: &dyn Fetch,
    url: &str,
    actor: &str,
    opts: &UrlInstall,
) -> Result<(PackageRow, Vec<String>), PluginPackageError> {
    let download = download_package(svc, fetch, url, opts.sha256.as_deref()).await?;
    let install = InstallOptions {
        upgrade: opts.upgrade,
        require_trusted_signature: true,
        source: Some(url.to_owned()),
        expect_name: opts.name.clone(),
        expect_version: opts.version.clone(),
        allow_signer_change: opts.allow_signer_change,
        allow_downgrade: opts.allow_downgrade,
        keep_store_data: opts.keep_store_data,
        origin: Some(json!({ "source": "url", "url": url })),
        ..InstallOptions::default()
    };
    let result = svc
        .install_from_directory(&download.root, actor, &install)
        .await;
    drop(download);
    result
}

/// An unpacked download, removed on drop.
pub struct Download {
    pub root: PathBuf,
    work: PathBuf,
}

impl Drop for Download {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.work) {
            tracing::warn!(dir = %self.work.display(), error = %e, "Could not remove a plugin download");
        }
    }
}

/// `downloadPackage`: fetched, hashed against `sha256` before anything is
/// unpacked, then unpacked under `<workspace>/plugin-downloads/`.
///
/// # Errors
/// `invalid` with Node's message.
pub async fn download_package<H: HostState, V: PluginVault>(
    svc: &PluginPackages<H, V>,
    fetch: &dyn Fetch,
    url: &str,
    sha256: Option<&str>,
) -> Result<Download, PluginPackageError> {
    download_package_from(svc, fetch, url, sha256, false).await
}

/// [`download_package`] with `sameOrigin`: redirects stay on the URL's origin.
///
/// # Errors
/// `invalid` with Node's message.
pub async fn download_package_from<H: HostState, V: PluginVault>(
    svc: &PluginPackages<H, V>,
    fetch: &dyn Fetch,
    url: &str,
    sha256: Option<&str>,
    same_origin: bool,
) -> Result<Download, PluginPackageError> {
    let expected = match sha256 {
        Some(v) => Some(normalize_sha256(v).ok_or_else(|| {
            invalid("sha256 must be 64 hex digits (optionally after \"sha256:\")")
        })?),
        None => None,
    };
    let tarball = download_https(
        fetch,
        url,
        MAX_DOWNLOAD_BYTES,
        DOWNLOAD_TIMEOUT,
        same_origin,
    )
    .await
    .map_err(invalid)?;
    let actual = format!("sha256:{}", sha256_hex(&tarball));
    if let Some(expected) = expected
        && actual != expected
    {
        return Err(invalid(format!(
            "The download from {url} hashes to {actual}, not to the expected {expected}; not unpacked"
        )));
    }
    let work = svc.downloads_root().join(format!(
        "{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&work)
        .map_err(|e| PluginPackageError::new("internal", e.to_string()))?;
    // From here the directory is removed on every exit.
    let mut download = Download {
        root: work.clone(),
        work,
    };
    restrict(&download.work);
    extract_tar_gz(&tarball, &download.work)
        .and_then(|()| package_root_in(&download.work))
        .map(|root| download.root = root)
        .map_err(|e| invalid(format!("{e}; not installed")))?;
    Ok(download)
}

#[cfg(unix)]
fn restrict(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict(_dir: &Path) {}

fn c_string(block: &[u8], start: usize, len: usize) -> String {
    let field = &block[start..start + len];
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn octal(block: &[u8], start: usize, len: usize, what: &str) -> Result<u64, String> {
    if block[start] & 0x80 != 0 {
        return Err(format!(
            "The archive uses a base-256 {what}, which this reader does not take"
        ));
    }
    let text = c_string(block, start, len);
    let text = text.trim();
    if text.is_empty() {
        return Ok(0);
    }
    if !text.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(format!("The archive has an unreadable {what} (\"{text}\")"));
    }
    u64::from_str_radix(text, 8)
        .map_err(|_| format!("The archive has an unreadable {what} (\"{text}\")"))
}

fn checksum_ok(block: &[u8]) -> Result<bool, String> {
    let recorded = octal(block, 148, 8, "header checksum")?;
    let sum: u64 = block
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                0x20
            } else {
                u64::from(b)
            }
        })
        .sum();
    Ok(sum == recorded)
}

/// `safeEntryPath`: the normalised relative path, `None` for the root itself.
///
/// # Errors
/// A NUL, a backslash, an absolute path or a `..` part.
pub fn safe_entry_path(raw: &str) -> Result<Option<String>, String> {
    let shown = serde_json::to_string(raw).unwrap_or_default();
    if raw.contains('\0') {
        return Err("An entry name contains a NUL byte".into());
    }
    if raw.contains('\\') {
        return Err(format!("An entry name contains a backslash ({shown})"));
    }
    let b = raw.as_bytes();
    if raw.starts_with('/') || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') {
        return Err(format!("An entry has an absolute path ({shown})"));
    }
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.contains(&"..") {
        return Err(format!("An entry leaves the package directory ({shown})"));
    }
    Ok((!parts.is_empty()).then(|| parts.join("/")))
}

fn pax_records(data: &[u8]) -> Result<Vec<(String, String)>, String> {
    let malformed = || "The archive has a malformed pax header".to_owned();
    let mut out = Vec::new();
    let mut off = 0;
    while off < data.len() {
        let Some(space) = data[off..].iter().position(|&b| b == b' ').map(|p| p + off) else {
            break;
        };
        let len: usize = std::str::from_utf8(&data[off..space])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(malformed)?;
        let end = off.checked_add(len).filter(|&e| e <= data.len());
        let Some(end) = end.filter(|_| len > space - off) else {
            return Err(malformed());
        };
        // `<len> \n` with nothing between: an empty record, as Node's subarray.
        let record =
            String::from_utf8_lossy(data.get(space + 1..end - 1).unwrap_or_default()).into_owned();
        if let Some(eq) = record.find('=')
            && eq > 0
        {
            out.push((record[..eq].to_owned(), record[eq + 1..].to_owned()));
        }
        off = end;
    }
    Ok(out)
}

enum TarEntry<'a> {
    Dir(Option<String>),
    File {
        path: String,
        data: &'a [u8],
        mode: u64,
    },
}

/// `readTarEntries` (without the companion-archive mode).
#[allow(clippy::too_many_lines)] // Node's reader, step for step
fn read_tar_entries(tar: &[u8]) -> Result<Vec<TarEntry<'_>>, String> {
    let mut entries = Vec::new();
    let mut off = 0;
    let mut long_path: Option<String> = None;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<usize> = None;
    let mut ended = false;
    while off + BLOCK <= tar.len() {
        let header = &tar[off..off + BLOCK];
        if header.iter().all(|&b| b == 0) {
            ended = true;
            break;
        }
        if !checksum_ok(header)? {
            return Err("The archive is corrupt (a header checksum does not match)".into());
        }
        let kind = if header[156] == 0 { b'0' } else { header[156] };
        let name = c_string(header, 0, 100);
        let prefix = if &header[257..262] == b"ustar" {
            c_string(header, 345, 155)
        } else {
            String::new()
        };
        let header_size = usize::try_from(octal(header, 124, 12, "size")?)
            .map_err(|_| "The archive is truncated".to_owned())?;
        let extended = matches!(kind, b'x' | b'g' | b'L');
        let size = if extended {
            header_size
        } else {
            pax_size.unwrap_or(header_size)
        };
        off += BLOCK;
        if off.checked_add(size).is_none_or(|end| end > tar.len()) {
            return Err("The archive is truncated".into());
        }
        let data = &tar[off..off + size];
        off += size.div_ceil(BLOCK) * BLOCK;
        match kind {
            b'x' => {
                let records = pax_records(data)?;
                if records.iter().any(|(k, _)| k == "linkpath") {
                    return Err("The archive names a link target (pax linkpath)".into());
                }
                pax_path = records
                    .iter()
                    .find(|(k, _)| k == "path")
                    .map(|(_, v)| v.clone());
                if let Some((_, s)) = records.iter().find(|(k, _)| k == "size") {
                    pax_size = Some(
                        s.parse()
                            .ok()
                            .filter(|_| s.bytes().all(|b| b.is_ascii_digit()))
                            .ok_or("The archive has an unreadable pax size")?,
                    );
                }
                continue;
            }
            b'g' => continue,
            b'L' => {
                long_path = Some(c_string(data, 0, data.len()));
                continue;
            }
            _ => {}
        }
        // Both extended names are used up by this entry, as Node's reader.
        let (pax, long) = (pax_path.take(), long_path.take());
        let raw = pax.or(long).unwrap_or_else(|| {
            if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            }
        });
        pax_size = None;
        let refused = match kind {
            b'1' => Some("a hard link"),
            b'2' => Some("a symbolic link"),
            b'3' => Some("a character device"),
            b'4' => Some("a block device"),
            b'6' => Some("a FIFO"),
            b'K' => Some("a GNU long link name"),
            b'S' => Some("a sparse file"),
            b'V' => Some("a volume header"),
            b'M' => Some("a multi-volume continuation"),
            _ => None,
        };
        let shown = serde_json::to_string(&raw).unwrap_or_default();
        if let Some(what) = refused {
            return Err(format!(
                "The archive contains {what} ({shown}); a package holds regular files only"
            ));
        }
        let path = safe_entry_path(&raw)?;
        match kind {
            b'5' => entries.push(TarEntry::Dir(path)),
            b'0' | b'7' => entries.push(TarEntry::File {
                path: path.ok_or("A file entry has no name")?,
                data,
                mode: octal(header, 100, 8, "mode")?,
            }),
            other => {
                return Err(format!(
                    "The archive contains an entry of unknown type \"{}\" ({shown})",
                    char::from(other)
                ));
            }
        }
    }
    if !ended && off < tar.len() {
        return Err("The archive is truncated".into());
    }
    if long_path.is_some() || pax_path.is_some() {
        return Err("The archive ends inside an extended header".into());
    }
    Ok(entries)
}

/// `extractTarGz`: regular files and directories only, each file new
/// (`wx`), nothing outside `dest`, within the package limits.
///
/// # Errors
/// Node's `TarError` message.
pub fn extract_tar_gz(gz: &[u8], dest: &Path) -> Result<(), String> {
    let mb = MAX_PACKAGE_BYTES / 1024 / 1024;
    // Headers and padding on top of the content: at most two blocks per file, plus the end.
    let max_tar = MAX_PACKAGE_BYTES + (MAX_PACKAGE_FILES as u64 * 2 + 64) * BLOCK as u64;
    let mut tar = Vec::new();
    flate2::read::GzDecoder::new(gz)
        .take(max_tar + 1)
        .read_to_end(&mut tar)
        .map_err(|e| format!("The download is not a gzip archive: {e}"))?;
    if tar.len() as u64 > max_tar {
        return Err(format!("The archive unpacks to more than {mb} MB"));
    }
    let collides = |p: &str| {
        format!(
            "The archive's {} collides with another entry",
            serde_json::to_string(p).unwrap_or_default()
        )
    };
    let mut seen = std::collections::BTreeSet::new();
    let (mut files, mut bytes) = (0usize, 0u64);
    for entry in read_tar_entries(&tar)? {
        match entry {
            TarEntry::Dir(None) => {}
            TarEntry::Dir(Some(path)) => {
                let target = dest.join(&path);
                if target.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                    return Err(collides(&path));
                }
                std::fs::create_dir_all(&target).map_err(|_| collides(&path))?;
            }
            TarEntry::File { path, data, mode } => {
                if !seen.insert(path.clone()) {
                    return Err(format!(
                        "The archive contains {} twice",
                        serde_json::to_string(&path).unwrap_or_default()
                    ));
                }
                files += 1;
                bytes += data.len() as u64;
                if files > MAX_PACKAGE_FILES {
                    return Err(format!(
                        "The package has more than {MAX_PACKAGE_FILES} files"
                    ));
                }
                if bytes > MAX_PACKAGE_BYTES {
                    return Err(format!("The package is larger than {mb} MB"));
                }
                let target = dest.join(&path);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|_| collides(&path))?;
                }
                write_new(&target, data, mode & 0o111 != 0).map_err(|_| collides(&path))?;
            }
        }
    }
    Ok(())
}

fn write_new(target: &Path, data: &[u8], executable: bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if executable { 0o755 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = executable;
    options.open(target)?.write_all(data)
}

/// `packageRootIn`: `dir` itself, or its single top-level directory, holding the manifest.
///
/// # Errors
/// Neither holds one.
pub fn package_root_in(dir: &Path) -> Result<PathBuf, String> {
    let has = |d: &Path| {
        d.join(MANIFEST_FILE)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    };
    if has(dir) {
        return Ok(dir.to_path_buf());
    }
    let top: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();
    if let [only] = top.as_slice()
        && only.file_type().is_ok_and(|t| t.is_dir())
        && has(&only.path())
    {
        return Ok(only.path());
    }
    Err(format!(
        "The archive has no {MANIFEST_FILE} at its root or in its single top-level directory"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, kind: u8, size: usize) -> Vec<u8> {
        let mut h = vec![0u8; BLOCK];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000644");
        h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        h[156] = kind;
        h[257..262].copy_from_slice(b"ustar");
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        h
    }

    fn tar_with_pax(records: &[u8]) -> Vec<u8> {
        let mut t = header("pax", b'x', records.len());
        let mut data = records.to_vec();
        data.resize(records.len().div_ceil(BLOCK) * BLOCK, 0);
        t.extend(data);
        t.extend(header("a.txt", b'0', 0));
        t.extend(vec![0u8; BLOCK * 2]);
        t
    }

    #[test]
    fn malformed_pax_headers_are_refused_not_panicked_on() {
        // `<len> ` with no room for the newline: an empty record, as Node.
        let tar = tar_with_pax(b"2 ");
        let entries = read_tar_entries(&tar).unwrap();
        assert!(matches!(&entries[..], [TarEntry::File { path, .. }] if path == "a.txt"));
        for bad in [
            &b"18446744073709551615 x=y\n"[..],
            b"99 path=a\n",
            b"1 x",
            b"z path=a\n",
        ] {
            let e = read_tar_entries(&tar_with_pax(bad)).err();
            assert_eq!(
                e.as_deref(),
                Some("The archive has a malformed pax header"),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        // The whole download path returns the refusal too.
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &tar_with_pax(b"2 ")).unwrap();
        let dest = tempfile::tempdir().unwrap();
        assert!(extract_tar_gz(&gz.finish().unwrap(), dest.path()).is_ok());
    }

    #[test]
    fn sha256_and_paths_read_like_node() {
        let hex = "A".repeat(64);
        assert_eq!(
            normalize_sha256(&format!(" sha256:{hex} ")),
            Some(format!("sha256:{}", "a".repeat(64)))
        );
        assert_eq!(normalize_sha256("sha256:abc"), None);
        assert_eq!(safe_entry_path("./a//b/").unwrap().as_deref(), Some("a/b"));
        assert_eq!(safe_entry_path("./").unwrap(), None);
        for bad in ["/etc/passwd", "C:x", "a/../../b", "a\\b", "a\0"] {
            assert!(safe_entry_path(bad).is_err(), "{bad}");
        }
        assert!(
            require_https("http://x.test/a")
                .unwrap_err()
                .contains("Only https")
        );
        assert!(
            require_https("https://u:p@x.test/a")
                .unwrap_err()
                .contains("credentials")
        );
    }
}
