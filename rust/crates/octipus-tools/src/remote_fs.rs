//! A filesystem operation on the remote account of an SSH execution
//! environment: the filesystem tool's handlers, the scorer host's
//! `file_exists` and the workspace snapshot of a stage that ran there.
//!
//! Each round trip runs one short POSIX `sh` script on the remote host,
//! through the environment's SSH transport
//! ([`crate::environment::environment_exec`]). The script checks its paths
//! against the approved folders, does one thing and reports; matching, editing,
//! sorting and limits happen here. The remote account needs only what a Linux,
//! macOS or `BusyBox` system has: `sh`, `find`, `stat`, `sed`, `readlink`,
//! `mktemp` and the usual file commands.
//!
//! A script's data comes back raw on stdout, after a line with the run's
//! random token. Its report comes back on stderr, one `<token> <key> <value>`
//! line per fact and `ok` last, so neither a login banner, a program's
//! complaint nor a file's name can pass for either. `mut` is reported just
//! before anything changes: without it, a failure is `NotExecuted`.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use octipus_models::js;
use serde_json::{Map, Value, json};

use crate::environment::{Backend, environment_exec, path_in_environment, quote_runtime_arg as q};
use crate::filesystem::{decode, glob_or_regex, iso_time};
use crate::js_regex::safe_regexp;
use crate::paths::{relative, resolve};
use crate::shell::exec::{ExecOptions, Stream};
use crate::workspace_snapshot::{self, WorkspaceSnapshot};
use crate::{ToolContext, ToolError};

/// The largest file read or written.
const MAX_FILE: usize = 1024 * 1024;
/// The most stdout kept: a listing over it is `truncated`.
const MAX_DATA: usize = 8 * 1024 * 1024;
/// Entries of one listing.
const MAX_ENTRIES: usize = 1000;
/// Entries read before a listing is sorted and cut, so that the cut does not
/// depend on the order in which the remote directory answers.
const LISTED: usize = 20_000;
/// Entries one search looks at.
const SCANNED: usize = 100_000;

/// What every script starts with, after its token `N`.
///
/// - `real`: the physical path of `$1` in `r`, through its nearest existing
///   parent when it does not exist yet. The `echo .` keeps a trailing newline
///   from being lost, so such a path is refused and not mistaken for another.
/// - `target`: `real` of `$1` in `t`, or a refusal: `$1` must be in an
///   approved folder as written (`$2` is 1 when it is) or by its real parent,
///   and `t` really in one. `top` is 1 for an approved folder itself.
const PRELUDE: &str = r#"
LC_ALL=C; export LC_ALL
nl='
'
say() { printf '%s %s\n' "$N" "$1" >&2; }
fail() { say "fail $1"; exit 1; }
missing() { fail "ENOENT: no such file or directory, $1 '$2'"; }
real() {
  a=$1; rest=
  while [ ! -e "$a" ] && [ ! -L "$a" ]; do rest=/${a##*/}$rest; a=${a%/*}; a=${a:-/}; done
  if [ -d "$a" ]; then r=$(cd -P "$a" && pwd -P && echo .) || fail; r=${r%"$nl".}
  elif [ -L "$a" ]; then
    [ -e "$a" ] || missing realpath "$a"
    r=$(readlink -f "$a" && echo .) || fail; r=${r%"$nl".}
  else r=$(cd -P "${a%/*}/" && pwd -P && echo .) || fail; r=${r%"$nl".}; r=${r%/}/${a##*/}
  fi
  r=${r%/}$rest; r=${r:-/}
  case $r in *"$nl"*) fail "Choose a path without line breaks";; esac
}
under() { u=${2%/}; case ${1%/}/ in "$u"/*) return 0;; esac; return 1; }
target() {
  lexical=$2; eachroot lexically "$1"
  [ "$lexical" = 1 ] || fail "Path is outside approved remote folders"
  real "$1"; t=$r; inside=0; top=0; eachroot physically
  [ "$inside" = 1 ] || fail "Symlink leaves approved remote folders"
}
lexically() { if under "$2" "$1"; then lexical=1; fi; }
physically() { if under "$t" "$1"; then inside=1; fi; if [ "$t" = "$1" ]; then top=1; fi; }
begin() { printf '%s\n' "$N"; }
sum_of() { cksum <"$1" 2>/dev/null || sha256sum <"$1" 2>/dev/null; }
say start
"#;

/// The size, times and mode of `$t` (GNU and `BusyBox`, else BSD `stat`).
const FILE_INFO: &str = r#"
[ -e "$t" ] || missing stat "$t"
kind=other; if [ -d "$t" ]; then kind=directory; elif [ -f "$t" ]; then kind=file; fi
if stat -c %s / >/dev/null 2>&1
then i=$(stat -L -c '%s %a %.9Y %.9Z %.9W' "$t")
else i=$(stat -L -f '%z %Lp %Fm %Fc %FB' "$t")
fi || fail
say "info $kind $i"
"#;

/// The file `$t` on stdout; its checksum lets [`WRITE`] see a later change.
const READ: &str = r#"
[ -d "$t" ] && fail "EISDIR: illegal operation on a directory, read"
[ -e "$t" ] || missing stat "$t"
[ -f "$t" ] || fail "Not a regular file"
n=$(wc -c <"$t") || fail
[ "$n" -le "$max" ] || fail "File is too large; maximum is 1 MiB"
sum=$(sum_of "$t")
say "size $((n))"; say "sum $sum"
begin; cat "$t" || fail
"#;

/// Stdin into the file `$t`. All of it must have arrived first.
const WRITE: &str = r#"
[ -d "$t" ] && fail "EISDIR: illegal operation on a directory, open '$t'"
tmp=$(mktemp) || fail
trap 'rm -f "$tmp"' EXIT
cat >"$tmp" || fail
got=$(wc -c <"$tmp") || fail
[ "$got" -eq "$bytes" ] || fail "The connection closed before all content arrived"
if [ -n "$sum" ]; then
  now=$(sum_of "$t")
  [ "$now" = "$sum" ] || fail "The file changed while it was being edited; read it again"
fi
say mut
if [ "$parents" = 1 ]; then up=${t%/*}; mkdir -p "${up:-/}" || fail; fi
if [ "$append" = 1 ]; then cat "$tmp" >>"$t" || fail; else cat "$tmp" >"$t" || fail; fi
"#;

const DELETE: &str = r#"
[ "$top" = 0 ] || fail "Cannot delete an environment root"
[ -e "$t" ] || missing rm "$t"
if [ -d "$t" ] && [ "$recursive" = 0 ]; then fail "Path is a directory; set recursive to delete it"; fi
say mut
rm -rf "$t" || fail
"#;

/// `$s` to `$t`: never into a directory `$t`, as `cp` and `mv` would.
const COPY_OR_MOVE: &str = r#"
[ -e "$s" ] || missing "$verb" "$s"
[ -d "$t" ] && fail "EISDIR: destination is a directory, $verb '$t'"
if [ "$verb" = copyfile ] && [ -d "$s" ]; then fail "EISDIR: source is a directory, copyfile '$s'"; fi
say mut
up=${t%/*}; mkdir -p "${up:-/}" || fail
if [ "$verb" = copyfile ]; then cp -f "$s" "$t" || fail; else mv -f "$s" "$t" || fail; fi
"#;

/// Changes into the directory `$t` for a `find .`.
const ENTER: &str = r#"
[ -e "$t" ] || missing scandir "$t"
[ -d "$t" ] || fail "ENOTDIR: not a directory, scandir '$t'"
cd -P "$t" || fail
begin
"#;

/// `withFileMutationQueue`: one operation at a time per remote path.
// ponytail: the key map only grows (one small entry per path touched);
// evict idle keys if a process ever touches millions of remote paths.
static QUEUES: Mutex<Option<HashMap<String, Arc<Mutex<()>>>>> = Mutex::new(None);

fn queue(key: String) -> Arc<Mutex<()>> {
    let mut map = QUEUES.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(map.get_or_insert_with(HashMap::new).entry(key).or_default())
}

fn refused(message: impl Into<String>) -> ToolError {
    ToolError::NotExecuted(message.into())
}

/// What a script reported.
struct Report {
    facts: HashMap<String, String>,
    data: Vec<u8>,
    /// Stdout went past [`MAX_DATA`].
    overflow: bool,
}

impl Report {
    fn get(&self, key: &str) -> &str {
        self.facts.get(key).map_or("", String::as_str)
    }

    fn path(&self) -> &str {
        self.get("path")
    }

    /// The lines of a listing.
    fn lines(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.data)
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// The remote account, and the folders this caller may touch there.
struct Remote<'a> {
    ctx: &'a ToolContext,
    environment: &'a crate::environment::ExecutionEnvironment,
    cwd: String,
    roots: Vec<String>,
}

impl<'a> Remote<'a> {
    fn new(ctx: &'a ToolContext) -> Result<Self, ToolError> {
        let environment = ctx
            .environment
            .as_ref()
            .filter(|e| e.backend == Backend::Ssh)
            .ok_or_else(|| refused("No remote environment selected"))?;
        let cwd = ctx
            .project_path
            .clone()
            .or_else(|| environment.roots.first().cloned())
            .unwrap_or_default();
        // `hasAccountAuthority ? accountFileRoots(environment) : roots`; over
        // SSH the account's roots are `/`.
        let roots = if ctx.account_authority {
            vec!["/".to_owned()]
        } else {
            environment.roots.iter().map(|r| resolve(&[r])).collect()
        };
        Ok(Self {
            ctx,
            environment,
            cwd,
            roots,
        })
    }

    /// Holds the queue of `path` while an operation on it runs.
    fn queue(&self, path: &str) -> Arc<Mutex<()>> {
        queue(format!(
            "ssh:{}:{}",
            self.environment.id,
            resolve(&[&self.cwd, path])
        ))
    }

    /// The script line that resolves and checks `path` into `$t`.
    fn target(&self, path: &str) -> Result<String, ToolError> {
        if path.contains(['\0', '\n']) {
            return Err(refused("Choose a valid path"));
        }
        let path = resolve(&[&self.cwd, path]);
        let lexical = self.roots.iter().any(|r| path_in_environment(r, &path));
        Ok(format!("target {} {}\n", q(&path), u8::from(lexical)))
    }

    /// Runs `script` with `input` on its stdin.
    fn run(&self, script: &str, input: String) -> Result<Report, ToolError> {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut program = format!("N={token}{PRELUDE}eachroot() {{\n");
        for root in &self.roots {
            let root = q(root);
            let _ = writeln!(
                program,
                "[ -e {root} ] || missing realpath {root}; real {root}; \"$1\" \"$r\" \"$2\""
            );
        }
        let _ = write!(program, "}}\n{script}\nsay ok");

        let stdout = Arc::new(Mutex::new((Vec::new(), false)));
        let sink = Arc::clone(&stdout);
        let options = ExecOptions {
            timeout: Some(Duration::from_secs(30)),
            input: Some(input),
            // The remote `sh` reads the script; nothing local does.
            unsafe_shell: true,
            on_data: Some(Arc::new(move |stream, chunk: &[u8]| {
                if stream == Stream::Stdout {
                    let mut out = sink.lock().unwrap_or_else(PoisonError::into_inner);
                    let room = MAX_DATA.saturating_sub(out.0.len());
                    out.1 |= chunk.len() > room;
                    out.0.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
            })),
            ..ExecOptions::default()
        };
        let result = environment_exec(
            self.environment,
            &program,
            &self.cwd,
            &options,
            self.ctx.account_authority,
        )?;
        if result.killed {
            return Err(ToolError::Failed(
                "Remote filesystem operation was interrupted; inspect its outcome before retrying a write".into(),
            ));
        }

        let mut facts = HashMap::new();
        // What a remote program itself said, for a failure without a text.
        let mut said: Vec<&str> = Vec::new();
        for line in result.stderr.lines() {
            match line
                .strip_prefix(&token)
                .and_then(|rest| rest.strip_prefix(' '))
            {
                Some(fact) => {
                    let (key, value) = fact.split_once(' ').unwrap_or((fact, ""));
                    if key == "start" {
                        said.clear();
                    }
                    facts.insert(key.to_owned(), value.to_owned());
                }
                None => said.push(line),
            }
        }
        if !facts.contains_key("ok") {
            let message = match facts.get("fail") {
                Some(m) if !m.is_empty() => m.clone(),
                Some(_) => said.join("\n"),
                None => format!(
                    "Remote filesystem returned an invalid response{}{}",
                    if said.is_empty() { "" } else { ": " },
                    said.join("\n")
                ),
            };
            let changed_nothing = facts.contains_key("fail") && !facts.contains_key("mut");
            return Err(if changed_nothing {
                refused(message)
            } else {
                ToolError::Failed(message)
            });
        }
        if let Some(partial) = facts.get_mut("partial") {
            *partial = said.join("\n");
        }
        let (stdout, overflow) =
            std::mem::take(&mut *stdout.lock().unwrap_or_else(PoisonError::into_inner));
        // A login script may have printed something before the token's line.
        let mark = format!("{token}\n");
        let data = stdout
            .windows(mark.len())
            .position(|w| w == mark.as_bytes())
            .map_or_else(Vec::new, |i| stdout[i + mark.len()..].to_vec());
        Ok(Report {
            facts,
            data,
            overflow,
        })
    }

    fn read(&self, path: &str) -> Result<Report, ToolError> {
        let report = self.run(
            &format!(
                "{}say \"path $t\"\nmax={MAX_FILE}{READ}",
                self.target(path)?
            ),
            String::new(),
        )?;
        if report.get("size").parse() != Ok(report.data.len()) {
            return Err(refused("The file changed while it was being read"));
        }
        Ok(report)
    }

    /// `content` into `path`, or after what it holds; `sum` is the
    /// checksum the file must still have.
    fn write(
        &self,
        path: &str,
        content: String,
        append: bool,
        parents: bool,
        sum: &str,
    ) -> Result<Report, ToolError> {
        let script = format!(
            "{}say \"path $t\"\nbytes={} append={} parents={} sum={}{WRITE}",
            self.target(path)?,
            content.len(),
            u8::from(append),
            u8::from(parents),
            q(sum),
        );
        self.run(&script, content)
    }

    fn edit(&self, path: &str, args: &Map<String, Value>) -> Result<Value, ToolError> {
        let read = self.read(path)?;
        let before = std::str::from_utf8(&read.data)
            .map_err(|_| refused("Only UTF-8 text files can be edited"))?;
        let text = |key: &str| args.get(key).and_then(Value::as_str);
        let (Some(old), Some(new)) = (
            text("old_string").filter(|s| !s.is_empty()),
            text("new_string").filter(|s| Some(*s) != text("old_string")),
        ) else {
            return Err(refused(
                "Choose a non-empty old_string and a different new_string",
            ));
        };
        let all = crate::truthy(args.get("replace_all"));
        let count = before.matches(old).count();
        if count == 0 || (!all && count != 1) {
            return Err(refused(
                "old_string must match exactly once, or use replace_all",
            ));
        }
        let sum = read.get("sum");
        if sum.is_empty() {
            return Err(refused(
                "Editing needs cksum or sha256sum on the remote host",
            ));
        }
        let content = before.replace(old, new);
        if content.len() > MAX_FILE {
            return Err(refused("Content is too large"));
        }
        let wrote = self.write(path, content, false, false, sum)?;
        Ok(json!({ "success": true, "path": wrote.path(), "replacements": count }))
    }

    /// Runs `find . <expression>` in `path`; its output through `filter`.
    fn find(&self, path: &str, expression: &str, filter: &str) -> Result<Report, ToolError> {
        self.run(
            &format!(
                "real {cwd}\nsay \"cwd $r\"\n{target}say \"path $t\"\n{ENTER}\
                 {{ find . {expression} || say partial; }} | {filter}",
                cwd = q(&self.cwd),
                target = self.target(path)?,
            ),
            String::new(),
        )
    }

    fn list(&self, path: &str, recursive: bool, hidden: bool) -> Result<Value, ToolError> {
        // Names with a line break are left out: they could pass for others.
        // No parentheses: inside them, `BusyBox` never runs an `-exec … +`.
        let expression = format!(
            "{} -name . -o {} -name \"*$nl*\" -prune -o -type l -o \
             -type d -exec printf 'd%s\\n' {{}} + -o -exec printf 'f%s\\n' {{}} +",
            if recursive { "" } else { "-maxdepth 1" },
            if hidden { "" } else { "-name '.*' -prune -o" },
        );
        let report = self.find(path, &expression, &format!("sed {}q", LISTED + 1))?;
        let mut lines = report.lines();
        lines.retain(|l| l.starts_with("d./") || l.starts_with("f./"));
        if report.facts.contains_key("partial") && lines.len() <= LISTED {
            return Err(refused(format!(
                "Some folders could not be read. {}",
                report.get("partial")
            )));
        }
        // A directory before its entries, siblings by name.
        lines.sort_by(|a, b| a[1..].split('/').cmp(b[1..].split('/')));
        let root = report.path().trim_end_matches('/');
        let entries: Vec<Value> = lines
            .iter()
            .take(MAX_ENTRIES)
            .map(|line| {
                let rel = &line[3..];
                let kind = if line.starts_with('d') {
                    "directory"
                } else {
                    "file"
                };
                let name = rel.rsplit('/').next().unwrap_or(rel);
                json!({ "name": name, "path": format!("{root}/{rel}"), "type": kind })
            })
            .collect();
        Ok(json!({ "path": report.path(), "entries": entries }))
    }

    fn search(&self, path: &str, args: &Map<String, Value>) -> Result<Value, ToolError> {
        let given = args.get("pattern").cloned().unwrap_or(Value::Null);
        let raw = given.as_str().unwrap_or_default();
        let Some(pattern) = safe_regexp(&glob_or_regex(raw)) else {
            return Ok(json!({
                "pattern": given,
                "results": [],
                "error": "Invalid or too complex regex pattern",
            }));
        };
        if !given.is_string() || js::utf16_len(raw) > 200 {
            return Err(refused("Choose a short filename pattern"));
        }
        let limit = match args.get("maxResults") {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        }
        .filter(|n: &f64| *n != 0.0 && !n.is_nan())
        .unwrap_or(100.0)
        .clamp(1.0, 1000.0)
        .ceil();
        // The line after the last one looked at becomes `more`.
        let filter = format!(
            "sed -n -e '{}{{s/.*/more/p;q;}}' -e {}",
            SCANNED + 1,
            q(&match name_filter(raw) {
                Some(f) => format!("/{f}/p"),
                None => "p".into(),
            })
        );
        let report = self.find(
            path,
            "! -name . \\( -name \"*$nl*\" -prune -o ! -type l -print \\)",
            &filter,
        )?;
        let mut lines = report.lines();
        let mut truncated = report.overflow || report.facts.contains_key("partial");
        if lines.last().is_some_and(|l| l == "more") {
            lines.pop();
            truncated = true;
        }
        lines.sort_by(|a, b| a.split('/').cmp(b.split('/')));
        let mut results: Vec<Value> = Vec::new();
        for line in &lines {
            let name = line.rsplit('/').next().unwrap_or(line);
            match pattern.test(name) {
                Some(false) => continue,
                Some(true) => {}
                None => {
                    return Err(ToolError::Failed(
                        "Regex match exceeded its backtracking budget".into(),
                    ));
                }
            }
            #[allow(clippy::cast_precision_loss)] // at most 1000
            if results.len() as f64 >= limit {
                truncated = true;
                break;
            }
            let full = resolve(&[report.path(), line]);
            results.push(relative(report.get("cwd"), &full).into());
        }
        Ok(json!({ "pattern": given, "results": results, "truncated": truncated }))
    }

    fn file_info(&self, path: &str) -> Result<Value, ToolError> {
        let script = format!("{}say \"path $t\"\n{FILE_INFO}", self.target(path)?);
        let report = self.run(&script, String::new())?;
        let info: Vec<&str> = report.get("info").split(' ').collect();
        let (Some(kind), Some(size), Some(mode), Some(modified)) = (
            info.first(),
            info.get(1).and_then(|s| s.parse::<u64>().ok()),
            info.get(2).and_then(|s| u32::from_str_radix(s, 8).ok()),
            info.get(3).and_then(|s| seconds(s)),
        ) else {
            return Err(ToolError::Failed(
                "Remote filesystem returned an invalid response".into(),
            ));
        };
        // Not every filesystem knows when a file was made: then, as Node, when
        // its inode last changed.
        let created = info
            .get(5)
            .and_then(|s| seconds(s))
            .filter(|t| t.0 > 0)
            .or_else(|| info.get(4).and_then(|s| seconds(s)))
            .unwrap_or(modified);
        let path = report.path();
        Ok(json!({
            "path": path,
            "name": path.rsplit('/').next().unwrap_or(path),
            "isFile": *kind == "file",
            "isDirectory": *kind == "directory",
            "size": size,
            "created": iso_time(created.0, created.1),
            "modified": iso_time(modified.0, modified.1),
            "permissions": format!("{:o}", mode & 0o777),
        }))
    }

    fn copy_or_move(&self, args: &Map<String, Value>, copy: bool) -> Result<Value, ToolError> {
        let script = format!(
            "{}s=$t\nsay \"source $s\"\n{}say \"path $t\"\nverb={}{COPY_OR_MOVE}",
            self.target(path_arg(args)?)?,
            self.target(string_arg(args, "destination")?)?,
            if copy { "copyfile" } else { "rename" },
        );
        let report = self.run(&script, String::new())?;
        Ok(json!({ "success": true, "source": report.get("source"), "destination": report.path() }))
    }
}

/// `stat`'s time, `<seconds>[.<fraction>]`, as seconds and nanoseconds.
fn seconds(s: &str) -> Option<(i64, i64)> {
    let (whole, fraction) = s.split_once(['.', ',']).unwrap_or((s, ""));
    let nanos: String = fraction
        .chars()
        .chain("000000000".chars())
        .take(9)
        .collect();
    Some((whole.parse().ok()?, nanos.parse().ok()?))
}

/// For a glob, a basic regular expression over `find`'s paths that matches
/// every name the glob does (and maybe more), so that a search does not
/// send every name over the connection.
fn name_filter(raw: &str) -> Option<String> {
    if glob_or_regex(raw) == raw {
        return None;
    }
    let name = raw.rsplit('/').next().unwrap_or(raw);
    let mut out = String::from("\\/");
    for c in name.chars() {
        match c {
            c if c.is_ascii_alphanumeric() || c == '_' || c == '-' => out.push(c),
            '.' => out.push_str("\\."),
            _ => out.push_str("[^/]*"),
        }
    }
    out.push('$');
    Some(out)
}

fn string_arg<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| refused("Choose a valid path"))
}

/// `args.path ?? args.source ?? '.'`.
fn path_arg(args: &Map<String, Value>) -> Result<&str, ToolError> {
    for key in ["path", "source"] {
        if args.get(key).is_some_and(|v| !v.is_null()) {
            return string_arg(args, key);
        }
    }
    Ok(".")
}

/// One handler of the filesystem tool, on the remote account.
///
/// # Errors
/// No SSH environment selected, or a refusal (`NotExecuted`: nothing
/// changed); an operation that failed after it began to change something, an
/// interrupted run or an answer that is not the script's (`Failed`).
pub fn remote_filesystem_operation(
    operation: &str,
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let remote = Remote::new(ctx)?;
    let path = path_arg(args)?;
    let lock = remote.queue(path);
    let _held = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let is = |key: &str| args.get(key) == Some(&Value::Bool(true));
    let unless = |key: &str| args.get(key) != Some(&Value::Bool(false));
    match operation {
        "read_file" => {
            let encoding = match args.get("encoding") {
                Some(Value::String(s)) if !s.is_empty() => s.as_str(),
                _ => "utf-8",
            };
            if decode(&[], encoding).is_none() {
                return Err(refused(format!(
                    "The argument 'encoding' is invalid encoding. Received '{encoding}'"
                )));
            }
            let report = remote.read(path)?;
            let content = decode(&report.data, encoding).unwrap_or_default();
            Ok(
                json!({ "path": report.path(), "size": js::utf16_len(&content), "content": content }),
            )
        }
        "write_file" | "append_file" => {
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| refused("content must be a string"))?;
            if content.len() > MAX_FILE {
                return Err(refused("Content is too large"));
            }
            let append = operation == "append_file";
            let report =
                remote.write(path, content.to_owned(), append, unless("createDirs"), "")?;
            Ok(json!({ "success": true, "path": report.path(), "bytesWritten": content.len() }))
        }
        "edit_file" => remote.edit(path, args),
        "list_directory" => remote.list(path, is("recursive"), is("includeHidden")),
        "file_info" => remote.file_info(path),
        "create_directory" => {
            let flag = if unless("recursive") { "-p " } else { "" };
            let script = format!(
                "{}say \"path $t\"\nsay mut\nmkdir {flag}\"$t\" || fail",
                remote.target(path)?
            );
            let report = remote.run(&script, String::new())?;
            Ok(json!({ "success": true, "path": report.path() }))
        }
        "delete_file" => {
            let script = format!(
                "{}say \"path $t\"\nrecursive={}{DELETE}",
                remote.target(path)?,
                u8::from(is("recursive"))
            );
            let report = remote.run(&script, String::new())?;
            Ok(json!({ "success": true, "path": report.path() }))
        }
        "copy_file" => remote.copy_or_move(args, true),
        "move_file" => remote.copy_or_move(args, false),
        "search_files" => remote.search(path, args),
        _ => Err(refused("Unsupported filesystem operation")),
    }
}

/// `snapshotWorkspace(root)` on the remote account, with the local walk's
/// pruning, suffixes and cap. A missing root is an empty snapshot.
///
/// # Errors
/// As [`remote_filesystem_operation`].
pub fn remote_snapshot(
    root: &str,
    max_files: usize,
    ctx: &ToolContext,
) -> Result<WorkspaceSnapshot, ToolError> {
    let remote = Remote::new(ctx)?;
    let (mut pruned, mut suffixes) = (String::new(), String::new());
    for dir in workspace_snapshot::PRUNED_DIRS {
        let _ = write!(pruned, "-name {} -o ", q(dir));
    }
    for suffix in workspace_snapshot::IGNORED_SUFFIXES {
        let _ = write!(suffixes, "! -name {} ", q(&format!("*{suffix}")));
    }
    // A name with a line break prints a line without a stamp, which makes the
    // snapshot `truncated`, like a folder that cannot be read.
    let script = format!(
        "{target}begin\n[ -e \"$t\" ] || {{ say ok; exit 0; }}\ncd -P \"$t\" || fail\n\
         if stat -c %s / >/dev/null 2>&1; then set -- -c '%s %.9Y %n'; else set -- -f '%z %Fm %N'; fi\n\
         {{ find . -type d \\( {pruned}-path {spill} \\) -prune -o -name \"*$nl*\" -print -o \
         -type f {suffixes}-exec stat \"$@\" {{}} + || say partial; }} | sed {last}q",
        target = remote.target(root)?,
        spill = q(&format!("./{}", crate::spill::SPILL_DIR)),
        last = 2 * max_files + 1,
    );
    let report = remote.run(&script, String::new())?;
    let mut snapshot = WorkspaceSnapshot {
        truncated: report.overflow || report.facts.contains_key("partial"),
        ..WorkspaceSnapshot::default()
    };
    for line in report.lines() {
        let mut parts = line.splitn(3, ' ');
        let (Some(size), Some(modified), Some(rel)) = (
            parts.next().and_then(|s| s.parse::<u64>().ok()),
            parts.next().and_then(seconds),
            parts.next().and_then(|p| p.strip_prefix("./")),
        ) else {
            snapshot.truncated = true;
            continue;
        };
        if !workspace_snapshot::is_egg_info_metadata(rel) {
            let stamp = format!("{}{:09}:{size}", modified.0, modified.1);
            snapshot.files.insert(rel.to_owned(), stamp);
        }
    }
    snapshot.truncated |= snapshot.files.len() > max_files;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_times_of_every_kind() {
        assert_eq!(
            seconds("1734946182.123456789"),
            Some((1_734_946_182, 123_456_789))
        );
        // `BusyBox` has whole seconds only.
        assert_eq!(seconds("1734946182"), Some((1_734_946_182, 0)));
        assert_eq!(seconds("0.5"), Some((0, 500_000_000)));
        assert_eq!(seconds("?"), None);
        assert_eq!(seconds("-"), None);
    }

    #[test]
    fn a_glob_is_filtered_remotely_a_regex_is_not() {
        assert_eq!(name_filter("*.txt").unwrap(), "\\/[^/]*\\.txt$");
        assert_eq!(
            name_filter("src/a?{b}'*").unwrap(),
            "\\/a[^/]*[^/]*b[^/]*[^/]*[^/]*$"
        );
        assert_eq!(name_filter("txt"), None);
        assert_eq!(name_filter("^a.*b$"), None);
    }

    #[test]
    fn without_ssh_nothing_runs() {
        let ctx = ToolContext::default();
        let err = remote_filesystem_operation("read_file", &Map::new(), &ctx).unwrap_err();
        assert!(
            matches!(err, ToolError::NotExecuted(ref m) if m == "No remote environment selected")
        );
        assert!(remote_snapshot("/", 1, &ctx).is_err());
    }
}
