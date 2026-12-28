//! What a model or its provider answers, and pictures.

use octipus_hostile::{bytes, changed_json, check, text};
use serde_json::json;

use crate::wire::{Decoder, Dialect};
use crate::{Request, args, js, leak, media};

#[test]
fn stream_events() {
    let samples = vec![
        json!({"model": "m", "choices": [{"index": 0, "delta": {"content": "<think>a", "tool_calls": [
            {"index": 0, "id": "c", "function": {"name": "n", "arguments": "{"}}]}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 1}}}),
        json!({"type": "message_start", "message": {"id": "m", "usage": {"input_tokens": 3}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t", "name": "n"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 4}}),
        json!({"candidates": [{"content": {"parts": [{"text": "a"}, {"functionCall": {"name": "n", "args": {}}}]},
            "finishReason": "STOP"}], "usageMetadata": {"promptTokenCount": 1}}),
        json!({"model": "m", "message": {"content": "a", "thinking": "b", "tool_calls": [
            {"function": {"name": "n", "arguments": {"a": 1}}}]}, "done": true, "eval_count": 5}),
    ];
    let event = || changed_json(samples.clone());
    check([event(), event(), event(), event()], |events| {
        for dialect in [
            Dialect::OpenAi,
            Dialect::Anthropic,
            Dialect::Gemini,
            Dialect::Ollama,
        ] {
            let mut decoder = Decoder::new(dialect, "p", &Request::default());
            for event in &events {
                let _ = decoder.event(&event.to_string(), "p");
            }
            let _ = decoder.finish();
        }
    });
}

#[test]
fn answers() {
    let pieces = [
        "{",
        "}",
        "[",
        "]",
        "\"",
        "\\",
        ":",
        ",",
        "{\"thinking\":",
        "<think>",
        "</think>",
        "```json",
        "<｜DSML｜function_calls>",
        "</｜DSML｜function_calls>",
        "<｜DSML｜invoke name=\"a\">",
        "<｜DSML｜parameter name=\"a\" string=\"true\">",
    ];
    check(
        text(&pieces, &["{\"thinking\": \"a\"}{\"a\": [1, \"b\"]}"]),
        |t| {
            let _ = args::parse_tool_call_arguments(&t, "t", "p");
            let _ = leak::strip_json_thinking_leak(&t);
            let _ = leak::parse_dsml_tool_calls(&t);
            let _ = js::parse_int(&t);
        },
    );
}

#[test]
fn dates() {
    let pieces = [
        "2026-12-28",
        "T",
        "Z",
        ":",
        "+01:00",
        "99999",
        "Mon, ",
        "Dec ",
        "GMT",
        "(",
        ")",
        "-",
    ];
    let samples = [
        "2026-12-28T10:11:12.345Z",
        "Mon, 28 Dec 2026 10:11:12 +0100",
        "12/28/2026 1:02 PM",
    ];
    check(text(&pieces, &samples), |t| {
        let _ = js::date::parse(&t);
        let _ = js::date::parse_naive_utc(&t);
    });
}

#[test]
fn pictures() {
    let picture = image::DynamicImage::new_rgba8(3, 2);
    let samples = [
        image::ImageFormat::Png,
        image::ImageFormat::Jpeg,
        image::ImageFormat::Gif,
        image::ImageFormat::WebP,
    ]
    .into_iter()
    .filter_map(|format| {
        let mut out = std::io::Cursor::new(Vec::new());
        let made = image::DynamicImage::from(picture.to_rgb8()).write_to(&mut out, format);
        made.ok().map(|()| out.into_inner())
    })
    .collect();
    let folder = tempfile::tempdir().unwrap();
    check(bytes(samples), |b| {
        let _ = media::normalize_image_bytes(&b, &folder.path().to_string_lossy());
    });
}
