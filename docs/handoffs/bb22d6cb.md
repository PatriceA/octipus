# 3j-3b-7 Dark voice pipeline + telephony (bb22d6cb)

Status: partial close. Two criteria are met. Criterion 1 (voice conformance) holds up to one difference that is not caused by this item: the database table `capabilities`. That difference shows up the same way when Node answers alone, so it predates this item (see "Conformance"). The speech engines, the live voice session, the installers, the phone reply and the media bridge are cut to the new item `59173bd0` (3j-3b-7b), which is inserted before the flip `c9764a53`. The coordinator must add `59173bd0` to the `dependsOn` of `c9764a53`; a stage cannot edit that field.

## What is served natively when `OCTIPUS_RUST_DARK_GROUPS` names `voice`

`native-routes.json`, `src/` and upstream are unchanged. Unset, everything stays proxied to Node.

- **All 19 `/api/voice/*` operations** (`routes/voice/mod.rs`, `api_routes()`) run through `pipeline::node_pipeline`, which applies auth, the `voice` module guard, audit rows and the public-path rule for `/api/voice/webhook/`. Each handler checks the request body by hand against the Elysia schema of `src/api/routes/voice.ts`. String lengths are counted in UTF‑16 units, numbers are checked against their ranges, literal unions and `SPEECH_SETTINGS` are checked too. An invalid body answers 422 before the admin check answers 403, which is the order Node uses.
- **Profiles** (`profiles.rs`): list, save, delete, set the active profile and serve the clip. The reference clip is normalised with ffmpeg; without ffmpeg a WAV file is kept as it is. Members get the same redacted view as in Node.
- **Speech engine rows and lane bindings** (`speech.rs`): candidate selection, pick and status per direction, the engine overview with its catalogue and `host.{ffmpeg,uv}` from PATH, `engines/use`, `engines/server`, `PATCH`/`DELETE engines/{name}`. Every write clears Node's model cache through `ModelRegistry::invalidate_node_cache`, which is now `pub`.
- **Telephony** (`telephony.rs`):
  - Twilio and Plivo v3 HMAC signatures, Telnyx Ed25519 signatures (raw or SPKI key, 300‑second window), and the Plivo nonce replay guard.
  - Parsers for all three carriers.
  - The call flow: inbound policy, allowlist, greeting followed by listen or stream, the unknown-call hang-up, status updates.
  - Twilio and Plivo XML answers, Telnyx Call Control commands.
  - The call list, one-call stream tokens, the call-assistant caller lookup, and credentials read from the vault (system vault first, then the first real admin's).
- **Sockets**: `/voice` and `/voice/media/{provider}`. Token checks close with 4001. The conversation and dictation refusals send an `error` frame and close with 4002. The media socket closes with 4001 when its token is missing or invalid. A request that is not a WebSocket upgrade still goes to Node.
- **`for_speech`** (`speech_text.rs`): a port of `src/shared/speech-text.ts`, including the inline-UI fences. I checked its output against Node's `forSpeech` on 7 inputs; all are identical.

## Deviations (marked `ponytail:` in the code)

- A request that reaches a bound engine does not get an engine result: transcribe and speak, `/voice` once an engine was picked, and a redeemed media stream. Each answers `speech::NOT_PORTED` and points to 3j-3b-7b. `engines/install` answers with a job that has already failed, carrying the same message.
- `/voices` lists the voices configured on the engine row; it does not ask the engine (`getVoices`).
- The speech turn of a phone call always says the "trouble" line, because the phone reply is not ported. That is the same line Node says when its reply throws.
- `/webhook/audio/{id}` always answers 404. This process stores no call audio.
- A session id that is not a uuid is treated as "session not found". In Node, the same id makes the database lookup throw.

## Gate record

HEAD before the commit: `f90ddf55` plus the working-tree changes listed below. All commands ran from `rust/` unless marked otherwise.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `gate-run.sh start -- cargo nextest run -p octipus-api -p octipus-models --no-fail-fast`, run `20261209T104957Z-2702930-3301` | 0 | `689 tests run: 689 passed, 5 skipped`; cleanup ok |
| `cargo nextest run -p octipus-api --lib voice` | 0 | 14 passed, including the three telephony parity tests |
| Control: `CONFORMANCE_TARGET=node CONFORMANCE_ONLY=voice-recording npm run compare` (conformance/), run `20261209T104715Z-2691432-9294` | 1 | only `$.db.capabilities.sha` (`8fd2d953…` → `594d3607…`) |
| Dark run 1: `CONFORMANCE_TARGET=rust CONFORMANCE_ONLY=voice-recording CONFORMANCE_START_CMD="OCTIPUS_RUST_DARK_GROUPS=voice,gateway …/conformance/scripts/start-rust-front.sh" npm run compare`, run `20261209T104812Z-2694637-13614` | 1 | only `$.db.capabilities.sha`, with the same value as the Node control; 75 voice requests `route_kind="native"`; all tests ✓ |
| Dark run 2: the same command, run `20261209T104848Z-2696692-14614` | 1 | identical to run 1 |

In the dark runs, 5–6 requests are counted as proxied with status 502. They are the readiness polls the front answers before Node has finished booting (`upstream request failed … Connection refused`). They are not voice requests.

## Telephony parity (criterion 2)

- `rust/crates/octipus-api/tests/voice_telephony_record.ts` runs Node's real `src/voice/telephony` code and writes `tests/voice_telephony_fixture.json`. The fixture has three parts:
  - 18 signature cases: valid, tampered, other URL, wrong token, missing header, replayed nonce, one valid signature among several, signed GET parameters, stale and edge-of-window timestamps, raw and SPKI keys, bad key, no key;
  - 30 parse cases across the three carriers;
  - 12 Twilio and Plivo call flows, with the XML Node answers at each step.
- The unit tests `webhook_signatures_match_node`, `webhook_parsing_matches_node` and `call_flow_replies_match_node` in `telephony.rs` replay every case and pass. To re-record from the repository root: `TSX_TSCONFIG_PATH=tsconfig.json node_modules/.bin/tsx --import ./scripts/md-loader.mjs rust/crates/octipus-api/tests/voice_telephony_record.ts`.

## Files

- New: `rust/crates/octipus-api/src/routes/voice/{mod,speech,speech_text,profiles,telephony}.rs`, `tests/voice_telephony_record.ts`, `tests/voice_telephony_fixture.json`.
- Changed, additive only:
  - `src/lib.rs`: a `voice` block in `dark_api_routes` and the two sockets in `router()`;
  - `src/routes/mod.rs`: `mod voice`;
  - `Cargo.toml`: `base64`, `hmac`, `sha1`, `ring` (all already in the lock file through octipus-security) and `uuid`;
  - `octipus-models/src/registry.rs`: `invalidate_node_cache` made `pub`.

## Known-issue candidates

- `conformance/baseline/47-voice-recording.json`: at HEAD, `$.db.capabilities.sha` no longer matches the baseline, even when Node answers alone (`8fd2d9533402e326` → `594d3607968c7adb`; the row count is still 42). An upstream change after `f521484c` changed the seeded capability rows. Re-recording the baseline needs an item whose `touches` declare `conformance-baseline`.

## Parked follow-ups

- `conformance/src/run.ts`: the backend's environment is fixed, so a dark compare needs a `CONFORMANCE_START_CMD` wrapper. A `CONFORMANCE_DARK_GROUPS` passthrough would remove that (855d5b64 parked the same idea).
- `rust/crates/octipus-api/tests/`: there is no Docker-Postgres integration test for the dark voice routes. The conformance compare covers all 80 recorded exchanges.
- `routes/voice/telephony.rs`: no Telnyx call-flow fixture, because Telnyx flows need a fake Call Control API. The test hook `OCTIPUS_TELNYX_API_BASE` exists; the fixture belongs to 3j-3b-7b.
- The Node capability cache (`notifyCapabilitiesChanged`) is not told about Rust engine writes. It is in-process only; the item that ports it should cover voice too.
