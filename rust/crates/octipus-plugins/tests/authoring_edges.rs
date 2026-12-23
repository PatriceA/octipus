//! Package-authoring boundaries; each case owns its temporary tree.

use std::path::Path;
use std::time::Instant;

use octipus_plugins::{authoring, pack};

#[test]
fn standalone_build_ignores_ancestor_lock_but_honors_its_own_lock() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("Cargo.lock"), "unrelated lock").unwrap();
    let dir = root.path().join("plugin with spaces");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let manifest =
        "[package]\nname = \"lock-edge\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n";
    std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    let target = root.path().join("build output");
    let wasm = octipus_plugins::build::build(&dir, "lock-edge", &target).unwrap();
    assert!(wasm.is_file());
    let lock = std::fs::read(dir.join("Cargo.lock")).unwrap();
    assert_eq!(
        std::fs::read(root.path().join("Cargo.lock")).unwrap(),
        b"unrelated lock"
    );
    std::fs::write(dir.join("Cargo.toml"), manifest.replace("0.1.0", "0.2.0")).unwrap();
    let error = octipus_plugins::build::build(&dir, "lock-edge", &target).unwrap_err();
    assert!(error.to_string().contains("--locked"), "{error}");
    assert_eq!(std::fs::read(dir.join("Cargo.lock")).unwrap(), lock);
}

#[test]
fn names_accept_exact_length_boundaries_and_reject_non_ascii() {
    for name in ["ab".to_owned(), "a".repeat(50)] {
        assert!(authoring::valid_name(&name), "{name}");
    }
    for name in ["", "a", "1a", "éa", "a\n", "a/b", "a_b", &"a".repeat(51)] {
        assert!(!authoring::valid_name(name), "{name:?}");
    }
}

#[test]
fn invalid_creation_does_not_create_directory_or_overwrite_existing_files() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("new");
    assert!(authoring::new_plugin("../escape", &dir, Path::new("/sdk")).is_err());
    assert!(!dir.exists());
    std::fs::create_dir(&dir).unwrap();
    let sentinel = dir.join("keep.txt");
    std::fs::write(&sentinel, b"keep me").unwrap();
    assert!(authoring::new_plugin("valid-name", &dir, Path::new("/sdk")).is_err());
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep me");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn missing_malformed_and_non_object_manifests_fail_without_building() {
    let root = tempfile::tempdir().unwrap();
    assert!(!authoring::validate(root.path()).is_empty());
    for body in ["{", "null", "[]", "42", "{}"] {
        std::fs::write(root.path().join(pack::MANIFEST_FILE), body).unwrap();
        assert!(!authoring::validate(root.path()).is_empty(), "{body}");
        assert!(authoring::pack_dir(root.path(), &root.path().join("target")).is_err());
        assert!(!root.path().join("target").exists());
    }
}

#[test]
fn oversized_sparse_file_is_refused_before_reading_contents() {
    let root = tempfile::tempdir().unwrap();
    let file = std::fs::File::create(root.path().join("oversized")).unwrap();
    file.set_len(pack::MAX_PACKAGE_BYTES + 1).unwrap();
    let error = pack::entries(root.path()).unwrap_err().to_string();
    assert!(error.contains("larger than 200 MB"), "{error}");
}

#[cfg(unix)]
#[test]
fn tree_refuses_external_and_dangling_links() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside.txt");
    std::fs::write(&outside, b"must not be packed").unwrap();
    for target in [outside, root.path().join("absent")] {
        let package = tempfile::tempdir().unwrap();
        symlink(target, package.path().join("link")).unwrap();
        let error = pack::entries(package.path()).unwrap_err().to_string();
        assert!(error.contains("symbolic link"), "{error}");
    }
}

#[test]
fn tree_creation_order_does_not_change_archive_or_content_hash() {
    let roots = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let files = [("alpha", b"first".as_slice()), ("zeta", b"last".as_slice())];
    for (index, root) in roots.iter().enumerate() {
        for offset in 0..files.len() {
            let (name, bytes) = files[(index + offset) % files.len()];
            std::fs::write(root.path().join(name), bytes).unwrap();
        }
    }
    let left = pack::pack(
        &pack::entries(roots[0].path()).unwrap(),
        "edge-test",
        "1.0.0",
    )
    .unwrap();
    let right = pack::pack(
        &pack::entries(roots[1].path()).unwrap(),
        "edge-test",
        "1.0.0",
    )
    .unwrap();
    assert_eq!(left.tarball, right.tarball);
    assert_eq!(left.content_hash, right.content_hash);
    assert_eq!(left.sha256, right.sha256);
}

#[test]
fn benchmark_small_package_packing_without_timing_threshold() {
    let entries = vec![pack::Entry::File("entry.wasm".into(), vec![0; 1024], false)];
    let expected = pack::pack(&entries, "bench-plugin", "1.0.0").unwrap();
    let start = Instant::now();
    for _ in 0..100 {
        let packed = pack::pack(&entries, "bench-plugin", "1.0.0").unwrap();
        assert_eq!(packed.sha256, expected.sha256);
    }
    eprintln!(
        "100 isolated 1 KiB package packs: {:?} (observational)",
        start.elapsed()
    );
}

#[test]
fn repeated_default_pack_inside_package_ignores_previous_archive() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(pack::MANIFEST_FILE),
        r#"{"name":"repack-edge","version":"1.0.0","runtime":"wasm","entry":"p.wasm","tools":{}}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("p.wasm"), b"\0asm").unwrap();
    let target = dir.path().join("target");
    let first = authoring::pack_dir(dir.path(), &target).unwrap();
    // What `octipus plugin pack` writes by default when run in the package.
    std::fs::write(
        dir.path().join(format!("{}.tgz", first.root)),
        &first.tarball,
    )
    .unwrap();
    let second = authoring::pack_dir(dir.path(), &target).unwrap();
    assert_eq!(first.content_hash, second.content_hash);
    assert_eq!(first.sha256, second.sha256);
}

#[test]
fn nested_wasm_entry_packs_without_existing_parent_directory() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("nested-edge");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"nested-edge\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        dir.join(pack::MANIFEST_FILE),
        r#"{"name":"nested-edge","version":"0.1.0","runtime":"wasm","entry":"dist/nested-edge.wasm","tools":{}}"#,
    )
    .unwrap();
    let packed = authoring::pack_dir(&dir, &root.path().join("target")).unwrap();
    assert_eq!(packed.root, "nested-edge-0.1.0");
    assert!(!dir.join("dist").exists(), "source tree left untouched");
}

#[test]
fn repacking_excludes_only_its_root_archive_and_preserves_other_archives() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(pack::MANIFEST_FILE),
        r#"{"name":"archive-edge","version":"1.0.0","runtime":"wasm","entry":"p.wasm","tools":{}}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("p.wasm"), b"\0asm").unwrap();
    std::fs::create_dir(dir.path().join("assets")).unwrap();
    for path in ["dependency.tgz", "assets/archive-edge-1.0.0.tgz"] {
        std::fs::write(dir.path().join(path), b"bundled asset").unwrap();
    }
    let expected =
        pack::pack(&pack::entries(dir.path()).unwrap(), "archive-edge", "1.0.0").unwrap();
    let previous = dir.path().join("archive-edge-1.0.0.tgz");
    std::fs::write(&previous, b"previous archive").unwrap();
    let actual = authoring::pack_dir(dir.path(), &dir.path().join("target")).unwrap();
    assert_eq!(actual.tarball, expected.tarball);
    assert_eq!(actual.content_hash, expected.content_hash);
    assert_eq!(std::fs::read(previous).unwrap(), b"previous archive");
    for path in ["dependency.tgz", "assets/archive-edge-1.0.0.tgz"] {
        assert_eq!(
            std::fs::read(dir.path().join(path)).unwrap(),
            b"bundled asset"
        );
    }
}

#[test]
fn nested_entry_with_a_file_as_parent_fails_without_overwriting_source() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("blocked-edge");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"blocked-edge\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        dir.join(pack::MANIFEST_FILE),
        r#"{"name":"blocked-edge","version":"0.1.0","runtime":"wasm","entry":"dist/blocked-edge.wasm","tools":{}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("dist"), b"keep this file").unwrap();
    let error = authoring::pack_dir(&dir, &root.path().join("target")).unwrap_err();
    assert!(
        error.to_string().contains("dist/blocked-edge.wasm"),
        "{error}"
    );
    assert_eq!(std::fs::read(dir.join("dist")).unwrap(), b"keep this file");
    assert_eq!(
        std::fs::read(dir.join("src/main.rs")).unwrap(),
        b"fn main() {}\n"
    );
    assert!(!dir.join("blocked-edge-0.1.0.tgz").exists());
}

#[test]
fn malformed_versions_are_refused_and_never_touch_files_outside_staging() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("pkg");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("p.wasm"), b"\0asm").unwrap();
    // A victim the traversal versions below would name once joined to staging.
    let victim = root.path().join("victim.tgz");
    std::fs::write(&victim, b"keep").unwrap();
    for version in [
        "1.2.3-/../../../victim",
        "1.2.3+a/../../victim",
        "1.2.3-..",
        "1.2.3-a..b",
        "1.2.3-a/b",
        "1.2.3+",
        "1.2.3-",
        "1.2.3-a\\b",
    ] {
        std::fs::write(
            dir.join(pack::MANIFEST_FILE),
            serde_json::json!({"name":"trav-edge","version":version,"runtime":"wasm","entry":"p.wasm","tools":{}})
                .to_string(),
        )
        .unwrap();
        let problems = authoring::validate(&dir);
        assert!(
            problems.iter().any(|p| p.contains("semantic version")),
            "{version}: {problems:?}"
        );
        assert!(
            authoring::pack_dir(&dir, &dir.join("target")).is_err(),
            "{version}"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep", "{version}");
    }
    for version in ["1.2.3-rc.1", "1.2.3+build-7.x", "1.2.3-alpha-1+sha.0a"] {
        std::fs::write(
            dir.join(pack::MANIFEST_FILE),
            serde_json::json!({"name":"trav-edge","version":version,"runtime":"wasm","entry":"p.wasm","tools":{}})
                .to_string(),
        )
        .unwrap();
        let packed = authoring::pack_dir(&dir, &dir.join("target")).unwrap();
        assert_eq!(packed.root, format!("trav-edge-{version}"));
    }
}

#[test]
fn prebuilt_pack_ships_the_entry_without_building_the_crate() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("prebuilt-edge");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    // A build would fail: the crate does not compile. Prebuilt never runs it.
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"prebuilt-edge\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.rs"),
        "compile_error!(\"never built\");\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(pack::MANIFEST_FILE),
        r#"{"name":"prebuilt-edge","version":"0.1.0","runtime":"wasm","entry":"p.wasm","tools":{}}"#,
    )
    .unwrap();
    assert!(
        authoring::pack_prebuilt(&dir).is_err(),
        "missing entry refused"
    );
    std::fs::write(dir.join("p.wasm"), b"\0asm shipped").unwrap();
    let packed = authoring::pack_prebuilt(&dir).unwrap();
    let expected = pack::pack(&pack::entries(&dir).unwrap(), "prebuilt-edge", "0.1.0").unwrap();
    assert_eq!(packed.tarball, expected.tarball);
    assert!(!root.path().join("target").exists() && !dir.join("target").exists());
}
