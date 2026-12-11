//! `download.ts`: streamed to a `.part` file with byte progress, resumed with
//! `Range` after a dropped connection, accepted only when the SHA-256
//! matches the pin. Nothing is used before it is verified.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// `(done, total)` bytes.
pub type ProgressFn<'a> = &'a (dyn Fn(u64, Option<u64>) + Send + Sync);

const MAX_ATTEMPTS: u32 = 4;
/// A connection that sends nothing for this long is dropped (and resumed).
const IDLE_TIMEOUT: Duration = Duration::from_mins(1);

/// `sha256File`.
///
/// # Errors
/// The file cannot be read.
pub async fn sha256_file(path: &Path) -> Result<String, String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
        let mut hash = Sha256::new();
        std::io::copy(&mut file, &mut hash).map_err(|e| e.to_string())?;
        Ok(format!("{:x}", hash.finalize()))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Options of [`download_verified`].
#[derive(Default)]
pub struct DownloadOptions<'a> {
    /// The pinned size: a larger download fails at once.
    pub size: Option<u64>,
    pub on_progress: Option<ProgressFn<'a>>,
    /// Default one minute.
    pub idle_timeout: Option<Duration>,
    /// The wait before attempt `n + 1` is `n` times this (default 1 s).
    pub retry_delay: Option<Duration>,
}

enum Failure {
    /// Retried after a delay (resuming from the `.part`).
    Retry(String),
    /// Ends the download: a checksum mismatch or an oversized file.
    Fatal(String),
}

fn part_path(target: &Path) -> PathBuf {
    let mut p = target.as_os_str().to_owned();
    p.push(".part");
    PathBuf::from(p)
}

/// `downloadVerified`: `url` to `target`, verifying `sha256` (and `size`
/// when known). A partial `.part` from an earlier attempt or run is resumed;
/// a resumed file that does not verify is fetched again from the start,
/// once. A connection idle for `idle_timeout` is dropped and resumed.
///
/// # Errors
/// The last attempt's error, Node's text.
pub async fn download_verified(
    http: &reqwest::Client,
    url: &str,
    target: &Path,
    sha256: &str,
    opts: &DownloadOptions<'_>,
) -> Result<(), String> {
    let idle = opts.idle_timeout.unwrap_or(IDLE_TIMEOUT);
    let delay = opts.retry_delay.unwrap_or(Duration::from_secs(1));
    let part = part_path(target);
    let mut last = String::new();
    let mut restarted = false;
    let mut attempt = 1;
    while attempt <= MAX_ATTEMPTS {
        // The folder may have been removed meanwhile; recreate it each attempt.
        if let Some(dir) = target.parent() {
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(|e| e.to_string())?;
        }
        let have = tokio::fs::metadata(&part).await.map_or(0, |m| m.len());
        match once(http, url, &part, have, idle, opts).await {
            Ok(None) => {
                // 416: the `.part` is past the end; start over.
                let _ = tokio::fs::remove_file(&part).await;
                attempt += 1;
                continue;
            }
            Ok(Some(resumed)) => {
                let actual = sha256_file(&part).await?;
                if actual == sha256 {
                    return tokio::fs::rename(&part, target)
                        .await
                        .map_err(|e| e.to_string());
                }
                let _ = tokio::fs::remove_file(&part).await;
                if resumed && !restarted {
                    restarted = true;
                    continue;
                }
                return Err(format!(
                    "Checksum mismatch for {url}: expected {sha256}, got {actual}"
                ));
            }
            Err(Failure::Fatal(e)) => return Err(e),
            Err(Failure::Retry(e)) => last = e,
        }
        tokio::time::sleep(delay * attempt).await;
        attempt += 1;
    }
    Err(last)
}

/// One attempt: `Ok(Some(resumed))` when the body was written whole,
/// `Ok(None)` on 416.
async fn once(
    http: &reqwest::Client,
    url: &str,
    part: &Path,
    have: u64,
    idle: Duration,
    opts: &DownloadOptions<'_>,
) -> Result<Option<bool>, Failure> {
    let idle_err = || Failure::Retry(format!("No data from {url} for {} s", idle.as_secs()));
    let mut req = http.get(url).header("user-agent", "octipus-local-engine");
    if have > 0 {
        req = req.header("range", format!("bytes={have}-"));
    }
    let mut res = tokio::time::timeout(idle, req.send())
        .await
        .map_err(|_| idle_err())?
        .map_err(|e| Failure::Retry(e.to_string()))?;
    let status = res.status().as_u16();
    if status == 416 {
        return Ok(None);
    }
    if !res.status().is_success() {
        return Err(Failure::Retry(format!("HTTP {status} for {url}")));
    }
    let resumed = status == 206;
    let length = res.content_length().filter(|&n| n > 0);
    let total = opts
        .size
        .or_else(|| length.map(|l| if resumed { have + l } else { l }));
    let mut done = if resumed { have } else { 0 };
    let mut out = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(resumed)
        .truncate(!resumed)
        .open(part)
        .await
        .map_err(|e| Failure::Retry(e.to_string()))?;
    loop {
        let chunk = tokio::time::timeout(idle, res.chunk())
            .await
            .map_err(|_| idle_err())?
            .map_err(|e| Failure::Retry(e.to_string()))?;
        let Some(chunk) = chunk else { break };
        // Keep what was written: the next attempt resumes from it.
        out.write_all(&chunk)
            .await
            .map_err(|e| Failure::Retry(e.to_string()))?;
        done += chunk.len() as u64;
        if opts.size.is_some_and(|s| done > s) {
            let _ = out.flush().await;
            return Err(Failure::Fatal(format!(
                "{url} is larger than the pinned {} bytes",
                opts.size.unwrap_or_default()
            )));
        }
        if let Some(p) = opts.on_progress {
            p(done, total);
        }
    }
    out.flush()
        .await
        .map_err(|e| Failure::Retry(e.to_string()))?;
    Ok(Some(resumed))
}
