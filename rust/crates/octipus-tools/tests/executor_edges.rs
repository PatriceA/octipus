//! Boundary and isolation checks for the executor core (not its pending middleware).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use octipus_tools::format::{DEFAULT_MAX_LENGTH, model_text, strip_binary_blobs};
use octipus_tools::{
    Filesystem, Handler, ToolContext, ToolError, ToolGroup, WorkspaceConfig, WorkspaceFs, call,
    parameter_schema,
};
use serde_json::{Map, Value, json};

const USER: &str = "11111111-1111-4111-8111-111111111111";

#[test]
fn spill_uses_utf16_threshold_and_private_workspace_files() {
    use octipus_tools::spill::{SPILL_DIR, THRESHOLD, spill_tool_output};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let config = WorkspaceConfig {
        root_path: dir.path().to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: false,
    };
    let ctx = ToolContext {
        user_id: USER.into(),
        ..Default::default()
    };
    let fs = WorkspaceFs::for_agent(&config, &ctx).unwrap();
    let exact = "😀".repeat(THRESHOLD / 2);
    assert_eq!(spill_tool_output(&exact, "boundary", &fs, None), None);
    let spill_dir = fs.resolve(SPILL_DIR).unwrap();
    assert!(!std::path::Path::new(&spill_dir).exists());
    let text = format!("{exact}x");
    let preview = spill_tool_output(&text, "../call/1", &fs, None).unwrap();
    let file = fs.resolve(&format!("{SPILL_DIR}/call1.txt")).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    assert!(preview.contains(&file));
    assert!(preview.contains("of 50001 characters omitted"));
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&spill_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );

    // An untrusted pre-existing output directory must not redirect spills.
    let outside = tempfile::tempdir().unwrap();
    std::fs::remove_file(file).unwrap();
    std::fs::remove_dir(&spill_dir).unwrap();
    std::os::unix::fs::symlink(outside.path(), &spill_dir).unwrap();
    assert_eq!(spill_tool_output(&text, "escape", &fs, None), None);
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

struct CountingGroup {
    handlers: Vec<Handler>,
    calls: AtomicUsize,
}

impl ToolGroup for CountingGroup {
    fn id(&self) -> &'static str {
        "probe"
    }
    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }
    fn run(&self, _: &str, args: &Map<String, Value>, _: &ToolContext) -> Result<Value, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Value::Object(args.clone()))
    }
}

#[test]
fn required_checks_precede_dispatch_but_do_not_coerce_falsy_values() {
    let group = CountingGroup {
        handlers: vec![Handler {
            name: "run",
            description: "QA dispatch probe",
            parameters: parameter_schema(&[
                ("first", "string", "First", true, None),
                ("second", "string", "Second", true, None),
            ]),
            permission_action: "read",
        }],
        calls: AtomicUsize::new(0),
    };
    let ctx = ToolContext::default();
    for (name, args, error) in [
        ("missing", json!({}), "Tool 'probe__missing' not found"),
        (
            "run",
            json!({}),
            "Missing required parameters: first, second",
        ),
        (
            "run",
            json!({"first": null, "second": "ok"}),
            "Missing required parameter: first",
        ),
    ] {
        assert_eq!(
            call(&group, name, args.as_object().unwrap(), &ctx).unwrap(),
            json!({"error": error})
        );
    }
    assert_eq!(group.calls.load(Ordering::SeqCst), 0);
    for first in [json!(""), json!(false), json!(0), json!([]), json!({})] {
        let args = json!({"first": first, "second": "ok"});
        assert_eq!(
            call(&group, "run", args.as_object().unwrap(), &ctx).unwrap(),
            args
        );
    }
    assert_eq!(group.calls.load(Ordering::SeqCst), 5);
}

#[test]
fn model_output_obeys_exact_blob_and_utf16_boundaries() {
    for n in [1023, 1024, 1025] {
        let run = "A".repeat(n);
        let input = format!("é:{run}:😀");
        let out = strip_binary_blobs(&input);
        if n < 1024 {
            assert_eq!(out, input);
        } else {
            assert!(out.contains(&format!("[binary blob omitted: {n} chars")));
        }
        assert!(out.starts_with("é:") && out.ends_with(":😀"));
    }
    let boundary = "😀".repeat(DEFAULT_MAX_LENGTH / 2);
    assert_eq!(model_text(&Ok(json!(boundary))), boundary);
    assert_eq!(
        model_text(&Ok(json!(format!("{boundary}é")))),
        format!("{boundary} [truncated]")
    );
    assert_eq!(model_text(&Ok(Value::Null)), "");
    assert_eq!(
        model_text(&Ok(
            json!({"__workStream": {}, "nested": {"__workStream": 1}})
        )),
        r#"{"nested":{"__workStream":1}}"#
    );
    assert_eq!(
        model_text(&Err(ToolError::Failed("read failed".into()))),
        "read failed"
    );
}

#[test]
fn resolver_checks_extra_root_boundaries_and_missing_symlink_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let extra = dir.path().join("extra");
    let outside = dir.path().join("extra-sibling");
    for p in [&root, &extra, &outside] {
        std::fs::create_dir(p).unwrap();
    }
    std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
    std::os::unix::fs::symlink(&extra, root.join("allowed")).unwrap();
    let fs = WorkspaceFs::with_root(
        root.to_str().unwrap(),
        &[extra.to_string_lossy().into_owned()],
    );
    assert!(fs.resolve(outside.join("new").to_str().unwrap()).is_err());
    assert!(fs.resolve("out/missing/deep/new.txt").is_err());
    assert_eq!(
        fs.resolve("allowed/missing/new.txt").unwrap(),
        extra.join("missing/new.txt").to_string_lossy()
    );
    assert!(fs.resolve("../files-sibling/new.txt").is_err());
    assert!(fs.resolve("name\0.txt").is_err());
    assert!(!outside.join("missing").exists());
}

#[test]
fn dangling_symlinks_cannot_create_files_outside_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let config = WorkspaceConfig {
        root_path: dir.path().join("data").to_string_lossy().into_owned(),
        additional_paths: vec![],
        session_folders: false,
    };
    let ctx = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let fs = WorkspaceFs::for_agent(&config, &ctx).unwrap();
    fs.ensure_root().unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let root = std::path::Path::new(&fs.root);
    // Dangling file link, dangling dir link, and a chain ending outside.
    std::os::unix::fs::symlink(outside.join("pwned.txt"), root.join("file-link")).unwrap();
    std::os::unix::fs::symlink(outside.join("newdir"), root.join("dir-link")).unwrap();
    std::os::unix::fs::symlink(root.join("file-link"), root.join("chain")).unwrap();
    // Dangling link to a missing target inside the root stays allowed.
    std::os::unix::fs::symlink(root.join("later.txt"), root.join("inside-link")).unwrap();
    for path in ["file-link", "dir-link/x.txt", "chain"] {
        assert!(fs.resolve(path).is_err(), "{path}");
    }
    assert!(fs.resolve("inside-link").is_ok());
    let group = Filesystem::new(config);
    for path in ["file-link", "dir-link/x.txt", "chain"] {
        let args = json!({"path": path, "content": "escaped"});
        assert!(call(&group, "write_file", args.as_object().unwrap(), &ctx).is_err());
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn deep_missing_paths_under_an_escaping_symlink_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let config = WorkspaceConfig {
        root_path: dir.path().join("data").to_string_lossy().into_owned(),
        additional_paths: vec![],
        session_folders: false,
    };
    let ctx = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let fs = WorkspaceFs::for_agent(&config, &ctx).unwrap();
    fs.ensure_root().unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let root = std::path::Path::new(&fs.root);
    std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
    let group = Filesystem::new(config);
    // 31 and 32+ missing levels used to straddle the old walk cap.
    for depth in [1usize, 31, 32, 33, 64] {
        let path = format!("out/{}f.txt", "d/".repeat(depth));
        assert!(fs.resolve(&path).is_err(), "depth {depth}");
        let args = json!({"path": path, "content": "escaped"});
        assert!(
            call(&group, "write_file", args.as_object().unwrap(), &ctx).is_err(),
            "depth {depth}"
        );
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn dangling_link_targets_resolve_dotdot_physically() {
    let dir = tempfile::tempdir().unwrap();
    let config = WorkspaceConfig {
        root_path: dir.path().join("data").to_string_lossy().into_owned(),
        additional_paths: vec![],
        session_folders: false,
    };
    let ctx = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let fs = WorkspaceFs::for_agent(&config, &ctx).unwrap();
    fs.ensure_root().unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(outside.join("deep")).unwrap();
    let root = std::path::Path::new(&fs.root);
    // `inner` points deep outside; `inner/..` is physically `outside`, but
    // textually `link`'s own directory.
    std::os::unix::fs::symlink(outside.join("deep"), root.join("inner")).unwrap();
    std::os::unix::fs::symlink("inner/../pwned.txt", root.join("link")).unwrap();
    // A loop must fail closed rather than fall back to the lexical path.
    std::os::unix::fs::symlink("loop-b", root.join("loop-a")).unwrap();
    std::os::unix::fs::symlink("loop-a", root.join("loop-b")).unwrap();
    for path in ["link", "loop-a"] {
        assert!(fs.resolve(path).is_err(), "{path}");
    }
    let group = Filesystem::new(config);
    let args = json!({"path": "link", "content": "escaped"});
    assert!(call(&group, "write_file", args.as_object().unwrap(), &ctx).is_err());
    assert!(!outside.join("pwned.txt").exists());
    // A plain dangling link to a missing file inside the root still resolves.
    std::os::unix::fs::symlink("sub/../later.txt", root.join("inside")).unwrap();
    assert!(fs.resolve("inside").is_ok());
}

#[test]
fn copying_a_file_onto_itself_preserves_its_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let group = Filesystem::new(WorkspaceConfig {
        root_path: dir.path().to_string_lossy().into_owned(),
        additional_paths: vec![],
        session_folders: false,
    });
    let ctx = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let args = json!({"path": "a.txt", "content": "payload"});
    let written = call(&group, "write_file", args.as_object().unwrap(), &ctx).unwrap();
    let a = std::path::PathBuf::from(written["path"].as_str().unwrap());
    let root = a.parent().unwrap();
    std::fs::hard_link(&a, root.join("hard.txt")).unwrap();
    std::os::unix::fs::symlink(&a, root.join("soft.txt")).unwrap();
    for (src, dest) in [
        ("a.txt", "a.txt"),
        ("a.txt", "./a.txt"),
        ("a.txt", "hard.txt"),
        ("hard.txt", "a.txt"),
        ("soft.txt", "a.txt"),
    ] {
        let args = json!({"source": src, "destination": dest});
        let out = call(&group, "copy_file", args.as_object().unwrap(), &ctx).unwrap();
        assert_eq!(out["success"], json!(true), "{src} -> {dest}");
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            "payload",
            "{src} -> {dest}"
        );
    }
}

#[test]
fn file_calls_isolate_users_and_workspace_segments() {
    let dir = tempfile::tempdir().unwrap();
    let config = WorkspaceConfig {
        root_path: dir.path().to_string_lossy().into_owned(),
        additional_paths: vec![],
        session_folders: false,
    };
    let group = Filesystem::new(config);
    let ctx = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let args = json!({"path": "private.txt", "content": "owner"});
    let written = call(&group, "write_file", args.as_object().unwrap(), &ctx).unwrap();
    for other in [
        ToolContext {
            user_id: "22222222-2222-4222-8222-222222222222".into(),
            ..ctx.clone()
        },
        ToolContext {
            workspace_segment: Some("other".into()),
            ..ctx.clone()
        },
    ] {
        let relative = json!({"path": "private.txt"});
        assert!(matches!(
            call(&group, "read_file", relative.as_object().unwrap(), &other),
            Err(ToolError::Failed(_))
        ));
        let absolute = json!({"path": written["path"]});
        assert!(matches!(
            call(&group, "read_file", absolute.as_object().unwrap(), &other),
            Err(ToolError::NotExecuted(_))
        ));
    }
    assert_eq!(
        std::fs::read_to_string(written["path"].as_str().unwrap()).unwrap(),
        "owner"
    );
}

#[test]
fn concurrent_appends_preserve_every_record() {
    let dir = tempfile::tempdir().unwrap();
    let group = Filesystem::new(WorkspaceConfig {
        root_path: dir.path().to_string_lossy().into_owned(),
        additional_paths: vec![],
        session_folders: false,
    });
    let ctx = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    std::thread::scope(|scope| {
        for i in 0..16 {
            let (group, ctx) = (&group, &ctx);
            scope.spawn(move || {
                let args = json!({"path": "records.txt", "content": format!("record-{i}\n")});
                call(group, "append_file", args.as_object().unwrap(), ctx).unwrap();
            });
        }
    });
    let args = json!({"path": "records.txt"});
    let result = call(&group, "read_file", args.as_object().unwrap(), &ctx).unwrap();
    let mut lines: Vec<_> = result["content"].as_str().unwrap().lines().collect();
    lines.sort_unstable();
    let mut expected: Vec<_> = (0..16).map(|i| format!("record-{i}")).collect();
    expected.sort_unstable();
    assert_eq!(lines, expected);
}

#[test]
fn benchmark_workspace_read_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let group = Filesystem::new(WorkspaceConfig {
        root_path: dir.path().to_string_lossy().into_owned(),
        additional_paths: vec![],
        session_folders: false,
    });
    let ctx = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let args = json!({"path": "bench.txt", "content": "é😀\n"});
    call(&group, "write_file", args.as_object().unwrap(), &ctx).unwrap();
    let read = json!({"path": "bench.txt"});
    let start = Instant::now();
    for _ in 0..1000 {
        let result = call(&group, "read_file", read.as_object().unwrap(), &ctx).unwrap();
        assert_eq!(result["content"], "é😀\n");
        assert_eq!(result["size"], 4);
    }
    eprintln!(
        "1000 workspace reads: {:?} (observational; no timing threshold)",
        start.elapsed()
    );
}
