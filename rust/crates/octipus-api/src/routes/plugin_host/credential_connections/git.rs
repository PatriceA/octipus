//! `authenticatedGit` (src/security/credential-git.ts) for `fetch`: a
//! short-lived, operation-bound Git HTTP broker on loopback. Git talks to the
//! broker, the broker forwards each request through [`authenticated`], so
//! the Git process never holds a vault value. The fetch runs in a fresh bare
//! repository sharing the work tree's object store, and only the
//! `refs/remotes/…` / `refs/tags/…` it changed are written back, in one
//! transaction.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use http_body_util::{BodyExt as _, Full};
use hyper::body::Bytes;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use regex::Regex;

use super::{Caller, Profile, Secrets, authenticated, can_use, connection_url, random_hex};

/// `GIT_FETCH_REFSPEC_PATTERN`.
static FETCH_REFSPEC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\+?refs/[A-Za-z0-9_./*-]+:refs/(?:remotes|tags)/[A-Za-z0-9_./*-]+$")
        .unwrap_or_else(|e| unreachable!("refspec pattern: {e}"))
});
static REMOTE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/(?:[a-zA-Z0-9_.-]+/)*[a-zA-Z0-9_.-]+\.git$")
        .unwrap_or_else(|e| unreachable!("remote path pattern: {e}"))
});
static REF_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^refs/[A-Za-z0-9_./-]+$").unwrap_or_else(|e| unreachable!("ref pattern: {e}"))
});
static HASH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-f0-9]{40,64}$").unwrap_or_else(|e| unreachable!("hash pattern: {e}"))
});

/// Which Git operation a broker serves (`args.operation`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Fetch,
    Push,
}

impl Op {
    fn service(self) -> &'static str {
        match self {
            Self::Fetch => "git-upload-pack",
            Self::Push => "git-receive-pack",
        }
    }
}
const MAX_TIME: Duration = Duration::from_mins(30);
const MAX_REQUEST: usize = 64 * 1024 * 1024;
// ponytail: the upstream answer is buffered (Node streams it) up to Node's
// 512 MiB cap; stream it if audit fetches ever approach that.
const MAX_RESPONSE: usize = 512 * 1024 * 1024;
const TRANSPORT_MESSAGES: [&str; 4] = [
    "Git request too large",
    "Git response too large",
    "Git client disconnected",
    "Authenticated connection request failed (network, TLS, cancellation or timeout); credentials withheld",
];

/// One fetch through connection `p`.
pub(crate) struct Fetch<'a> {
    /// The work tree's path (resolved to its real path here).
    pub(crate) path: &'a str,
    pub(crate) remote_path: &'a str,
    pub(crate) refspecs: &'a [String],
    /// `true`: the caller's environment has account authority (its roots are
    /// the whole file system); else the profile's `repositoryRoots` bound it.
    pub(crate) account: bool,
    /// The environment's `pathDirectories`, for Git's PATH with account authority.
    pub(crate) path_dirs: &'a [String],
    pub(crate) timeout: Duration,
}

/// `authenticatedGit(p, caller, { operation: 'fetch', … })`.
///
/// # Errors
/// A refusal or a failed Git step, its text masked of every credential used.
pub(crate) async fn fetch(
    vault: &dyn Secrets,
    p: &Profile,
    c: &Caller,
    f: &Fetch<'_>,
) -> Result<(), String> {
    transfer(vault, p, c, f, Op::Fetch).await.map(|_| ())
}

/// `authenticatedGit(p, caller, { operation, … })`: Git's masked
/// `(stdout, stderr)` of the transfer.
///
/// # Errors
/// A refusal or a failed Git step, its text masked of every credential used.
#[allow(clippy::many_single_char_names, clippy::too_many_lines)] // authenticatedGit's own names and steps
pub(crate) async fn transfer(
    vault: &dyn Secrets,
    p: &Profile,
    c: &Caller,
    f: &Fetch<'_>,
    op: Op,
) -> Result<(String, String), String> {
    if !can_use(p, &c.user, c.workspace.as_deref()) {
        return Err("Connection access denied".into());
    }
    let h = p
        .http
        .as_ref()
        .filter(|h| h.git)
        .ok_or("Connection is not enabled for Git")?;
    let cwd = real(f.path)?;
    let approved: Vec<String> = if f.account {
        vec!["/".into()]
    } else {
        h.repository_roots.clone()
    };
    let roots: Vec<PathBuf> = approved.iter().filter_map(|r| real(r).ok()).collect();
    if !inside(&roots, &cwd) {
        return Err(if f.account {
            "Repository is outside the selected environment folders".into()
        } else {
            "Repository is outside the connection repository roots; select an account-authority environment to use its approved project folders".into()
        });
    }
    if !REMOTE_PATH.is_match(f.remote_path) {
        return Err("Invalid remotePath: use /group/project.git with exactly one leading slash; do not supply //group/project.git or a full URL. Correct the arguments before retrying other repositories.".into());
    }
    connection_url(h, f.remote_path)?;
    if f.refspecs.is_empty()
        || f.refspecs.iter().any(|r| {
            r.is_empty() || r.starts_with('-') || r.chars().any(|ch| ch.is_whitespace() || ch < ' ')
        })
    {
        return Err("Explicit Git refspecs are required; flags are not allowed".into());
    }
    if op == Op::Fetch && f.refspecs.iter().any(|r| !FETCH_REFSPEC.is_match(r)) {
        return Err("Invalid fetch refspec: destinations must be refs/remotes/... or refs/tags/.... For an isolated audit use +refs/heads/*:refs/remotes/pi29-audit/* and +refs/tags/*:refs/tags/pi29-audit/*. refs/pi29-audit/tags/* is unsupported. Correct the arguments before retrying other repositories.".into());
    }
    let ms = f.timeout.as_millis();
    if !(1..=1_800_000).contains(&ms) {
        return Err("Git timeout must be 1–1800000 milliseconds".into());
    }
    let broker = Broker {
        vault,
        p,
        c,
        prefix: format!("/{}{}", random_hex(16), f.remote_path),
        service: op.service(),
        remote_path: f.remote_path,
        masks: Mutex::default(),
        failure: Mutex::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("Git broker could not start: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Git broker could not start: {e}"))?
        .port();
    let url = format!("http://127.0.0.1:{port}{}", broker.prefix);
    let git = Git {
        path: if f.account {
            f.path_dirs
                .iter()
                .cloned()
                .chain(std::env::var("PATH").ok())
                .collect::<Vec<_>>()
                .join(":")
        } else {
            std::env::var("PATH").unwrap_or_default()
        },
    };
    let work = async {
        tokio::time::timeout(f.timeout, run(&git, &cwd, &roots, &url, f.refspecs, op))
            .await
            .unwrap_or_else(|_| Err("Git operation failed (cancelled or timed out): ".into()))
    };
    let serve = async {
        let mut conns = FuturesUnordered::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        conns.push(serve_one(&broker, stream));
                    }
                }
                Some(()) = conns.next(), if !conns.is_empty() => {}
            }
        }
    };
    let done: Result<(String, String), String> = tokio::select! {
        r = work => r,
        () = serve => Ok(Default::default()),
    };
    let origin = format!("{}{}", h.origin, f.remote_path);
    match done {
        Ok((out, err)) => Ok((
            broker.mask(&out.replace(&url, &origin)),
            broker.mask(&err.replace(&url, &origin)),
        )),
        Err(e) => {
            let mut text = e.replace(&url, &origin);
            if let Some(t) = lock(&broker.failure).clone() {
                let _ = write!(text, "\nGit broker: {t}");
            }
            Err(broker.mask(&text))
        }
    }
}

/// The Git steps of a fetch (all with no hooks, no system or global config).
#[allow(clippy::too_many_lines)] // one port of authenticatedGit's Git sequence
async fn run(
    git: &Git,
    cwd: &Path,
    roots: &[PathBuf],
    url: &str,
    refspecs: &[String],
    op: Op,
) -> Result<(String, String), String> {
    // Network Git never reads the agent-writable repository configuration.
    let repo = Repository { cwd, roots };
    let common = repo
        .call(
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            None,
        )
        .await?;
    let common = real(common.trim())?;
    let objects = real(&common.join("objects").to_string_lossy())?;
    let refs = real(&common.join("refs").to_string_lossy())?;
    if !inside(roots, &common) || !inside(roots, &objects) || !inside(roots, &refs) {
        return Err("Git metadata is outside the approved repository roots".into());
    }
    let format = repo
        .call(&["rev-parse", "--show-object-format"], None)
        .await?
        .trim()
        .to_owned();
    if !matches!(format.as_str(), "sha1" | "sha256") {
        return Err("Unsupported Git object format".into());
    }
    let listing = ["for-each-ref", "--format=%(refname) %(objectname)"];
    let before = ref_map(&repo.call(&listing, None).await?)?;
    let temporary = TempDir::new()?;
    let tmp = temporary.0.as_path();
    let tmp_text = tmp.to_string_lossy().into_owned();
    git.call(
        &[
            "init",
            "--bare",
            &format!("--object-format={format}"),
            &tmp_text,
        ],
        tmp,
        None,
        None,
    )
    .await?;
    let objects_text = objects.to_string_lossy().into_owned();
    let env = Some(("GIT_OBJECT_DIRECTORY", objects_text.as_str()));
    let clean = format!("--git-dir={tmp_text}");
    if !before.is_empty() {
        let input = before.iter().fold(String::new(), |mut s, (r, h)| {
            let _ = writeln!(s, "update {r} {h}");
            s
        });
        git.call(&[&clean, "update-ref", "--stdin"], tmp, Some(&input), env)
            .await?;
    }
    if op == Op::Push
        && refspecs
            .iter()
            .any(|r| r.strip_prefix('+').unwrap_or(r).starts_with("HEAD:"))
    {
        let head = repo
            .call(&["rev-parse", "--verify", "HEAD"], None)
            .await?
            .trim()
            .to_owned();
        if !HASH.is_match(&head) {
            return Err("Invalid HEAD".into());
        }
        std::fs::write(tmp.join("HEAD"), format!("{head}\n"))
            .map_err(|e| format!("Git transport HEAD: {e}"))?;
    }
    let (verb, flags): (&str, &[&str]) = match op {
        Op::Fetch => ("fetch", &["--no-tags", "--no-recurse-submodules"]),
        Op::Push => ("push", &["--no-verify"]),
    };
    let mut args: Vec<&str> = vec![
        &clean,
        "-c",
        "credential.helper=",
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.http.allow=always",
        "-c",
        "http.followRedirects=false",
        "-c",
        "http.proxy=",
        "-c",
        "http.extraHeader=",
        verb,
    ];
    args.extend(flags);
    args.extend(["--", url]);
    args.extend(refspecs.iter().map(String::as_str));
    let (stdout, stderr) = git.call_full(&args, tmp, None, env).await?;
    if op == Op::Push {
        return Ok((stdout, stderr));
    }
    let after = ref_map(
        &git.call(&[&clean, listing[0], listing[1]], tmp, None, env)
            .await?,
    )?;
    let changes: Vec<&(String, String)> = after
        .iter()
        .filter(|(r, h)| before.iter().find(|(b, _)| b == r).map(|(_, bh)| bh) != Some(h))
        .collect();
    if changes
        .iter()
        .any(|(r, _)| !r.starts_with("refs/remotes/") && !r.starts_with("refs/tags/"))
    {
        return Err("Fetch changed an unexpected ref".into());
    }
    if !changes.is_empty() {
        let zero = "0".repeat(if format == "sha256" { 64 } else { 40 });
        let mut input = String::from("start\n");
        for (r, h) in changes {
            let old = before
                .iter()
                .find(|(b, _)| b == r)
                .map_or(zero.as_str(), |(_, bh)| bh.as_str());
            let _ = writeln!(input, "update {r} {h} {old}");
        }
        input.push_str("prepare\ncommit\n");
        repo.call(&["update-ref", "--stdin"], Some(&input)).await?;
    }
    Ok((stdout, stderr))
}

/// The user's repository, all of it in `roots`.
struct Repository<'a> {
    cwd: &'a Path,
    roots: &'a [PathBuf],
}

impl Repository<'_> {
    async fn call(&self, args: &[&str], input: Option<&str>) -> Result<String, String> {
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let roots: Vec<String> = self.roots.iter().map(|r| text(r)).collect();
        // The transfer as a whole has its own deadline.
        let out = crate::plugin_git::run(&roots, &text(self.cwd), args, input, MAX_TIME).await?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        Err(failure(&out.stderr))
    }
}

/// The last of what git said.
fn failure(stderr: &[u8]) -> String {
    let err: Vec<char> = String::from_utf8_lossy(stderr).chars().collect();
    let tail: String = err[err.len().saturating_sub(64_000)..].iter().collect();
    format!("Git operation failed: {tail}")
}

/// git for the private repository of the transfer.
struct Git {
    path: String,
}

/// The fetch's bare repository, removed when the fetch ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("octipus-git-transport-{}", random_hex(8)));
        std::fs::create_dir(&dir).map_err(|e| format!("Git transport directory: {e}"))?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Git {
    /// `gitCall`: fixed executable, no shell, an isolated environment.
    async fn call(
        &self,
        args: &[&str],
        cwd: &Path,
        input: Option<&str>,
        env: Option<(&str, &str)>,
    ) -> Result<String, String> {
        self.call_full(args, cwd, input, env)
            .await
            .map(|(out, _)| out)
    }

    /// [`Self::call`] with Git's stderr too (`gitCall`'s `{ stdout, stderr }`).
    async fn call_full(
        &self,
        args: &[&str],
        cwd: &Path,
        input: Option<&str>,
        env: Option<(&str, &str)>,
    ) -> Result<(String, String), String> {
        use tokio::io::AsyncWriteExt as _;
        let mut cmd = tokio::process::Command::new("git");
        cmd.args([
            "--no-replace-objects",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs([
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_ASKPASS", ""),
            ("SSH_ASKPASS", ""),
            ("GIT_NO_LAZY_FETCH", "1"),
            ("PATH", self.path.as_str()),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
        if let Some((k, v)) = env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|_| "Git executable could not start".to_owned())?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Some(text) = input {
                let _ = stdin.write_all(text.as_bytes()).await;
            }
            drop(stdin);
        }
        let out = child
            .wait_with_output()
            .await
            .map_err(|_| "Git executable could not start".to_owned())?;
        if !out.status.success() {
            return Err(failure(&out.stderr));
        }
        Ok((
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }
}

/// `refMap`: `refname hash` lines.
fn ref_map(text: &str) -> Result<Vec<(String, String)>, String> {
    text.trim()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let (r, h) = line.split_once(' ').ok_or("Unsupported repository refs")?;
            if !REF_LINE.is_match(r) || !HASH.is_match(h) {
                return Err("Unsupported repository refs".to_owned());
            }
            Ok((r.to_owned(), h.to_owned()))
        })
        .collect()
}

fn real(path: &str) -> Result<PathBuf, String> {
    std::fs::canonicalize(path).map_err(|_| format!("{path} does not exist"))
}

fn inside(roots: &[PathBuf], path: &Path) -> bool {
    roots.iter().any(|r| path.starts_with(r))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The broker's per-fetch state.
struct Broker<'a> {
    vault: &'a dyn Secrets,
    p: &'a Profile,
    c: &'a Caller,
    prefix: String,
    service: &'static str,
    remote_path: &'a str,
    /// Every credential variant a forwarded request used.
    masks: Mutex<Vec<String>>,
    /// The first transport failure (`transportFailure`).
    failure: Mutex<Option<String>>,
}

impl Broker<'_> {
    fn mask(&self, text: &str) -> String {
        lock(&self.masks)
            .iter()
            .filter(|s| !s.is_empty())
            .fold(text.to_owned(), |t, s| t.replace(s.as_str(), "[REDACTED]"))
    }

    fn fail(&self, phase: &str, why: &str) {
        lock(&self.failure).get_or_insert_with(|| format!("{phase}: {why}"));
    }

    /// One Git request: the operation's two endpoints only, forwarded
    /// through the connection, the answer checked to be Git's.
    #[allow(clippy::too_many_lines)] // one port of the broker's request handler
    async fn handle(&self, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let reply = |code: StatusCode, body: String, kind: Option<&str>| {
            let mut r = Response::new(Full::new(Bytes::from(body)));
            *r.status_mut() = code;
            if let Some(k) = kind
                && let Ok(v) = k.parse()
            {
                r.headers_mut().insert("content-type", v);
            }
            r
        };
        let post = req.method() == hyper::Method::POST;
        let service = self.service;
        let phase = if post {
            "pack transfer"
        } else {
            "ref discovery"
        };
        let target = req.uri().path_and_query().map_or("", |p| p.as_str());
        let advertise = req.method() == hyper::Method::GET
            && target == format!("{}/info/refs?service={service}", self.prefix);
        let pack = post && target == format!("{}/{service}", self.prefix);
        if !advertise && !pack {
            return reply(StatusCode::FORBIDDEN, String::new(), None);
        }
        let encoding = req
            .headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let Ok(body) = http_body_util::Limited::new(req.into_body(), MAX_REQUEST)
            .collect()
            .await
            .map(http_body_util::Collected::to_bytes)
        else {
            self.fail(phase, TRANSPORT_MESSAGES[0]);
            return reply(
                StatusCode::BAD_GATEWAY,
                "Authenticated Git transport failed".into(),
                None,
            );
        };
        if encoding.as_deref().is_some_and(|e| e != "gzip") {
            self.fail(phase, "broker request failed");
            return reply(
                StatusCode::BAD_GATEWAY,
                "Authenticated Git transport failed".into(),
                None,
            );
        }
        let mut headers = vec![];
        if pack {
            headers.push((
                "content-type".into(),
                format!("application/x-{service}-request"),
            ));
            if let Some(e) = encoding {
                headers.push(("content-encoding".into(), e));
            }
        }
        let path = if advertise {
            format!("{}/info/refs?service={service}", self.remote_path)
        } else {
            format!("{}/{service}", self.remote_path)
        };
        let method = if pack { "POST" } else { "GET" };
        let authed = match authenticated(
            self.vault,
            self.p,
            self.c,
            &path,
            method,
            headers,
            pack.then(|| body.to_vec()),
        )
        .await
        {
            Ok(a) => a,
            Err(e) => {
                let why = if TRANSPORT_MESSAGES.contains(&e.as_str()) {
                    e
                } else {
                    "broker request failed".into()
                };
                self.fail(phase, &why);
                return reply(
                    StatusCode::BAD_GATEWAY,
                    "Authenticated Git transport failed".into(),
                    None,
                );
            }
        };
        lock(&self.masks).extend(authed.secrets);
        let mut response = authed.response;
        let status = response.status();
        if !status.is_success() {
            self.fail(phase, &format!("upstream HTTP {}", status.as_u16()));
            let text = super::read_bounded(response, 64_000)
                .await
                .unwrap_or_default();
            let diagnostic: String = self.mask(&text).chars().take(4000).collect();
            return reply(
                StatusCode::BAD_GATEWAY,
                format!("Git upstream returned {}: {diagnostic}", status.as_u16()),
                Some("text/plain"),
            );
        }
        let expected = format!(
            "application/x-{service}-{}",
            if advertise { "advertisement" } else { "result" }
        );
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::trim);
        if kind != Some(expected.as_str()) {
            self.fail(phase, "upstream returned a non-Git response");
            return reply(
                StatusCode::BAD_GATEWAY,
                "Authenticated Git transport failed".into(),
                None,
            );
        }
        let mut all = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(c)) => {
                    all.extend_from_slice(&c);
                    if all.len() > MAX_RESPONSE {
                        self.fail(phase, TRANSPORT_MESSAGES[1]);
                        return reply(
                            StatusCode::BAD_GATEWAY,
                            "Authenticated Git transport failed".into(),
                            None,
                        );
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    self.fail(phase, TRANSPORT_MESSAGES[3]);
                    return reply(
                        StatusCode::BAD_GATEWAY,
                        "Authenticated Git transport failed".into(),
                        None,
                    );
                }
            }
        }
        let mut r = Response::new(Full::new(Bytes::from(all)));
        if let Ok(v) = expected.parse() {
            r.headers_mut().insert("content-type", v);
        }
        r
    }
}

/// One loopback connection of the Git client.
async fn serve_one(broker: &Broker<'_>, stream: tokio::net::TcpStream) {
    let service = hyper::service::service_fn(|req| async move {
        Ok::<_, std::convert::Infallible>(broker.handle(req).await)
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
        .await;
}

#[cfg(test)]
mod op_tests {
    use super::{Git, Op, run};

    /// A transfer reads no repository that takes objects from elsewhere, and
    /// says so before it connects.
    #[tokio::test]
    async fn a_repository_that_reaches_outside_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (mine, other) = (base.join("mine"), base.join("other"));
        for repo in [&mine, &other] {
            let init = std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(repo)
                .status();
            assert!(init.unwrap().success());
        }
        let objects = format!("{}\n", other.join(".git/objects").display());
        std::fs::write(mine.join(".git/objects/info/alternates"), objects).unwrap();
        let git = Git {
            path: std::env::var("PATH").unwrap(),
        };
        let refspecs = ["+refs/heads/*:refs/remotes/audit/*".to_owned()];
        let nowhere = "http://127.0.0.1:1/x.git";
        let roots = [mine.clone()];
        let why = run(&git, &mine, &roots, nowhere, &refspecs, Op::Fetch)
            .await
            .unwrap_err();
        assert!(why.contains("outside the folders"), "{why}");
    }

    #[test]
    fn each_operation_serves_its_own_git_service() {
        assert_eq!(Op::Fetch.service(), "git-upload-pack");
        assert_eq!(Op::Push.service(), "git-receive-pack");
    }
}
