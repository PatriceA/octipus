//! Which pull request a session is about. A pull request an agent opens
//! through the `github` tool, or with `gh pr create` in the shell, is linked
//! to the session it ran in; the owner links and unlinks the rest by hand.
//! What happens to a linked pull request is the server's sweep.

use serde_json::{Map, Value};
use sqlx::PgPool;

/// A pull request on github.com.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    /// `owner/name`.
    pub repo: String,
    pub number: i32,
}

impl PullRequest {
    #[must_use]
    pub fn url(&self) -> String {
        format!("https://github.com/{}/pull/{}", self.repo, self.number)
    }

    /// `https://github.com/owner/name/pull/N`, with what a browser adds after
    /// the number (`/files`, `?…`, `#…`); anything else is `None`. Only
    /// github.com: no other forge's address is ever asked.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let rest = text.trim().strip_prefix("https://github.com/")?;
        let rest = rest.split(['?', '#']).next()?;
        let mut parts = rest.split('/');
        let (owner, name) = (parts.next()?, parts.next()?);
        if parts.next()? != "pull" {
            return None;
        }
        let number = parts.next()?;
        let part = |p: &str| {
            (1..=100).contains(&p.len())
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
                && p.bytes().any(|b| b != b'.')
        };
        if !part(owner) || !part(name) || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Self {
            repo: format!("{owner}/{name}"),
            number: number.parse().ok().filter(|n| *n > 0)?,
        })
    }
}

/// The pull request whose address, alone on its line, ends `output`, as
/// `gh pr create` does. One further up is a body or a listing it showed.
fn printed(output: &str) -> Option<PullRequest> {
    let line = output
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    PullRequest::parse(line).filter(|p| p.url().eq_ignore_ascii_case(line))
}

/// The pull request a successful tool call opened.
#[must_use]
pub fn opened_by(
    tool: &str,
    name: &str,
    args: &Map<String, Value>,
    result: &Value,
) -> Option<PullRequest> {
    match (tool, name) {
        ("github", "pr_create") => printed(result.get("output")?.as_str()?),
        ("shell", "run") => {
            let command = args.get("command")?.as_str()?;
            let words: Vec<&str> = command.split_whitespace().collect();
            let creates = words.windows(3).any(|w| w == ["gh", "pr", "create"]);
            // These only show: nothing is opened.
            let shows = words
                .iter()
                .any(|w| w.starts_with("--dry-run") || *w == "--help");
            if !creates || shows || result.get("exitCode").and_then(Value::as_i64) != Some(0) {
                return None;
            }
            printed(result.get("stdout")?.as_str()?)
        }
        _ => None,
    }
}

/// Link `pr`, opened by an agent, to `session` (a chat that exists; anything
/// else links nothing). One already linked stays as it is.
///
/// # Errors
/// The database error.
pub async fn record_opened(
    db: &PgPool,
    session: &str,
    pr: &PullRequest,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO session_pull_requests (session_id, repo, number, source)
         SELECT id, $2, $3, 'agent' FROM sessions WHERE id::text = $1 AND kind = 'chat'
         ON CONFLICT DO NOTHING",
    )
    .bind(session)
    .bind(&pr.repo)
    .bind(pr.number)
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pr(repo: &str, number: i32) -> PullRequest {
        PullRequest {
            repo: repo.into(),
            number,
        }
    }

    #[test]
    fn only_a_github_pull_request_address_is_one() {
        let p = PullRequest::parse;
        assert_eq!(p("https://github.com/o/r/pull/7"), Some(pr("o/r", 7)));
        assert_eq!(
            p(" https://github.com/a-b/c.d_e/pull/12/files?x=1#y\n"),
            Some(pr("a-b/c.d_e", 12))
        );
        for not in [
            "http://github.com/o/r/pull/7",
            "https://github.com.evil.test/o/r/pull/7",
            "https://evil.test/o/r/pull/7",
            "https://github.com/o/r/issues/7",
            "https://github.com/o/../pull/7",
            "https://github.com/o/r/pull/0",
            "https://github.com/o/r/pull/x",
            "https://github.com/o/r/pull/99999999999",
            "https://user@github.com/o/r/pull/7",
            "o/r#7",
        ] {
            assert_eq!(p(not), None, "{not}");
        }
    }

    #[test]
    fn a_pull_request_counts_as_opened_only_by_a_command_that_opens_one() {
        let shell = |command: &str, code: i64, stdout: &str| {
            let args = json!({ "command": command });
            opened_by(
                "shell",
                "run",
                args.as_object().unwrap(),
                &json!({ "exitCode": code, "stdout": stdout }),
            )
        };
        let url = "Creating pull request\nhttps://github.com/o/r/pull/3\n";
        assert_eq!(
            shell("cd r && gh pr create --fill", 0, url),
            Some(pr("o/r", 3))
        );
        assert_eq!(shell("gh pr create --fill", 1, url), None);
        assert_eq!(shell("gh pr view 3", 0, url), None);
        assert_eq!(
            shell("echo see https://github.com/o/r/pull/3", 0, url),
            None
        );
        // A mention inside a line is no address gh printed.
        assert_eq!(
            shell("gh pr create", 0, "see https://github.com/o/r/pull/3 first"),
            None
        );
        assert_eq!(
            opened_by(
                "github",
                "pr_create",
                &Map::new(),
                &json!({ "output": "https://github.com/o/r/pull/4" })
            ),
            Some(pr("o/r", 4))
        );
        assert_eq!(
            opened_by(
                "github",
                "pr_view",
                &Map::new(),
                &json!({ "output": "https://github.com/o/r/pull/4" })
            ),
            None
        );
    }

    /// What a command only shows, or prints after `gh`, is not a pull request
    /// it opened.
    #[test]
    fn a_dry_run_or_a_later_commands_output_links_nothing() {
        let opened = |command: &str, stdout: &str| {
            let args = json!({ "command": command });
            opened_by(
                "shell",
                "run",
                args.as_object().unwrap(),
                &json!({ "exitCode": 0, "stdout": stdout }),
            )
        };
        let url = "https://github.com/o/r/pull/3";
        let body = format!("title: x\nbody:\n{url}\n");
        assert_eq!(opened("gh pr create --dry-run --fill", &body), None);
        assert_eq!(opened("gh pr create --help", &body), None);
        assert_eq!(
            opened(
                "gh pr create --fill; cat notes.md",
                &format!("{url}\nmore\n")
            ),
            None
        );
        assert_eq!(
            opened("git push && gh pr create --fill", &format!("{url}\n\n")),
            Some(pr("o/r", 3))
        );
    }
}
