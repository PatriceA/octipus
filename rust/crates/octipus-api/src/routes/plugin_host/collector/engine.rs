//! The evidence engine of a collector run (`host-collector.ts`,
//! `collectEvidence` and `collectInBackground`): fixed Git reads of approved
//! repositories (refs, ranges since a baseline, pairwise ancestry, changed
//! files, patch equivalence) and paginated GETs through approved connections,
//! charged against one evidence budget. The policy is re-resolved before each
//! step, so an admin's withdrawal stops the run where it is.
//!
//! A repository's `fetch` (Connection Git, `credential-git.ts`) needs the
//! authenticated Git broker, which this backend has not ported: each fetch is
//! recorded as failed, as Node records a fetch that throws, and the refs it
//! would have refreshed answer `fetch_failed`.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::super::authz::Authorized;
use super::super::credential_connections::{self as cc, Caller};
use super::super::mail::{Outcome, Refusal, denies, limited, native};
use super::super::{LiveRun, approval_stamp, data_approval, track_plugin_run, untrack_plugin_run};
use super::{Policy, real, resolve_policy, run_git_within};
use crate::AppState;
use crate::pipeline::Failure;

const RUN_TIMEOUT: Duration = Duration::from_mins(15);
const GIT_OP_TIMEOUT: Duration = Duration::from_mins(2);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESULT_BYTES: usize = 8 * 1024 * 1024;
const EVIDENCE_BUDGET_BYTES: usize = MAX_RESULT_BYTES - 512 * 1024;
const MAX_ITEMS: usize = 200_000;
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CHANGED_FILES: usize = 2000;
const MAX_BODY_CHARS: usize = 2000;
const RUNS_PER_HOUR: f64 = 12.0;
const RUN_BURST: f64 = 4.0;
const MAX_IN_FLIGHT: u32 = 1;
pub(super) const BUDGET_EXHAUSTED: &str =
    "The evidence budget of the run is exhausted; collection stopped here";
/// `COLLECTOR_FETCH_TIMEOUT_MS`.
const FETCH_TIMEOUT: Duration = Duration::from_mins(5);

// ── Request ────────────────────────────────────────────────────────────────

fn js_re(pattern: &str) -> Option<regress::Regex> {
    regress::Regex::new(pattern).ok()
}

static REF_NAME: LazyLock<Option<regress::Regex>> = LazyLock::new(|| {
    js_re(
        r"^(?!.*\.\.)(?!.*\/\/)(?!.*@\{)(?!.*\.lock(?:\/|$))[A-Za-z0-9][A-Za-z0-9._/+-]{0,199}(?<![./])$",
    )
});
static SHA: LazyLock<Option<regress::Regex>> =
    LazyLock::new(|| js_re("^(?:[0-9a-f]{40}|[0-9a-f]{64})$"));
static KEY: LazyLock<Option<regress::Regex>> =
    LazyLock::new(|| js_re("^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$"));
static CONNECTION_ID: LazyLock<Option<regress::Regex>> =
    LazyLock::new(|| js_re("^[A-Za-z0-9_-]{1,80}$"));
static POINTER: LazyLock<Option<regress::Regex>> =
    LazyLock::new(|| js_re(r"^(?:\/[^/]{0,100}){0,8}$"));
static PARAM: LazyLock<Option<regress::Regex>> =
    LazyLock::new(|| js_re("^[A-Za-z][A-Za-z0-9_.-]{0,40}$"));
static REMOTE_PATH: LazyLock<Option<regress::Regex>> =
    LazyLock::new(|| js_re(r"^\/(?:[a-zA-Z0-9_.-]+\/)*[a-zA-Z0-9_.-]+\.git$"));
static PROJECT: LazyLock<Option<regress::Regex>> =
    LazyLock::new(|| js_re("^[A-Z][A-Z0-9_]{0,19}$"));

/// A failed pattern compile matches nothing (fails closed).
fn re_ok(re: &LazyLock<Option<regress::Regex>>, s: &str) -> bool {
    re.as_ref().is_some_and(|r| r.find(s).is_some())
}

#[derive(Debug, Clone)]
pub(super) enum RefKind {
    Branch(String),
    Tag(String),
    Sha(String),
    Local(String),
}

#[derive(Debug, Clone)]
pub(super) struct RefIn {
    name: String,
    kind: RefKind,
}

impl RefIn {
    fn text(&self) -> &str {
        match &self.kind {
            RefKind::Branch(s) | RefKind::Tag(s) | RefKind::Sha(s) | RefKind::Local(s) => s,
        }
    }

    /// `auditRef`: the audit-only destination of a fetched ref.
    fn audit(&self) -> Option<(String, String)> {
        match &self.kind {
            RefKind::Branch(b) => Some((
                format!("refs/heads/{b}"),
                format!("refs/remotes/octipus-audit/heads/{b}"),
            )),
            RefKind::Tag(t) => Some((
                format!("refs/tags/{t}"),
                format!("refs/remotes/octipus-audit/tags/{t}"),
            )),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct RepoIn {
    key: String,
    path: String,
    /// The approved connection and its `remotePath`.
    fetch: Option<(String, String)>,
    baseline: RefIn,
    refs: Vec<RefIn>,
}

#[derive(Debug, Clone)]
pub(super) enum Pagination {
    None,
    Offset {
        start: String,
        limit_param: String,
        limit: u64,
        total: Option<String>,
    },
    Token {
        token: String,
        next: String,
        last: Option<String>,
    },
    Page {
        page: String,
        per_page_param: String,
        per_page: u64,
    },
}

#[derive(Debug, Clone)]
pub(super) enum KeySource {
    Commits,
    Http { id: String, pointer: String },
}

#[derive(Debug, Clone)]
pub(super) struct Expand {
    projects: Vec<String>,
    from: KeySource,
    batch: usize,
}

#[derive(Debug, Clone)]
pub(super) struct HttpIn {
    pub(super) id: String,
    connection: String,
    pub(super) path: String,
    items: String,
    pub(super) pagination: Pagination,
    pub(super) max_pages: u64,
    expand: Option<Expand>,
}

#[derive(Debug, Clone)]
pub(super) struct Request {
    environment_id: String,
    title: Option<String>,
    max_commits: usize,
    repos: Vec<RepoIn>,
    http: Vec<HttpIn>,
}

type Obj = Map<String, Value>;

/// One field check: `path: message` as Node's issue list words it.
struct Issues(Vec<String>);

impl Issues {
    fn add(&mut self, path: &str, message: impl Into<String>) {
        let path = if path.is_empty() { "(request)" } else { path };
        self.0.push(format!("{path}: {}", message.into()));
    }
}

fn only(o: &Obj, keys: &[&str], path: &str, is: &mut Issues) {
    for k in o.keys().filter(|k| !keys.contains(&k.as_str())) {
        is.add(path, format!("Unrecognized key: \"{k}\""));
    }
}

fn text(o: &Obj, k: &str, path: &str, is: &mut Issues, ok: impl Fn(&str) -> bool) -> String {
    let p = if path.is_empty() {
        k.to_owned()
    } else {
        format!("{path}.{k}")
    };
    match o.get(k).and_then(Value::as_str) {
        Some(s) if ok(s) => s.to_owned(),
        Some(_) => {
            is.add(&p, "Invalid string");
            String::new()
        }
        None => {
            is.add(&p, "Invalid input: expected string");
            String::new()
        }
    }
}

fn int(
    o: &Obj,
    k: &str,
    path: &str,
    is: &mut Issues,
    lo: u64,
    hi: u64,
    default: Option<u64>,
) -> u64 {
    let p = if path.is_empty() {
        k.to_owned()
    } else {
        format!("{path}.{k}")
    };
    match (o.get(k), default) {
        (None, Some(d)) => d,
        (Some(v), _) if v.as_u64().is_some_and(|n| (lo..=hi).contains(&n)) => {
            v.as_u64().unwrap_or(lo)
        }
        _ => {
            is.add(&p, format!("Invalid input: expected an integer {lo}-{hi}"));
            lo
        }
    }
}

fn obj<'v>(v: Option<&'v Value>, path: &str, is: &mut Issues) -> Option<&'v Obj> {
    let o = v.and_then(Value::as_object);
    if o.is_none() {
        is.add(path, "Invalid input: expected object");
    }
    o
}

fn array<'v>(o: &'v Obj, k: &str, path: &str, is: &mut Issues, max: usize) -> &'v [Value] {
    let p = if path.is_empty() {
        k.to_owned()
    } else {
        format!("{path}.{k}")
    };
    match o.get(k) {
        None => &[],
        Some(Value::Array(a)) if a.len() <= max => a,
        Some(_) => {
            is.add(
                &p,
                format!("Invalid input: expected an array of at most {max}"),
            );
            &[]
        }
    }
}

fn ref_in(v: &Value, path: &str, is: &mut Issues) -> RefIn {
    let Some(o) = obj(Some(v), path, is) else {
        return RefIn {
            name: String::new(),
            kind: RefKind::Sha(String::new()),
        };
    };
    let name = text(o, "name", path, is, |s| re_ok(&KEY, s));
    let kinds = ["branch", "tag", "sha", "localRef"];
    let given: Vec<&str> = kinds
        .iter()
        .copied()
        .filter(|k| o.contains_key(*k))
        .collect();
    if given.len() != 1 || o.len() != 2 {
        is.add(path, "Invalid input: one of branch, tag, sha or localRef");
        return RefIn {
            name,
            kind: RefKind::Sha(String::new()),
        };
    }
    let kind = match given[0] {
        "branch" => RefKind::Branch(text(o, "branch", path, is, |s| re_ok(&REF_NAME, s))),
        "tag" => RefKind::Tag(text(o, "tag", path, is, |s| re_ok(&REF_NAME, s))),
        "sha" => RefKind::Sha(text(o, "sha", path, is, |s| re_ok(&SHA, s))),
        _ => RefKind::Local(text(o, "localRef", path, is, |s| {
            re_ok(&REF_NAME, s) && s.starts_with("refs/")
        })),
    };
    RefIn { name, kind }
}

fn pagination(v: Option<&Value>, path: &str, is: &mut Issues) -> (String, Pagination) {
    let Some(o) = obj(v, path, is) else {
        return (String::new(), Pagination::None);
    };
    let ptr = |o: &Obj, k: &str, is: &mut Issues| text(o, k, path, is, |s| re_ok(&POINTER, s));
    let param = |o: &Obj, k: &str, is: &mut Issues| text(o, k, path, is, |s| re_ok(&PARAM, s));
    let items = ptr(o, "itemsPointer", is);
    let p = match o.get("type").and_then(Value::as_str) {
        Some("none") => {
            only(o, &["type", "itemsPointer"], path, is);
            Pagination::None
        }
        Some("offset") => {
            only(
                o,
                &[
                    "type",
                    "itemsPointer",
                    "startParam",
                    "limitParam",
                    "limit",
                    "totalPointer",
                ],
                path,
                is,
            );
            Pagination::Offset {
                start: param(o, "startParam", is),
                limit_param: param(o, "limitParam", is),
                limit: int(o, "limit", path, is, 1, 500, None),
                total: o
                    .contains_key("totalPointer")
                    .then(|| ptr(o, "totalPointer", is)),
            }
        }
        Some("token") => {
            only(
                o,
                &[
                    "type",
                    "itemsPointer",
                    "tokenParam",
                    "nextTokenPointer",
                    "lastPointer",
                ],
                path,
                is,
            );
            Pagination::Token {
                token: param(o, "tokenParam", is),
                next: ptr(o, "nextTokenPointer", is),
                last: o
                    .contains_key("lastPointer")
                    .then(|| ptr(o, "lastPointer", is)),
            }
        }
        Some("page") => {
            only(
                o,
                &[
                    "type",
                    "itemsPointer",
                    "pageParam",
                    "perPageParam",
                    "perPage",
                ],
                path,
                is,
            );
            Pagination::Page {
                page: param(o, "pageParam", is),
                per_page_param: param(o, "perPageParam", is),
                per_page: int(o, "perPage", path, is, 1, 500, None),
            }
        }
        _ => {
            is.add(&format!("{path}.type"), "Invalid discriminator value");
            Pagination::None
        }
    };
    (items, p)
}

fn expand(v: &Value, path: &str, is: &mut Issues) -> Option<Expand> {
    let o = obj(Some(v), path, is)?;
    only(o, &["projects", "from", "batch"], path, is);
    let projects: Vec<String> = array(o, "projects", path, is, 20)
        .iter()
        .filter_map(Value::as_str)
        .filter(|p| re_ok(&PROJECT, p))
        .map(str::to_owned)
        .collect();
    if projects.is_empty() || projects.len() != o["projects"].as_array().map_or(0, Vec::len) {
        is.add(
            &format!("{path}.projects"),
            "Invalid input: 1-20 project keys",
        );
    }
    let fp = format!("{path}.from");
    let from = match obj(o.get("from"), &fp, is) {
        Some(f) if f.get("source") == Some(&json!("commits")) => {
            only(f, &["source"], &fp, is);
            KeySource::Commits
        }
        Some(f) if f.get("source") == Some(&json!("http")) => {
            only(f, &["source", "id", "pointer"], &fp, is);
            KeySource::Http {
                id: text(f, "id", &fp, is, |s| re_ok(&KEY, s)),
                pointer: text(f, "pointer", &fp, is, |s| re_ok(&POINTER, s)),
            }
        }
        _ => {
            is.add(&format!("{fp}.source"), "Invalid discriminator value");
            KeySource::Commits
        }
    };
    #[allow(clippy::cast_possible_truncation)]
    let batch = int(o, "batch", path, is, 1, 100, Some(50)) as usize;
    Some(Expand {
        projects,
        from,
        batch,
    })
}

/// `collectorRequestSchema.safeParse(body)`: the request, or Node's issue
/// list (at most 5, `path: message`).
// ponytail: messages name the field and rule, not zod's exact wording.
#[allow(clippy::too_many_lines)] // one port of collectorRequestSchema
pub(super) fn parse_request(body: &Value) -> Result<Request, String> {
    let mut is = Issues(vec![]);
    let Some(o) = obj(Some(body), "", &mut is) else {
        return Err(is.0.join("; "));
    };
    only(
        o,
        &["environmentId", "title", "maxCommits", "repos", "http"],
        "",
        &mut is,
    );
    let environment_id = text(o, "environmentId", "", &mut is, |s| {
        (1..=100).contains(&s.encode_utf16().count())
    });
    let title = o
        .get("title")
        .map(|_| text(o, "title", "", &mut is, |s| s.encode_utf16().count() <= 200));
    #[allow(clippy::cast_possible_truncation)]
    let max_commits = int(o, "maxCommits", "", &mut is, 1, 5000, Some(2000)) as usize;
    let mut repos = vec![];
    for (i, r) in array(o, "repos", "", &mut is, 25).iter().enumerate() {
        let p = format!("repos.{i}");
        let Some(ro) = obj(Some(r), &p, &mut is) else {
            continue;
        };
        only(
            ro,
            &["key", "path", "fetch", "baseline", "refs"],
            &p,
            &mut is,
        );
        let fetch = ro.get("fetch").and_then(|f| {
            let fp = format!("{p}.fetch");
            let fo = obj(Some(f), &fp, &mut is)?;
            only(fo, &["connection", "remotePath"], &fp, &mut is);
            let remote = text(fo, "remotePath", &fp, &mut is, |s| re_ok(&REMOTE_PATH, s));
            Some((
                text(fo, "connection", &fp, &mut is, |s| re_ok(&CONNECTION_ID, s)),
                remote,
            ))
        });
        let refs_raw = array(ro, "refs", &p, &mut is, 6);
        if refs_raw.is_empty() {
            is.add(&format!("{p}.refs"), "Too small: expected 1-6 refs");
        }
        let refs: Vec<RefIn> = refs_raw
            .iter()
            .enumerate()
            .map(|(j, x)| ref_in(x, &format!("{p}.refs.{j}"), &mut is))
            .collect();
        let key = text(ro, "key", &p, &mut is, |s| re_ok(&KEY, s));
        if refs.iter().map(|x| &x.name).collect::<BTreeSet<_>>().len() != refs.len() {
            is.add("", format!("repo {key}: ref names repeat"));
        }
        repos.push(RepoIn {
            path: text(ro, "path", &p, &mut is, |s| {
                (2..=1000).contains(&s.encode_utf16().count())
                    && s.starts_with('/')
                    && !s.contains('\0')
            }),
            fetch,
            baseline: ref_in(
                ro.get("baseline").unwrap_or(&Value::Null),
                &format!("{p}.baseline"),
                &mut is,
            ),
            refs,
            key,
        });
    }
    let mut http: Vec<HttpIn> = vec![];
    for (i, h) in array(o, "http", "", &mut is, 40).iter().enumerate() {
        let p = format!("http.{i}");
        let Some(ho) = obj(Some(h), &p, &mut is) else {
            continue;
        };
        only(
            ho,
            &[
                "id",
                "connection",
                "path",
                "pagination",
                "maxPages",
                "expand",
            ],
            &p,
            &mut is,
        );
        let id = text(ho, "id", &p, &mut is, |s| re_ok(&KEY, s));
        let path = text(ho, "path", &p, &mut is, |s| {
            (1..=4000).contains(&s.encode_utf16().count())
                && s.starts_with('/')
                && !s.starts_with("//")
                && !s.contains(['\\', '\r', '\n', '\0', '#'])
        });
        let (items, pag) = pagination(ho.get("pagination"), &format!("{p}.pagination"), &mut is);
        let ex = ho
            .get("expand")
            .and_then(|e| expand(e, &format!("{p}.expand"), &mut is));
        if path.contains("{keys}") != ho.contains_key("expand") {
            is.add(
                "",
                format!("http {id}: {{keys}} in path and expand go together"),
            );
        }
        if let Some(Expand {
            from: KeySource::Http { id: src, .. },
            ..
        }) = &ex
            && !http.iter().any(|e| &e.id == src)
        {
            is.add(
                "",
                format!("http {id}: expands from an earlier request only"),
            );
        }
        http.push(HttpIn {
            connection: text(ho, "connection", &p, &mut is, |s| re_ok(&CONNECTION_ID, s)),
            max_pages: int(ho, "maxPages", &p, &mut is, 1, 50, Some(20)),
            id,
            path,
            items,
            pagination: pag,
            expand: ex,
        });
    }
    if repos.is_empty() && http.is_empty() {
        is.add("", "Nothing to collect");
    }
    if repos.iter().map(|r| &r.key).collect::<BTreeSet<_>>().len() != repos.len() {
        is.add("", "repo keys repeat");
    }
    if http.iter().map(|h| &h.id).collect::<BTreeSet<_>>().len() != http.len() {
        is.add("", "http ids repeat");
    }
    if !is.0.is_empty() {
        is.0.truncate(5);
        return Err(is.0.join("; "));
    }
    Ok(Request {
        environment_id,
        title,
        max_commits,
        repos,
        http,
    })
}

// ── Budget ─────────────────────────────────────────────────────────────────

/// `EvidenceBudget`: UTF-8 bytes of the JSON form and a count of items.
#[derive(Debug)]
pub(super) struct Budget {
    pub(super) exhausted: bool,
    pub(super) bytes: usize,
    items: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            exhausted: false,
            bytes: EVIDENCE_BUDGET_BYTES,
            items: MAX_ITEMS,
        }
    }
}

impl Budget {
    #[cfg(test)]
    pub(super) fn of(bytes: usize, items: usize) -> Self {
        Self {
            exhausted: false,
            bytes,
            items,
        }
    }

    /// `take`: false, and exhausted from now on, when it does not fit.
    pub(super) fn take(&mut self, value: &Value, count: usize) -> bool {
        if self.exhausted {
            return false;
        }
        let size = value.to_string().len();
        if size > self.bytes || count > self.items {
            self.exhausted = true;
            return false;
        }
        self.bytes -= size;
        self.items -= count;
        if self.bytes == 0 || self.items == 0 {
            self.exhausted = true;
        }
        true
    }
}

// ── Git ────────────────────────────────────────────────────────────────────

fn iso_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

const SEP_RECORD: char = '\x1e';
const SEP_FIELD: char = '\x1f';

/// `parseLog`.
pub(super) fn parse_log(stdout: &str) -> Vec<Value> {
    stdout
        .split(SEP_RECORD)
        .filter(|r| !r.trim().is_empty())
        .map(|record| {
            let record = record.strip_prefix('\n').unwrap_or(record);
            let mut f = record.split(SEP_FIELD);
            let mut next = || f.next().unwrap_or_default();
            let (sha, parents, ct, subject, body) = (next(), next(), next(), next(), next());
            let body = body.trim();
            let committed = ct
                .parse::<i64>()
                .ok()
                .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
                .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
            let kept: String = body.chars().take(MAX_BODY_CHARS).collect();
            let mut c = json!({
                "sha": sha,
                "parents": if parents.is_empty() { vec![] } else { parents.split(' ').collect::<Vec<_>>() },
                "committedAt": committed,
                "subject": subject,
                "body": kept,
            });
            if body.chars().count() > MAX_BODY_CHARS {
                c["bodyTruncated"] = json!(true);
            }
            c
        })
        .collect()
}

/// `parseCherry`.
fn parse_cherry(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| json!({"sha": l.get(2..).unwrap_or_default().trim(), "equivalent": l.starts_with('-')}))
        .collect()
}

/// What a run step needs: the caller, the state, the request's knobs.
struct Ctx<'a> {
    state: &'a AppState,
    a: &'a Authorized,
    environment_id: &'a str,
    max_commits: usize,
    budget: Budget,
}

/// A fetch that ends the run, or one recorded as failed.
enum FetchError {
    Stop(Stop),
    Failed(String),
}

/// A step's refusal (`CollectorError`), or the database failing.
enum Stop {
    Refused(Refusal),
    Failed(Failure),
}

impl From<Failure> for Stop {
    fn from(f: Failure) -> Self {
        Self::Failed(f)
    }
}

impl From<Refusal> for Stop {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

impl Stop {
    fn message(&self) -> String {
        match self {
            Self::Refused(r) => r.error.clone(),
            Self::Failed(f) => f.to_string(),
        }
    }
}

impl Ctx<'_> {
    async fn policy(&self) -> Result<Policy, Stop> {
        let native = native(self.state)?;
        Ok(resolve_policy(self.state, native, self.a, self.environment_id).await??)
    }

    /// One audit ref fetched through the approved connection: the policy,
    /// folder and connection rechecked first (the admin may withdraw one
    /// between two fetches), then `authenticatedGit`.
    async fn fetch(
        &self,
        policy: &mut Policy,
        path: &str,
        connection: &str,
        remote_path: &str,
        refspec: &str,
    ) -> Result<(), FetchError> {
        *policy = self.policy().await.map_err(FetchError::Stop)?;
        let cwd = repo_dir(policy, path).map_err(|r| FetchError::Stop(r.into()))?;
        if !policy.connections.iter().any(|c| c == connection) {
            return Err(FetchError::Stop(not_approved(connection).into()));
        }
        let native = native(self.state).map_err(|f| FetchError::Stop(f.into()))?;
        let g = &self.a.grant;
        let ws = self.a.principal.workspace_id();
        let failed = |e: String| FetchError::Failed(e);
        if denies(native, &g.user_id, "", Some(ws), "connections", "fetch")
            .await
            .map_err(|f| failed(f.to_string()))?
        {
            return Err(failed("Your rules deny connections.fetch".into()));
        }
        let profile = cc::connection_for(native, connection, &g.user_id, Some(ws))
            .await
            .map_err(|f| failed(f.to_string()))?;
        // `assertInternalConnection`.
        let approval = data_approval(&self.a.db, &g.plugin)
            .await
            .map_err(|f| failed(f.to_string()))?;
        if let Some(ap) = &approval
            && ap["level"].as_f64().is_some_and(|l| l > 1.0)
            && !super::super::connections::trusted(ap, &profile)
        {
            return Err(failed("The connection destination changed or is not trusted for this data level. Review Data access in the plugin settings.".into()));
        }
        let caller = Caller {
            user: g.user_id.clone(),
            workspace: Some(ws.to_owned()),
            tool: "connections",
            agent: String::new(),
            trusted_mcp_transport: false,
        };
        cc::git::fetch(
            native,
            &profile,
            &caller,
            &cc::git::Fetch {
                path: &cwd,
                remote_path,
                refspecs: &[refspec.to_owned()],
                account: policy.account,
                path_dirs: &policy.dirs,
                timeout: FETCH_TIMEOUT,
            },
        )
        .await
        .map_err(failed)
    }

    async fn git(
        &self,
        p: &Policy,
        cwd: &str,
        args: &[&str],
        ok: &[i32],
    ) -> Result<(i32, String), Stop> {
        Ok(run_git_within(&p.roots, cwd, args, ok, GIT_OP_TIMEOUT).await?)
    }

    async fn commit(
        &self,
        p: &Policy,
        cwd: &str,
        rev: &str,
    ) -> Result<Option<(String, String)>, Stop> {
        let spec = format!("{rev}^{{commit}}");
        let (code, out) = self
            .git(
                p,
                cwd,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &spec,
                ],
                &[0, 1, 128],
            )
            .await?;
        if code != 0 {
            return Ok(None);
        }
        let sha = out.trim().to_owned();
        let tree = format!("{sha}^{{tree}}");
        let (_, t) = self
            .git(
                p,
                cwd,
                &["rev-parse", "--verify", "--end-of-options", &tree],
                &[0],
            )
            .await?;
        Ok(Some((sha, t.trim().to_owned())))
    }
}

/// `repoDir`: the real path, inside a folder both sides approved.
fn repo_dir(p: &Policy, path: &str) -> Result<String, Refusal> {
    let real =
        real(path).map_err(|_| Refusal::new(404, "repo_missing", "Repository folder not found"))?;
    if !p
        .roots
        .iter()
        .any(|r| octipus_tools::environment::path_in_environment(r, &real))
    {
        return Err(Refusal::new(
            403,
            "repo_not_approved",
            "Repository is outside the folders both the environment and the plugin admin approved",
        ));
    }
    Ok(real)
}

fn not_approved(connection: &str) -> Refusal {
    Refusal::new(
        403,
        "connection_not_approved",
        format!("Connection {connection} is not approved for this plugin"),
    )
}

fn flag(complete: &mut bool, problems: &mut Vec<String>, p: String) {
    *complete = false;
    problems.push(p);
}

/// `collectRepo`.
#[allow(clippy::too_many_lines)] // one port of collectRepo
async fn collect_repo(ctx: &mut Ctx<'_>, repo: &RepoIn) -> Result<Value, Stop> {
    let mut problems: Vec<String> = vec![];
    let mut complete = true;
    let policy = ctx.policy().await?;
    let cwd = repo_dir(&policy, &repo.path)?;
    let (_, common) = ctx
        .git(
            &policy,
            &cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            &[0],
        )
        .await?;
    if !policy
        .roots
        .iter()
        .any(|r| octipus_tools::environment::path_in_environment(r, common.trim()))
    {
        return Err(Refusal::new(
            403,
            "repo_not_approved",
            "Repository metadata is outside the approved folders",
        )
        .into());
    }
    let shallow = ctx
        .git(
            &policy,
            &cwd,
            &["rev-parse", "--is-shallow-repository"],
            &[0],
        )
        .await?
        .1
        .trim()
        == "true";
    if shallow {
        flag(
            &mut complete,
            &mut problems,
            "shallow clone: history is incomplete, ancestry and ranges are not conclusive".into(),
        );
    }
    let mut fetch_log = vec![];
    let mut fetched: HashMap<String, bool> = HashMap::new();
    let mut policy = policy;
    if let Some((connection, remote_path)) = &repo.fetch {
        if !policy.connections.contains(connection) {
            return Err(not_approved(connection).into());
        }
        for input in std::iter::once(&repo.baseline).chain(&repo.refs) {
            let Some((source, dest)) = input.audit() else {
                continue;
            };
            if fetched.contains_key(&dest) {
                continue;
            }
            let refspec = format!("+{source}:{dest}");
            let at = iso_now();
            match ctx
                .fetch(&mut policy, &repo.path, connection, remote_path, &refspec)
                .await
            {
                Ok(()) => {
                    fetched.insert(dest, true);
                    fetch_log
                        .push(json!({"ref": input.name, "refspec": refspec, "ok": true, "at": at}));
                }
                // A withdrawn folder or connection ends the run, as in Node.
                Err(FetchError::Stop(stop)) => return Err(stop),
                Err(FetchError::Failed(e)) => {
                    fetched.insert(dest, false);
                    let error: String = e.chars().take(500).collect();
                    fetch_log.push(json!({"ref": input.name, "refspec": refspec, "ok": false, "error": error, "at": at}));
                    flag(
                        &mut complete,
                        &mut problems,
                        format!("fetch of {} failed: its state is unknown", input.name),
                    );
                }
            }
        }
    }
    let policy = policy;
    let resolve = async |input: &RefIn,
                         problems: &mut Vec<String>,
                         complete: &mut bool|
           -> Result<Value, Stop> {
        let at = iso_now();
        let mapped = input.audit();
        let fetched_ref = repo.fetch.as_ref().and(mapped.as_ref());
        let resolved = match (&input.kind, fetched_ref, &mapped) {
            (_, Some((_, dest)), _) => dest.clone(),
            (RefKind::Sha(s) | RefKind::Local(s), None, _) => s.clone(),
            (_, None, Some((source, _))) => source.clone(),
            (_, None, None) => String::new(),
        };
        let source = if fetched_ref.is_some() {
            "fetched"
        } else if matches!(input.kind, RefKind::Sha(_)) {
            "sha"
        } else {
            "local"
        };
        if fetched_ref.is_some_and(|(_, d)| fetched.get(d) == Some(&false)) {
            return Ok(
                json!({"name": input.name, "input": input.text(), "resolvedRef": resolved, "sha": null, "tree": null,
                "status": "fetch_failed", "source": source, "at": at}),
            );
        }
        let c = ctx.commit(&policy, &cwd, &resolved).await?;
        if c.is_none() {
            *complete = false;
            problems.push(format!(
                "{} ({}) does not resolve to a commit",
                input.name,
                input.text()
            ));
        } else if source == "local" {
            problems.push(format!(
                "{} read from local refs without a fetch: may be stale",
                input.name
            ));
        }
        Ok(
            json!({"name": input.name, "input": input.text(), "resolvedRef": resolved,
            "sha": c.as_ref().map(|c| &c.0), "tree": c.as_ref().map(|c| &c.1),
            "status": if c.is_some() { "ok" } else { "missing" }, "source": source, "at": at}),
        )
    };
    let baseline = resolve(&repo.baseline, &mut problems, &mut complete).await?;
    let mut refs = vec![];
    for input in &repo.refs {
        refs.push(resolve(input, &mut problems, &mut complete).await?);
    }
    let mut out = json!({"key": repo.key, "shallow": shallow, "fetches": fetch_log, "baseline": baseline, "refs": refs,
        "ranges": [], "pairs": [], "complete": complete, "problems": problems});
    let fail = |out: &mut Value, p: String| {
        out["complete"] = json!(false);
        if let Some(a) = out["problems"].as_array_mut() {
            a.push(json!(p));
        }
    };
    let resolved: Vec<(String, String, String)> = out["refs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some((
                r["name"].as_str()?.to_owned(),
                r["sha"].as_str()?.to_owned(),
                r["tree"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let base = out["baseline"]["sha"].as_str().map(str::to_owned);
    if base.is_none() {
        fail(&mut out, "baseline unresolved: no ranges collected".into());
    }
    let max = ctx.max_commits;
    for (name, sha, _) in resolved.iter().filter(|_| base.is_some()) {
        let base = base.as_deref().unwrap_or_default();
        let anc = ctx
            .git(
                &policy,
                &cwd,
                &["merge-base", "--is-ancestor", base, sha],
                &[0, 1],
            )
            .await?
            .0;
        let format =
            format!("--format={SEP_RECORD}%H{SEP_FIELD}%P{SEP_FIELD}%ct{SEP_FIELD}%s{SEP_FIELD}%b");
        let count = format!("--max-count={}", max + 1);
        let range_spec = format!("{base}..{sha}");
        let log = ctx
            .git(
                &policy,
                &cwd,
                &["log", &count, &format, &range_spec, "--"],
                &[0],
            )
            .await?
            .1;
        let mut commits = parse_log(&log);
        let truncated = commits.len() > max;
        commits.truncate(max);
        let n = commits.len();
        let range = json!({"ref": name, "baseSha": base, "refSha": sha, "baselineIsAncestor": anc == 0, "commits": commits, "truncated": truncated});
        if !ctx.budget.take(&range, n) {
            fail(&mut out, format!("{name}: {BUDGET_EXHAUSTED}"));
            return Ok(out);
        }
        if truncated {
            fail(
                &mut out,
                format!("{name}: more than {max} commits since the baseline; range truncated"),
            );
        }
        if let Some(a) = out["ranges"].as_array_mut() {
            a.push(range);
        }
    }
    for (i, (an, a, at)) in resolved.iter().enumerate() {
        for (bn, b, bt) in &resolved[i + 1..] {
            let a_in_b =
                ctx.git(
                    &policy,
                    &cwd,
                    &["merge-base", "--is-ancestor", a, b],
                    &[0, 1],
                )
                .await?
                .0 == 0;
            let b_in_a =
                ctx.git(
                    &policy,
                    &cwd,
                    &["merge-base", "--is-ancestor", b, a],
                    &[0, 1],
                )
                .await?
                .0 == 0;
            let sym = format!("{a}...{b}");
            let counts = ctx
                .git(
                    &policy,
                    &cwd,
                    &["rev-list", "--left-right", "--count", &sym, "--"],
                    &[0],
                )
                .await?
                .1;
            let mut counts = counts
                .split_whitespace()
                .map(|n| n.parse::<usize>().unwrap_or(0));
            let (only_a, only_b) = (counts.next().unwrap_or(0), counts.next().unwrap_or(0));
            let names: Vec<String> = if at == bt {
                vec![]
            } else {
                ctx.git(
                    &policy,
                    &cwd,
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--name-only",
                        "-z",
                        a,
                        b,
                        "--",
                    ],
                    &[0],
                )
                .await?
                .1
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
            };
            let a_to_b = if only_a > max {
                vec![]
            } else {
                parse_cherry(&ctx.git(&policy, &cwd, &["cherry", b, a], &[0]).await?.1)
            };
            let b_to_a = if only_b > max {
                vec![]
            } else {
                parse_cherry(&ctx.git(&policy, &cwd, &["cherry", a, b], &[0]).await?.1)
            };
            let cherry_truncated = only_a > max || only_b > max;
            let kept = names.len().min(MAX_CHANGED_FILES);
            let n = kept + a_to_b.len() + b_to_a.len();
            let pair = json!({"a": an, "b": bn, "aInB": a_in_b, "bInA": b_in_a, "onlyInA": only_a, "onlyInB": only_b,
                "sameTree": at == bt, "changedFiles": &names[..kept], "changedFilesTruncated": names.len() > MAX_CHANGED_FILES,
                "cherryAtoB": a_to_b, "cherryBtoA": b_to_a, "cherryTruncated": cherry_truncated});
            if !ctx.budget.take(&pair, n) {
                fail(&mut out, format!("{an}/{bn}: {BUDGET_EXHAUSTED}"));
                return Ok(out);
            }
            if cherry_truncated {
                fail(
                    &mut out,
                    format!("{an}/{bn}: too many diverging commits for patch equivalence"),
                );
            }
            if let Some(p) = out["pairs"].as_array_mut() {
                p.push(pair);
            }
        }
    }
    Ok(out)
}

// ── HTTP ───────────────────────────────────────────────────────────────────

/// RFC 6901, read only. `""` is the whole document.
pub(super) fn json_pointer<'v>(doc: &'v Value, pointer: &str) -> Option<&'v Value> {
    if pointer.is_empty() {
        return Some(doc);
    }
    let mut cur = doc;
    for raw in pointer.get(1..).unwrap_or_default().split('/') {
        let key = raw.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Value::Object(o) => o.get(&key)?,
            Value::Array(a) => a.get(key.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// A page read's failure; `exhausted` when it ran past the budget's bytes.
pub(super) struct GetError {
    pub(super) message: String,
    pub(super) exhausted: bool,
}

/// `URLSearchParams.set` on `path`; the result is `pathname + search`.
fn with_params(path: &str, set: &[(&str, String)]) -> String {
    let Ok(mut u) = url::Url::parse("http://collector.invalid").and_then(|b| b.join(path)) else {
        return path.to_owned();
    };
    if !set.is_empty() {
        let keep: Vec<(String, String)> = u
            .query_pairs()
            .filter(|(k, _)| !set.iter().any(|(s, _)| s == k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        u.query_pairs_mut()
            .clear()
            .extend_pairs(keep)
            .extend_pairs(set.iter().map(|(k, v)| (*k, v.as_str())));
    }
    match u.query() {
        Some(q) if !q.is_empty() => format!("{}?{q}", u.path()),
        _ => u.path().to_owned(),
    }
}

/// `paginate`: the pages of one request; `get(path, budget bytes left)`
/// answers its parsed JSON body. Each page's items are charged before they
/// are kept, and no page is requested once the budget is exhausted.
#[allow(clippy::too_many_lines)] // one port of paginate, every pagination type
pub(super) async fn paginate<G, F>(spec: &HttpIn, mut get: G, budget: &mut Budget) -> Value
where
    G: FnMut(String, usize) -> F,
    F: Future<Output = Result<Value, GetError>>,
{
    let mut items: Vec<Value> = vec![];
    let mut total: Option<Value> = None;
    let mut token: Option<String> = None;
    let done = |items: Vec<Value>,
                pages: u64,
                total: Option<Value>,
                complete: bool,
                error: Option<String>| {
        let mut v = json!({"items": items, "pages": pages, "total": total, "complete": complete});
        if let Some(e) = error {
            v["error"] = json!(e);
        }
        v
    };
    for page in 0..spec.max_pages {
        if budget.exhausted {
            return done(items, page, total, false, Some(BUDGET_EXHAUSTED.into()));
        }
        let set: Vec<(&str, String)> = match &spec.pagination {
            Pagination::Offset {
                start,
                limit_param,
                limit,
                ..
            } => {
                vec![
                    (start, (page * limit).to_string()),
                    (limit_param, limit.to_string()),
                ]
            }
            Pagination::Page {
                page: p,
                per_page_param,
                per_page,
            } => {
                vec![
                    (p, (page + 1).to_string()),
                    (per_page_param, per_page.to_string()),
                ]
            }
            Pagination::Token { token: t, .. } => {
                token.iter().map(|v| (t.as_str(), v.clone())).collect()
            }
            Pagination::None => vec![],
        };
        let body = match get(with_params(&spec.path, &set), budget.bytes).await {
            Ok(b) => b,
            Err(e) => {
                if e.exhausted {
                    budget.exhausted = true;
                }
                return done(
                    items,
                    page,
                    total,
                    false,
                    Some(e.message.chars().take(500).collect()),
                );
            }
        };
        let Some(Value::Array(got)) = json_pointer(&body, &spec.items) else {
            let at = if spec.items.is_empty() {
                "(root)"
            } else {
                &spec.items
            };
            return done(
                items,
                page + 1,
                total,
                false,
                Some(format!("No array at {at}")),
            );
        };
        if !budget.take(&Value::Array(got.clone()), got.len()) {
            return done(items, page + 1, total, false, Some(BUDGET_EXHAUSTED.into()));
        }
        let n = got.len();
        items.extend(got.iter().cloned());
        match &spec.pagination {
            Pagination::None => return done(items, 1, None, true, None),
            Pagination::Offset {
                limit, total: tp, ..
            } => {
                let t = tp.as_deref().and_then(|p| json_pointer(&body, p));
                if let Some(p) = tp
                    && !t.is_some_and(Value::is_number)
                {
                    return done(
                        items,
                        page + 1,
                        total,
                        false,
                        Some(format!("No number at {p}")),
                    );
                }
                if let Some(t) = t.filter(|t| t.is_number()) {
                    total = Some(t.clone());
                }
                #[allow(clippy::cast_precision_loss)]
                let len = items.len() as f64;
                #[allow(clippy::cast_possible_truncation)]
                let short = (n as u64) < *limit;
                let t = total.as_ref().and_then(Value::as_f64);
                if n == 0 || t.map_or(short, |t| len >= t) {
                    let complete = t.is_none_or(|t| (len - t).abs() < f64::EPSILON);
                    return done(items, page + 1, total, complete, None);
                }
            }
            Pagination::Page { per_page, .. } => {
                if (n as u64) < *per_page {
                    return done(items, page + 1, None, true, None);
                }
            }
            Pagination::Token { next, last, .. } => {
                let last = last.as_deref().and_then(|p| json_pointer(&body, p));
                let nxt = json_pointer(&body, next);
                let empty = matches!(nxt, None | Some(Value::Null)) || nxt == Some(&json!(""));
                if last == Some(&json!(true)) || (empty && last != Some(&json!(false))) {
                    return done(items, page + 1, None, true, None);
                }
                match nxt.and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    Some(t) => token = Some(t.to_owned()),
                    None => {
                        return done(
                            items,
                            page + 1,
                            None,
                            false,
                            Some("Not the last page, but no next token".into()),
                        );
                    }
                }
            }
        }
    }
    done(
        items,
        spec.max_pages,
        total,
        false,
        Some(format!("Stopped at {} pages", spec.max_pages)),
    )
}

/// `issueKeys`: keys of `projects` in `texts`, sorted and distinct.
pub(super) fn issue_keys<'t>(
    projects: &[String],
    texts: impl IntoIterator<Item = &'t str>,
) -> Vec<String> {
    let Some(re) = js_re(&format!(
        "(?<![A-Za-z0-9_])(?:{})-[1-9][0-9]{{0,8}}(?![0-9])",
        projects.join("|")
    )) else {
        return vec![];
    };
    let mut keys = BTreeSet::new();
    for t in texts {
        for m in re.find_iter(t) {
            keys.insert(t[m.range()].to_owned());
        }
    }
    keys.into_iter().collect()
}

/// `expansionKeys`.
fn expansion_keys(ex: &Expand, repos: &[Value], earlier: &[Value]) -> (Vec<String>, bool) {
    match &ex.from {
        KeySource::Commits => {
            let texts = repos.iter().flat_map(|r| {
                r["ranges"].as_array().into_iter().flatten().flat_map(|g| {
                    g["commits"].as_array().into_iter().flatten().flat_map(|c| {
                        [
                            c["subject"].as_str().unwrap_or_default(),
                            c["body"].as_str().unwrap_or_default(),
                        ]
                    })
                })
            });
            (
                issue_keys(&ex.projects, texts),
                repos.iter().all(|r| r["complete"] == json!(true)),
            )
        }
        KeySource::Http { id, pointer } => {
            let Some(src) = earlier.iter().find(|e| e["id"] == json!(id)) else {
                return (vec![], false);
            };
            let texts = src["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| json_pointer(i, pointer)?.as_str());
            (
                issue_keys(&ex.projects, texts),
                src["complete"] == json!(true),
            )
        }
    }
}

impl Ctx<'_> {
    /// One page through the connection, re-checked against the policy now.
    async fn page(&self, spec: &HttpIn, path: &str, left: usize) -> Result<Value, GetError> {
        let err = |message: String| GetError {
            message,
            exhausted: false,
        };
        let policy = self.policy().await.map_err(|s| err(s.message()))?;
        if !policy.connections.contains(&spec.connection) {
            return Err(err(not_approved(&spec.connection).error));
        }
        let native = native(self.state).map_err(|f| err(f.to_string()))?;
        let g = &self.a.grant;
        let ws = self.a.principal.workspace_id();
        if denies(native, &g.user_id, "", Some(ws), "connections", "read")
            .await
            .map_err(|f| err(f.to_string()))?
        {
            return Err(err("Your rules deny connections.read".into()));
        }
        let profile = cc::connection_for(native, &spec.connection, &g.user_id, Some(ws))
            .await
            .map_err(|f| err(f.to_string()))?;
        // `assertInternalConnection`.
        let approval = data_approval(&self.a.db, &g.plugin)
            .await
            .map_err(|f| err(f.to_string()))?;
        if g.data_approval != approval_stamp(approval.as_ref()) {
            return Err(err("The plugin data approval changed during collection; review the result before starting another run.".into()));
        }
        if let Some(ap) = &approval
            && ap["level"].as_f64().is_some_and(|l| l > 1.0)
            && !super::super::connections::trusted(ap, &profile)
        {
            return Err(err("The connection destination changed or is not trusted for this data level. Review Data access in the plugin settings.".into()));
        }
        let caller = Caller {
            user: g.user_id.clone(),
            workspace: Some(ws.to_owned()),
            tool: "connections",
            agent: String::new(),
            trusted_mcp_transport: false,
        };
        let limit = MAX_PAGE_BYTES.min(left);
        let read = async {
            let authed = cc::authenticated(
                native,
                &profile,
                &caller,
                path,
                "GET",
                vec![("accept".into(), "application/json".into())],
                None,
            )
            .await
            .map_err(|e| (e, false))?;
            let status = authed.response.status();
            let text = cc::read_bounded(authed.response, limit)
                .await
                .map_err(|e| (e, true))?;
            Ok::<_, (String, bool)>((status, text, authed.secrets))
        };
        let (status, text, secrets) = match tokio::time::timeout(HTTP_TIMEOUT, read).await {
            Err(_) => return Err(err("The connection request timed out".into())),
            Ok(Err((_, true))) if limit < MAX_PAGE_BYTES => {
                return Err(GetError {
                    message: BUDGET_EXHAUSTED.into(),
                    exhausted: true,
                });
            }
            Ok(Err((e, _))) => return Err(err(e)),
            Ok(Ok(r)) => r,
        };
        if !status.is_success() {
            return Err(err(format!("HTTP {}", status.as_u16())));
        }
        let body: Value =
            serde_json::from_str(&text).map_err(|_| err("The response is not JSON".into()))?;
        Ok(octipus_tools::credential_redaction::redact_credential_data(
            &body, &secrets,
        ))
    }

    async fn fetch_pages(&mut self, spec: &HttpIn) -> Value {
        let mut budget = std::mem::take(&mut self.budget);
        let this = &*self;
        let out = paginate(
            spec,
            |path, left| async move { this.page(spec, &path, left).await },
            &mut budget,
        )
        .await;
        self.budget = budget;
        out
    }

    /// `collectHttp`.
    async fn collect_http(&mut self, spec: &HttpIn, repos: &[Value], earlier: &[Value]) -> Value {
        let at = iso_now();
        let head = json!({"id": spec.id, "connection": spec.connection, "pages": 0, "items": [], "total": null});
        let Some(ex) = &spec.expand else {
            let mut v = json!({"id": spec.id, "connection": spec.connection, "at": at});
            if let (Some(v), Value::Object(o)) = (v.as_object_mut(), self.fetch_pages(spec).await) {
                v.extend(o);
            }
            return v;
        };
        let (keys, complete) = expansion_keys(ex, repos, earlier);
        if !self.budget.take(&json!(keys), keys.len()) {
            let mut v = head;
            v["complete"] = json!(false);
            v["error"] = json!(BUDGET_EXHAUSTED);
            v["at"] = json!(at);
            return v;
        }
        let mut merged = head;
        merged["at"] = json!(at);
        merged["complete"] = json!(complete);
        merged["keys"] = json!(keys);
        if !complete {
            merged["error"] = json!("The source of the keys is incomplete");
        }
        let mut pages = 0;
        let mut items = vec![];
        for batch in keys.chunks(ex.batch) {
            if self.budget.exhausted {
                merged["complete"] = json!(false);
                merged["error"] = json!(BUDGET_EXHAUSTED);
                break;
            }
            let joined = url::form_urlencoded::byte_serialize(batch.join(",").as_bytes())
                .collect::<String>();
            let one = HttpIn {
                path: spec.path.replace("{keys}", &joined),
                ..spec.clone()
            };
            let out = self.fetch_pages(&one).await;
            pages += out["pages"].as_u64().unwrap_or(0);
            items.extend(out["items"].as_array().cloned().unwrap_or_default());
            if out["complete"] != json!(true) {
                merged["complete"] = json!(false);
                merged["error"] = out["error"].clone();
            }
        }
        merged["pages"] = json!(pages);
        merged["items"] = json!(items);
        merged
    }
}

// ── Runs ───────────────────────────────────────────────────────────────────

/// `collectEvidence`: the whole run, stages reported through `stage`.
async fn collect(
    state: &AppState,
    a: &Authorized,
    req: &Request,
    job: Option<&str>,
) -> Result<Value, Stop> {
    let started = iso_now();
    let mut ctx = Ctx {
        state,
        a,
        environment_id: &req.environment_id,
        max_commits: req.max_commits,
        budget: Budget::default(),
    };
    let report_stage = async |s: String| {
        if let Some(id) = job {
            let _ = sqlx::query("UPDATE background_jobs SET stage = $2, updated_at = now() WHERE id = $1::uuid AND status = 'running'")
                .bind(id)
                .bind(s)
                .execute(&a.db)
                .await;
        }
    };
    let mut repos = vec![];
    for r in &req.repos {
        if ctx.budget.exhausted {
            repos.push(json!({"key": r.key, "shallow": null, "fetches": [], "baseline": null, "refs": [], "ranges": [], "pairs": [],
                "complete": false, "problems": [format!("not collected: {BUDGET_EXHAUSTED}")]}));
            continue;
        }
        report_stage(format!("repository {}", r.key)).await;
        repos.push(collect_repo(&mut ctx, r).await?);
    }
    let mut http = vec![];
    for h in &req.http {
        if ctx.budget.exhausted {
            http.push(json!({"id": h.id, "connection": h.connection, "pages": 0, "items": [], "total": null, "complete": false,
                "error": BUDGET_EXHAUSTED, "at": iso_now()}));
            continue;
        }
        report_stage(format!("request {}", h.id)).await;
        let one = ctx.collect_http(h, &repos, &http).await;
        http.push(one);
    }
    let complete = repos
        .iter()
        .chain(&http)
        .all(|e| e["complete"] == json!(true));
    Ok(
        json!({"environmentId": req.environment_id, "startedAt": started, "finishedAt": iso_now(),
        "complete": complete, "repos": repos, "http": http}),
    )
}

static IN_FLIGHT: LazyLock<Mutex<HashMap<String, u32>>> = LazyLock::new(Mutex::default);

fn in_flight() -> std::sync::MutexGuard<'static, HashMap<String, u32>> {
    IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn release(key: &str) {
    let mut m = in_flight();
    match m.get(key).copied().unwrap_or(1) {
        0 | 1 => {
            m.remove(key);
        }
        n => {
            m.insert(key.to_owned(), n - 1);
        }
    }
}

/// `startCollectorRun` after the tool and space checks: the request, the
/// up-front refusals, the run caps, then the background run.
#[allow(clippy::too_many_lines)] // startCollectorRun: every up-front refusal, then the job
pub(super) async fn start(state: &Arc<AppState>, a: Authorized, bytes: &[u8]) -> Outcome<Value> {
    let body: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    let req = match parse_request(&body) {
        Ok(r) => r,
        Err(e) => return Ok(Err(Refusal::new(400, "invalid", e))),
    };
    let native = native(state)?;
    let g = Arc::clone(&a.grant);
    let ws = a.principal.workspace_id().to_owned();
    // Refuse up front what would fail on the first step.
    let policy = match resolve_policy(state, native, &a, &req.environment_id).await? {
        Ok(p) => p,
        Err(r) => return Ok(Err(r)),
    };
    for r in &req.repos {
        if let Err(refused) = repo_dir(&policy, &r.path) {
            return Ok(Err(refused));
        }
        if let Some((c, _)) = r
            .fetch
            .as_ref()
            .filter(|(c, _)| !policy.connections.contains(c))
        {
            return Ok(Err(not_approved(c)));
        }
    }
    if let Some(h) = req
        .http
        .iter()
        .find(|h| !policy.connections.contains(&h.connection))
    {
        return Ok(Err(not_approved(&h.connection)));
    }
    if req.repos.iter().any(|r| r.fetch.is_some())
        && denies(native, &g.user_id, "", Some(&ws), "connections", "fetch").await?
    {
        return Ok(Err(Refusal::new(
            403,
            "connection_denied",
            "Your rules deny connections.fetch",
        )));
    }
    if !req.http.is_empty()
        && denies(native, &g.user_id, "", Some(&ws), "connections", "read").await?
    {
        return Ok(Err(Refusal::new(
            403,
            "connection_denied",
            "Your rules deny connections.read",
        )));
    }
    let key = format!("{}\n{}", g.plugin, g.user_id);
    if in_flight().get(&key).copied().unwrap_or(0) >= MAX_IN_FLIGHT {
        let mut r = Refusal::new(
            429,
            "too_many_runs",
            format!("At most {MAX_IN_FLIGHT} collector run of a plugin at once"),
        );
        r.retry_after = Some(60);
        return Ok(Err(r));
    }
    if let Err(after) = limited(
        &format!("plugin-host-collector:{}:{}", g.plugin, g.user_id),
        RUN_BURST,
        RUNS_PER_HOUR / 3600.0,
    ) {
        let mut r = Refusal::new(
            429,
            "rate_limited",
            format!("At most {RUNS_PER_HOUR} collector runs an hour per plugin"),
        );
        r.retry_after = Some(after);
        return Ok(Err(r));
    }
    let title = req
        .title
        .as_deref()
        .map(octipus_models::js::trim)
        .filter(|t| !t.is_empty())
        .map_or_else(
            || {
                format!(
                    "{} repositories, {} requests",
                    req.repos.len(),
                    req.http.len()
                )
            },
            str::to_owned,
        )
        .chars()
        .take(200)
        .collect::<String>();
    // Reserved before the first await of the row: two requests never both pass.
    *in_flight().entry(key.clone()).or_default() += 1;
    let payload = json!({"plugin": g.plugin, "tool": g.tool, "environmentId": req.environment_id, "workspaceId": ws});
    let id: Result<String, sqlx::Error> = sqlx::query_scalar(
        "INSERT INTO background_jobs (kind, user_id, workspace_id, title, status, payload, started_at)
         VALUES ('collector', $1::uuid, $2::uuid, $3, 'running', $4::jsonb, now()) RETURNING id::text",
    )
    .bind(&g.user_id)
    .bind(&ws)
    .bind(&title)
    .bind(payload.to_string())
    .fetch_one(&a.db)
    .await;
    let id = match id {
        Ok(id) => id,
        Err(e) => {
            release(&key);
            return Err(e.into());
        }
    };
    tracing::info!(
        plugin = g.plugin,
        job_id = id,
        repos = req.repos.len(),
        http = req.http.len(),
        "plugin-host: collector run started"
    );
    tokio::spawn(in_background(Arc::clone(state), a, req, id.clone(), key));
    Ok(Ok(json!({"id": id, "status": "running"})))
}

/// `collectInBackground`.
async fn in_background(state: Arc<AppState>, a: Authorized, req: Request, id: String, key: String) {
    let cancel = CancellationToken::new();
    let stopped: Arc<Mutex<Option<String>>> = Arc::default();
    {
        let (cancel, stopped) = (cancel.clone(), Arc::clone(&stopped));
        track_plugin_run(
            &id,
            LiveRun {
                plugin: a.grant.plugin.clone(),
                session_id: format!("collector:{id}"),
                stop: Box::new(move |reason| {
                    stopped
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_or_insert_with(|| reason.to_owned());
                    cancel.cancel();
                }),
            },
        );
    }
    let ran = tokio::select! {
        () = cancel.cancelled() => None,
        r = tokio::time::timeout(RUN_TIMEOUT, collect(&state, &a, &req, Some(&id))) => Some(r),
    };
    let stop_reason = stopped
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let result = match (stop_reason, ran) {
        (Some(reason), _) => Err(reason),
        (None, None) => Err("Cancelled".into()),
        (None, Some(Err(_))) => Err(format!(
            "The collector run took longer than {} minutes and was stopped",
            RUN_TIMEOUT.as_secs() / 60
        )),
        (None, Some(Ok(Err(stop)))) => Err(stop.message()),
        (None, Some(Ok(Ok(evidence)))) => finish(&state, &a, &req, evidence).await,
    };
    let done = match &result {
        Ok(result) => sqlx::query(
            "UPDATE background_jobs SET status = 'done', stage = 'done', result = $2::jsonb, result_ref = NULL, error = NULL,
               finished_at = now(), updated_at = now() WHERE id = $1::uuid AND status = 'running'",
        )
        .bind(&id)
        .bind(result.to_string())
        .execute(&a.db)
        .await,
        Err(message) => {
            tracing::warn!(plugin = a.grant.plugin, job_id = id, err = message, "plugin-host: collector run failed");
            sqlx::query(
                "UPDATE background_jobs SET status = 'error', error = $2, finished_at = now(), updated_at = now()
                 WHERE id = $1::uuid AND status = 'running'",
            )
            .bind(&id)
            .bind(message.chars().take(1000).collect::<String>())
            .execute(&a.db)
            .await
        }
    };
    if let Err(err) = done {
        tracing::error!(job_id = id, %err, "plugin-host: could not record a collector run's end");
    }
    untrack_plugin_run(&id);
    release(&key);
}

/// The stored result: the evidence within its bound, at the level now.
async fn finish(
    state: &AppState,
    a: &Authorized,
    req: &Request,
    evidence: Value,
) -> Result<Value, String> {
    if evidence.to_string().len() > MAX_RESULT_BYTES {
        return Err(format!(
            "The evidence exceeds {MAX_RESULT_BYTES} bytes; collect fewer repositories or a smaller range"
        ));
    }
    let native = native(state).map_err(|f| f.to_string())?;
    let level = match resolve_policy(state, native, a, &req.environment_id).await {
        Ok(Ok(p)) => p.level,
        Ok(Err(r)) => return Err(r.error),
        Err(f) => return Err(f.to_string()),
    };
    tracing::info!(
        plugin = a.grant.plugin,
        complete = evidence["complete"] == json!(true),
        "plugin-host: collector run finished"
    );
    Ok(json!({"evidence": evidence, "protectionLevel": level}))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn spec(p: &Value) -> HttpIn {
        parse_request(&json!({"environmentId": "e", "http": [{"id": "h", "connection": "c", "path": "/api/x?q=1", "pagination": p}]}))
            .unwrap()
            .http
            .remove(0)
    }

    #[tokio::test]
    async fn offset_pages_until_the_total_and_charge_the_budget() {
        let s = spec(
            &json!({"type": "offset", "itemsPointer": "/values", "startParam": "startAt", "limitParam": "maxResults", "limit": 2, "totalPointer": "/total"}),
        );
        let seen = Mutex::new(vec![]);
        let mut budget = Budget::default();
        let out = paginate(
            &s,
            |path, _| {
                seen.lock().unwrap().push(path.clone());
                async move {
                    let start: usize = path
                        .split("startAt=")
                        .nth(1)
                        .and_then(|r| r.split('&').next())
                        .unwrap()
                        .parse()
                        .unwrap();
                    Ok(json!({"total": 3, "values": (start..3.min(start + 2)).collect::<Vec<_>>()}))
                }
            },
            &mut budget,
        )
        .await;
        assert_eq!(
            out,
            json!({"items": [0, 1, 2], "pages": 2, "total": 3, "complete": true})
        );
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "/api/x?q=1&startAt=0&maxResults=2",
                "/api/x?q=1&startAt=2&maxResults=2"
            ]
        );
        let mut tiny = Budget::of(4, 10);
        let out = paginate(
            &s,
            |_, _| async { Ok(json!({"total": 3, "values": [1, 2]})) },
            &mut tiny,
        )
        .await;
        assert_eq!(out["error"], json!(BUDGET_EXHAUSTED));
        assert!(tiny.exhausted);
    }

    #[tokio::test]
    async fn token_pages_follow_the_next_token() {
        let s = spec(
            &json!({"type": "token", "itemsPointer": "/items", "tokenParam": "next", "nextTokenPointer": "/next"}),
        );
        let out = paginate(
            &s,
            |path, _| async move {
                Ok(if path.contains("next=t1") {
                    json!({"items": ["b"], "next": null})
                } else {
                    json!({"items": ["a"], "next": "t1"})
                })
            },
            &mut Budget::default(),
        )
        .await;
        assert_eq!(
            out,
            json!({"items": ["a", "b"], "pages": 2, "total": null, "complete": true})
        );
    }

    #[test]
    fn requests_are_checked_as_the_schema_checks_them() {
        assert!(
            parse_request(&json!({"environmentId": "e"}))
                .unwrap_err()
                .contains("Nothing to collect")
        );
        let bad_ref = json!({"environmentId": "e", "repos": [{"key": "r", "path": "/x", "baseline": {"name": "b", "branch": "a..b"}, "refs": [{"name": "m", "branch": "main"}]}]});
        assert!(
            parse_request(&bad_ref)
                .unwrap_err()
                .starts_with("repos.0.baseline.branch")
        );
        let keys = json!({"environmentId": "e", "http": [{"id": "h", "connection": "c", "path": "/x/{keys}", "pagination": {"type": "none", "itemsPointer": ""}}]});
        assert!(
            parse_request(&keys)
                .unwrap_err()
                .contains("{keys} in path and expand go together")
        );
    }

    #[test]
    fn issue_keys_are_the_listed_projects_only() {
        let p = vec!["DEV".to_owned(), "OPS".to_owned()];
        assert_eq!(
            issue_keys(&p, ["DEV-12: fix", "see OPS-3 and XDEV-4, DEV-12, DEV-0"]),
            ["DEV-12", "OPS-3"]
        );
    }

    #[test]
    fn log_records_parse_into_commit_evidence() {
        let c =
            parse_log("\x1eabc\x1fp1 p2\x1f0\x1fsubject\x1f body \n\n\x1edef\x1f\x1f1\x1fs2\x1f");
        assert_eq!(
            c[0],
            json!({"sha": "abc", "parents": ["p1", "p2"], "committedAt": "1970-01-01T00:00:00.000Z", "subject": "subject", "body": "body"})
        );
        assert_eq!(c[1]["parents"], json!([]));
    }
}
