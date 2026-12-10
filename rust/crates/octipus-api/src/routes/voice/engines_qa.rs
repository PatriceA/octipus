//! Boundary and failure-contract tests for the dark speech adapter.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse;

struct Server {
    endpoint: Endpoint,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn server(replies: Vec<(u16, &'static str)>) -> Server {
    let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let app = axum::Router::new().fallback(move |body: Bytes| {
        let recorded = Arc::clone(&recorded);
        let replies = Arc::clone(&replies);
        async move {
            recorded.lock().unwrap().push(body.to_vec());
            let (status, body) = replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((500, "unexpected extra request"));
            (StatusCode::from_u16(status).unwrap(), body).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        endpoint: Endpoint {
            base: format!("http://{address}"),
            headers: Vec::new(),
            query: Vec::new(),
        },
        requests,
        task,
    }
}

async fn transcribe(server: &Server) -> Result<Value, String> {
    tokio::time::timeout(
        Duration::from_secs(5),
        Engine::compatible_post(
            &server.endpoint,
            "test-stt",
            Some("de-DE"),
            &[0, 1, 128, 255],
            "clip.wav",
        ),
    )
    .await
    .expect("local speech adapter timed out")
}

#[tokio::test]
async fn format_rejection_retries_once_preserving_audio_model_and_language() {
    for status in [400, 422] {
        let server = server(vec![
            (status, "response_format verbose_json unsupported"),
            (200, r#"{"text":"heard"}"#),
        ])
        .await;
        assert_eq!(transcribe(&server).await.unwrap(), json!({"text": "heard"}));
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (request, format) in requests.iter().zip(["verbose_json", "json"]) {
            let text = String::from_utf8_lossy(request);
            for (name, value) in [
                ("model", "test-stt"),
                ("language", "de"),
                ("response_format", format),
            ] {
                assert!(
                    text.contains(&format!("name=\"{name}\"\r\n\r\n{value}\r\n")),
                    "{text}"
                );
            }
            assert!(text.contains("filename=\"clip.wav\""));
            assert!(request.windows(4).any(|bytes| bytes == [0, 1, 128, 255]));
        }
    }
}

#[tokio::test]
async fn invalid_audio_and_server_errors_do_not_retry() {
    for (status, detail) in [
        (400, "invalid audio"),
        (422, "missing file"),
        (500, "verbose_json server unavailable"),
    ] {
        let server = server(vec![(status, detail)]).await;
        assert_eq!(
            transcribe(&server).await.unwrap_err(),
            format!("Transcription failed ({status}): {detail}")
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn second_format_rejection_is_terminal_and_error_detail_is_bounded() {
    let server = server(vec![
        (400, "response_format unsupported"),
        (422, "response_format still unsupported"),
    ])
    .await;
    assert_eq!(
        transcribe(&server).await.unwrap_err(),
        "Transcription failed (422): response_format still unsupported"
    );
    assert_eq!(server.requests.lock().unwrap().len(), 2);

    let detail = "x".repeat(501);
    // js_head is also used to bound server-provided failure details.
    assert_eq!(js_head(&detail, 500).len(), 500);
    assert_eq!(js_head("😀tail", 2), "😀");
    assert_eq!(js_head("😀tail", 0), "");
}

#[tokio::test]
async fn malformed_success_json_is_rejected_without_retry() {
    let server = server(vec![(200, "not json")]).await;
    assert!(transcribe(&server).await.is_err());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn query_auth_key_stays_out_of_speech_errors() {
    const KEY: &str = "sekret-query-key";
    // A server that hangs up without answering: no io cause, so the error
    // is reqwest's own text, which names the URL and with it the key.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hangup = tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut conn, &mut buf).await;
        }
    });
    let ep = Endpoint {
        base: format!("http://{address}"),
        headers: Vec::new(),
        query: vec![("key".to_owned(), KEY.to_owned())],
    };
    let err = Engine::compatible_post(&ep, "m", None, &[0], "clip.wav")
        .await
        .unwrap_err();
    hangup.abort();
    assert!(err.starts_with("The speech server at "), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[test]
fn cloud_tts_spreads_the_rows_extra_body_last() {
    let row = super::super::speech::tests::row(
        "openai",
        "tts-1",
        None,
        serde_json::json!({ "speech": { "direction": "tts", "extraBody": { "seed": 7, "voice": "nova" } } }),
    );
    let mut body =
        serde_json::json!({ "model": "tts-1", "voice": "alloy", "response_format": "mp3" });
    spread(&mut body, &extra_body(&row));
    assert_eq!(
        body,
        serde_json::json!({ "model": "tts-1", "voice": "nova", "response_format": "mp3", "seed": 7 })
    );
}

#[test]
fn wav_header_preserves_empty_and_binary_pcm_and_rejects_truncation() {
    for pcm in [&[][..], &[0, 128, 255, 127][..]] {
        let wav = pcm16k_mono_to_wav(pcm);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize,
            36 + pcm.len()
        );
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize,
            pcm.len()
        );
        assert_eq!(
            &wav[16..36],
            &[
                16, 0, 0, 0, 1, 0, 1, 0, 128, 62, 0, 0, 0, 125, 0, 0, 2, 0, 16, 0
            ]
        );
        assert_eq!(&wav[44..], pcm);
        assert!(conformant_wav(&wav));
        for length in 0..44 {
            assert!(!conformant_wav(&wav[..length]));
        }
        for offset in [0, 8, 20, 22, 24, 34] {
            let mut invalid = wav.clone();
            invalid[offset] ^= 0xff;
            assert!(!conformant_wav(&invalid), "offset {offset}");
        }
    }
}

#[test]
fn language_and_silence_markers_keep_spoken_content() {
    for (input, expected) in [
        (" DE_de ", Some("de")),
        ("eng-US", Some("eng")),
        ("a", None),
        ("abcd", None),
        ("12", None),
        ("äö", None),
        ("auto", None),
        ("", None),
    ] {
        assert_eq!(speech_language(Some(input)).as_deref(), expected, "{input}");
    }
    assert_eq!(
        strip_non_speech("[silence]hello (music) world [chapter one]"),
        " hello world [chapter one]"
    );
}

#[test]
fn benchmark_dictation_window_wav_encoding() {
    let pcm = vec![0_u8; 64_000];
    let started = Instant::now();
    for _ in 0..1_000 {
        let wav = pcm16k_mono_to_wav(std::hint::black_box(&pcm));
        assert_eq!(std::hint::black_box(wav.len()), 64_044);
    }
    eprintln!(
        "1000 two-second PCM windows encoded in {:?} (observational)",
        started.elapsed()
    );
}
