//! What a person attaches to a message, through a real turn: what the model
//! is sent, what is stored with the message and what later turns replay.
use super::*;
use base64::Engine as _;
use std::fmt::Write as _;

/// A solid image, `edge` pixels square.
fn image(edge: u32, format: image::ImageFormat) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        edge,
        edge,
        image::Rgb([200, 0, 0]),
    ))
    .write_to(&mut out, format)
    .unwrap();
    out.into_inner()
}

/// A one-page PDF whose text layer is `text`.
fn pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 20 100 Td ({text}) Tj ET");
    let objects = [
        "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
        "<</Type/Pages/Kids[3 0 R]/Count 1>>".to_owned(),
        "<</Type/Page/Parent 2 0 R/MediaBox[0 0 900 200]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>".to_owned(),
        format!("<</Length {}>>stream\n{stream}\nendstream", stream.len()),
        "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".to_owned(),
    ];
    let mut out = "%PDF-1.4\n".to_owned();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        writeln!(out, "{} 0 obj{object}endobj", i + 1).unwrap();
    }
    let start = out.len();
    out += "xref\n0 6\n0000000000 65535 f \n";
    for offset in offsets {
        writeln!(out, "{offset:010} 00000 n ").unwrap();
    }
    write!(
        out,
        "trailer<</Size 6/Root 1 0 R>>\nstartxref\n{start}\n%%EOF"
    )
    .unwrap();
    out.into_bytes()
}

fn upload(folder: &Path, name: &str, bytes: &[u8]) -> String {
    let path = format!(".octipus/attachments/u/{name}");
    let target = folder.join(&path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(target, bytes).unwrap();
    path
}

async fn ask(app: &Router, message: &str, paths: &[&str]) {
    let refs: Vec<Value> = paths
        .iter()
        .map(|p| json!({"path": p, "protectionLevel": 1}))
        .collect();
    let (status, body) = request(
        app,
        "POST",
        "/api/chat",
        json!({"message": message, "sessionId": CHAT, "fileRefs": refs}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn sees(pool: &PgPool, yes: bool) {
    exec(
        pool,
        &format!("UPDATE model_config SET supports_vision = {yes} WHERE name = 'chat-model'"),
    )
    .await;
}

/// The images of each user message sent, in order.
fn images_sent(request: &Value) -> Vec<Vec<Value>> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| {
            m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["type"] == "image_url")
                .cloned()
                .collect()
        })
        .collect()
}

fn last(fake: &Fake) -> Value {
    fake.chats.lock().unwrap().last().cloned().unwrap()
}

/// A model that reads images gets the pixels with the message, and again in
/// the next turn; one that does not gets the path. The message's row keeps
/// its files, not their bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attached_image_reaches_the_session_model() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    sees(&pool, true).await;
    let path = upload(&f.files(), "red.png", &image(8, image::ImageFormat::Png));
    let app = router(state(&pool));

    ask(&app, "What colour is this?", &[&path]).await;
    let sent = last(&fake);
    let images = images_sent(&sent);
    assert_eq!(images.last().unwrap().len(), 1, "{sent}");
    let url = images.last().unwrap()[0]["image_url"]["url"]
        .as_str()
        .unwrap();
    assert!(url.starts_with("data:image/png;base64,"), "{url}");
    let text = sent["messages"].to_string();
    assert!(text.contains("Shown to you directly"), "{text}");
    assert!(!text.contains("You cannot see images yourself"), "{text}");

    let stored: Value = sqlx::query_scalar::<_, String>(
        "SELECT (metadata->'attachments')::text FROM messages
          WHERE session_id = $1::uuid AND role = 'user' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(CHAT)
    .fetch_one(&pool)
    .await
    .map(|t| serde_json::from_str(&t).unwrap())
    .unwrap();
    assert_eq!(stored[0]["type"], "image");
    assert_eq!(stored[0]["path"], path);
    assert_eq!(stored[0]["filename"], "red.png");
    assert_eq!(stored[0]["source"], "user");
    assert!(stored[0].get("data").is_none(), "{stored}");

    ask(&app, "And now?", &[]).await;
    let replayed = images_sent(&last(&fake));
    assert_eq!(replayed.concat().len(), 1, "{replayed:?}");
    assert!(
        replayed.last().unwrap().is_empty(),
        "not on the new message"
    );

    // The same conversation on a model that does not read images.
    sees(&pool, false).await;
    ask(&app, "Look again", &[&path]).await;
    let sent = last(&fake);
    assert!(images_sent(&sent).concat().is_empty(), "{sent}");
    assert!(
        sent["messages"]
            .to_string()
            .contains("this model cannot see images: call vision__view_image"),
        "{sent}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// `view_image` on a model that reads images: the picture follows the tool's
/// result, which itself carries neither bytes nor the internal key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn view_image_shows_the_model_the_picture() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(vec![json!({"content": "", "tool_calls": [
        call("v", "vision__view_image", &json!({"source": "chart.jpg"})),
    ]})])
    .await;
    let f = Folders::new(&pool, &fake).await;
    sees(&pool, true).await;
    std::fs::write(
        f.files().join("chart.jpg"),
        image(8, image::ImageFormat::Jpeg),
    )
    .unwrap();
    let app = router(state(&pool));
    ask(&app, "Read the chart", &[]).await;

    let sent = last(&fake);
    let result = &tool_results(&sent)["v"];
    assert!(result.contains("you can see it now"), "{result}");
    assert!(!result.contains("__showModel"), "{result}");
    assert_eq!(images_sent(&sent).last().unwrap().len(), 1, "{sent}");
    let messages = sent["messages"].as_array().unwrap();
    let shown = messages.last().unwrap()["content"].to_string();
    assert!(shown.contains("you asked to see"), "{shown}");
    assert!(shown.contains("- chart.jpg"), "{shown}");

    // The next turn still has it.
    ask(&app, "And the axis?", &[]).await;
    let replayed = images_sent(&last(&fake));
    assert_eq!(replayed.concat().len(), 1, "{replayed:?}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A PDF arrives as its text; one without a text layer, and a file that is
/// not what its name says, are reported as such.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attached_document_arrives_as_its_text() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let words = "The quarterly report names a margin of forty two percent for the northern region";
    let report = upload(&f.files(), "report.pdf", &pdf(words));
    let scan = upload(&f.files(), "scan.pdf", &pdf(""));
    let broken = upload(&f.files(), "broken.docx", b"not a zip");
    let damaged = upload(&f.files(), "damaged.pdf", b"not a pdf");
    let app = router(state(&pool));
    ask(&app, "Summarise", &[&report, &scan, &broken, &damaged]).await;

    let text = last(&fake)["messages"].to_string();
    assert!(text.contains(words), "{text}");
    assert!(text.contains("No text layer was found"), "{text}");
    assert!(
        text.contains(&format!("vision__read_document_text with path \\\"{scan}")),
        "{text}"
    );
    assert!(text.contains("broken.docx (path "), "{text}");
    assert!(text.contains("could not be read: "), "{text}");
    // Not taken for a scan.
    assert_eq!(text.matches("No text layer was found").count(), 1, "{text}");
    assert_eq!(text.matches("could not be read: ").count(), 2, "{text}");

    let run = executor(&self::state(&pool), turn()).await.unwrap();
    let read = run("vision__read_document_text", json!({"path": report}))
        .unwrap()
        .await
        .unwrap();
    assert!(read.contains(words), "{read}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// In an environment without a project, uploads go to its first folder: the
/// turn reads them there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_of_an_environment_session_are_read() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let granted = real(f.outside.path());
    environment(&pool, &granted).await;
    let path = upload(&granted, "notes.txt", b"kept-in-the-environment");
    let app = router(state(&pool));
    ask(&app, "Read it", &[&path]).await;
    let text = last(&fake)["messages"].to_string();
    assert!(text.contains("kept-in-the-environment"), "{text}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A vendor CLI is given the original image.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cli_root_is_given_the_attached_image() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let claude = FakeClaude::new(&pool).await;
    exec(
        &pool,
        "UPDATE model_config SET provider = 'cli', model_id = 'cli/claude', endpoint = NULL WHERE name = 'chat-model'",
    )
    .await;
    let picture = image(8, image::ImageFormat::Png);
    let path = upload(&f.files(), "red.png", &picture);
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(
                ["agents", "chat", "gateway", "sessions"]
                    .map(str::to_owned)
                    .to_vec(),
            )
            .with_native(Native::new(pool.clone(), env())),
    );
    let app = router(state);
    ask(&app, "What is this?", &[&path]).await;
    // The fake's `echo` breaks the line at the JSON's `\n`: look for the block.
    let given = claude.input();
    let data = base64::engine::general_purpose::STANDARD.encode(&picture);
    assert!(given.contains(&format!("\"data\":\"{data}\"")), "{given}");
    assert!(given.contains("\"media_type\":\"image/png\""), "{given}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

async fn send_file(app: &Router, session: &str, name: &str, bytes: &[u8]) -> String {
    let mut body = format!("--qa\r\nContent-Disposition: form-data; name=\"files\"; filename=\"{name}\"\r\nContent-Type: image/png\r\n\r\n").into_bytes();
    body.extend(bytes);
    body.extend(b"\r\n--qa--\r\n");
    let mut req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{session}/attachments"))
        .header("authorization", "Bearer alice")
        .header("content-type", "multipart/form-data; boundary=qa")
        .header("content-length", body.len())
        .body(Body::from(body))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    body["uploaded"][0]["path"].as_str().unwrap().to_owned()
}

/// A file goes up before the first message, which chooses the folder. That
/// message, the next ones and the file view read it; the files of another
/// chat, and what a link leads to, stay out of reach.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_uploaded_before_the_folder_was_chosen_stays_readable() {
    const OTHER: &str = "aaaaaaaa-0000-4000-8000-0000000000aa";
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    sees(&pool, true).await;
    exec(
        &pool,
        &format!("INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{OTHER}', '{ALICE}', '{WS_A}', 'webchat', 'o')"),
    )
    .await;
    let app = router(crate::agent_tools::workspace_project::whole(&pool));
    let png = image(8, image::ImageFormat::Png);
    let own = send_file(&app, CHAT, "own.png", &png).await;
    let foreign = send_file(&app, OTHER, "foreign.png", &png).await;
    let leak = Path::new(&own).with_file_name("leak.png");
    std::os::unix::fs::symlink(f.files().join(&foreign), f.files().join(&leak)).unwrap();

    let (status, body) = request(
        &app,
        "POST",
        "/api/chat",
        json!({"message": "What is this?", "sessionId": CHAT, "projectPath": f.repo(),
               "fileRefs": [{"path": own}, {"path": foreign}, {"path": leak}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = last(&fake);
    assert_eq!(images_sent(&sent).last().unwrap().len(), 1, "{sent}");
    let text = sent["messages"].to_string();
    for name in ["foreign.png", "leak.png"] {
        assert!(
            text.contains(&format!("{name} (could not be read: File not found)")),
            "{text}"
        );
    }
    chat(&app, "And now?").await;
    let sent = last(&fake);
    assert_eq!(images_sent(&sent).concat().len(), 1, "{sent}");
    for (path, wanted) in [
        (own.as_str(), StatusCode::OK),
        (foreign.as_str(), StatusCode::NOT_FOUND),
        (leak.to_str().unwrap(), StatusCode::NOT_FOUND),
    ] {
        let uri = format!("/api/sessions/{CHAT}/files?path={path}");
        let (status, body) = request(&app, "GET", &uri, Value::Null).await;
        assert_eq!(status, wanted, "{path}: {body}");
    }
    assert_eq!(f.found("own.png").len(), 2);
    assert!(f.repo().join(&own).is_file());
    drop(fake);
    pool.close().await;
    drop(pg);
}

fn git(at: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(at)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Attachments in a project folder never show up in its repository: those
/// copied for the first message, and those uploaded there later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attachments_stay_out_of_the_projects_repository() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    std::fs::remove_dir(f.repo().join("listed-in-repo")).unwrap();
    git(&f.repo(), &["init", "-q"]);
    let app = router(crate::agent_tools::workspace_project::whole(&pool));
    let png = image(8, image::ImageFormat::Png);
    let first = send_file(&app, CHAT, "first.png", &png).await;
    let (status, body) = request(
        &app,
        "POST",
        "/api/chat",
        json!({"message": "Look", "sessionId": CHAT, "projectPath": f.repo(), "fileRefs": [{"path": first}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(f.repo().join(&first).is_file());
    assert_eq!(git(&f.repo(), &["status", "--porcelain"]), "");

    std::fs::remove_dir_all(f.repo().join(".octipus")).unwrap();
    let later = send_file(&app, CHAT, "later.png", &png).await;
    assert!(f.repo().join(&later).is_file());
    assert_eq!(git(&f.repo(), &["status", "--porcelain"]), "");
    git(&f.repo(), &["add", "-A"]);
    assert_eq!(git(&f.repo(), &["ls-files"]), "");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// An environment may name its folder by a link, and a project inside it may
/// be one: the first message brings its file along all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_reaches_a_project_behind_a_link_of_its_environment() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    sees(&pool, true).await;
    let outside = real(f.outside.path());
    let (granted, root) = (outside.join("granted"), outside.join("root"));
    std::fs::create_dir_all(granted.join("app")).unwrap();
    std::os::unix::fs::symlink(&granted, &root).unwrap();
    std::os::unix::fs::symlink(granted.join("app"), granted.join("link")).unwrap();
    environment(&pool, &root).await;
    let app = router(crate::agent_tools::workspace_project::whole(&pool));
    let png = image(8, image::ImageFormat::Png);
    let path = send_file(&app, CHAT, "own.png", &png).await;
    let (status, body) = request(
        &app,
        "POST",
        "/api/chat",
        json!({"message": "Look", "sessionId": CHAT, "projectPath": root.join("link"), "fileRefs": [{"path": path}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = last(&fake);
    assert_eq!(images_sent(&sent).last().unwrap().len(), 1, "{sent}");
    assert!(granted.join("app").join(&path).is_file());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A chat that does not get the folder leaves no copy of its files there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_folder_keeps_no_copy_of_the_files() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let app = router(crate::agent_tools::workspace_project::whole(&pool));
    let png = image(8, image::ImageFormat::Png);
    let path = send_file(&app, CHAT, "own.png", &png).await;
    exec(
        &pool,
        &format!("INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status) VALUES (gen_random_uuid(), 'root', '{CHAT}', '{ALICE}', '{WS_A}', 'Paused', 'general', 'paused')"),
    )
    .await;
    let ask = || {
        request(
            &app,
            "POST",
            "/api/chat",
            json!({"message": "Look", "sessionId": CHAT, "projectPath": f.repo(), "fileRefs": [{"path": path}]}),
        )
    };
    let (status, body) = ask().await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.found("own.png"), [f.files().join(&path)]);
    exec(&pool, "DELETE FROM pipelines").await;
    let (status, body) = ask().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.found("own.png").len(), 2);
    drop(fake);
    pool.close().await;
    drop(pg);
}
