#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::companion_supervisor::maintenance::overlaps;
use crate::routes::plugin_host::tests::start_pg_as;

#[test]
fn a_checkout_is_the_enclosing_one_inside_the_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    for made in [".git", "mine/repo/.git", "mine/repo/src/deep", "mine/loose"] {
        std::fs::create_dir_all(root.join(made)).unwrap();
    }
    let at = |p: &str| root.join(p).to_string_lossy().into_owned();
    let files = WorkspaceFs::with_root(&at("mine"), &[]);
    for (folder, wanted) in [
        ("mine/repo/src/deep", "mine/repo"),
        ("mine/repo", "mine/repo"),
        // The one around the folders is not theirs.
        ("mine/loose", "mine/loose"),
    ] {
        assert_eq!(enclosing(&at(folder), &files), at(wanted));
    }
}

/// Only a folder that is not there or not open to the server is refused; one
/// that cannot be read now can be asked for again.
#[test]
fn a_folder_that_cannot_be_read_now_is_not_refused() {
    use rustix::io::Errno;
    let refused = |e: Errno| matches!(unread("/srv/app", &e.into()), Error::Refused(_));
    for lasting in [Errno::NOENT, Errno::NOTDIR, Errno::ACCESS] {
        assert!(refused(lasting), "{lasting}");
    }
    for passing in [Errno::IO, Errno::STALE, Errno::TIMEDOUT, Errno::NFILE] {
        assert!(!refused(passing), "{passing}");
    }
}

/// The same path on this machine, over SSH and in another environment are
/// three checkouts; one inside the other on one machine is the same.
#[test]
fn a_remote_checkout_is_its_environment_and_path() {
    let there = remote_resource("box", "/srv/app");
    assert!(overlaps(&there, &remote_resource("box", "/srv/app")));
    assert!(overlaps(&there, &remote_resource("box", "/srv/app/web")));
    for other in [
        "checkout:/srv/app".to_owned(),
        "maintenance-root:/srv".to_owned(),
        remote_resource("box", "/srv/apps"),
        remote_resource("other", "/srv/app"),
        remote_resource("box:/srv", "/app"),
    ] {
        assert!(!overlaps(&there, &other), "{other}");
    }
}

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const GUEST: &str = "22222222-2222-4222-8222-222222222222";
const STRANGER: &str = "33333333-3333-4333-8333-333333333333";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-00000000000b";
const OWN: &str = "cccccccc-0000-4000-8000-000000000001";
const REMOTE: &str = "cccccccc-0000-4000-8000-000000000002";
const SHARED: &str = "cccccccc-0000-4000-8000-000000000003";

async fn sql(db: &sqlx::PgPool, text: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(text.to_owned()))
        .execute(db)
        .await
        .unwrap();
}

fn repository(at: &std::path::Path) -> String {
    std::fs::create_dir_all(at).unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(at)
        .status();
    assert!(init.unwrap().success());
    at.to_string_lossy().into_owned()
}

/// A pipeline's repository is judged by the folders of its session: a
/// space's files, less for a guest, else the owner's own, whose environments
/// on this machine count and whose SSH ones do not.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_repository_follows_the_folders_of_its_session() {
    let (_pg, db) = start_pg_as("run-folders").await;
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let files = base.join("root/spaces").join(SPACE).join("files");
    let (open, closed) = (
        repository(&files.join("client/app")),
        repository(&files.join("internal")),
    );
    let mine = repository(&base.join("env/app"));
    let environment = |id: &str, backend: &str, root: &std::path::Path| json!({"id": id, "name": id, "userId": ALICE, "backend": backend, "enabled": true, "roots": [root]});
    let mut ssh = environment("box", "ssh", std::path::Path::new("/srv"));
    ssh["ssh"] = json!({"host": "box.example", "user": "alice"});
    let environments = json!([environment("here", "host", &base.join("env")), ssh]);
    sql(
        &db,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{GUEST}', 'guest', false), ('{STRANGER}', 'stranger', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal'),
               ('{SPACE}', NULL, 'team', 'Team', 'team', false, 'shared');
             INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES
               ('{SPACE}', '{ALICE}', 'editor', NULL),
               ('{SPACE}', '{GUEST}', 'guest', '{{\"folders\": [\"client\"], \"rooms\": []}}');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context) VALUES
               ('{OWN}', '{ALICE}', '{WS}', 'api', 'a', '{{}}'),
               ('{REMOTE}', '{ALICE}', '{WS}', 'api', 'b', '{{\"executionEnvironmentId\": \"box\", \"projectPath\": \"/srv/app\"}}'),
               ('{SHARED}', '{ALICE}', '{SPACE}', 'api', 'c', '{{}}');
             INSERT INTO settings (key, value, value_type, category) VALUES
               ('workspace.rootPath', '{}', 'string', 'test'),
               ('security.executionEnvironments', '{environments}', 'json', 'test');",
            base.join("root").display(),
        ),
    )
    .await;
    let native = crate::pipeline::Native::new(db.clone(), octipus_core::config::Env::default());
    let state = AppState::new(None, None).unwrap().with_native(native);
    let check = async |user: &str, ws: &str, session: &str, path: &str| {
        let mut out = Vec::new();
        for purpose in [Use::Stage, Use::Lanes] {
            let found = run_repository(&state, user, Some(ws), session, path, purpose).await;
            out.push(match found {
                Ok(at) => {
                    assert_eq!(at, std::path::Path::new(path));
                    "allowed"
                }
                Err(Error::Refused(why)) if why.contains("has no access") => "no member",
                Err(Error::Refused(why)) => {
                    assert!(why.contains("is outside the folders"), "{why}");
                    "outside"
                }
                Err(Error::Failed(why)) => panic!("{why}"),
            });
        }
        assert_eq!(out[0], out[1], "{path}");
        out[0]
    };
    for (user, ws, session, path, wanted) in [
        (ALICE, SPACE, SHARED, &open, "allowed"),
        (ALICE, SPACE, SHARED, &closed, "allowed"),
        (ALICE, SPACE, SHARED, &mine, "outside"),
        (GUEST, SPACE, SHARED, &open, "allowed"),
        (GUEST, SPACE, SHARED, &closed, "outside"),
        (STRANGER, SPACE, SHARED, &open, "no member"),
        (ALICE, WS, OWN, &mine, "allowed"),
        (ALICE, WS, OWN, &open, "outside"),
        (ALICE, WS, REMOTE, &mine, "allowed"),
        (ALICE, WS, REMOTE, &"/srv/app".to_owned(), "outside"),
    ] {
        assert_eq!(
            check(user, ws, session, path).await,
            wanted,
            "{user} {session} {path}"
        );
    }

    // What cannot be read is no refusal.
    sql(&db, "ALTER TABLE workspace_members RENAME TO away").await;
    let failed = run_repository(&state, ALICE, Some(SPACE), SHARED, &open, Use::Stage).await;
    assert!(matches!(failed, Err(Error::Failed(_))), "{failed:?}");
}

/// Without settings nobody knows which environment a session has.
#[tokio::test]
async fn unread_settings_are_no_missing_environments() {
    let nowhere = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://nobody@127.0.0.1:1/none")
        .unwrap();
    let native = crate::pipeline::Native::new(nowhere, octipus_core::config::Env::default());
    let state = AppState::new(None, None).unwrap().with_native(native);
    let why = configured_environments(&state)
        .await
        .unwrap_err()
        .to_string();
    assert!(why.contains("settings are unavailable"), "{why}");
}

/// A copy that fails halfway leaves nothing of its own behind, and what was
/// there stays.
#[test]
fn a_failed_copy_of_uploads_removes_what_it_copied() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let real = |d: &tempfile::TempDir| std::fs::canonicalize(d.path()).unwrap();
    let (from, to) = (real(&a), real(&b));
    let uploads = uploads_of("s");
    for upload in ["u1", "u2", "u3"] {
        std::fs::create_dir_all(from.join(&uploads).join(upload)).unwrap();
        std::fs::write(from.join(&uploads).join(upload).join("f"), upload).unwrap();
    }
    std::fs::create_dir_all(to.join(&uploads).join("u1")).unwrap();
    std::fs::write(to.join(&uploads).join("u1/f"), "mine").unwrap();
    // In the way of the folder of the second.
    std::fs::write(to.join(&uploads).join("u2"), "").unwrap();
    let at = |p: &std::path::Path| WorkspaceFs::at(&p.to_string_lossy(), &[]);
    let mut copied = Vec::new();
    assert!(copy_uploads(&at(&from), &at(&to), &uploads, &mut copied).is_err());
    remove_copies(&copied);
    let left = |dir: &str| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(to.join(dir))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(left(&uploads), ["u1", "u2"]);
    assert_eq!(left(&format!("{uploads}/u1")), ["f"]);
    let kept = std::fs::read_to_string(to.join(&uploads).join("u1/f")).unwrap();
    assert_eq!(kept, "mine");
}

/// The `.gitignore` is written once, and never through a link.
#[test]
fn attachments_are_ignored_without_touching_what_is_there() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let fs = WorkspaceFs::at(&root.to_string_lossy(), &[]);
    let ignore = root.join(ATTACHMENTS).join(".gitignore");
    ignore_attachments(&fs).unwrap();
    assert_eq!(std::fs::read_to_string(&ignore).unwrap(), "*\n");
    std::fs::write(&ignore, "own").unwrap();
    ignore_attachments(&fs).unwrap();
    assert_eq!(std::fs::read_to_string(&ignore).unwrap(), "own");
    // A link in its place, to a file that is not there.
    std::fs::remove_file(&ignore).unwrap();
    std::os::unix::fs::symlink(other.path().join("made"), &ignore).unwrap();
    ignore_attachments(&fs).unwrap();
    // A link in the place of the folder, inside the same files.
    std::fs::remove_dir_all(root.join(".octipus")).unwrap();
    std::fs::create_dir_all(root.join(".octipus")).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::os::unix::fs::symlink(root.join("src"), root.join(ATTACHMENTS)).unwrap();
    ignore_attachments(&fs).unwrap();
    assert!(!root.join("src/.gitignore").exists());
    assert!(!other.path().join("made").exists());
}
