//! The pure pieces of a streamed phone call, ported one to one so the bytes
//! on the line match Node's:
//!
//! - μ-law (G.711) and the streaming resampler (src/voice/audio-codec.ts),
//! - the carrier ↔ speech conversions (src/voice/telephony/media-bridge.ts),
//! - the endpointer (src/voice/endpointer.ts),
//! - the sentence chunker (`SentenceChunker`, src/shared/speech-text.ts),
//! - the end-of-call marker filter (`EndCallFilter`, telephony/reply.ts),
//! - the carriers' media-stream wire formats (telephony/media-wire.ts).
//!
//! JavaScript's `Math.round` rounds half up; [`js_round`] keeps that, so a
//! resampled or filtered sample lands on the same integer as in Node.

use std::collections::VecDeque;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::speech_text::for_speech;

/// `Math.round(x)`: half rounds up (towards +∞), not away from zero.
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

#[allow(clippy::cast_possible_truncation)]
fn to_i16(x: f64) -> i16 {
    // Callers keep `x` inside the i16 range (interpolation, or clamped).
    x as i16
}

// ── audio-codec.ts ──────────────────────────────────────────────────────

/// `StreamingResampler`: linear interpolation that carries its read
/// position and last sample across pushes.
pub(crate) struct Resampler {
    step: f64,
    pos: f64,
    prev: i16,
}

impl Resampler {
    pub(crate) fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            step: f64::from(in_rate) / f64::from(out_rate),
            pos: 0.0,
            prev: 0,
        }
    }

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    pub(crate) fn push(&mut self, input: &[i16]) -> Vec<i16> {
        let Some(&last) = input.last() else {
            return Vec::new();
        };
        let n = input.len();
        let end = (n - 1) as f64;
        let mut p = self.pos;
        let mut out = Vec::new();
        while p <= end {
            let i0 = p.floor();
            let frac = p - i0;
            let s0 = if i0 < 0.0 {
                self.prev
            } else {
                input[i0 as usize]
            };
            let s1 = input[((i0 + 1.0) as usize).min(n - 1)];
            out.push(to_i16(js_round(
                f64::from(s0) * (1.0 - frac) + f64::from(s1) * frac,
            )));
            p += self.step;
        }
        self.pos = p - n as f64;
        self.prev = last;
        out
    }
}

const MULAW_BIAS: i32 = 0x84;
const MULAW_CLIP: i32 = 32635;

/// `muLawEncodeSample`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(crate) fn mulaw_encode(sample: i16) -> u8 {
    let mut s = i32::from(sample);
    let sign = (s >> 8) & 0x80;
    if sign != 0 {
        s = -s;
    }
    s = s.min(MULAW_CLIP) + MULAW_BIAS;
    let idx = (s >> 7) & 0xff;
    let exponent = if idx == 0 {
        0
    } else {
        (31 - idx.leading_zeros().cast_signed()).min(7)
    };
    let mantissa = (s >> (exponent + 3)) & 0x0f;
    (!(sign | (exponent << 4) | mantissa) & 0xff) as u8
}

/// `muLawDecodeSample`.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn mulaw_decode(byte: u8) -> i16 {
    let m = i32::from(!byte);
    let exponent = (m >> 4) & 0x07;
    let sample = ((((m & 0x0f) << 3) + MULAW_BIAS) << exponent) - MULAW_BIAS;
    (if m & 0x80 != 0 { -sample } else { sample }) as i16
}

// ── media-bridge.ts ─────────────────────────────────────────────────────

pub(crate) const TELEPHONY_RATE: u32 = 8000;
/// One carrier frame: 20 ms of 8 kHz μ-law.
pub(crate) const FRAME_BYTES: usize = 160;
pub(crate) const FRAME_MS: u64 = 20;
const MULAW_SILENCE: u8 = 0xff;

/// `TelephonyInboundDecoder`: μ-law frames → 16 kHz s16le PCM.
pub(crate) struct InboundDecoder(Resampler);

impl Default for InboundDecoder {
    fn default() -> Self {
        Self(Resampler::new(TELEPHONY_RATE, 16_000))
    }
}

impl InboundDecoder {
    pub(crate) fn push(&mut self, mulaw: &[u8]) -> Vec<u8> {
        let pcm: Vec<i16> = mulaw.iter().map(|&b| mulaw_decode(b)).collect();
        self.0
            .push(&pcm)
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect()
    }
}

/// One biquad of the low-pass, with its state.
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

/// `LowPass`: 4th-order Butterworth at 3.4 kHz, two biquads.
struct LowPass(Vec<Biquad>);

impl LowPass {
    fn new(sample_rate: u32) -> Self {
        let w0 = (2.0 * std::f64::consts::PI * 3400.0) / f64::from(sample_rate);
        let cos = w0.cos();
        Self(
            [0.541_196_10, 1.306_562_96]
                .into_iter()
                .map(|q| {
                    let alpha = w0.sin() / (2.0 * q);
                    let a0 = 1.0 + alpha;
                    Biquad {
                        b0: (1.0 - cos) / 2.0 / a0,
                        b1: (1.0 - cos) / a0,
                        b2: (1.0 - cos) / 2.0 / a0,
                        a1: (-2.0 * cos) / a0,
                        a2: (1.0 - alpha) / a0,
                        x1: 0.0,
                        x2: 0.0,
                        y1: 0.0,
                        y2: 0.0,
                    }
                })
                .collect(),
        )
    }

    fn run(&mut self, samples: &[i16]) -> Vec<i16> {
        samples
            .iter()
            .map(|&s| {
                let mut value = f64::from(s);
                for q in &mut self.0 {
                    let y = q.b0 * value + q.b1 * q.x1 + q.b2 * q.x2 - q.a1 * q.y1 - q.a2 * q.y2;
                    q.x2 = q.x1;
                    q.x1 = value;
                    q.y2 = q.y1;
                    q.y1 = y;
                    value = y;
                }
                to_i16(js_round(value).clamp(-32768.0, 32767.0))
            })
            .collect()
    }
}

/// `TelephonyOutboundEncoder`: the engine's PCM → whole 20 ms μ-law frames.
#[derive(Default)]
pub(crate) struct OutboundEncoder {
    resampler: Option<Resampler>,
    low_pass: Option<LowPass>,
    rate: u32,
    odd_byte: Option<u8>,
    pending: Vec<u8>,
}

impl OutboundEncoder {
    pub(crate) fn push(&mut self, pcm: &[u8], sample_rate: u32) -> Vec<Vec<u8>> {
        if sample_rate != self.rate {
            // Another engine took over mid-reply: its audio starts a new signal.
            self.rate = sample_rate;
            self.resampler = (sample_rate != TELEPHONY_RATE)
                .then(|| Resampler::new(sample_rate, TELEPHONY_RATE));
            self.low_pass = (sample_rate > TELEPHONY_RATE).then(|| LowPass::new(sample_rate));
            self.odd_byte = None;
        }
        let mut bytes: Vec<u8> = self.odd_byte.take().into_iter().collect();
        bytes.extend_from_slice(pcm);
        if bytes.len() % 2 == 1 {
            self.odd_byte = bytes.pop();
        }
        let samples: Vec<i16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        let band = match &mut self.low_pass {
            Some(lp) => lp.run(&samples),
            None => samples,
        };
        let narrow = match &mut self.resampler {
            Some(r) => r.push(&band),
            None => band,
        };
        self.pending.extend(narrow.into_iter().map(mulaw_encode));
        let whole = self.pending.len() / FRAME_BYTES * FRAME_BYTES;
        let frames = self.pending[..whole]
            .chunks(FRAME_BYTES)
            .map(<[u8]>::to_vec)
            .collect();
        self.pending.drain(..whole);
        frames
    }

    /// The samples short of a frame, padded with silence; none when there are none.
    pub(crate) fn flush(&mut self) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        let mut frame = std::mem::take(&mut self.pending);
        frame.resize(FRAME_BYTES, MULAW_SILENCE);
        Some(frame)
    }
}

/// `parseWav(wav)`: mono s16le samples and their rate.
pub(crate) fn parse_wav(wav: &[u8]) -> Result<(u32, Vec<u8>), String> {
    let u16_at = |o: usize| wav.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |o: usize| {
        wav.get(o..o + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err("Not a WAV file (no RIFF/WAVE header).".into());
    }
    let (mut format, mut channels, mut rate, mut bits) = (0u16, 0u16, 0u32, 0u16);
    let mut data: Option<&[u8]> = None;
    let mut offset = 12usize;
    while offset + 8 <= wav.len() {
        let id = &wav[offset..offset + 4];
        let declared = u32_at(offset + 4).unwrap_or(0) as usize;
        let start = offset + 8;
        // A streamed WAV leaves the size at 0 or 0xFFFFFFFF: the data runs to the end.
        let size = if id == b"data" && (declared == 0 || start + declared > wav.len()) {
            wav.len() - start
        } else {
            declared
        };
        if id == b"fmt " {
            format = u16_at(start).unwrap_or(0);
            channels = u16_at(start + 2).unwrap_or(0);
            rate = u32_at(start + 4).unwrap_or(0);
            bits = u16_at(start + 14).unwrap_or(0);
            if format == 0xfffe && size >= 26 {
                format = u16_at(start + 24).unwrap_or(0);
            }
        } else if id == b"data" {
            data = wav.get(start..start + size);
            break;
        }
        offset = start + size + size % 2;
    }
    let (Some(data), true, true) = (data, channels > 0, rate > 0) else {
        return Err("WAV file has no audio data.".into());
    };
    let width = usize::from(bits / 8);
    let frame = width * usize::from(channels);
    if frame == 0 || !matches!((format, bits), (1, 16) | (3, 32)) {
        return Err(format!(
            "Unsupported WAV encoding (format {format}, {bits}-bit); expected 16-bit PCM or 32-bit float."
        ));
    }
    let mut out = Vec::with_capacity(data.len() / frame * 2);
    for f in data.chunks_exact(frame) {
        let sum: f64 = f
            .chunks_exact(width)
            .map(|s| {
                if format == 1 {
                    f64::from(i16::from_le_bytes([s[0], s[1]]))
                } else {
                    f64::from(f32::from_le_bytes([s[0], s[1], s[2], s[3]])).clamp(-1.0, 1.0)
                        * 32767.0
                }
            })
            .sum();
        let mixed = js_round(sum / f64::from(channels)).clamp(-32768.0, 32767.0);
        out.extend_from_slice(&to_i16(mixed).to_le_bytes());
    }
    Ok((rate, out))
}

// ── endpointer.ts ───────────────────────────────────────────────────────

const EP_FRAME_BYTES: usize = 640;
const EP_FRAME_MS: f64 = 20.0;

/// `EndpointEvent`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EndpointEvent {
    SpeechStart,
    SpeechEnd(Vec<u8>),
    BargeIn,
}

/// `pcmToWav(pcm, sampleRate)`: mono s16le in a 44-byte WAV header.
pub(crate) fn pcm_to_wav(pcm: &[u8], rate: u32) -> Vec<u8> {
    let len = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&36u32.wrapping_add(len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&rate.wrapping_mul(2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// `pcmRms`.
fn pcm_rms(pcm: &[u8]) -> f64 {
    let n = pcm.len() / 2;
    if n == 0 {
        return 0.0;
    }
    let sum: f64 = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| {
            let s = f64::from(i16::from_le_bytes(*b)) / 32768.0;
            s * s
        })
        .sum();
    #[allow(clippy::cast_precision_loss)]
    (sum / n as f64).sqrt()
}

/// `Endpointer`, with the options a phone call sets (`silenceMs`,
/// `bargeIn`) and Node's defaults for the rest.
pub(crate) struct Endpointer {
    silence_ms: f64,
    barge_in: bool,
    preroll_frames: usize,
    carry: Vec<u8>,
    preroll: VecDeque<Vec<u8>>,
    utterance: Vec<Vec<u8>>,
    in_speech: bool,
    speaking: bool,
    onset: f64,
    voiced_ms: f64,
    trailing_ms: f64,
    noise: f64,
}

const MIN_SPEECH_MS: f64 = 200.0;
const SPEECH_RMS: f64 = 0.012;
const BARGE_RMS: f64 = 0.04;
const BARGE_MS: f64 = 300.0;
const MAX_UTTERANCE_MS: f64 = 60_000.0;

impl Endpointer {
    pub(crate) fn new(silence_ms: u32, barge_in: bool) -> Self {
        Self {
            silence_ms: f64::from(silence_ms),
            barge_in,
            preroll_frames: 15, // ceil(300 / 20)
            carry: Vec::new(),
            preroll: VecDeque::new(),
            utterance: Vec::new(),
            in_speech: false,
            speaking: false,
            onset: 0.0,
            voiced_ms: 0.0,
            trailing_ms: 0.0,
            noise: 0.0,
        }
    }

    pub(crate) fn set_speaking(&mut self, on: bool) {
        self.speaking = on;
        if !self.in_speech {
            self.onset = 0.0;
        }
    }

    pub(crate) const fn active(&self) -> bool {
        self.in_speech
    }

    /// `currentBytes`: how much of an utterance has been heard so far.
    pub(crate) fn current_bytes(&self) -> usize {
        if self.in_speech {
            self.utterance.len() * EP_FRAME_BYTES
        } else {
            0
        }
    }

    /// `current()`: the utterance so far.
    pub(crate) fn current(&self) -> Vec<u8> {
        self.utterance.concat()
    }

    fn reset(&mut self) {
        self.in_speech = false;
        self.utterance.clear();
        self.preroll.clear();
        self.onset = 0.0;
        self.voiced_ms = 0.0;
        self.trailing_ms = 0.0;
    }

    pub(crate) fn push(&mut self, pcm: &[u8]) -> Vec<EndpointEvent> {
        let mut events = Vec::new();
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(pcm);
        let whole = data.len() / EP_FRAME_BYTES * EP_FRAME_BYTES;
        for frame in data[..whole].chunks(EP_FRAME_BYTES) {
            self.frame(frame.to_vec(), &mut events);
        }
        self.carry = data[whole..].to_vec();
        events
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn frame(&mut self, frame: Vec<u8>, events: &mut Vec<EndpointEvent>) {
        let level = pcm_rms(&frame);
        let floor = SPEECH_RMS.max(self.noise * 3.0);
        if !self.in_speech {
            let threshold = if self.speaking {
                BARGE_RMS.max(floor)
            } else {
                floor
            };
            let loud = level >= threshold;
            if !loud && !self.speaking {
                self.noise = if self.noise == 0.0 {
                    level
                } else {
                    self.noise * 0.95 + level * 0.05
                };
            }
            self.preroll.push_back(frame);
            let onset_frames = if self.speaking {
                (BARGE_MS / EP_FRAME_MS).ceil()
            } else {
                3.0
            };
            while self.preroll.len() > self.preroll_frames + onset_frames as usize {
                self.preroll.pop_front();
            }
            if self.speaking && !self.barge_in {
                self.onset = 0.0;
                return;
            }
            self.onset = if loud {
                self.onset + 1.0
            } else {
                (self.onset - if self.speaking { 0.5 } else { 1.0 }).max(0.0)
            };
            if self.onset < onset_frames {
                return;
            }
            if self.speaking {
                events.push(EndpointEvent::BargeIn);
                self.speaking = false;
            }
            events.push(EndpointEvent::SpeechStart);
            self.in_speech = true;
            self.utterance = std::mem::take(&mut self.preroll).into();
            self.voiced_ms = js_round(self.onset) * EP_FRAME_MS;
            self.trailing_ms = 0.0;
            self.onset = 0.0;
            return;
        }
        self.utterance.push(frame);
        if level >= floor {
            self.voiced_ms += EP_FRAME_MS;
            self.trailing_ms = 0.0;
        } else {
            self.trailing_ms += EP_FRAME_MS;
        }
        let length_ms = self.utterance.len() as f64 * EP_FRAME_MS;
        if self.trailing_ms < self.silence_ms && length_ms < MAX_UTTERANCE_MS {
            return;
        }
        let frames = std::mem::take(&mut self.utterance);
        let voiced = self.voiced_ms;
        let trailing = self.trailing_ms;
        self.reset();
        if voiced < MIN_SPEECH_MS {
            return; // a click, not a turn
        }
        let drop = ((trailing - 200.0) / EP_FRAME_MS).floor().max(0.0) as usize;
        let keep = frames.len().saturating_sub(drop).max(1);
        events.push(EndpointEvent::SpeechEnd(frames[..keep].concat()));
    }
}

// ── SentenceChunker (speech-text.ts) ────────────────────────────────────

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The byte offset of UTF-16 offset `units` (a split surrogate pair rounds up).
fn byte_at(s: &str, units: usize) -> usize {
    let mut seen = 0;
    for (i, c) in s.char_indices() {
        if seen >= units {
            return i;
        }
        seen += c.len_utf16();
    }
    s.len()
}

struct ChunkPatterns {
    end: Regex,
    abbreviation: Regex,
    fence: Regex,
    sources: Regex,
}

static CHUNK: LazyLock<Option<ChunkPatterns>> = LazyLock::new(|| {
    Some(ChunkPatterns {
        end: Regex::new(r#"([.!?…]+["')\]]*)(\s+)|(\n+)"#).ok()?,
        abbreviation: Regex::new(
            r"(?:^|[\s(])(?:[0-9]+|[A-Za-z]|[A-Za-z]\.[A-Za-z]|Dr|Mr|Mrs|Ms|Prof|St|vs|etc|bzw|ca|Nr|z\.B|d\.h)\.$",
        )
        .ok()?,
        fence: Regex::new(r"^ {0,3}(`{3,}|~{3,})").ok()?,
        sources: Regex::new(r"(?i)^[ \t]*[#>*_\-]*[ \t]*(?:sources?|quellen?)[ \t]*[*_]*[ \t]*(?::|$)")
            .ok()?,
    })
});

/// `cutPoint(text, min, max, lineComplete)`, as a byte offset.
fn cut_point(text: &str, min: usize, max: usize, line_complete: bool) -> usize {
    let Some(p) = CHUNK.as_ref() else { return 0 };
    for m in p.end.captures_iter(text) {
        let Some(whole) = m.get(0) else { continue };
        let at = whole.end();
        let breaks = whole.as_str().contains('\n');
        if at >= text.len() && !breaks && !line_complete {
            break;
        }
        if let Some(g1) = m.get(1)
            && !breaks
            && p.abbreviation.is_match(&text[..g1.end()])
        {
            continue;
        }
        if utf16_len(&for_speech(&text[..at])) >= min {
            return at;
        }
    }
    if utf16_len(text) > max {
        let window = &text[..byte_at(text, max)];
        let unit = |b: Option<usize>| b.map(|b| utf16_len(&window[..b]));
        let clause = [", ", "; ", " – ", " — "]
            .into_iter()
            .filter_map(|s| unit(window.rfind(s)))
            .max();
        if let Some(c) = clause
            && c * 2 > max
        {
            return byte_at(text, c + 2);
        }
        return match unit(window.rfind(' ')) {
            Some(space) if space > 0 => byte_at(text, space + 1),
            _ => window.len(),
        };
    }
    0
}

/// `SentenceChunker`: a reply cut into speakable pieces while it streams.
#[derive(Default)]
pub(crate) struct SentenceChunker {
    buffer: String,
    fence: Option<String>,
    line: String,
    done: bool,
    emitted: usize,
}

const FIRST_MIN: usize = 8;
const MIN: usize = 24;
const MAX: usize = 320;

impl SentenceChunker {
    pub(crate) fn push(&mut self, delta: &str) -> Vec<String> {
        if self.done {
            return vec![];
        }
        for c in delta.chars() {
            self.line.push(c);
            if c != '\n' {
                continue;
            }
            let line = std::mem::take(&mut self.line);
            self.take_line(&line);
            if self.done {
                return self.drain(true, "");
            }
        }
        let pending = if self.fence.is_some() {
            String::new()
        } else {
            self.line.clone()
        };
        self.drain(false, &pending)
    }

    pub(crate) fn flush(&mut self) -> Vec<String> {
        if self.done {
            return vec![];
        }
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.take_line(&line);
        }
        self.done = true;
        self.drain(true, "")
    }

    fn take_line(&mut self, line: &str) {
        let Some(p) = CHUNK.as_ref() else { return };
        let fence = p
            .fence
            .captures(line)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_owned());
        if let Some(open) = &self.fence {
            if let Some(f) = fence
                && f.chars().next() == open.chars().next()
                && f.len() >= open.len()
                && line
                    .trim()
                    .get(f.len()..)
                    .is_none_or(|r| r.trim().is_empty())
            {
                self.fence = None;
            }
            return;
        }
        if fence.is_some() {
            self.fence = fence;
            return;
        }
        if p.sources.is_match(line.trim_end()) {
            self.done = true;
            return;
        }
        self.buffer.push_str(line);
    }

    fn drain(&mut self, all: bool, pending: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut text = format!("{}{pending}", self.buffer);
        loop {
            let min = if self.emitted == 0 { FIRST_MIN } else { MIN };
            let cut = if all {
                text.len()
            } else {
                cut_point(&text, min, MAX, pending.is_empty())
            };
            if cut == 0 {
                break;
            }
            let piece = for_speech(&text[..cut]);
            let taken = cut.saturating_sub(self.buffer.len());
            self.buffer = self.buffer.get(cut..).unwrap_or_default().to_owned();
            if taken > 0 {
                self.line = self.line.get(taken..).unwrap_or_default().to_owned();
            }
            text = text[cut..].to_owned();
            if !piece.is_empty() {
                out.push(piece);
                self.emitted += 1;
            }
            if all {
                break;
            }
        }
        out
    }
}

/// `sentencesOf(text)` (session.ts).
pub(crate) fn sentences_of(text: &str) -> Vec<String> {
    let mut c = SentenceChunker::default();
    let mut out = c.push(text);
    out.extend(c.flush());
    out
}

/// `unspoken(final, streamedText)` (session.ts): what of the final answer
/// the stream did not say, as sentences.
pub(crate) fn unspoken(final_text: &str, streamed: &str) -> Vec<String> {
    static NON_WORD: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").ok());
    let want = sentences_of(final_text);
    if streamed.trim().is_empty() {
        return want;
    }
    let norm = |t: &str| {
        let lower = t.to_lowercase();
        NON_WORD
            .as_ref()
            .map_or(lower.clone(), |r| r.replace_all(&lower, " ").into_owned())
            .trim()
            .to_owned()
    };
    let said = norm(&sentences_of(streamed).join(" "));
    let whole = norm(&want.join(" "));
    if whole.is_empty() || whole == said || said.starts_with(&whole) {
        return vec![];
    }
    want.iter()
        .position(|s| !said.contains(&norm(s)))
        .map_or_else(Vec::new, |i| want[i..].to_vec())
}

// ── EndCallFilter (reply.ts) ────────────────────────────────────────────

pub(crate) const END_CALL_MARKER: &str = "[END_CALL]";

/// `EndCallFilter`: the marker taken out of streamed text, even split over deltas.
#[derive(Default)]
pub(crate) struct EndCallFilter {
    held: String,
    pub(crate) end_call: bool,
}

impl EndCallFilter {
    pub(crate) fn push(&mut self, delta: &str) -> String {
        let mut text = std::mem::take(&mut self.held) + delta;
        while text.contains(END_CALL_MARKER) {
            self.end_call = true;
            text = text.replacen(END_CALL_MARKER, "", 1);
        }
        for len in (1..END_CALL_MARKER.len().min(text.len() + 1)).rev() {
            if let Some(tail) = text.get(text.len() - len..)
                && END_CALL_MARKER.starts_with(tail)
            {
                tail.clone_into(&mut self.held);
                text.truncate(text.len() - len);
                return text;
            }
        }
        text
    }

    pub(crate) fn flush(&mut self) -> String {
        std::mem::take(&mut self.held)
    }
}

// ── media-wire.ts ───────────────────────────────────────────────────────

/// `MediaStreamEvent`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WireEvent {
    Start { call_id: String, stream_id: String },
    Media(String),
    Mark(String),
    Stop,
    Error(String),
    Other,
}

/// A carrier's media-stream wire format (`mediaWireFor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wire {
    Twilio,
    Telnyx,
    Plivo,
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn part<'a>(v: &'a Value, key: &str) -> &'a Value {
    static EMPTY: Value = Value::Null;
    v.get(key).filter(|p| p.is_object()).unwrap_or(&EMPTY)
}

/// `callerMedia(frame)`: caller audio only.
fn caller_media(frame: &Value) -> WireEvent {
    let media = part(frame, "media");
    let track = text(media, "track");
    let payload = text(media, "payload");
    if payload.is_empty() || (!track.is_empty() && track != "inbound") {
        return WireEvent::Other;
    }
    WireEvent::Media(payload.to_owned())
}

fn or<'a>(a: &'a str, b: &'a str) -> &'a str {
    if a.is_empty() { b } else { a }
}

impl Wire {
    pub(crate) fn for_provider(provider: &str) -> Option<Self> {
        match provider {
            "twilio" => Some(Self::Twilio),
            "telnyx" => Some(Self::Telnyx),
            "plivo" => Some(Self::Plivo),
            _ => None,
        }
    }

    pub(crate) fn read(self, frame: &Value) -> WireEvent {
        if !frame.is_object() {
            return WireEvent::Other;
        }
        let event = frame
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match (self, event) {
            (Self::Twilio, "start") => {
                let s = part(frame, "start");
                WireEvent::Start {
                    call_id: text(s, "callSid").to_owned(),
                    stream_id: or(text(s, "streamSid"), text(frame, "streamSid")).to_owned(),
                }
            }
            (Self::Telnyx, "start") => WireEvent::Start {
                call_id: text(part(frame, "start"), "call_control_id").to_owned(),
                stream_id: text(frame, "stream_id").to_owned(),
            },
            (Self::Plivo, "start") => {
                let s = part(frame, "start");
                WireEvent::Start {
                    call_id: text(s, "callId").to_owned(),
                    stream_id: or(text(s, "streamId"), text(frame, "streamId")).to_owned(),
                }
            }
            (_, "media") => caller_media(frame),
            (Self::Twilio | Self::Telnyx, "mark") => {
                WireEvent::Mark(text(part(frame, "mark"), "name").to_owned())
            }
            (Self::Plivo, "playedStream") => WireEvent::Mark(text(frame, "name").to_owned()),
            (_, "stop") => WireEvent::Stop,
            (Self::Telnyx, "error") => {
                let p = part(frame, "payload");
                WireEvent::Error(
                    format!("{} {}", or(text(p, "title"), "error"), text(p, "detail"))
                        .trim()
                        .to_owned(),
                )
            }
            _ => WireEvent::Other,
        }
    }

    pub(crate) fn audio(self, stream_id: &str, payload: &str) -> Value {
        match self {
            Self::Twilio => {
                json!({ "event": "media", "streamSid": stream_id, "media": { "payload": payload } })
            }
            Self::Telnyx => json!({ "event": "media", "media": { "payload": payload } }),
            Self::Plivo => json!({
                "event": "playAudio",
                "media": { "contentType": "audio/x-mulaw", "sampleRate": 8000, "payload": payload },
            }),
        }
    }

    pub(crate) fn clear(self, stream_id: &str) -> Value {
        match self {
            Self::Twilio => json!({ "event": "clear", "streamSid": stream_id }),
            Self::Telnyx => json!({ "event": "clear" }),
            Self::Plivo => json!({ "event": "clearAudio", "streamId": stream_id }),
        }
    }

    pub(crate) fn mark(self, stream_id: &str, name: &str) -> Value {
        match self {
            Self::Twilio => {
                json!({ "event": "mark", "streamSid": stream_id, "mark": { "name": name } })
            }
            Self::Telnyx => json!({ "event": "mark", "mark": { "name": name } }),
            Self::Plivo => json!({ "event": "checkpoint", "streamId": stream_id, "name": name }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mulaw_round_trips_and_matches_g711_reference_points() {
        assert_eq!(mulaw_encode(0), 0xff);
        assert_eq!(mulaw_decode(0xff), 0);
        assert_eq!(mulaw_encode(-32768), 0x00);
        assert_eq!(mulaw_decode(0x00), -32124);
        for b in 0..=255u8 {
            // 0x7f and 0xff both decode to 0, which encodes as 0xff.
            if b != 0x7f {
                assert_eq!(mulaw_encode(mulaw_decode(b)), b, "{b:#x}");
            }
        }
    }

    #[test]
    fn resampler_is_identical_across_push_boundaries() {
        let signal: Vec<i16> = (0..500)
            .map(|i: i32| i16::try_from((i * 37) % 2000 - 1000).unwrap())
            .collect();
        let whole = Resampler::new(24_000, 8000).push(&signal);
        let mut r = Resampler::new(24_000, 8000);
        let parts: Vec<i16> = signal.chunks(37).flat_map(|c| r.push(c)).collect();
        assert_eq!(whole, parts);
    }

    #[test]
    fn chunker_cuts_sentences_and_skips_code_and_sources() {
        let mut c = SentenceChunker::default();
        let mut out = c.push("Hello there. This is ");
        out.extend(c.push("the second sentence, e.g. this one. "));
        out.extend(c.push("\n```\ncode()\n```\nAfter code.\nSources: x"));
        out.extend(c.flush());
        assert_eq!(
            out,
            [
                "Hello there.",
                "This is the second sentence, e.g. this one.",
                "After code."
            ]
        );
    }

    #[test]
    fn end_call_filter_holds_a_split_marker() {
        let mut f = EndCallFilter::default();
        assert_eq!(f.push("Bye! [END"), "Bye! ");
        assert_eq!(f.push("_CALL]"), "");
        assert!(f.end_call);
        let mut g = EndCallFilter::default();
        assert_eq!(g.push("a [E"), "a ");
        assert_eq!(g.flush(), "[E");
        assert!(!g.end_call);
    }

    #[test]
    fn endpointer_hears_a_turn_and_a_barge_in() {
        let tone = |n: usize, amp: i16| -> Vec<u8> {
            (0..n)
                .flat_map(|i| (if i % 2 == 0 { amp } else { -amp }).to_le_bytes())
                .collect()
        };
        let mut e = Endpointer::new(700, true);
        let mut events = e.push(&tone(16_000, 0));
        events.extend(e.push(&tone(16_000, 3000)));
        events.extend(e.push(&tone(16_000, 0)));
        assert_eq!(events.len(), 2, "{:?}", events.len());
        assert_eq!(events[0], EndpointEvent::SpeechStart);
        assert!(matches!(&events[1], EndpointEvent::SpeechEnd(pcm) if pcm.len() > 32_000));
        e.set_speaking(true);
        let events = e.push(&tone(16_000, 6000));
        assert_eq!(
            events[..2],
            [EndpointEvent::BargeIn, EndpointEvent::SpeechStart]
        );
    }
}
