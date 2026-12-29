//! Managed device login is scoped to the current user's isolated Codex home.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use octipus_tools::cli_agent::worker::{
    CredentialOwner, cli_env_for, cli_quota_key, cli_tool_for, personal_codex_home,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines};
use tokio::sync::watch;

use crate::AppState;
use crate::agent_host::{AgentSettings, install_root};
use crate::pipeline::{Principal, Reply};

const DEVICE_URL: &str = "https://auth.openai.com/codex/device";
const LOGIN_LIMIT: Duration = Duration::from_mins(15);
const RESULT_TTL: Duration = Duration::from_mins(10);

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum Status {
    #[default]
    Idle,
    Starting,
    Pending {
        #[serde(rename = "verificationUrl")]
        verification_url: &'static str,
        #[serde(rename = "userCode")]
        user_code: String,
    },
    Cancelling,
    Ready,
    Failed {
        message: &'static str,
    },
}

struct Attempt {
    created: Instant,
    status: Status,
    cancel: watch::Sender<bool>,
}

#[derive(Default)]
pub(crate) struct Logins(Mutex<HashMap<String, Attempt>>);

impl Logins {
    fn set(&self, user: &str, status: Status) {
        if let Some(attempt) = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(user)
        {
            if attempt.status == Status::Cancelling && matches!(status, Status::Pending { .. }) {
                return;
            }
            attempt.status = status;
            attempt.created = Instant::now();
        }
    }

    fn status(&self, user: &str) -> Status {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(user)
            .filter(|a| !terminal(&a.status) || a.created.elapsed() < RESULT_TTL)
            .map_or_else(Status::default, |a| a.status.clone())
    }

    fn commit(
        &self,
        user: &str,
        staged: &std::path::Path,
        destination: &std::path::Path,
    ) -> Result<bool, &'static str> {
        let mut logins = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(attempt) = logins.get_mut(user) else {
            return Ok(false);
        };
        if attempt.status == Status::Cancelling {
            return Ok(false);
        }
        let error = "Could not store your personal Codex sign-in";
        #[cfg(not(unix))]
        let directory = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let directory = {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut directory = std::fs::DirBuilder::new();
            directory.mode(0o700);
            directory
        };
        match directory.create(destination) {
            Ok(()) => {}
            Err(err)
                if err.kind() == std::io::ErrorKind::AlreadyExists
                    && std::fs::symlink_metadata(destination).is_ok_and(|m| m.is_dir()) => {}
            Err(_) => return Err(error),
        }
        let source = staged.join("auth.json");
        if !std::fs::symlink_metadata(&source).is_ok_and(|m| m.is_file()) {
            return Err(error);
        }
        std::fs::rename(source, destination.join("auth.json")).map_err(|_| error)?;
        attempt.status = Status::Ready;
        attempt.created = Instant::now();
        Ok(true)
    }

    fn current(&self, root: &Path, user: &str) -> Status {
        match self.status(user) {
            Status::Idle | Status::Ready => {
                if has_saved_login(root, user) {
                    Status::Ready
                } else {
                    Status::Idle
                }
            }
            status => status,
        }
    }
}

/// The vendor's auth file is installed atomically by `commit`. Its presence
/// records setup, while the app-server remains responsible for token validity.
fn has_saved_login(root: &Path, user: &str) -> bool {
    let Some(home) = personal_codex_home(root, user) else {
        return false;
    };
    home.ancestors()
        .take_while(|path| *path != root)
        .all(|path| std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()))
        && std::fs::symlink_metadata(home.join("auth.json"))
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

pub(super) async fn ready(state: &AppState, user: &str) -> bool {
    let root = install_root(&AgentSettings::read(state).await.root);
    state.codex_logins.current(&root, user) == Status::Ready
}

fn terminal(status: &Status) -> bool {
    matches!(status, Status::Idle | Status::Ready | Status::Failed { .. })
}

fn response(status: StatusCode, body: Value) -> Response {
    let mut res = Reply::status(status, body).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn unauthorized() -> Response {
    response(
        StatusCode::UNAUTHORIZED,
        json!({"error": "Authentication required"}),
    )
}

pub(crate) async fn start(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Response {
    let Some(user) = p.user.map(|u| u.id) else {
        return unauthorized();
    };
    let (cancel, receiver) = watch::channel(false);
    {
        let mut logins = state
            .codex_logins
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        logins.retain(|_, attempt| {
            !terminal(&attempt.status) || attempt.created.elapsed() < RESULT_TTL
        });
        if logins.get(&user).is_some_and(|a| !terminal(&a.status)) {
            return response(
                StatusCode::CONFLICT,
                json!({"error": "A Codex sign-in is already in progress"}),
            );
        }
        if logins.len() >= 512 || logins.values().filter(|a| !terminal(&a.status)).count() >= 16 {
            return response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "Too many Codex sign-ins. Try again shortly."}),
            );
        }
        logins.insert(
            user.clone(),
            Attempt {
                created: Instant::now(),
                status: Status::Starting,
                cancel,
            },
        );
    }
    tokio::spawn(async move {
        let status = match run(&state, &user, receiver).await {
            Ok(true) => return,
            Ok(false) => Status::Idle,
            Err(message) => Status::Failed { message },
        };
        state.codex_logins.set(&user, status);
    });
    response(StatusCode::ACCEPTED, json!(Status::Starting))
}

pub(crate) async fn status(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Response {
    let Some(user) = p.user.map(|u| u.id) else {
        return unauthorized();
    };
    let root = install_root(&AgentSettings::read(&state).await.root);
    response(
        StatusCode::OK,
        json!(state.codex_logins.current(&root, &user)),
    )
}

pub(crate) async fn cancel(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Response {
    let Some(user) = p.user.map(|u| u.id) else {
        return unauthorized();
    };
    {
        let mut logins = state
            .codex_logins
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(attempt) = logins.get_mut(&user).filter(|a| !terminal(&a.status)) {
            attempt.status = Status::Cancelling;
            attempt.cancel.send_replace(true);
        }
    }
    let root = install_root(&AgentSettings::read(&state).await.root);
    let status = state.codex_logins.current(&root, &user);
    response(StatusCode::OK, json!(status))
}

async fn run(
    state: &AppState,
    user: &str,
    mut cancel: watch::Receiver<bool>,
) -> Result<bool, &'static str> {
    let root = install_root(&AgentSettings::read(state).await.root);
    let tool = cli_tool_for("cli/codex").ok_or("Codex CLI is unavailable")?;
    let context = crate::routes::settings::ctx(state)
        .await
        .map_err(|_| "Could not load Codex installation settings")?;
    let binary = crate::routes::onboarding::summary::cli_binary(&context, tool.name)
        .await
        .ok_or("Codex CLI is not installed on this server")?;
    if *cancel.borrow() {
        return Ok(false);
    }
    // Use the worker's personal home and no install credentials or host keychain.
    let process = ["HOME", "PATH", "LANG", "TZ", "TMPDIR"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok().map(|value| (k.to_owned(), value)))
        .collect();
    let owner = CredentialOwner {
        user_id: user.to_owned(),
        token: None,
    };
    let mut env = cli_env_for(Some(&owner), tool, &Vec::new(), false, &process, &root)
        .map_err(|_| "Could not prepare your personal Codex home")?;
    let home = env
        .iter()
        .find(|(k, _)| k == "HOME")
        .map(|(_, v)| v.clone())
        .ok_or("Personal CLI home is unavailable")?;
    let codex_home = env
        .iter_mut()
        .find(|(k, _)| k == "CODEX_HOME")
        .map(|(_, v)| v)
        .ok_or("Personal Codex home is unavailable")?;
    let destination = std::path::PathBuf::from(&*codex_home);
    // Do not let a cancelled or failed attempt replace an existing login.
    let staged = tempfile::Builder::new()
        .prefix(".codex-sign-in-")
        .tempdir_in(&home)
        .map_err(|_| "Could not create a private Codex sign-in directory")?;
    *codex_home = staged
        .path()
        .to_str()
        .ok_or("Invalid personal Codex home")?
        .to_owned();
    let mut child = tokio::process::Command::new(binary)
        .args(["-c", "cli_auth_credentials_store=\"file\"", "app-server"])
        .current_dir(home)
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "Could not start Codex CLI. Verify the server installation.")?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or("Codex login input is unavailable")?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Codex login output is unavailable")?;
    let result = tokio::select! {
        biased;
        _ = cancel.wait_for(|requested| *requested) => Ok(false),
        result = tokio::time::timeout(LOGIN_LIMIT, authenticate(&mut stdin, BufReader::new(stdout), |status| {
            state.codex_logins.set(user, status);
        })) => result.unwrap_or(Err("Codex sign-in timed out. Start again for a new code.")).map(|()| true),
    };
    // Close the process on completion and cancellation, and reap it before starting another attempt.
    let _ = child.kill().await;
    if !result?
        || !state
            .codex_logins
            .commit(user, staged.path(), &destination)?
    {
        return Ok(false);
    }
    // A replacement login can be another ChatGPT account with its own limits.
    let key = cli_quota_key(tool.quota_provider, Some(&owner));
    if let Ok(db) = state.db()
        && let Err(error) = sqlx::query("DELETE FROM kv_store WHERE key IN ($1, $2)")
            .bind(format!("quota:{key}"))
            .bind(format!("usage:{key}"))
            .execute(db)
            .await
    {
        tracing::warn!(%error, "Could not clear previous personal Codex quota after sign-in");
    }
    Ok(true)
}

async fn send(stdin: &mut (impl AsyncWrite + Unpin), message: Value) -> Result<(), &'static str> {
    let payload = format!("{message}\n");
    stdin
        .write_all(payload.as_bytes())
        .await
        .map_err(|_| "Codex login connection closed")
}

async fn message(lines: &mut Lines<impl AsyncBufRead + Unpin>) -> Result<Value, &'static str> {
    let line = lines
        .next_line()
        .await
        .map_err(|_| "Could not read the Codex login response")?
        .ok_or("Codex ended the sign-in before it was confirmed")?;
    serde_json::from_str(&line).map_err(|_| "Codex returned an invalid sign-in response")
}

async fn result(
    lines: &mut Lines<impl AsyncBufRead + Unpin>,
    id: u64,
) -> Result<Value, &'static str> {
    loop {
        let mut msg = message(lines).await?;
        if msg["id"] == id {
            return msg.as_object_mut().and_then(|m| m.remove("result"))
                .ok_or("Codex rejected sign-in. Check that the CLI supports device codes and your ChatGPT account allows them.");
        }
    }
}

async fn authenticate(
    stdin: &mut (impl AsyncWrite + Unpin),
    reader: impl AsyncBufRead + Unpin,
    pending: impl FnOnce(Status),
) -> Result<(), &'static str> {
    let mut lines = reader.lines();
    send(
        stdin,
        json!({"id": 1, "method": "initialize", "params": {
            "clientInfo": {"name": "octipus", "version": env!("CARGO_PKG_VERSION")}
        }}),
    )
    .await?;
    result(&mut lines, 1).await?;
    send(stdin, json!({"method": "initialized", "params": {}})).await?;
    send(
        stdin,
        json!({"id": 2, "method": "account/login/start", "params": {"type": "chatgptDeviceCode"}}),
    )
    .await?;
    let started = result(&mut lines, 2).await?;
    let login_id = started["loginId"]
        .as_str()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .ok_or("Codex returned an invalid sign-in identifier")?;
    let code = started["userCode"]
        .as_str()
        .filter(|s| {
            (4..=36).contains(&s.len())
                && s.bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'-')
        })
        .ok_or("Codex returned an invalid sign-in code")?;
    if started["type"] != "chatgptDeviceCode" || started["verificationUrl"] != DEVICE_URL {
        return Err("Codex returned an unsupported verification page");
    }
    pending(Status::Pending {
        verification_url: DEVICE_URL,
        user_code: code.to_owned(),
    });
    loop {
        let msg = message(&mut lines).await?;
        if msg["method"] == "account/login/completed" && msg["params"]["loginId"] == login_id {
            return if msg["params"]["success"] == true {
                Ok(())
            } else {
                Err("Codex sign-in failed. Check your ChatGPT account and try again.")
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGIN_ID: &str = "22572792-f776-4576-adc1-638a35984079";

    #[tokio::test]
    async fn device_login_requires_matching_completion_and_exposes_only_the_code() {
        let (client, server) = tokio::io::duplex(8192);
        let (client_read, mut client_write) = tokio::io::split(client);
        let (server_read, mut server_write) = tokio::io::split(server);
        let mut requests = BufReader::new(server_read).lines();
        let fake_server = async {
            assert_eq!(
                message(&mut requests).await.unwrap()["method"],
                "initialize"
            );
            send(&mut server_write, json!({"id": 1, "result": {}}))
                .await
                .unwrap();
            assert_eq!(
                message(&mut requests).await.unwrap()["method"],
                "initialized"
            );
            let start = message(&mut requests).await.unwrap();
            assert_eq!(start["method"], "account/login/start");
            assert_eq!(start["params"], json!({"type": "chatgptDeviceCode"}));
            send(
                &mut server_write,
                json!({"id": 2, "result": {
                    "type": "chatgptDeviceCode", "loginId": LOGIN_ID,
                    "verificationUrl": DEVICE_URL, "userCode": "CODE-1234"
                }}),
            )
            .await
            .unwrap();
            send(
                &mut server_write,
                json!({"method": "account/login/completed", "params": {
                    "loginId": "unrelated", "success": false,
                }}),
            )
            .await
            .unwrap();
            send(
                &mut server_write,
                json!({"method": "account/login/completed", "params": {
                    "loginId": LOGIN_ID, "success": true,
                }}),
            )
            .await
            .unwrap();
        };
        let client = authenticate(&mut client_write, BufReader::new(client_read), |status| {
            assert_eq!(
                json!(status),
                json!({"status": "pending", "verificationUrl": DEVICE_URL, "userCode": "CODE-1234"})
            );
        });
        let (logged_in, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(client, fake_server)
        })
        .await
        .unwrap();
        logged_in.unwrap();
    }

    #[test]
    fn managed_codex_uses_an_isolated_home_without_an_api_key() {
        let root = tempfile::tempdir().unwrap();
        let owner = CredentialOwner {
            user_id: LOGIN_ID.to_owned(),
            token: None,
        };
        let tool = cli_tool_for("cli/codex").unwrap();
        let install = vec![
            ("CODEX_HOME".into(), "/operator/codex".into()),
            ("OPENAI_API_KEY".into(), "operator-api-key".into()),
            ("CODEX_API_KEY".into(), "operator-codex-key".into()),
        ];
        let managed =
            cli_env_for(Some(&owner), tool, &Vec::new(), true, &install, root.path()).unwrap();
        let key_owner = CredentialOwner {
            token: Some("owner-api-key".into()),
            ..owner
        };
        let key = cli_env_for(
            Some(&key_owner),
            tool,
            &Vec::new(),
            true,
            &install,
            root.path(),
        )
        .unwrap();
        let home = |env: &[(String, String)]| {
            env.iter()
                .find(|(k, _)| k == "CODEX_HOME")
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(
            home(&managed),
            root.path()
                .join("users")
                .join(LOGIN_ID)
                .join("cli-home")
                .join(".codex-chatgpt")
                .to_string_lossy()
        );
        assert_ne!(home(&key), home(&managed));
        assert!(
            managed
                .iter()
                .all(|(k, _)| k != "OPENAI_API_KEY" && k != "CODEX_API_KEY")
        );
        assert!(
            key.iter()
                .any(|(k, v)| k == "OPENAI_API_KEY" && v == "owner-api-key")
        );
    }

    #[test]
    fn saved_login_survives_restart_and_keeps_in_progress_status() {
        let root = tempfile::tempdir().unwrap();
        let owner = LOGIN_ID;
        let other = "86c75d0e-8780-4953-8efd-4c96b5413fc5";
        let home = personal_codex_home(root.path(), owner).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("auth.json"), "simulated persisted login").unwrap();
        let logins = Logins::default();
        assert_eq!(logins.current(root.path(), owner), Status::Ready);
        assert_eq!(logins.current(root.path(), other), Status::Idle);

        let (cancel, _) = watch::channel(false);
        logins.0.lock().unwrap().insert(
            owner.into(),
            Attempt {
                created: Instant::now().checked_sub(RESULT_TTL).unwrap(),
                status: Status::Ready,
                cancel,
            },
        );
        assert_eq!(logins.status(owner), Status::Idle);
        assert_eq!(logins.current(root.path(), owner), Status::Ready);
        logins.set(owner, Status::Cancelling);
        assert_eq!(logins.current(root.path(), owner), Status::Cancelling);
        logins.set(owner, Status::Idle);
        assert_eq!(logins.current(root.path(), owner), Status::Ready);

        let other_home = personal_codex_home(root.path(), other).unwrap();
        std::fs::create_dir_all(&other_home).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(home.join("auth.json"), other_home.join("auth.json"))
                .unwrap();
            assert_eq!(logins.current(root.path(), other), Status::Idle);
        }
        std::fs::remove_file(home.join("auth.json")).unwrap();
        assert_eq!(logins.current(root.path(), owner), Status::Idle);
    }

    #[test]
    fn current_login_is_per_owner_and_cancellation_drops_the_code() {
        let logins = Logins::default();
        let (cancel, _) = watch::channel(false);
        logins.0.lock().unwrap().insert(
            "owner".into(),
            Attempt {
                created: Instant::now(),
                status: Status::Starting,
                cancel,
            },
        );
        logins.set(
            "owner",
            Status::Pending {
                verification_url: DEVICE_URL,
                user_code: "CODE-1234".into(),
            },
        );
        assert_eq!(logins.status("other"), Status::Idle);
        logins.set("owner", Status::Cancelling);
        logins.set(
            "owner",
            Status::Pending {
                verification_url: DEVICE_URL,
                user_code: "CODE-1234".into(),
            },
        );
        assert_eq!(
            json!(logins.status("owner")),
            json!({"status": "cancelling"})
        );

        let staged = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        std::fs::write(staged.path().join("auth.json"), "simulated new login").unwrap();
        std::fs::write(
            destination.path().join("auth.json"),
            "simulated previous login",
        )
        .unwrap();
        assert!(
            !logins
                .commit("owner", staged.path(), destination.path())
                .unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(destination.path().join("auth.json")).unwrap(),
            "simulated previous login"
        );
    }
}
