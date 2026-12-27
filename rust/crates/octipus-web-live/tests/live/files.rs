//! Files (docs/plans/heavy-testing.md, step 1, flow 3): sent with a message,
//! and kept as documents. Each is opened, downloaded and compared, and one that
//! is too large is refused.

use crate::browser::{COMPOSER, Tab, env, sign_in};

const TEXT: &str = "The harbour opens at nine.\nGr\u{fc}\u{df}e, \u{1f419}\n";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_file_sent_with_a_message_opens_and_downloads() {
    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("harbour.txt");
    std::fs::write(&small, TEXT).unwrap();
    let large = dir.path().join("large.txt");
    std::fs::write(&large, vec![b'x'; 10 * 1024 * 1024 + 1]).unwrap();

    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.open("/chat?new=1").await;
    tab.click("button", "Create Session").await;
    tab.fill(COMPOSER, "When does the harbour open").await;
    let input = "input[type=file][multiple]";
    tab.choose(input, &[&large]).await;
    tab.wait("[role=alert]", "large.txt is larger than 10 MB")
        .await;
    tab.choose(input, &[&small]).await;
    tab.wait("button", "Remove harbour.txt").await;
    tab.click("button[title='Send message']", "").await;
    // The scripted model answers this only when it was given the file's text.
    tab.wait("p", "It opens at nine.").await;

    for _ in 0..2 {
        tab.click("[data-testid=user-attachment-file]", "Open harbour.txt")
            .await;
        tab.wait("pre, code, .cm-content", "The harbour opens at nine.")
            .await;
        tab.click("button[aria-label='Download file']", "").await;
        assert_eq!(tab.downloaded("harbour.txt").await, TEXT.as_bytes());
        tab.reload().await;
    }
    tab.assert_no_errors();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by scripts/web-live.sh"]
async fn a_document_is_uploaded_opened_downloaded_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("tides.txt");
    std::fs::write(&small, TEXT).unwrap();
    let large = dir.path().join("large.bin");
    std::fs::File::create(&large)
        .unwrap()
        .set_len(51 * 1024 * 1024)
        .unwrap();

    let tab = Tab::launch(&env("OCTIPUS_LIVE_URL")).await;
    sign_in(&tab).await;
    tab.open("/documents").await;
    tab.click("button", "Upload").await;
    let input = "input[type=file]";
    tab.wait("h2", "Upload Documents").await;
    tab.choose(input, &[&large, &small]).await;
    tab.click("button", "Upload (2)").await;
    // The small one is taken; the large one stays chosen, with the reason.
    tab.wait("[role=alert]", "large.bin: File too large (max 50MB)")
        .await;
    tab.wait("button", "Upload (1)").await;
    tab.reload().await;

    for _ in 0..2 {
        tab.wait("h3", "tides.txt").await;
        tab.wait("span", "completed").await;
        tab.gone("h3", "large.bin").await;
        tab.click("button[title='View details']", "").await;
        tab.wait("pre", "The harbour opens at nine.").await;
        tab.click("button[title='Download original file']", "")
            .await;
        assert_eq!(tab.downloaded("tides.txt").await, TEXT.as_bytes());
        tab.open("/documents").await;
    }
    tab.click("button[title='Delete document']", "").await;
    tab.gone("h3", "tides.txt").await;
    assert_eq!(
        tab.asked(),
        ["Are you sure you want to delete this document?"]
    );
    tab.reload().await;
    tab.wait("button", "Upload").await;
    tab.wait("p", "No documents").await;
    tab.assert_no_errors();
}
