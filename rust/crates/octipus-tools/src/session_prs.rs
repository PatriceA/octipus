//! Which pull request a session is about. A pull request an agent opens
//! through the `github` tool, or with `gh pr create` in the shell, is linked
//! to the session it ran in; the owner links and unlinks the rest by hand.
//! What happens to a linked pull request is the server's sweep.

use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::cli_agent::command::words;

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

/// The words of the command `rest` goes on with, quotes removed.
fn own_words(rest: &str) -> Vec<String> {
    let mut end = 0;
    words(rest)
        .into_iter()
        .take_while(|&(start, next, _)| {
            // `>&`, `<&` and `&>` redirect: they end no command.
            let between = rest[end..start]
                .replace(">&", "")
                .replace("<&", "")
                .replace("&>", "");
            end = next;
            !between.contains([';', '&', '|', '\n']) && !rest[start..].starts_with('#')
        })
        .map(|(_, _, word)| word)
        .collect()
}

/// Whether `line` runs a `gh pr create` that opens one: `--dry-run` and
/// `--help` among its own flags only show. Quotes are read from the command
/// on, so one left open in a comment or a heredoc above hides nothing. In
/// doubt it opens: only the address that ends the output is linked.
fn creates(line: &str) -> bool {
    // An operator ends a word too: `cd r;gh pr create|cat`.
    let words: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || ";&|<>()".contains(c))
        .filter(|word| !word.is_empty())
        .collect();
    words.windows(3).any(|w| {
        // Each word is a part of `line`.
        let after = w[2].as_ptr().addr() - line.as_ptr().addr() + w[2].len();
        w == ["gh", "pr", "create"]
            && !own_words(&line[after..])
                .iter()
                .any(|w| w == "--dry-run" || w.starts_with("--dry-run=") || w == "--help")
    })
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
            if !creates(command) || result.get("exitCode").and_then(Value::as_i64) != Some(0) {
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

    /// Only the flags of `gh pr create` itself say that it opens nothing.
    #[test]
    fn another_commands_flags_and_quoted_text_do_not_hide_a_pull_request() {
        let url = "https://github.com/o/r/pull/3\n";
        let opened = |command: &str| {
            let args = json!({ "command": command });
            opened_by(
                "shell",
                "run",
                args.as_object().unwrap(),
                &json!({ "exitCode": 0, "stdout": url }),
            )
        };
        for opens in [
            "gh pr create --title \"fix --dry-run output\" --fill",
            "gh pr create --body 'see --help' --fill",
            "cargo publish --dry-run && gh pr create --fill",
            "gh pr create --fill 2>&1 | tee out.log; npm --help >/dev/null",
            "gh pr create --fill\nterraform --help",
        ] {
            assert_eq!(opened(opens), Some(pr("o/r", 3)), "{opens}");
        }
        for shows in [
            "gh pr create --fill 2>&1 --dry-run",
            "gh pr create \\\n  --dry-run --fill",
            "true && gh pr create --dry-run=true | cat",
            "echo \"gh pr create\"",
        ] {
            assert_eq!(opened(shows), None, "{shows}");
        }
    }

    /// An apostrophe in a comment or a heredoc hides nothing after it.
    #[test]
    fn a_quote_left_open_above_the_command_does_not_hide_it() {
        let url = "https://github.com/o/r/pull/3\n";
        let opened = |command: &str| {
            let args = json!({ "command": command });
            opened_by(
                "shell",
                "run",
                args.as_object().unwrap(),
                &json!({ "exitCode": 0, "stdout": url }),
            )
        };
        for opens in [
            "# it's ready\ngh pr create --fill",
            "cat > body.md <<'EOF'\nThe PR's body.\nEOF\ngh pr create --body-file body.md",
            "gh pr create --fill # not a --dry-run",
            "# gh pr create --dry-run first\ngh pr create --fill",
            "cd r;gh pr create --fill",
            "true&&gh pr create|tail -1",
            "gh pr create;echo",
        ] {
            assert_eq!(opened(opens), Some(pr("o/r", 3)), "{opens}");
        }
        assert_eq!(opened("# it's a check\ngh pr create --dry-run"), None);
    }
}
