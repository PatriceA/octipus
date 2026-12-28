//! The filesystem tool and the workspace snapshot on an SSH host
//! (`src/remote_fs.rs`), at their edges: odd names, links out of the approved
//! folders, limits, lost connections and hosts with other tools. The ordinary
//! answers are in `environment_runtime_parity`.
//!
//! A fake `ssh` runs the payload on this machine with a PATH that holds only
//! the tools `remote_fs` says it needs, so a run that needs anything else
//! fails. It prints a banner on both streams, as a login script may. The test
//! re-runs itself as a child with that `ssh` first on PATH, once per kind of
//! host:
//!
//! - `gnu`: this machine's tools;
//! - `bsd`: the same with a `stat` that has only BSD's options (macOS);
//! - `busybox`: `BusyBox`'s shell and tools (skipped without a `busybox`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use octipus_tools::environment::{Backend, ExecutionEnvironment, SshTarget};
use octipus_tools::remote_fs::{remote_filesystem_operation, remote_snapshot};
use octipus_tools::workspace_snapshot::snapshot_workspace;
use octipus_tools::{ToolContext, ToolError};
use serde_json::{Value, json};

const CHILD: &str = "OCTIPUS_REMOTE_FS_WORLD";

/// `cut` in the world loses the end of the next request; `then` runs after
/// the next call.
const FAKE_SSH: &str = r#"#!/bin/sh
world=${0%/bin/ssh}
for payload; do :; done
echo "Welcome"; echo "banner: ok" >&2
if [ -e "$world/cut" ]; then rm "$world/cut"; head -c -3 >"$world/in"; else cat >"$world/in"; fi
PATH="$world/remote1:$world/remote2:$world/remote3" "$world/remote1/sh" -c "$payload" <"$world/in"
code=$?
if [ -e "$world/then" ]; then sh "$world/then"; rm "$world/then"; fi
exit $code
"#;

const BSD_STAT: &str = r#"#!/bin/sh
follow=
[ "$1" = -L ] && { follow=-L; shift; }
[ "$1" = -f ] || { echo "stat: illegal option" >&2; exit 1; }
format=$(printf %s "$2" | sed -e 's/%z/%s/; s/%Lp/%a/; s/%Fm/%.9Y/; s/%Fc/%.9Z/; s/%FB/%.9W/; s/%N/%n/')
shift 2
exec REAL_STAT $follow -c "$format" "$@"
"#;

/// The remote PATH: each tool at its first places on this machine's.
const REMOTE_PATH: [&str; 3] = ["remote1", "remote2", "remote3"];

const TOOLS: [&str; 18] = [
    "sh",
    "cat",
    "cksum",
    "cp",
    "find",
    "mkdir",
    "mktemp",
    "mv",
    "printf",
    "pwd",
    "readlink",
    "rm",
    "sed",
    "sha256sum",
    "stat",
    "wc",
    "id",
    "true",
];

/// Every `name` on PATH, in its order: the first may be a wrapper that runs
/// the next.
fn all(name: &str) -> Vec<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(name))
        .filter(|p| p.is_file())
        .collect()
}

fn which(name: &str) -> Option<PathBuf> {
    all(name).into_iter().next()
}

fn executable(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Runs [`child`] against a host of `kind`.
fn on_host(kind: &str) {
    let dir = tempfile::tempdir().unwrap();
    let world = std::fs::canonicalize(dir.path()).unwrap();
    for sub in ["bin", "root", "outside"].iter().chain(&REMOTE_PATH) {
        std::fs::create_dir(world.join(sub)).unwrap();
    }
    executable(&world.join("bin/ssh"), FAKE_SSH);
    let busybox = which("busybox");
    for tool in TOOLS {
        let targets = if kind == "busybox" {
            vec![busybox.clone().unwrap()]
        } else {
            all(tool)
        };
        assert!(!targets.is_empty(), "no {tool} on this machine");
        for (dir, target) in REMOTE_PATH.iter().zip(targets) {
            symlink(target, world.join(dir).join(tool)).unwrap();
        }
    }
    if kind == "bsd" {
        let stat = world.join("remote1/stat");
        std::fs::remove_file(&stat).unwrap();
        let real = std::fs::canonicalize(which("stat").unwrap()).unwrap();
        executable(
            &stat,
            &BSD_STAT.replace("REAL_STAT", &real.to_string_lossy()),
        );
    }
    let mut path = vec![world.join("bin")];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "remote_fs::child", "--ignored", "--nocapture"])
        .env("PATH", std::env::join_paths(path).unwrap())
        .env(CHILD, &world)
        .env("OCTIPUS_REMOTE_FS_KIND", kind)
        .output()
        .unwrap();
    // A folder without permissions would survive the clean-up.
    let _ = Command::new("chmod")
        .arg("-R")
        .arg("u+rwx")
        .arg(&world)
        .status();
    assert!(
        out.status.success(),
        "{kind}:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn on_a_gnu_host() {
    on_host("gnu");
}

#[test]
fn on_a_bsd_host() {
    on_host("bsd");
}

#[test]
fn on_a_busybox_host() {
    if which("busybox").is_none() {
        eprintln!("skipped: no busybox on this machine");
        return;
    }
    on_host("busybox");
}

struct Host {
    ctx: ToolContext,
    root: PathBuf,
}

impl Host {
    fn new(root: &Path) -> Self {
        let environment = ExecutionEnvironment {
            id: "env".into(),
            backend: Backend::Ssh,
            roots: vec![root.to_string_lossy().into_owned()],
            ssh: Some(SshTarget {
                host: "remote.test".into(),
                user: "me".into(),
                port: 22,
            }),
            ..ExecutionEnvironment::default()
        };
        Self {
            ctx: ToolContext {
                environment: Some(environment),
                ..ToolContext::default()
            },
            root: root.to_path_buf(),
        }
    }

    fn call(&self, op: &str, args: Value) -> Result<Value, ToolError> {
        let Value::Object(args) = args else {
            panic!("{args}")
        };
        remote_filesystem_operation(op, &args, &self.ctx)
    }

    fn ok(&self, op: &str, args: Value) -> Value {
        let shown = format!(
            "{op} {}",
            args.to_string().chars().take(200).collect::<String>()
        );
        self.call(op, args)
            .unwrap_or_else(|e| panic!("{shown}: {e:?}"))
    }

    /// The message of a refusal that changed nothing.
    fn refused(&self, op: &str, args: Value) -> String {
        match self.call(op, args.clone()) {
            Err(ToolError::NotExecuted(m)) => m,
            other => panic!("{op} {args}: {other:?}"),
        }
    }
}

#[test]
#[ignore = "child process of the tests above"]
fn child() {
    let Some(world) = std::env::var_os(CHILD).map(PathBuf::from) else {
        return;
    };
    let kind = std::env::var("OCTIPUS_REMOTE_FS_KIND").unwrap();
    let root = world.join("root");
    let outside = world.join("outside");
    let host = Host::new(&root);
    names_and_contents(&host);
    limits(&host);
    folders(&host, &outside);
    edits(&host, &world);
    copies(&host);
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::create_dir(&root).unwrap();
    listings(&host);
    info(&host, &kind);
    snapshots(&host, &kind);
}

fn names_and_contents(host: &Host) {
    for name in [
        "plain.txt",
        "it's \"quoted\" $(touch pwned) `id`.txt",
        "-rf",
        "back\\slash\\n",
        "*?[a].txt",
        "ünï 😀",
        " spaces  ",
        "new/parents/é/x",
    ] {
        for content in [
            "",
            "no newline",
            "a\r\n\n\n",
            "null \0 and 😀\n",
            "ok\nfail x\n$N",
        ] {
            let wrote = host.ok("write_file", json!({ "path": name, "content": content }));
            assert_eq!(wrote["bytesWritten"], content.len());
            assert_eq!(wrote["path"], json!(host.root.join(name)));
            assert_eq!(
                std::fs::read(host.root.join(name)).unwrap(),
                content.as_bytes()
            );
            let read = host.ok("read_file", json!({ "path": name }));
            assert_eq!(read["content"], content, "{name}");
            assert_eq!(read["size"], content.encode_utf16().count());
        }
        host.ok("append_file", json!({ "path": name, "content": "+" }));
        host.ok("delete_file", json!({ "path": name }));
        assert!(!host.root.join(name).exists());
    }
    assert!(!host.root.join("pwned").exists());
    std::fs::write(host.root.join("binary"), [0, 159, 146, 150, 10]).unwrap();
    let read = host.ok(
        "read_file",
        json!({ "path": "binary", "encoding": "base64" }),
    );
    assert_eq!(read["content"], "AJ+Slgo=");
    assert!(
        host.refused("read_file", json!({ "path": "binary", "encoding": "x" }))
            .contains("encoding")
    );
    for path in [json!("a\nb"), json!("a\0b"), json!(1)] {
        assert_eq!(
            host.refused("read_file", json!({ "path": path })),
            "Choose a valid path"
        );
    }
}

fn limits(host: &Host) {
    let full = "x".repeat(1024 * 1024);
    host.ok("write_file", json!({ "path": "full", "content": full }));
    assert_eq!(
        host.ok("read_file", json!({ "path": "full" }))["content"],
        full
    );
    let more = format!("{full}x");
    assert_eq!(
        host.refused("write_file", json!({ "path": "full", "content": more })),
        "Content is too large"
    );
    host.ok("append_file", json!({ "path": "full", "content": "x" }));
    assert_eq!(
        host.refused("read_file", json!({ "path": "full" })),
        "File is too large; maximum is 1 MiB"
    );
}

fn folders(host: &Host, outside: &Path) {
    let root = &host.root;
    std::fs::write(outside.join("secret"), "s").unwrap();
    symlink(outside, root.join("out")).unwrap();
    symlink(outside.join("secret"), root.join("out-file")).unwrap();
    symlink(outside.join("absent"), root.join("dangling")).unwrap();
    std::fs::write(root.join("real"), "r").unwrap();
    symlink("real", root.join("in")).unwrap();
    let away = "Path is outside approved remote folders";
    let link = "Symlink leaves approved remote folders";
    let secret = outside.join("secret");
    for (path, want) in [
        (json!("../outside/secret"), away),
        (json!(secret), away),
        // A sibling whose name begins like the folder's.
        (json!(format!("{}-other", root.display())), away),
        (json!("out/secret"), link),
        (json!("out-file"), link),
        (json!("out/new/deep"), link),
        (json!("dangling"), "ENOENT"),
    ] {
        for op in [
            "read_file",
            "write_file",
            "append_file",
            "file_info",
            "create_directory",
            "delete_file",
            "list_directory",
        ] {
            let said = host.refused(
                op,
                json!({ "path": path, "content": "x", "recursive": true }),
            );
            assert!(said.contains(want), "{op} {path}: {said}");
        }
        let said = host.refused(
            "copy_file",
            json!({ "source": "real", "destination": path }),
        );
        assert!(said.contains(want), "{path}: {said}");
    }
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "s");
    assert_eq!(std::fs::read_dir(outside).unwrap().count(), 1);
    let read = host.ok("read_file", json!({ "path": "in" }));
    assert_eq!(
        (&read["content"], &read["path"]),
        (&json!("r"), &json!(root.join("real")))
    );
    for path in [".", "in/..", "new/.."] {
        assert_eq!(
            host.refused("delete_file", json!({ "path": path, "recursive": true })),
            "Cannot delete an environment root"
        );
    }
    assert!(root.join("real").exists());
    // The whole account, for a caller with its authority.
    let account = Host {
        ctx: ToolContext {
            account_authority: true,
            ..host.ctx.clone()
        },
        root: root.clone(),
    };
    assert_eq!(
        account.ok("read_file", json!({ "path": secret }))["content"],
        "s"
    );

    host.ok("create_directory", json!({ "path": "dir/deep" }));
    let said = host.refused("delete_file", json!({ "path": "dir" }));
    assert!(said.contains("is a directory"), "{said}");
    host.ok("delete_file", json!({ "path": "dir", "recursive": true }));
    // It began: the outcome is not "nothing happened".
    let args = json!({ "path": "no/parent", "content": "x", "createDirs": false });
    let failed = host.call("write_file", args);
    assert!(
        matches!(&failed, Err(ToolError::Failed(m)) if m.contains("no/parent")),
        "{failed:?}"
    );
}

fn edits(host: &Host, world: &Path) {
    let file = host.root.join("script");
    executable(&file, "one two two\n");
    let edit = |old: &str, new: &str, all: bool| json!({ "path": "script", "old_string": old, "new_string": new, "replace_all": all });
    host.ok("edit_file", edit("one", "$& \\1", false));
    assert!(
        host.refused("edit_file", edit("two", "x", false))
            .contains("exactly once")
    );
    assert_eq!(
        host.ok("edit_file", edit("two", "x", true))["replacements"],
        2
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "$& \\1 x x\n");
    assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o755);
    // Somebody else writes between the read and the write.
    std::fs::write(
        world.join("then"),
        format!("echo theirs >'{}'", file.display()),
    )
    .unwrap();
    assert!(
        host.refused("edit_file", edit("x x", "y", false))
            .contains("changed")
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs\n");
    std::fs::write(&file, [b'a', 0xff]).unwrap();
    assert!(
        host.refused("edit_file", edit("a", "b", false))
            .contains("UTF-8")
    );
    // The connection is lost before all content is there.
    std::fs::write(world.join("cut"), "").unwrap();
    let said = host.refused(
        "write_file",
        json!({ "path": "script", "content": "whole text" }),
    );
    assert!(said.contains("connection closed"), "{said}");
    assert_eq!(std::fs::read(&file).unwrap(), [b'a', 0xff]);
}

fn copies(host: &Host) {
    let root = &host.root;
    std::fs::create_dir_all(root.join("into")).unwrap();
    std::fs::write(root.join("from"), "f").unwrap();
    for op in ["copy_file", "move_file"] {
        let onto_dir = json!({ "source": "from", "destination": "into" });
        assert!(
            host.refused(op, onto_dir)
                .contains("destination is a directory")
        );
        let absent = json!({ "source": "absent", "destination": "x" });
        assert!(host.refused(op, absent).contains("ENOENT"));
    }
    let dir = json!({ "source": "into", "destination": "x" });
    assert!(
        host.refused("copy_file", dir)
            .contains("source is a directory")
    );
    host.ok(
        "copy_file",
        json!({ "source": "from", "destination": "a b/copy" }),
    );
    host.ok(
        "move_file",
        json!({ "source": "from", "destination": "a b/moved" }),
    );
    host.ok(
        "move_file",
        json!({ "source": "into", "destination": "a b/dir" }),
    );
    assert!(!root.join("from").exists() && root.join("a b/dir").is_dir());
    assert_eq!(std::fs::read_to_string(root.join("a b/copy")).unwrap(), "f");
}

fn listings(host: &Host) {
    let root = &host.root;
    for dir in ["b/c", "b.d", ".hidden/x"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    for file in [
        "a.txt",
        "b/c/z.TXT",
        "b/it's.txt",
        "b.d/y.txt",
        ".hidden/x/h.txt",
        "new\nline.txt",
        "é.txt",
    ] {
        std::fs::write(root.join(file), "").unwrap();
    }
    symlink(root, root.join("loop")).unwrap();
    let list = |args: Value| -> Vec<String> {
        let got = host.ok("list_directory", args);
        got["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let path = Path::new(e["path"].as_str().unwrap());
                assert_eq!(path.file_name().unwrap().to_str(), e["name"].as_str());
                assert_eq!(path.is_dir(), e["type"] == "directory");
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    };
    assert_eq!(list(json!({ "path": "." })), ["a.txt", "b", "b.d", "é.txt"]);
    assert_eq!(list(json!({ "path": ".hidden" })), [".hidden/x"]);
    assert_eq!(
        list(json!({ "path": ".", "recursive": true, "includeHidden": true })),
        [
            ".hidden",
            ".hidden/x",
            ".hidden/x/h.txt",
            "a.txt",
            "b",
            "b/c",
            "b/c/z.TXT",
            "b/it's.txt",
            "b.d",
            "b.d/y.txt",
            "é.txt",
        ]
    );
    assert!(
        host.refused("list_directory", json!({ "path": "a.txt" }))
            .contains("ENOTDIR")
    );

    let search = |args: Value| host.ok("search_files", args);
    let all = json!([
        ".hidden/x/h.txt",
        "a.txt",
        "b/it's.txt",
        "b.d/y.txt",
        "é.txt"
    ]);
    for pattern in ["*.txt", "\\.txt$", "**/*.txt"] {
        let got = search(json!({ "pattern": pattern }));
        assert_eq!(
            (&got["results"], &got["truncated"]),
            (&all, &json!(false)),
            "{pattern}"
        );
    }
    assert_eq!(
        search(json!({ "pattern": "?.txt", "path": "b.d" }))["results"],
        json!(["b.d/y.txt"])
    );
    assert_eq!(
        search(json!({ "pattern": "it's*" }))["results"],
        json!(["b/it's.txt"])
    );
    let some = search(json!({ "pattern": "*.txt", "maxResults": 2 }));
    assert_eq!(
        (&some["results"], &some["truncated"]),
        (&json!([".hidden/x/h.txt", "a.txt"]), &json!(true))
    );
    assert_eq!(search(json!({ "pattern": "none*" }))["results"], json!([]));

    let many = root.join("many");
    std::fs::create_dir(&many).unwrap();
    for i in 0..1200 {
        std::fs::write(many.join(format!("{i:04}")), "").unwrap();
    }
    let got = list(json!({ "path": "many" }));
    assert_eq!(
        (got.len(), got.last().unwrap().as_str()),
        (1000, "many/0999")
    );

    // Root reads everything, so only another account can see this.
    let closed = root.join("closed");
    std::fs::create_dir(&closed).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o0)).unwrap();
    if std::fs::read_dir(&closed).is_err() {
        let said = host.refused("list_directory", json!({ "path": ".", "recursive": true }));
        assert!(said.contains("closed"), "{said}");
        assert_eq!(search(json!({ "pattern": "a.txt" }))["truncated"], true);
        let snapshot = remote_snapshot(&root.to_string_lossy(), 9999, &host.ctx).unwrap();
        assert!(snapshot.truncated);
    }
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn info(host: &Host, kind: &str) {
    let meta = host.root.join("a.txt").metadata().unwrap();
    let got = host.ok("file_info", json!({ "path": "a.txt" }));
    let modified = chrono::DateTime::parse_from_rfc3339(got["modified"].as_str().unwrap())
        .unwrap()
        .timestamp_millis();
    let wanted = meta.mtime() * 1000 + meta.mtime_nsec() / 1_000_000;
    // `BusyBox`'s `stat` has whole seconds only; a rounded time may be in the
    // next millisecond.
    let off = if kind == "busybox" {
        wanted - meta.mtime() * 1000
    } else {
        1
    };
    assert!((modified - wanted).abs() <= off, "{got}: {wanted}");
    assert!(got["created"].as_str().unwrap().starts_with("20"), "{got}");
    assert_eq!((&got["name"], &got["size"]), (&json!("a.txt"), &json!(0)));
    let dir = host.ok("file_info", json!({ "path": "." }));
    assert_eq!(
        (&dir["isDirectory"], &dir["isFile"]),
        (&json!(true), &json!(false))
    );
}

/// The remote measurement is the local one's.
fn snapshots(host: &Host, kind: &str) {
    let root = &host.root;
    std::fs::remove_file(root.join("new\nline.txt")).unwrap();
    for file in [
        "node_modules/x.js",
        "b/.git/HEAD",
        "b/x.pyc",
        "p.egg-info/PKG-INFO",
        "p.egg-info/mine",
        ".octipus/tool-output/s.txt",
        ".octipus/kept",
        "b/two  words",
    ] {
        std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        std::fs::write(root.join(file), "text").unwrap();
    }
    let at = root.to_string_lossy().into_owned();
    let local = snapshot_workspace(&at, 20_000).unwrap();
    let remote = remote_snapshot(&at, 20_000, &host.ctx).unwrap();
    assert!(local.files.len() > 1200 && !local.truncated);
    assert!(!remote.truncated);
    assert_eq!(remote.files.len(), local.files.len());
    // How exact a time is depends on the remote `stat`: `BusyBox` has whole
    // seconds, Ubuntu 26.04's rounds to some 100 ns. Snapshots are only ever
    // compared with others of the same host.
    let exact = if kind == "busybox" {
        1_000_000_000
    } else {
        1000
    };
    let parts = |stamp: &str| -> (i128, u64) {
        let (time, size) = stamp.split_once(':').unwrap();
        (time.parse().unwrap(), size.parse().unwrap())
    };
    for (path, stamp) in &local.files {
        let (time, size) = parts(stamp);
        let (remote_time, remote_size) = parts(&remote.files[path]);
        assert_eq!(remote_size, size, "{path}");
        assert!((remote_time - time).abs() < exact, "{path}: {stamp}");
    }
    // The same files measure the same, a changed one does not.
    assert_eq!(remote_snapshot(&at, 20_000, &host.ctx).unwrap(), remote);
    std::fs::write(root.join("a.txt"), "changed").unwrap();
    let after = remote_snapshot(&at, 20_000, &host.ctx).unwrap();
    let changed: Vec<_> = after
        .files
        .iter()
        .filter(|(path, stamp)| remote.files.get(*path) != Some(*stamp))
        .map(|(path, _)| path.as_str())
        .collect();
    assert_eq!(changed, ["a.txt"]);
    assert!(remote_snapshot(&at, 1000, &host.ctx).unwrap().truncated);
    std::fs::write(root.join("line\nbreak"), "").unwrap();
    assert!(remote_snapshot(&at, 20_000, &host.ctx).unwrap().truncated);
    let missing = remote_snapshot(&format!("{at}/absent"), 9, &host.ctx).unwrap();
    assert!(missing.files.is_empty() && !missing.truncated);
}
