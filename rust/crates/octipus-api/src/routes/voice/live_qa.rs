//! Socket-level boundary checks without a database or external provider.

use super::*;
use base64::Engine as _;
use std::time::Duration;
use tokio::net::TcpListener;

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

async fn collect(
    mut rx: mpsc::UnboundedReceiver<Result<Text, String>>,
) -> Vec<Result<Text, String>> {
    tokio::time::timeout(Duration::from_secs(5), async move {
        let mut result = vec![];
        while let Some(piece) = rx.recv().await {
            result.push(piece);
        }
        result
    })
    .await
    .expect("live engine must end after input or provider termination")
}

async fn receive(socket: &mut Socket) -> Option<Value> {
    loop {
        match socket.next().await? {
            Ok(Message::Text(text)) => return Some(serde_json::from_str(&text).unwrap()),
            Ok(Message::Close(_)) => return None,
            Ok(_) => {}
            Err(error) => panic!("provider read failed: {error}"),
        }
    }
}

async fn mistral_audio(chunks: Vec<Vec<u8>>) -> (Vec<Value>, Vec<Result<Text, String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let mut frames = vec![];
        while let Some(frame) = receive(&mut socket).await {
            let done = frame["type"] == "input_audio.end";
            frames.push(frame);
            if done {
                socket
                    .send(Message::Text(
                        json!({"type":"transcription.done"}).to_string().into(),
                    ))
                    .await
                    .unwrap();
            }
        }
        frames
    });
    let (tx, rx) = mpsc::unbounded_channel();
    for chunk in chunks {
        tx.send(Input::Audio(chunk)).unwrap();
    }
    drop(tx);
    let result = collect(open(mistral(&base, "", "test-model"), rx)).await;
    let frames = tokio::time::timeout(Duration::from_secs(5), provider)
        .await
        .unwrap()
        .unwrap();
    (frames, result)
}

fn audio(frames: &[Value]) -> Vec<u8> {
    frames
        .iter()
        .filter_map(|frame| frame["audio"].as_str())
        .flat_map(|data| {
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap()
        })
        .collect()
}

#[tokio::test]
async fn every_wav_header_split_preserves_pcm_and_final_order() {
    let pcm = vec![1, 0, 255, 127, 0, 128, 42, 0];
    let wav = super::super::engines::pcm16k_mono_to_wav(&pcm);
    for split in 0..=44 {
        let (frames, result) =
            mistral_audio(vec![wav[..split].to_vec(), vec![], wav[split..].to_vec()]).await;
        assert!(result.is_empty(), "split {split}: {result:?}");
        assert_eq!(audio(&frames), pcm, "split {split}");
        let kinds: Vec<_> = frames.iter().map(|f| f["type"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            ["input_audio.append", "input_audio.flush", "input_audio.end"]
        );
    }
}

#[tokio::test]
async fn short_raw_pcm_and_empty_input_drain_without_a_wav_header() {
    for pcm in [vec![], vec![0, 0], vec![1; 42], vec![2; 44]] {
        let (frames, result) = mistral_audio(vec![pcm.clone()]).await;
        assert!(result.is_empty());
        assert_eq!(audio(&frames), pcm);
        let end = &frames[frames.len() - 2..];
        assert_eq!(end[0]["type"], "input_audio.flush");
        assert_eq!(end[1]["type"], "input_audio.end");
    }
}

#[tokio::test]
async fn invalid_wav_format_errors_before_sending_audio_or_finalizers() {
    for (offset, bytes, detail) in [
        (22, vec![2, 0], "16000Hz 2ch 16-bit"),
        (24, 8000_u32.to_le_bytes().to_vec(), "8000Hz 1ch 16-bit"),
        (34, vec![8, 0], "16000Hz 1ch 8-bit"),
    ] {
        let mut wav = super::super::engines::pcm16k_mono_to_wav(&[1, 0]);
        wav[offset..offset + bytes.len()].copy_from_slice(&bytes);
        let (frames, result) = mistral_audio(vec![wav[..13].to_vec(), wav[13..].to_vec()]).await;
        assert!(frames.is_empty());
        assert_eq!(
            result,
            [Err(format!(
                "Realtime transcription requires 16kHz mono 16-bit PCM; got {detail}. Resample before streaming."
            ))]
        );
    }
}

#[tokio::test]
async fn malformed_and_unknown_events_do_not_hide_deltas_or_provider_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        for frame in [
            Message::Text("not json".into()),
            Message::Text(json!({"type":"future.event"}).to_string().into()),
            Message::Binary(
                json!({"type":"transcription.text.delta","text":"hello"})
                    .to_string()
                    .into_bytes()
                    .into(),
            ),
            Message::Text(
                json!({"type":"error","error":{"message":"fixture failure"}})
                    .to_string()
                    .into(),
            ),
        ] {
            socket.send(frame).await.unwrap();
        }
        assert!(receive(&mut socket).await.is_none());
    });
    let (tx, rx) = mpsc::unbounded_channel();
    // Keep input open: provider error must terminate the pump independently.
    assert_eq!(
        collect(open(mistral(&base, "", "test-model"), rx)).await,
        [
            Ok(Text::Delta("hello".into())),
            Err("Mistral realtime transcription error: fixture failure".into())
        ]
    );
    tokio::time::timeout(Duration::from_secs(5), tx.closed())
        .await
        .expect("audio pump must release its receiver");
    provider.await.unwrap();
}

#[tokio::test]
async fn openai_input_end_flushes_resampled_audio_without_waiting_for_server_ack() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let mut frames = vec![];
        while let Some(frame) = receive(&mut socket).await {
            frames.push(frame);
        }
        frames
    });
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(Input::Audio(vec![0; 3200])).unwrap();
    drop(tx);
    assert!(
        collect(open(openai_cloud(&base, "", "test-model", "de-DE"), rx))
            .await
            .is_empty()
    );
    let frames = provider.await.unwrap();
    assert_eq!(frames[0]["type"], "session.update");
    assert_eq!(
        frames[0]["session"]["audio"]["input"]["transcription"]["language"],
        "de"
    );
    assert_eq!(
        frames[0]["session"]["audio"]["input"]["format"]["rate"],
        24_000
    );
    assert_eq!(
        frames.len(),
        2,
        "session update then audio, no commit required"
    );
    let pcm = audio(&frames);
    // Interpolation covers source sample positions 0..=1599; it must not
    // invent a sample beyond the last source position when input ends.
    assert_eq!(pcm.len(), 4798);
    assert!(pcm.iter().all(|byte| *byte == 0));
}

#[tokio::test]
async fn openai_manual_turn_streams_before_commit_and_returns_authoritative_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let settings = receive(&mut socket).await.unwrap();
        let input = &settings["session"]["audio"]["input"];
        assert_eq!(input["turn_detection"], Value::Null);
        assert_eq!(
            input["transcription"],
            json!({ "model": "gpt-live-transcribe", "languages": ["de"] })
        );
        socket
            .send(Message::Text(
                json!({"type": "session.updated"}).to_string().into(),
            ))
            .await
            .unwrap();
        for id in ["first", "second", "dictation"] {
            let audio = receive(&mut socket).await.unwrap();
            assert_eq!(audio["type"], "input_audio_buffer.append");
            let delta = json!({
                "type": "conversation.item.input_audio_transcription.delta", "item_id": id, "delta": "draft"
            });
            socket
                .send(Message::Text(delta.to_string().into()))
                .await
                .unwrap();
            assert_eq!(
                receive(&mut socket).await.unwrap()["type"],
                "input_audio_buffer.commit"
            );
            // The final can race its acknowledgement.
            for event in [
                json!({ "type": "conversation.item.input_audio_transcription.completed", "item_id": id, "transcript": id }),
                json!({ "type": "input_audio_buffer.committed", "item_id": id }),
            ] {
                socket
                    .send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
        assert!(receive(&mut socket).await.is_none());
    });
    let (tx, rx) = mpsc::unbounded_channel();
    let mut pieces = open(openai_cloud(&base, "", "gpt-live-transcribe", "de"), rx);
    tokio::time::timeout(Duration::from_secs(5), async {
        for expected in ["first", "second"] {
            tx.send(Input::Audio(vec![0; 6400])).unwrap();
            assert_eq!(pieces.recv().await, Some(Ok(Text::Delta("draft".into()))));
            let (reply, result) = oneshot::channel();
            tx.send(Input::Commit(reply)).unwrap();
            assert_eq!(result.await.unwrap(), expected);
        }
        tx.send(Input::Audio(vec![0; 6400])).unwrap();
        assert_eq!(pieces.recv().await, Some(Ok(Text::Delta("draft".into()))));
        drop(tx);
        assert_eq!(
            pieces.recv().await,
            Some(Ok(Text::Final("dictation".into())))
        );
        assert!(pieces.recv().await.is_none());
        provider.await.unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn mistral_realtime_v3_sends_settings_and_preserves_a_selected_legacy_model() {
    let current = mistral_cloud(
        "https://api.mistral.ai",
        "",
        "voxtral-mini-transcribe-realtime-3-0",
        "de-DE",
    );
    assert_eq!(
        current.on_open.unwrap(),
        json!({
            "type": "session.update",
            "session": {"audio_format": {"encoding": "pcm_s16le", "sample_rate": 16000}, "language": "de"}
        })
    );
    assert_eq!(current.finals, [json!({"type": "input_audio.end"})]);
    let legacy = mistral_cloud(
        "https://api.mistral.ai",
        "",
        "voxtral-mini-transcribe-realtime-2602",
        "de",
    );
    assert!(
        legacy
            .url
            .ends_with("voxtral-mini-transcribe-realtime-2602")
    );
    assert!(legacy.on_open.is_none());
}

#[tokio::test]
async fn mistral_realtime_v3_waits_for_configuration_before_audio() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        for event in ["session.created", "session.updated"] {
            assert!(
                tokio::time::timeout(Duration::from_millis(40), receive(&mut socket))
                    .await
                    .is_err()
            );
            socket
                .send(Message::Text(json!({"type": event}).to_string().into()))
                .await
                .unwrap();
            if event == "session.created" {
                assert_eq!(
                    receive(&mut socket).await.unwrap()["type"],
                    "session.update"
                );
            }
        }
        assert_eq!(
            receive(&mut socket).await.unwrap()["type"],
            "input_audio.append"
        );
        assert_eq!(
            receive(&mut socket).await.unwrap()["type"],
            "input_audio.end"
        );
        socket
            .send(Message::Text(
                json!({"type": "transcription.done"}).to_string().into(),
            ))
            .await
            .unwrap();
        assert!(receive(&mut socket).await.is_none());
    });
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(Input::Audio(vec![0; 6400])).unwrap();
    drop(tx);
    assert!(
        collect(open(
            mistral_cloud(&base, "", "voxtral-mini-transcribe-realtime-3", "de"),
            rx
        ))
        .await
        .is_empty()
    );
    provider.await.unwrap();
}

#[tokio::test]
async fn clean_provider_close_terminates_an_open_audio_input() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        socket.close(None).await.unwrap();
    });
    let (tx, rx) = mpsc::unbounded_channel();
    assert!(
        collect(open(mistral(&base, "", "test-model"), rx))
            .await
            .is_empty()
    );
    tokio::time::timeout(Duration::from_secs(5), tx.closed())
        .await
        .expect("closed provider must release audio input");
    provider.await.unwrap();
}
