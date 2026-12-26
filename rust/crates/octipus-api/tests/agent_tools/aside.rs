//! `/btw`: a side question only its asker sees, kept out of the conversation.
use super::steering::Live;
use super::*;

#[tokio::test]
async fn a_btw_question_is_answered_to_its_asker_and_stored_nowhere() {
    let (_pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(vec![
        json!({"content": "Port 5432."}),
        json!({"content": "Port 6379."}),
    ])
    .await;
    seed(&pool, &fake, root.path()).await;
    let mut asker = Live::start(&pool).await;
    let mut other = asker.again().await;
    other.subscribe().await;
    let rows = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let ask = async |live: &mut Live, question: &str, aside: bool, frame: &str| {
        live.send(json!({"type": "chat.interject", "sessionId": CHAT,
            "content": question, "aside": aside}))
            .await;
        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                live.drain(&mut seen).await;
                if let Some(found) = seen.iter().find(|f| f["type"] == frame) {
                    return found.clone();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {frame} frame: {seen:?}"))
    };

    let answer = ask(&mut asker, "which port is Postgres on?", true, "chat.aside").await;
    assert_eq!(answer["question"], "which port is Postgres on?");
    assert!(
        answer["answer"].as_str().unwrap().starts_with("Port 5432."),
        "{answer}"
    );
    assert_eq!(rows().await, 0);
    // The other tab of the same person saw nothing of it.
    let mut seen = Vec::new();
    other.drain(&mut seen).await;
    assert!(!json!(seen).to_string().contains("5432"), "{seen:?}");

    // Without `aside` it is the side question as before: two rows.
    ask(&mut asker, "and Redis?", false, "event").await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while rows().await < 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    // The aside is not in what the model was given next.
    let chats = fake.chats.lock().unwrap().clone();
    assert!(
        !chats
            .last()
            .unwrap()
            .to_string()
            .contains("which port is Postgres")
    );
}
