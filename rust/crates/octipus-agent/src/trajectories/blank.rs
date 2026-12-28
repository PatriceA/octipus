//! Removes the records of deleted sessions from a daily trajectory file.
//!
//! The file holds the turns of every user, and `trajectory_runs` names a
//! record by its line number: a removed record leaves `{}` behind, so the
//! other lines keep their numbers.

use std::collections::HashSet;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::while_closed;

/// What a removed record leaves.
const BLANK: &[u8] = b"{}";

/// Blank the records of `sessions` in the daily file `path` (`….jsonl`) or,
/// once it is compressed, in `….jsonl.gz`. Returns how many there were; a
/// file that does not exist has none.
///
/// # Errors
/// The file cannot be read or replaced; it is unchanged then.
pub fn sessions<S: std::hash::BuildHasher>(
    path: &Path,
    sessions: &HashSet<String, S>,
) -> std::io::Result<usize> {
    let mut gz = path.as_os_str().to_owned();
    gz.push(".gz");
    let gz = PathBuf::from(gz);
    while_closed(|| {
        let mut blanked = 0;
        if let Some(bytes) = read(path)? {
            let (out, n) = without(&bytes, sessions);
            if n > 0 {
                replace(path, &out)?;
            }
            blanked += n;
        }
        if let Some(bytes) = read(&gz)? {
            let mut plain = Vec::new();
            flate2::read::MultiGzDecoder::new(bytes.as_slice()).read_to_end(&mut plain)?;
            let (out, n) = without(&plain, sessions);
            if n > 0 {
                let mut enc =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                enc.write_all(&out)?;
                replace(&gz, &enc.finish()?)?;
            }
            blanked += n;
        }
        Ok(blanked)
    })
}

fn read(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A line that cannot be parsed stays: nothing says whose it is.
fn without<S: std::hash::BuildHasher>(
    jsonl: &[u8],
    sessions: &HashSet<String, S>,
) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(jsonl.len());
    let mut blanked = 0;
    for line in jsonl.split_inclusive(|b| *b == b'\n') {
        let theirs = serde_json::from_slice::<Value>(line)
            .ok()
            .and_then(|v| Some(sessions.contains(v.get("rootSessionId")?.as_str()?)))
            .unwrap_or(false);
        if theirs {
            blanked += 1;
            out.extend_from_slice(BLANK);
            if line.ends_with(b"\n") {
                out.push(b'\n');
            }
        } else {
            out.extend_from_slice(line);
        }
    }
    (out, blanked)
}

/// All of `bytes` or the file as it was.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(".rewrite");
    let next = PathBuf::from(name);
    let written = (|| {
        let mode = std::fs::metadata(path)?.permissions();
        let mut f = std::fs::File::create(&next)?;
        f.set_permissions(mode)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&next, path)
    })();
    if written.is_err() {
        drop(std::fs::remove_file(&next));
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(session: &str) -> String {
        format!(
            "{{\"schemaVersion\":1,\"rootSessionId\":\"{session}\",\"userMessage\":\"text of {session}\"}}\n"
        )
    }

    #[test]
    fn only_the_deleted_records_go_and_every_line_keeps_its_number() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("2026-12-01.jsonl");
        let gone = HashSet::from(["a".to_owned()]);
        assert_eq!(sessions(&path, &gone).unwrap(), 0, "no file yet");
        let day = [
            record("a"),
            record("b"),
            "broken a\n".into(),
            record("a"),
            record("c"),
        ]
        .concat();
        let want = ["{}\n", &record("b"), "broken a\n", "{}\n", &record("c")].concat();
        std::fs::write(&path, &day).unwrap();
        assert_eq!(sessions(&path, &gone).unwrap(), 2);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
        assert_eq!(sessions(&path, &gone).unwrap(), 0, "again changes nothing");

        std::fs::remove_file(&path).unwrap();
        let gz = dir.path().join("2026-12-01.jsonl.gz");
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(day.as_bytes()).unwrap();
        std::fs::write(&gz, enc.finish().unwrap()).unwrap();
        assert_eq!(sessions(&path, &gone).unwrap(), 2);
        let mut text = String::new();
        flate2::read::GzDecoder::new(std::fs::read(&gz).unwrap().as_slice())
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, want);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "nothing left beside it"
        );
    }
}
