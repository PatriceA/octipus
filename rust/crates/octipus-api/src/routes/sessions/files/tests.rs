use super::*;

fn read(fs: &WorkspaceFs, path: &str) -> Value {
    match read_session_file(fs, path).unwrap() {
        Ok(body) => body,
        Err(e) => panic!("{} {} {}", e.0, e.1, e.2),
    }
}

#[test]
fn file_view_obeys_byte_limit_and_preserves_binary_and_empty_files() {
    let dir = tempfile::tempdir().unwrap();
    let fs = WorkspaceFs::with_root(dir.path().to_str().unwrap(), &[]);
    for (name, data, kind) in [
        ("empty.txt", vec![], "text"),
        ("binary.dat", vec![b'a', 0, b'b'], "binary"),
        (
            "exact.txt",
            vec![b'x'; usize::try_from(MAX_FILE).unwrap()],
            "text",
        ),
        (
            "large.txt",
            vec![b'x'; usize::try_from(MAX_FILE).unwrap() + 1],
            "too-large",
        ),
    ] {
        std::fs::write(dir.path().join(name), &data).unwrap();
        let body = read(&fs, name);
        assert_eq!(body["type"], kind, "{name}");
        assert_eq!(body["size"], data.len());
        if kind == "text" {
            assert_eq!(body["content"].as_str().unwrap().as_bytes(), data);
            assert!(body["version"].is_string());
        }
    }
}

#[test]
fn file_view_rejects_escape_nul_and_missing_paths() {
    let dir = tempfile::tempdir().unwrap();
    let fs = WorkspaceFs::with_root(dir.path().to_str().unwrap(), &[]);
    for path in ["../escape.txt", "bad\0name"] {
        let Err(e) = read_session_file(&fs, path).unwrap() else {
            panic!("accepted {path:?}")
        };
        assert_eq!((e.0, e.1), (StatusCode::BAD_REQUEST, "invalid_path"));
    }
    let Err(e) = read_session_file(&fs, "missing.txt").unwrap() else {
        panic!("accepted missing file")
    };
    assert_eq!((e.0, e.1), (StatusCode::NOT_FOUND, "not_found"));
}

#[test]
fn diff_cap_preserves_exact_limit_and_valid_utf8_across_boundary() {
    let exact = "x".repeat(MAX_DIFF);
    assert_eq!(cap(&exact), (exact.as_str(), false));
    for suffix in ["é", "€", "😀"] {
        let text = format!("{}{suffix}", "x".repeat(MAX_DIFF - 1));
        let (prefix, truncated) = cap(&text);
        assert!(truncated);
        assert_eq!(prefix.len(), MAX_DIFF - 1);
        assert!(text.starts_with(prefix));
    }
    assert_eq!(cap(""), ("", false));
}

#[test]
fn multipart_keeps_binary_bytes_and_rejects_missing_or_incomplete_framing() {
    let mut headers = HeaderMap::new();
    assert!(multipart(&headers, b"").is_none());
    headers.insert(
        "content-type",
        HeaderValue::from_static("multipart/form-data; boundary=\"qa-boundary\""),
    );
    let body = b"--qa-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"data.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n\0\xff\r\n--qa-boundary--\r\n";
    assert_eq!(
        multipart(&headers, body).unwrap(),
        vec![(
            "file".into(),
            "data.bin".into(),
            "application/octet-stream".into(),
            vec![0, 255]
        )]
    );
    assert!(multipart(&headers, &body[..body.len() - 12]).is_none());
    headers.insert(
        "content-type",
        HeaderValue::from_static("multipart/form-data"),
    );
    assert!(multipart(&headers, body).is_none());
}

/// `git` as a user runs it, for setting a repository up.
fn setup_git(dir: &FsPath, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn committed(dir: &FsPath, text: &str) {
    std::fs::create_dir_all(dir).unwrap();
    setup_git(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join(".gitattributes"), "*.txt filter=own\n").unwrap();
    std::fs::write(dir.join("a.txt"), text).unwrap();
    setup_git(dir, &["add", "-A"]);
    setup_git(dir, &["commit", "-qm", "one"]);
}

#[tokio::test]
async fn changes_and_diff_run_nothing_the_repository_configures() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let (repo, inner, ran) = (base.join("repo"), base.join("inner"), base.join("ran"));
    committed(&repo, "1\n");
    committed(&inner, "1\n");
    setup_git(&repo, &["submodule", "--quiet", "add", "../inner", "sub"]);
    setup_git(&repo, &["commit", "-qm", "two"]);
    let program = format!("touch '{}'; cat", ran.display());
    for at in [repo.clone(), repo.join("sub")] {
        for key in [
            "core.fsmonitor",
            "filter.own.clean",
            "filter.own.smudge",
            "filter.own.process",
        ] {
            setup_git(&at, &["config", key, &program]);
        }
        std::fs::write(at.join("a.txt"), "2\n").unwrap();
    }
    assert!(!ran.exists(), "setup must not run the programs itself");

    let fs = WorkspaceFs::with_root(repo.to_str().unwrap(), &[]);
    let changes = workspace_changes(&fs).await;
    assert_eq!(changes["branch"], "main", "{changes}");
    assert!(
        changes["changes"]
            .as_array()
            .unwrap()
            .contains(&json!({ "path": "a.txt", "status": "modified" })),
        "{changes}"
    );
    let diff = workspace_change_diff(&fs, repo.join("a.txt").to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        (&diff["original"], &diff["modified"]),
        (&json!("1\n"), &json!("2\n"))
    );
    assert!(!ran.exists(), "a file view started a program");
}

#[tokio::test]
async fn changes_come_only_from_a_repository_inside_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    committed(&base.join("other"), "private\n");
    let own = |name: &str| {
        let at = base.join("files").join(name);
        committed(&at, "mine\n");
        at
    };
    let plain = own("plain");
    let pointed = base.join("files/pointed");
    std::fs::create_dir_all(&pointed).unwrap();
    let other = base.join("other/.git");
    std::fs::write(
        pointed.join(".git"),
        format!("gitdir: {}\n", other.display()),
    )
    .unwrap();
    let borrowed = own("borrowed");
    std::fs::create_dir_all(borrowed.join(".git/objects/info")).unwrap();
    std::fs::write(
        borrowed.join(".git/objects/info/alternates"),
        format!("{}\n", other.join("objects").display()),
    )
    .unwrap();
    for (folder, seen) in [(plain, true), (pointed, false), (borrowed, false)] {
        let fs = WorkspaceFs::with_root(folder.to_str().unwrap(), &[]);
        let changes = workspace_changes(&fs).await;
        assert_eq!(changes["isGitRepo"], seen, "{}", folder.display());
        let file = folder.join("a.txt");
        let diff = workspace_change_diff(&fs, file.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(diff["original"] != "", seen, "{diff}");
    }
}
