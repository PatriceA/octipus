//! Vault entries that hold a reference instead of a value: the value stays in
//! 1Password (`op://vault/item/field`) or Bitwarden Secrets Manager
//! (`bws://id`) and is read when it is used.
//!
//! The vendors' command-line tools read it, with an access token from the vault
//! of the entry's owner. The tool's own login on this machine is never used:
//! with it, every account here could read the operator's passwords.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use octipus_security::vault::VaultKeys;
use serde_json::Value;
use sqlx::PgPool;

use crate::routes::vault;

/// Read again after this long. A family account of 1Password allows 1000 reads
/// a day, and one `op read` takes three.
const FRESH: Duration = Duration::from_mins(15);
/// A failure is not repeated at once: agents ask in a loop.
const FAILED: Duration = Duration::from_secs(30);
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_VALUE: usize = 64 * 1024;

#[derive(Debug, PartialEq)]
enum Reference {
    OnePassword(String),
    Bitwarden { server: Option<String>, id: String },
}

/// The reference that `value` is; `None` for an ordinary value, an error for
/// one that starts like a reference and is none.
fn parse(value: &str) -> Option<Result<Reference, &'static str>> {
    let value = value.trim();
    let fits = value.len() <= 1000 && !value.chars().any(char::is_control);
    if let Some(rest) = value.strip_prefix("op://") {
        let parts: Vec<&str> = rest.split('?').next().unwrap_or(rest).split('/').collect();
        let ok = fits && matches!(parts.len(), 3 | 4) && parts.iter().all(|p| !p.trim().is_empty());
        return Some(if ok {
            Ok(Reference::OnePassword(value.to_owned()))
        } else {
            Err("A 1Password reference looks like op://vault/item/field")
        });
    }
    let rest = value.strip_prefix("bws://")?;
    let (server, id) = match rest.rsplit_once('/') {
        Some((host, id)) => (Some(format!("https://{host}")), id),
        None => (None, rest),
    };
    let origin =
        |s: &String| url::Url::parse(s).is_ok_and(|u| u.origin().ascii_serialization() == *s);
    let ok = fits && uuid::Uuid::parse_str(id).is_ok() && server.as_ref().is_none_or(origin);
    Some(if ok {
        Ok(Reference::Bitwarden {
            server,
            id: id.to_owned(),
        })
    } else {
        Err(
            "A Bitwarden reference looks like bws://secret-id or bws://vault.bitwarden.eu/secret-id",
        )
    })
}

impl Reference {
    /// The tool, and the vault entry with its access token.
    fn tool(&self) -> (&'static str, &'static str) {
        match self {
            Self::OnePassword(_) => ("op", "OP_SERVICE_ACCOUNT_TOKEN"),
            Self::Bitwarden { .. } => ("bws", "BWS_ACCESS_TOKEN"),
        }
    }

    async fn read(&self, token: &str) -> Result<String, String> {
        let (program, variable) = self.tool();
        let args: Vec<&str> = match self {
            Self::OnePassword(reference) => vec!["read", "--no-newline", reference],
            Self::Bitwarden { server, id } => {
                let mut args = vec!["secret", "get", id, "--output", "json", "--color", "no"];
                if let Some(server) = server {
                    // The user names the server, so it is not for looking
                    // around in the network of this machine.
                    octipus_models::ssrf::validate_external_url(
                        server,
                        &octipus_models::ssrf::system_resolve,
                    )
                    .await
                    .map_err(|_| "The Bitwarden server is not a public address")?;
                    args.extend(["--server-url", server]);
                }
                args
            }
        };
        let out = run(program, &args, (variable, token)).await?;
        let value = match self {
            Self::OnePassword(_) => out,
            Self::Bitwarden { .. } => serde_json::from_str::<Value>(&out)
                .ok()
                .and_then(|v| v["value"].as_str().map(str::to_owned))
                .ok_or("bws gave no secret")?,
        };
        // Like a value typed into the vault.
        let value = value.trim();
        if value.is_empty() {
            return Err("The secret is empty".into());
        }
        Ok(value.to_owned())
    }
}

/// Run `program` with nothing of this process but the path, the proxy and the
/// certificates, in an empty home folder that goes away afterwards.
async fn run(program: &str, args: &[&str], token: (&str, &str)) -> Result<String, String> {
    const PASSED: [&str; 7] = [
        "PATH",
        "HTTPS_PROXY",
        "https_proxy",
        "NO_PROXY",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ];
    let home = tempfile::tempdir().map_err(|e| format!("No temporary folder: {e}"))?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(
            PASSED
                .iter()
                .filter_map(|k| Some((k, std::env::var_os(k)?))),
        )
        .env("HOME", home.path())
        // Else `op` leaves a background process behind that keeps a cache.
        .env("OP_CACHE", "false")
        .env(token.0, token.1)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = command
        .spawn()
        .map_err(|_| format!("The program \"{program}\" is not installed on the Octipus server"))?;
    let out = tokio::time::timeout(TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| format!("{program} did not answer in time"))?
        .map_err(|e| format!("{program}: {e}"))?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr).replace(token.1, "[token]");
        return Err(format!("{program}: {}", complaint(&text)));
    }
    if out.stdout.len() > MAX_VALUE {
        return Err("The secret is too long".into());
    }
    String::from_utf8(out.stdout).map_err(|_| "The secret is not text".into())
}

/// The line of a tool's error output that says what is wrong.
fn complaint(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("0: ").or_else(|| l.strip_prefix("[ERROR] ")))
        .or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("failed without a message");
    line.chars().take(300).collect()
}

struct Read {
    at: Instant,
    result: Result<String, String>,
    /// The last value that was read, also when reading it again failed.
    last: Option<String>,
}

type Slot = Arc<tokio::sync::Mutex<Option<Read>>>;

/// What was read, by entry and reference. One reader at a time per entry; the
/// others wait for its answer.
static READ: LazyLock<Mutex<HashMap<(String, String), Slot>>> = LazyLock::new(Mutex::default);

/// The owner's access token for the tool of `reference`.
async fn token(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    reference: &Reference,
) -> Result<String, String> {
    let (_, name) = reference.tool();
    let missing = || format!("Save the access token for it as a secret named {name}");
    let token = vault::get_stored(db, keys, owner, name)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(missing)?;
    if parse(&token).is_some() {
        return Err(format!("{name} must be the token itself, not a reference"));
    }
    Ok(token)
}

/// The value of the entry `(owner, id)` with the plaintext `plain`: the
/// plaintext itself, or what its reference leads to.
pub(crate) async fn resolve(
    db: &PgPool,
    keys: &VaultKeys,
    entry: (&str, &str),
    plain: &str,
) -> Result<String, String> {
    let Some(reference) = parse(plain) else {
        return Ok(plain.to_owned());
    };
    let reference = reference?;
    let slot = slot(entry.1, plain);
    let mut slot = slot.lock().await;
    if let Some(read) = &*slot {
        let keep = if read.result.is_ok() { FRESH } else { FAILED };
        if read.at.elapsed() < keep {
            return read.result.clone();
        }
    }
    let result = match token(db, keys, entry.0, &reference).await {
        Ok(token) => reference.read(&token).await,
        Err(e) => Err(e),
    };
    if let Err(error) = &result {
        tracing::warn!(
            error,
            credential_id = entry.1,
            "A secret reference could not be read"
        );
    }
    let last = slot.take().and_then(|read| read.last);
    *slot = Some(Read {
        at: Instant::now(),
        last: result.clone().ok().or(last),
        result: result.clone(),
    });
    result
}

/// What to hide of the entry in a text. A reference is read once for this, not
/// again when it is old: views ask for it every few seconds.
pub(crate) async fn hidden(
    db: &PgPool,
    keys: &VaultKeys,
    entry: (&str, &str),
    plain: &str,
) -> Option<String> {
    parse(plain)?.ok()?;
    if let Some(read) = &*slot(entry.1, plain).lock().await {
        return read.last.clone();
    }
    resolve(db, keys, entry, plain).await.ok()
}

fn slot(id: &str, plain: &str) -> Slot {
    let mut read = READ.lock().unwrap_or_else(PoisonError::into_inner);
    // An entry has one reference: an older one is not needed any more.
    read.retain(|(entry, text), _| entry != id || text == plain);
    Arc::clone(read.entry((id.to_owned(), plain.to_owned())).or_default())
}

/// Why `value` cannot be saved for `owner`: a reference that leads nowhere.
pub(crate) async fn refusal(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    value: &str,
) -> Option<String> {
    let reference = match parse(value)? {
        Ok(reference) => reference,
        Err(error) => return Some(error.into()),
    };
    match token(db, keys, owner, &reference).await {
        Ok(token) => reference.read(&token).await.err(),
        Err(error) => Some(error),
    }
}

#[cfg(test)]
#[path = "secret_refs_pg_tests.rs"]
mod pg_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_are_told_from_values() {
        for value in ["sk-123", "https://example.com", "x op://a/b/c", ""] {
            assert!(parse(value).is_none(), "{value}");
        }
        let one = "op://Work/Weather API/section/key?attribute=otp";
        assert_eq!(
            parse(&format!(" {one}\n")),
            Some(Ok(Reference::OnePassword(one.into())))
        );
        let id = "be8e0ad8-d545-4017-a55a-b02f014d4158";
        let bitwarden = |server: Option<&str>| {
            Some(Ok(Reference::Bitwarden {
                server: server.map(str::to_owned),
                id: id.into(),
            }))
        };
        assert_eq!(parse(&format!("bws://{id}")), bitwarden(None));
        assert_eq!(
            parse(&format!("bws://vault.bitwarden.eu/{id}")),
            bitwarden(Some("https://vault.bitwarden.eu"))
        );
        for value in [
            "op://a/b".to_owned(),
            "op://a//c".into(),
            "op://a/b/c\nd".into(),
            "bws://not-an-id".into(),
            format!("bws://user@host/{id}"),
            format!("bws://host/path/{id}"),
        ] {
            assert!(matches!(parse(&value), Some(Err(_))), "{value}");
        }
    }

    #[test]
    fn a_tools_complaint_is_one_line() {
        assert_eq!(
            complaint("Error: \n   0: invalid_client\n\nLocation:\n   main.rs:68"),
            "invalid_client"
        );
        assert_eq!(
            complaint("No accounts\n[ERROR] 2026/12/24 13:18:42 could not read"),
            "2026/12/24 13:18:42 could not read"
        );
    }
}
