//! Whether a pull request merged, asked with the session owner's own access:
//!
//! - a chat of a shared space: the space's GitHub connection, never the
//!   host's login;
//! - else the owner's API connection to `https://api.github.com` (Secrets);
//! - else, for an administrator, the server's `gh` login, the one their
//!   agents open pull requests with.
//!
//! Only github.com is asked. The address is made from a checked `owner/name`
//! and number, goes out through the SSRF guard and follows no redirect.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use octipus_models::ssrf;
use octipus_tools::session_prs::PullRequest;
use serde_json::Value;
use sqlx::PgPool;

use crate::AppState;
use crate::routes::plugin_host::credential_connections::{
    Caller, authenticated, available, read_bounded,
};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ANSWER: usize = 2 * 1024 * 1024;
const NO_ACCESS: &str = "Octipus has no GitHub access of yours to check this with. Add an API connection to https://api.github.com under Secrets.";

/// Where GitHub is. A test puts its own server here.
#[derive(Clone, Debug)]
pub struct GitHub {
    /// The REST API's origin.
    pub api: String,
    /// The SSRF guard's judgement of an address.
    pub is_private_ip: fn(IpAddr) -> bool,
    /// The `gh` program.
    pub gh: PathBuf,
}

impl Default for GitHub {
    fn default() -> Self {
        Self {
            api: "https://api.github.com".into(),
            is_private_ip: ssrf::is_private_ip,
            gh: "gh".into(),
        }
    }
}

/// Whose access asks: the session's.
pub(super) struct Owner<'a> {
    pub user: &'a str,
    pub workspace: Option<&'a str>,
    /// The workspace is a shared space.
    pub shared: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Open,
    Merged,
    Closed,
}

impl State {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }
}

pub(super) struct Seen {
    pub state: State,
    pub title: Option<String>,
    pub head_sha: Option<String>,
    /// When it merged, as GitHub says.
    pub merged_at: Option<DateTime<Utc>>,
}

/// The fields of GitHub's answer for a pull request.
fn seen(text: &str) -> Result<Seen, String> {
    let unknown = || "GitHub's answer was not a pull request.".to_owned();
    let v: Value = serde_json::from_str(text).map_err(|_| unknown())?;
    let merged = v["merged"] == true || v["merged_at"].is_string();
    let state = match v["state"].as_str() {
        _ if merged => State::Merged,
        Some("open") => State::Open,
        Some("closed") => State::Closed,
        _ => return Err(unknown()),
    };
    Ok(Seen {
        state,
        title: v["title"].as_str().map(|t| t.chars().take(300).collect()),
        head_sha: v["head"]["sha"]
            .as_str()
            .filter(|s| (40..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_owned),
        merged_at: v["merged_at"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.to_utc()),
    })
}

/// What a status other than 200 means to the owner.
fn refused(status: u16) -> String {
    match status {
        401 | 403 => format!(
            "GitHub refused the request ({status}). Check that the token is valid and may read this repository."
        ),
        404 => "GitHub does not show this pull request to the account Octipus checks with (404). Check the link and that the token may read the repository.".to_owned(),
        300..=399 => "GitHub says the repository has moved. Link the pull request at its new address.".to_owned(),
        429 => "GitHub's rate limit is reached. Octipus tries again later.".to_owned(),
        _ => format!("GitHub answered {status}."),
    }
}

async fn answered(response: reqwest::Response) -> Result<Seen, String> {
    let status = response.status().as_u16();
    if status != 200 {
        return Err(refused(status));
    }
    seen(&read_bounded(response, MAX_ANSWER).await?)
}

fn headers() -> Vec<(String, String)> {
    [
        ("accept", "application/vnd.github+json"),
        ("user-agent", "octipus"),
        ("x-github-api-version", "2022-11-28"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .to_vec()
}

/// GitHub's current word on `pr`.
///
/// # Errors
/// Why it cannot be had, in words for the session's owner.
pub(super) async fn look(
    state: &Arc<AppState>,
    db: &PgPool,
    owner: &Owner<'_>,
    pr: &PullRequest,
) -> Result<Seen, String> {
    let asked = tokio::time::timeout(TIMEOUT, async {
        if owner.shared {
            with_space_token(state, db, owner, pr).await
        } else {
            with_own_access(state, db, owner, pr).await
        }
    });
    asked
        .await
        .unwrap_or_else(|_| Err("GitHub did not answer in time.".to_owned()))
}

fn path(pr: &PullRequest) -> String {
    format!("/repos/{}/pulls/{}", pr.repo, pr.number)
}

async fn with_space_token(
    state: &Arc<AppState>,
    db: &PgPool,
    owner: &Owner<'_>,
    pr: &PullRequest,
) -> Result<Seen, String> {
    let space = owner.workspace.ok_or(NO_ACCESS)?;
    let mut c = db.acquire().await.map_err(|e| e.to_string())?;
    // A member who left takes no token with them.
    let member: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid)",
    )
    .bind(space)
    .bind(owner.user)
    .fetch_one(&mut *c)
    .await
    .map_err(|e| e.to_string())?;
    if !member {
        return Err("The session's owner is no longer a member of this space.".to_owned());
    }
    let token = crate::turn_tools::space_github_token(state, &mut c, space)
        .await
        .ok_or("This space has no GitHub connection. A space owner can add one in the space's settings, under GitHub.")?;
    drop(c);
    let mut headers = headers();
    headers.push(("authorization".into(), format!("Bearer {token}")));
    let request = ssrf::Request {
        method: "GET".into(),
        headers,
        body: None,
    };
    let response = ssrf::fetch_guarded_response_with(
        &format!("{}{}", state.github.api, path(pr)),
        &request,
        0,
        &ssrf::system_resolve,
        state.github.is_private_ip,
        &|_, _| Ok(()),
    )
    .await
    .map_err(|e| format!("GitHub could not be reached: {e}"))?;
    answered(response).await
}

async fn with_own_access(
    state: &Arc<AppState>,
    db: &PgPool,
    owner: &Owner<'_>,
    pr: &PullRequest,
) -> Result<Seen, String> {
    let native = state.native.as_ref().ok_or(NO_ACCESS)?;
    let mut why = None;
    let origin = state.github.api.trim_end_matches('/');
    let connections = available(native, owner.user, owner.workspace)
        .await
        .map_err(|_| "Your API connections could not be read; see Secrets.".to_owned())?;
    let caller = Caller {
        user: owner.user.to_owned(),
        workspace: owner.workspace.map(str::to_owned),
        tool: "connections",
        agent: "session-pull-requests".into(),
        trusted_mcp_transport: false,
    };
    for connection in connections
        .iter()
        .filter(|p| p.http.as_ref().is_some_and(|h| h.origin == origin))
    {
        let tried = match authenticated(
            native,
            connection,
            &caller,
            &path(pr),
            "GET",
            headers(),
            None,
        )
        .await
        {
            Ok(sent) => answered(sent.response).await,
            Err(e) => Err(format!("The connection {} failed: {e}", connection.id)),
        };
        match tried {
            Ok(seen) => return Ok(seen),
            Err(e) => why = Some(e),
        }
    }
    let admin: Option<bool> = sqlx::query_scalar("SELECT is_admin FROM users WHERE id = $1::uuid")
        .bind(owner.user)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
    if admin == Some(true) && crate::cron::heartbeat::github_allowed(state, db, owner.user).await {
        match with_gh(state, pr).await {
            Ok(seen) => return Ok(seen),
            Err(e) => why = why.or(Some(e)),
        }
    }
    Err(why.unwrap_or_else(|| NO_ACCESS.to_owned()))
}

/// `gh api` with the server's own login, to github.com only.
async fn with_gh(state: &AppState, pr: &PullRequest) -> Result<Seen, String> {
    let mut cmd = tokio::process::Command::new(&state.github.gh);
    cmd.args(["api", "--hostname", "github.com"])
        .arg(path(pr).trim_start_matches('/'))
        .env_clear()
        .envs(octipus_tools::git::child_env_keeping(&[
            "GH_TOKEN",
            "GITHUB_TOKEN",
        ]))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = cmd
        .output()
        .await
        .map_err(|e| format!("The server's gh command could not run: {e}"))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        let first: String = said
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        return Err(format!(
            "The server's GitHub login could not read it: {first}"
        ));
    }
    seen(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pull_request_is_merged_only_when_github_says_so() {
        let state = |text: &str| seen(text).map(|s| s.state);
        assert_eq!(state(r#"{"state":"open","merged":false}"#), Ok(State::Open));
        assert_eq!(
            state(r#"{"state":"closed","merged":false,"merged_at":null}"#),
            Ok(State::Closed)
        );
        assert_eq!(
            state(r#"{"state":"closed","merged":true}"#),
            Ok(State::Merged)
        );
        assert_eq!(
            state(r#"{"state":"closed","merged_at":"2026-01-01T00:00:00Z"}"#),
            Ok(State::Merged)
        );
        assert!(state(r#"{"message":"Not Found"}"#).is_err());
        assert!(state("<html>").is_err());
    }
}
