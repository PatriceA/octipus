//! Filesystem tool parity: the same calls run through Node's handlers
//! (tests/filesystem-peer.ts, src/tools/filesystem/index.ts) and through
//! this crate, each on a fresh copy of one fixture tree at the same path,
//! must give equal answers and leave equal trees. `fixtures/filesystem.json`
//! is Node's answer, recorded with `RECORD_FS_FIXTURE=1`; it keeps the check
//! alive once src/ is gone. The live comparison needs the repository's
//! `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::collections::BTreeMap;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use octipus_tools::{Filesystem, ToolContext, ToolError, WorkspaceConfig, call};
use serde_json::{Map, Value, json};

const USER: &str = "11111111-1111-4111-8111-111111111111";
const SESSION: &str = "abcdef12-3456-4789-8abc-def012345678";

/// The tests share `/tmp/assistant-…` names; run them one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/filesystem.json")
}

struct World {
    _dir: tempfile::TempDir,
    /// Data root as created (lexical) and canonical.
    root: String,
    real: String,
    /// `/tmp/assistant-<unique>`: the transient extra prefix.
    scratch: String,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        let real = std::fs::canonicalize(dir.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let name = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let scratch = format!("/tmp/assistant-octipus-tools-{name}");
        Self {
            _dir: dir,
            root,
            real,
            scratch,
        }
    }

    fn files(&self) -> String {
        format!("{}/users/{USER}/workspaces/default/files", self.root)
    }

    /// The fixture tree, rebuilt from scratch.
    fn reset(&self) {
        for entry in std::fs::read_dir(&self.root).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() && !p.is_symlink() {
                std::fs::remove_dir_all(p).unwrap();
            } else {
                std::fs::remove_file(p).unwrap();
            }
        }
        let _ = std::fs::remove_dir_all(&self.scratch);
        let f = PathBuf::from(self.files());
        let w = |rel: &str, bytes: &[u8]| {
            let p = f.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        };
        w("a.txt", b"hi\n");
        w("bin.dat", b"hi\xc3\xa9\xff\x00\n");
        w(".hidden", b"secret\n");
        w("notes.md", b"# Notes\n\nalpha\n  beta\ngamma\nbeta\n");
        w("sub/inner.txt", b"inner\n");
        w("sub/deep/x.log", b"log\n");
        w("repo/package.json", b"{\"name\":\"repo\"}\n");
        w("repo/src/app.ts", b"export {};\n");
        w("big.txt", &vec![b'x'; 300 * 1024]);
        std::fs::create_dir_all(f.join("broken")).unwrap();
        symlink(f.join("nope"), f.join("broken/dangling")).unwrap();
        // Escapes to a file outside the workspace (stable size, unlike /etc).
        std::fs::write(Path::new(&self.root).join("outside.txt"), b"out\n").unwrap();
        symlink(
            Path::new(&self.root).join("outside.txt"),
            f.join("link-out"),
        )
        .unwrap();
    }

    fn subst(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(
                s.replace("<F>", &self.files())
                    .replace("<TMP>", &self.scratch),
            ),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.subst(x)).collect()),
            Value::Object(o) => {
                Value::Object(o.iter().map(|(k, x)| (k.clone(), self.subst(x))).collect())
            }
            v => v.clone(),
        }
    }

    /// Paths, dates and times written the same way for every run.
    fn normalise(&self, v: &mut Value) {
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        match v {
            Value::String(s) => {
                *s = s
                    .replace(&self.real, "<root>")
                    .replace(&self.root, "<root>")
                    .replace(&self.scratch, "<tmp>")
                    .replace(&format!("{today}-"), "<date>-");
                // Node 26.13 appends the path to an async EISDIR read, 26.15 does not.
                *s = regex::Regex::new(r"(EISDIR: illegal operation on a directory, read) '[^']*'")
                    .unwrap()
                    .replace_all(s, "$1")
                    .into_owned();
            }
            Value::Array(a) => a.iter_mut().for_each(|x| self.normalise(x)),
            Value::Object(o) => {
                // A directory's size depends on the file system.
                let o_is_dir = o.get("isDirectory") == Some(&Value::Bool(true));
                for (k, x) in o.iter_mut() {
                    if k == "size" && o_is_dir {
                        *x = json!("<dir size>");
                    } else if (k == "created" || k == "modified") && x.is_string() {
                        let t = x.as_str().unwrap();
                        assert!(
                            chrono::DateTime::parse_from_rfc3339(t).is_ok() && t.len() == 24,
                            "time {t}"
                        );
                        *x = json!("<time>");
                    } else {
                        self.normalise(x);
                    }
                }
            }
            _ => {}
        }
    }

    /// Every entry under the data root and the scratch prefix: kind, bytes, link.
    fn tree(&self) -> BTreeMap<String, String> {
        fn walk(base: &Path, p: &Path, out: &mut BTreeMap<String, String>) {
            let Ok(meta) = std::fs::symlink_metadata(p) else {
                return;
            };
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
            if meta.is_symlink() {
                out.insert(
                    rel,
                    format!("link {}", std::fs::read_link(p).unwrap().display()),
                );
            } else if meta.is_dir() {
                out.insert(rel, "dir".into());
                for e in std::fs::read_dir(p).unwrap() {
                    walk(base, &e.unwrap().path(), out);
                }
            } else {
                out.insert(rel, format!("{:?}", std::fs::read(p).unwrap()));
            }
        }
        let mut out = BTreeMap::new();
        walk(Path::new(&self.root), Path::new(&self.root), &mut out);
        let mut scratch = BTreeMap::new();
        walk(Path::new("/tmp"), Path::new(&self.scratch), &mut scratch);
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let name = Path::new(&self.scratch)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        out.into_iter()
            .chain(
                scratch
                    .into_iter()
                    .map(|(k, v)| (format!("<tmp>{}", k.trim_start_matches(&name)), v)),
            )
            .map(|(k, v)| (k.replace(&today, "<date>"), v.replace(&self.files(), "<F>")))
            .collect()
    }
}

fn ops() -> Vec<Value> {
    let c0 = json!({ "userId": USER });
    let cs = json!({ "userId": USER, "sessionId": SESSION, "topic": "Parity run/é" });
    let cp = json!({ "userId": USER, "projectPath": "<F>/repo" });
    let cx = json!({ "userId": "system" });
    let op =
        |tool: &str, args: Value, ctx: &Value| json!({ "tool": tool, "args": args, "ctx": ctx });
    vec![
        // read_file: content, errors, sandbox, encodings
        op("read_file", json!({ "path": "a.txt" }), &c0),
        op("read_file", json!({ "path": "missing.txt" }), &c0),
        op("read_file", json!({ "path": "sub" }), &c0),
        op("read_file", json!({ "path": "/etc/hostname" }), &c0),
        op(
            "read_file",
            json!({ "path": format!("{}etc/passwd", "../".repeat(40)) }),
            &c0,
        ),
        op("read_file", json!({ "path": "link-out" }), &c0),
        op("read_file", json!({ "path": "" }), &c0),
        op("read_file", json!({}), &c0),
        op("read_file", json!({ "path": null }), &c0),
        op("read_file", json!({ "path": "bin.dat" }), &c0),
        op(
            "read_file",
            json!({ "path": "bin.dat", "encoding": "latin1" }),
            &c0,
        ),
        op(
            "read_file",
            json!({ "path": "bin.dat", "encoding": "ascii" }),
            &c0,
        ),
        op(
            "read_file",
            json!({ "path": "bin.dat", "encoding": "base64" }),
            &c0,
        ),
        op(
            "read_file",
            json!({ "path": "bin.dat", "encoding": "base64url" }),
            &c0,
        ),
        op(
            "read_file",
            json!({ "path": "bin.dat", "encoding": "HEX" }),
            &c0,
        ),
        op(
            "read_file",
            json!({ "path": "bin.dat", "encoding": "UTF8" }),
            &c0,
        ),
        op(
            "read_file",
            json!({ "path": "a.txt", "encoding": "bogus" }),
            &c0,
        ),
        op(
            "read_file",
            json!({ "path": "missing.txt", "encoding": "bogus" }),
            &c0,
        ),
        op("read_file", json!({ "path": "a.txt", "encoding": "" }), &c0),
        op("read_file", json!({ "path": "<F>/a.txt" }), &c0),
        op("read_file", json!({ "path": "a.txt" }), &cx),
        // list_directory
        op("list_directory", json!({}), &c0),
        op(
            "list_directory",
            json!({ "path": "sub", "recursive": true }),
            &c0,
        ),
        op(
            "list_directory",
            json!({ "path": "sub", "recursive": "yes", "includeHidden": 1 }),
            &c0,
        ),
        op("list_directory", json!({ "includeHidden": true }), &c0),
        op("list_directory", json!({ "path": "a.txt" }), &c0),
        op("list_directory", json!({ "path": "broken" }), &c0),
        op("list_directory", json!({ "path": "nope" }), &c0),
        op("list_directory", json!({ "path": 5 }), &c0),
        op("list_directory", json!({ "path": "/" }), &c0),
        // the two calls of scripts/e2e/tests/tools.ts
        op("list_directory", json!({ "path": "/tmp" }), &c0),
        // file_info
        op("file_info", json!({ "path": "a.txt" }), &c0),
        op("file_info", json!({ "path": "sub" }), &c0),
        op("file_info", json!({ "path": "missing" }), &c0),
        op("file_info", json!({ "path": true }), &c0),
        // search_files
        op("search_files", json!({ "pattern": "*.txt" }), &c0),
        op("search_files", json!({ "pattern": "\\.log$" }), &c0),
        op("search_files", json!({ "pattern": "deep/*.LOG" }), &c0),
        op("search_files", json!({ "pattern": "sub/x?log" }), &c0),
        op("search_files", json!({ "pattern": "(" }), &c0),
        op("search_files", json!({ "pattern": "^(a+)+$" }), &c0),
        op("search_files", json!({ "pattern": "a.*.*.*b" }), &c0),
        op("search_files", json!({ "pattern": "(?<=n)ner" }), &c0),
        op(
            "search_files",
            json!({ "pattern": ".", "maxResults": 2 }),
            &c0,
        ),
        op(
            "search_files",
            json!({ "pattern": ".", "maxResults": "3" }),
            &c0,
        ),
        op(
            "search_files",
            json!({ "pattern": "x", "path": "nope" }),
            &c0,
        ),
        op(
            "search_files",
            json!({ "pattern": "t", "path": "sub" }),
            &c0,
        ),
        // write_file without a session: workspace root
        op(
            "write_file",
            json!({ "path": "new.txt", "content": "hello\n" }),
            &c0,
        ),
        op(
            "write_file",
            json!({ "path": "a.txt", "content": "hi\nthere\n" }),
            &c0,
        ),
        op(
            "write_file",
            json!({ "path": "nested/x/y.txt", "content": "y" }),
            &c0,
        ),
        op(
            "write_file",
            json!({ "path": "nested2/z.txt", "content": "z", "createDirs": false }),
            &c0,
        ),
        op("write_file", json!({ "path": "sub", "content": "z" }), &c0),
        op("write_file", json!({ "path": "e.txt", "content": "" }), &c0),
        op(
            "write_file",
            json!({ "path": "/etc/evil", "content": "x" }),
            &c0,
        ),
        op(
            "write_file",
            json!({ "path": "big.txt", "content": "small" }),
            &c0,
        ),
        op(
            "write_file",
            json!({ "path": "uni.txt", "content": "ünï😀\n" }),
            &c0,
        ),
        op(
            "write_file",
            json!({ "path": "<TMP>/t.txt", "content": "scratch" }),
            &c0,
        ),
        op("read_file", json!({ "path": "<TMP>/t.txt" }), &c0),
        // session agent: redirect, project escape, read round trip
        op("list_directory", json!({}), &cs),
        op(
            "write_file",
            json!({ "path": "out.md", "content": "# Out\n" }),
            &cs,
        ),
        op(
            "write_file",
            json!({ "path": "repo/src/new.ts", "content": "export const n = 1;\n" }),
            &cs,
        ),
        op(
            "write_file",
            json!({ "path": "<F>/abs.txt", "content": "abs" }),
            &cs,
        ),
        op(
            "write_file",
            json!({ "path": "<F>/repo/abs.ts", "content": "abs" }),
            &cs,
        ),
        op("read_file", json!({ "path": "out.md" }), &cs),
        op("read_file", json!({ "path": "a.txt" }), &cs),
        op("read_file", json!({ "path": "<F>/new.txt" }), &cs),
        op("list_directory", json!({}), &cs),
        op("create_directory", json!({ "path": "made" }), &cs),
        op(
            "append_file",
            json!({ "path": "out.md", "content": "more\n" }),
            &cs,
        ),
        op("search_files", json!({ "pattern": "*.md" }), &cs),
        // project-scoped agent
        op(
            "write_file",
            json!({ "path": "src/p.ts", "content": "p" }),
            &cp,
        ),
        op("read_file", json!({ "path": "package.json" }), &cp),
        op("list_directory", json!({ "path": "src" }), &cp),
        // edit_file
        op(
            "edit_file",
            json!({ "path": "notes.md", "old_string": "alpha", "new_string": "ALPHA" }),
            &c0,
        ),
        op(
            "edit_file",
            json!({ "path": "notes.md", "old_string": "  beta\ngama", "new_string": "x" }),
            &c0,
        ),
        op(
            "edit_file",
            json!({ "path": "notes.md", "old_string": "zzz", "new_string": "x" }),
            &c0,
        ),
        op(
            "edit_file",
            json!({ "path": "notes.md", "old_string": "beta", "new_string": "B" }),
            &c0,
        ),
        op(
            "edit_file",
            json!({ "path": "notes.md", "old_string": "beta", "new_string": "B\nB2", "replace_all": true }),
            &c0,
        ),
        op(
            "edit_file",
            json!({ "path": "notes.md", "old_string": "gamma\n", "new_string": "" }),
            &c0,
        ),
        op(
            "edit_file",
            json!({ "path": "notes.md", "old_string": "x", "new_string": "x" }),
            &c0,
        ),
        op(
            "edit_file",
            json!({ "path": "missing.md", "old_string": "a", "new_string": "b" }),
            &c0,
        ),
        op(
            "edit_file",
            json!({ "path": "notes.md", "old_string": "", "new_string": "b" }),
            &c0,
        ),
        op(
            "edit_file",
            json!({ "path": "notes.md", "old_string": "ALPHA" }),
            &c0,
        ),
        // append_file
        op(
            "append_file",
            json!({ "path": "a.txt", "content": "more\n" }),
            &c0,
        ),
        op(
            "append_file",
            json!({ "path": "fresh.txt", "content": "first\n" }),
            &c0,
        ),
        op("append_file", json!({ "path": "sub", "content": "x" }), &c0),
        op(
            "append_file",
            json!({ "path": "a.txt", "content": "" }),
            &c0,
        ),
        // create_directory
        op("create_directory", json!({ "path": "newdir/inner" }), &c0),
        op("create_directory", json!({ "path": "sub" }), &c0),
        op("create_directory", json!({ "path": "a.txt" }), &c0),
        op("create_directory", json!({ "path": "a.txt/x" }), &c0),
        op(
            "create_directory",
            json!({ "path": "q/r", "recursive": false }),
            &c0,
        ),
        op(
            "create_directory",
            json!({ "path": "sub", "recursive": false }),
            &c0,
        ),
        // copy_file / move_file
        op(
            "copy_file",
            json!({ "source": "a.txt", "destination": "copy.txt" }),
            &c0,
        ),
        op(
            "copy_file",
            json!({ "source": "missing", "destination": "copy2.txt" }),
            &c0,
        ),
        op(
            "copy_file",
            json!({ "source": "sub", "destination": "copy3" }),
            &c0,
        ),
        op(
            "copy_file",
            json!({ "source": "a.txt", "destination": "sub" }),
            &c0,
        ),
        op(
            "copy_file",
            json!({ "source": "missing", "destination": "sub" }),
            &c0,
        ),
        op(
            "copy_file",
            json!({ "source": "/etc/hostname", "destination": "h" }),
            &c0,
        ),
        op(
            "move_file",
            json!({ "source": "copy.txt", "destination": "moved.txt" }),
            &c0,
        ),
        op(
            "move_file",
            json!({ "source": "missing", "destination": "m.txt" }),
            &c0,
        ),
        op(
            "move_file",
            json!({ "source": "moved.txt", "destination": "sub" }),
            &c0,
        ),
        op(
            "move_file",
            json!({ "source": "fresh.txt", "destination": "newdir/fresh.txt" }),
            &c0,
        ),
        // delete_file
        op("delete_file", json!({ "path": "new.txt" }), &c0),
        op(
            "delete_file",
            json!({ "path": "new.txt", "recursive": "yes" }),
            &c0,
        ),
        op(
            "delete_file",
            json!({ "path": "new.txt", "recursive": null }),
            &c0,
        ),
        op(
            "delete_file",
            json!({ "path": "new.txt", "recursive": 0 }),
            &c0,
        ),
        op(
            "delete_file",
            json!({ "path": "missing", "recursive": false }),
            &c0,
        ),
        op(
            "delete_file",
            json!({ "path": "sub", "recursive": false }),
            &c0,
        ),
        op(
            "delete_file",
            json!({ "path": "link-out", "recursive": false }),
            &c0,
        ),
        op(
            "delete_file",
            json!({ "path": "broken/dangling", "recursive": false }),
            &c0,
        ),
        op(
            "delete_file",
            json!({ "path": "new.txt", "recursive": false }),
            &c0,
        ),
        op(
            "delete_file",
            json!({ "path": "nested", "recursive": true }),
            &c0,
        ),
        op("list_directory", json!({ "recursive": true }), &c0),
        // search_files is a flagless JavaScript RegExp over UTF-16 units:
        // ASCII-only \w/\d, '.' is one unit of an astral pair, no (?i).
        op("create_directory", json!({ "path": "uni" }), &c0),
        op(
            "write_file",
            json!({ "path": "uni/é.txt", "content": "x" }),
            &c0,
        ),
        op(
            "write_file",
            json!({ "path": "uni/٣.txt", "content": "x" }),
            &c0,
        ),
        op(
            "write_file",
            json!({ "path": "uni/😀.txt", "content": "x" }),
            &c0,
        ),
        op(
            "write_file",
            json!({ "path": "uni/A.txt", "content": "x" }),
            &c0,
        ),
        op(
            "search_files",
            json!({ "pattern": "^\\w\\.txt$", "path": "uni" }),
            &c0,
        ),
        op(
            "search_files",
            json!({ "pattern": "^\\d\\.txt$", "path": "uni" }),
            &c0,
        ),
        op(
            "search_files",
            json!({ "pattern": "^.\\.txt$", "path": "uni" }),
            &c0,
        ),
        op(
            "search_files",
            json!({ "pattern": "^..\\.txt$", "path": "uni" }),
            &c0,
        ),
        op(
            "search_files",
            json!({ "pattern": "(?i)a", "path": "uni" }),
            &c0,
        ),
        op(
            "search_files",
            json!({ "pattern": "\\bt", "path": "uni" }),
            &c0,
        ),
    ]
}

fn node(world: &World, ops: &[Value]) -> Vec<Value> {
    let root = node_reference();
    let home = tempfile::tempdir().unwrap();
    let ops = Value::Array(ops.iter().map(|o| world.subst(o)).collect());
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/filesystem-peer.ts"))
        .arg(ops.to_string())
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("TZ", "UTC")
        .env("LOG_LEVEL", "fatal")
        .env("WORKSPACE_PATH", &world.root)
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "filesystem peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn rust(world: &World, ops: &[Value]) -> Vec<Value> {
    let group = Filesystem::new(WorkspaceConfig {
        root_path: world.root.clone(),
        additional_paths: Vec::new(),
        session_folders: true,
    });
    ops.iter()
        .map(|op| {
            let op = world.subst(op);
            let c = &op["ctx"];
            let ctx = ToolContext {
                agent_id: "agent-1".into(),
                user_id: c["userId"].as_str().unwrap().into(),
                session_id: c["sessionId"].as_str().unwrap_or_default().into(),
                topic: c["topic"].as_str().map(Into::into),
                role: "general".into(),
                project_path: c["projectPath"].as_str().map(Into::into),
                workspace_segment: None,
                ..ToolContext::default()
            };
            let args: Map<String, Value> = op["args"].as_object().cloned().unwrap();
            match call(&group, op["tool"].as_str().unwrap(), &args, &ctx) {
                Ok(result) => json!({ "result": result }),
                Err(ToolError::NotExecuted(m)) => json!({ "notExecuted": m }),
                Err(ToolError::Failed(m)) => json!({ "error": m }),
            }
        })
        .collect()
}

fn run(
    world: &World,
    side: fn(&World, &[Value]) -> Vec<Value>,
    ops: &[Value],
) -> (Vec<Value>, BTreeMap<String, String>) {
    world.reset();
    let mut answers = side(world, ops);
    for a in &mut answers {
        world.normalise(a);
    }
    let tree = world.tree();
    let _ = std::fs::remove_dir_all(&world.scratch);
    (answers, tree)
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/filesystem.json (record with RECORD_FS_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

/// Node and Rust give equal answers and leave equal trees; Node's answers
/// are still the fixture.
#[test]
fn rust_matches_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = ops();
    let world = World::new();
    let (from_node, node_tree) = run(&world, node, &ops);
    let (from_rust, rust_tree) = run(&world, rust, &ops);
    assert_eq!(from_node.len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(from_rust[i], from_node[i], "op {i} differs from Node: {op}");
    }
    assert_eq!(rust_tree, node_tree, "the trees differ after the run");
    if std::env::var_os("RECORD_FS_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = ops();
    let recorded = recorded();
    assert_eq!(recorded.len(), ops.len(), "fixture and ops out of step");
    let world = World::new();
    let (from_rust, _) = run(&world, rust, &ops);
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            from_rust[i], recorded[i],
            "op {i} differs from the fixture: {op}"
        );
    }
}

/// The fixture exercises results, refusals and failures of every handler.
#[test]
fn fixture_is_not_degenerate() {
    let recorded = recorded();
    let ops = ops();
    for tool in [
        "read_file",
        "write_file",
        "edit_file",
        "append_file",
        "list_directory",
        "file_info",
        "create_directory",
        "delete_file",
        "copy_file",
        "move_file",
        "search_files",
    ] {
        let kinds: Vec<&str> = ops
            .iter()
            .zip(&recorded)
            .filter(|(o, _)| o["tool"] == tool)
            .map(|(_, a)| a.as_object().unwrap().keys().next().unwrap().as_str())
            .collect();
        assert!(kinds.contains(&"result"), "{tool}: no result");
        assert!(
            kinds.contains(&"notExecuted") || kinds.contains(&"error"),
            "{tool}: no failure"
        );
    }
    let text = serde_json::to_string(&recorded).unwrap();
    for needle in [
        "outside allowed workspace directories",
        "\"redirected\":true",
        "Nearest match",
        "__workStream",
        "<root>/users",
        "/sessions/<date>-Parity-run---abcdef12/",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

/// Unicode replacements, literal replacement syntax, falsy flags, and
/// destination escapes must agree in both responses and persisted effects.
#[test]
fn edge_cases_match_node_without_changing_the_baseline() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let c = json!({"userId": USER});
    let op = |tool: &str, args: Value| json!({"tool": tool, "args": args, "ctx": c});
    let ops = vec![
        op(
            "write_file",
            json!({"path": "unicode.txt", "content": "😀é\r\n😀é\r\n"}),
        ),
        op("read_file", json!({"path": "unicode.txt"})),
        op(
            "edit_file",
            json!({"path": "unicode.txt", "old_string": "😀é", "new_string": "$&$`$'$$", "replace_all": true}),
        ),
        op("read_file", json!({"path": "unicode.txt"})),
        op(
            "write_file",
            json!({"path": "overlap.txt", "content": "aaa"}),
        ),
        op(
            "edit_file",
            json!({"path": "overlap.txt", "old_string": "aa", "new_string": "b"}),
        ),
        op("read_file", json!({"path": "overlap.txt"})),
        op("read_file", json!({"path": "a.txt", "encoding": false})),
        op("read_file", json!({"path": "a.txt", "encoding": 0})),
        op(
            "copy_file",
            json!({"source": "a.txt", "destination": "../outside-copy.txt"}),
        ),
        op(
            "move_file",
            json!({"source": "a.txt", "destination": "../outside-move.txt"}),
        ),
        op(
            "write_file",
            json!({"path": "bad\u{0}.txt", "content": "blocked"}),
        ),
        op("read_file", json!({"path": "a.txt"})),
        op(
            "edit_file",
            json!({"path": "a.txt", "old_string": "hi", "new_string": ""}),
        ),
        op("read_file", json!({"path": "a.txt"})),
    ];
    let world = World::new();
    let (node_answers, node_tree) = run(&world, node, &ops);
    let (rust_answers, rust_tree) = run(&world, rust, &ops);
    assert_eq!(rust_answers.len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(rust_answers[i], node_answers[i], "edge op {i}: {op}");
    }
    assert_eq!(rust_tree, node_tree);
}

/// Check the safety boundary and legacy JS character classes against live Node
/// without changing the recorded fixture. Each run owns a fresh filesystem.
#[test]
fn regexp_boundaries_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ctx = json!({"userId": USER});
    let op = |tool: &str, args: Value| json!({"tool": tool, "args": args, "ctx": ctx});
    let mut ops = Vec::new();
    for name in [
        "A.txt",
        "é.txt",
        "٣.txt",
        "😀.txt",
        "\u{feff}.txt",
        "\u{85}.txt",
    ] {
        ops.push(op(
            "write_file",
            json!({"path": format!("regex/{name}"), "content": "x"}),
        ));
    }
    for pattern in [
        String::new(),
        r"^\w\.txt$".into(),
        r"^\W\.txt$".into(),
        r"^\d\.txt$".into(),
        r"^\s\.txt$".into(),
        r"^\S\.txt$".into(),
        r"^\uD83D\uDE00\.txt$".into(),
        r"^\uD83D\uDE00{1}\.txt$".into(),
        r"^[\uD83D\uDE00]\.txt$".into(),
        r"^\uD83D.\.txt$".into(),
        r"^.\uDE00\.txt$".into(),
        r"^\\uD83D\\uDE00\.txt$".into(),
        r"^[😀]\.txt$".into(),
        r"^😀{1}\.txt$".into(),
        "(?i)a".into(),
        "[".into(),
        "a.*.*b".into(),
        "a.*.*.*b".into(),
        "(a+)+".into(),
        format!("{}|A", "😀".repeat(98)),  // 198 UTF-16 units
        format!("{}|A", "😀".repeat(99)),  // 200: accepted
        format!("{}x|A", "😀".repeat(99)), // 201: refused
    ] {
        ops.push(op(
            "search_files",
            json!({"path": "regex", "pattern": pattern}),
        ));
    }
    let world = World::new();
    let (node_answers, node_tree) = run(&world, node, &ops);
    let (rust_answers, rust_tree) = run(&world, rust, &ops);
    assert_eq!(node_answers.len(), ops.len());
    assert_eq!(rust_answers.len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(rust_answers[i], node_answers[i], "regex op {i}: {op}");
    }
    assert_eq!(rust_tree, node_tree);
}

/// Node hangs on catastrophic backtracking; Rust stops at the step budget
/// (a recorded deviation), quickly, and keeps serving later searches.
#[test]
fn catastrophic_search_pattern_fails_within_budget() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ctx = json!({"userId": USER});
    let op = |tool: &str, args: Value| json!({"tool": tool, "args": args, "ctx": ctx});
    let name = format!("{}!", "a".repeat(64));
    let ops = [
        op(
            "write_file",
            json!({"path": format!("redos/{name}"), "content": "x"}),
        ),
        op(
            "search_files",
            json!({"path": "redos", "pattern": "^(a|aa)+$"}),
        ),
        op("search_files", json!({"path": "redos", "pattern": "^a+!$"})),
    ];
    let world = World::new();
    let started = std::time::Instant::now();
    let (answers, _) = run(&world, rust, &ops);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(
        answers[1],
        json!({"error": "Regex match exceeded its backtracking budget"})
    );
    assert_eq!(
        answers[2]["result"]["results"].as_array().map(Vec::len),
        Some(1)
    );
}

/// Binary differences must survive the tree oracle, even when both byte
/// sequences decode to the same replacement character as UTF-8 text.
#[test]
fn tree_comparison_preserves_invalid_utf8_bytes() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    world.reset();
    let path = PathBuf::from(world.files()).join("bin.dat");
    std::fs::write(&path, [0xff]).unwrap();
    let before = world.tree();
    std::fs::write(&path, [0xfe]).unwrap();
    let key = path.strip_prefix(&world.root).unwrap().to_str().unwrap();
    assert_ne!(
        before.get(key),
        world.tree().get(key),
        "binary corruption was normalised away"
    );
}
