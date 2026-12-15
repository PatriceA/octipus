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
