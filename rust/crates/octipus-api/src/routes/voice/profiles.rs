//! Voice profiles (src/voice/profiles.ts): named ways of speaking in the
//! `voice.profiles` setting, the active one in `voice.profile`, reference
//! clips as WAV files under `OCTIPUS_VOICES_DIR` (`~/.octipus/voices`).

use std::path::PathBuf;

use serde_json::{Map, Value};

use super::super::settings::Ctx;
use crate::pipeline::Failure;

const MAX_CLIP_BYTES: usize = 10 * 1024 * 1024;
const MAX_CLIP_SECONDS: u32 = 20;
const CLIP_RATE: u32 = 24_000;

/// A stored profile, keys in Node's insertion order.
pub(crate) type Profile = Map<String, Value>;

pub(crate) fn voices_dir() -> PathBuf {
    std::env::var_os("OCTIPUS_VOICES_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(
            || {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .join(".octipus/voices")
            },
            PathBuf::from,
        )
}

/// `NAME`: `^[\p{L}\p{N}][\p{L}\p{N} ._-]{0,59}$`.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let n = name.chars().count();
    chars.next().is_some_and(char::is_alphanumeric)
        && n <= 60
        && chars.all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
}

/// `CLIP_FILE`: a generated uuid file name, never a path from a request.
fn clip_file(name: &str) -> bool {
    let Some((stem, ext)) = name.split_once('.') else {
        return false;
    };
    stem.len() == 36
        && stem
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase() || b == b'-')
        && (2..=5).contains(&ext.len())
        && ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn as_profiles(v: &Value) -> Vec<Profile> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|p| p.get("name").is_some_and(Value::is_string))
        .cloned()
        .collect()
}

fn name_of(p: &Profile) -> &str {
    p.get("name").and_then(Value::as_str).unwrap_or_default()
}

pub(crate) async fn list(ctx: &Ctx<'_>) -> Result<Vec<Profile>, Failure> {
    Ok(as_profiles(&ctx.get("voice.profiles").await?))
}

pub(crate) async fn get(ctx: &Ctx<'_>, name: &str) -> Result<Option<Profile>, Failure> {
    let wanted = name.trim().to_lowercase();
    Ok(list(ctx)
        .await?
        .into_iter()
        .find(|p| name_of(p).to_lowercase() == wanted))
}

pub(crate) async fn active_name(ctx: &Ctx<'_>) -> Result<String, Failure> {
    Ok(ctx
        .get("voice.profile")
        .await?
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// `setActiveVoiceProfile(name, userId)`; `Ok(Err(text))`: what it throws.
pub(crate) async fn set_active(
    ctx: &Ctx<'_>,
    name: &str,
    user: &str,
) -> Result<Result<(), String>, Failure> {
    if !name.is_empty() && get(ctx, name).await?.is_none() {
        return Ok(Err(format!("No voice profile named \"{name}\".")));
    }
    let set = ctx.set("voice.profile", name.into(), user).await?;
    ctx.settle().await;
    Ok(set)
}

fn is_wav(data: &[u8]) -> bool {
    data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE"
}

/// `audioExtensionFor(mimeType, 'bin')`.
fn audio_extension(mime: &str) -> String {
    let sub = mime
        .split('/')
        .nth(1)
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let sub = sub.strip_prefix("x-").unwrap_or(&sub);
    if sub.starts_with("vnd.wave") {
        return "wav".into();
    }
    let known = match sub {
        "mpeg" | "mp3" | "mpga" => "mp3",
        "mp4" | "m4a" => "m4a",
        "aac" => "aac",
        "wav" | "wave" => "wav",
        "ogg" => "ogg",
        "opus" => "opus",
        "webm" => "webm",
        "flac" => "flac",
        "amr" => "amr",
        "3gpp" => "3gp",
        s if (2..=5).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) =>
        {
            s
        }
        _ => "bin",
    };
    known.to_owned()
}

/// Demuxers of real audio/video containers (`MEDIA_DEMUXERS`, src/voice/ffmpeg.ts).
pub(crate) const MEDIA_DEMUXERS: &str = "wav,mp3,ogg,flac,aac,amr,matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,avi,asf,caf,aiff,au,w64,mpegts,mpeg,flv";

/// `safeInput`: ffmpeg reads `path` and nothing else. The demuxer whitelist
/// keeps a `.wav` that is really an HLS playlist from opening other files;
/// the protocol whitelist keeps ffmpeg on the local file. `path` is absolute
/// (temp dir), so it is never read as an option.
pub(crate) fn safe_input(path: &std::path::Path) -> [&std::ffi::OsStr; 6] {
    [
        "-protocol_whitelist".as_ref(),
        "file".as_ref(),
        "-format_whitelist".as_ref(),
        MEDIA_DEMUXERS.as_ref(),
        "-i".as_ref(),
        path.as_os_str(),
    ]
}

/// `normalizeClip`: mono 16-bit WAV, at most 20 s, through ffmpeg; without
/// ffmpeg a WAV is taken as it is.
// ponytail: Node downmixes and cuts a WAV itself when ffmpeg is missing
// (wav.ts); here it is stored as uploaded. Port wav.ts with the engines.
async fn normalize_clip(data: &[u8], mime: &str) -> Result<Vec<u8>, String> {
    if octipus_tools::shell::exec::which("ffmpeg").is_none() {
        if !is_wav(data) {
            return Err(format!(
                "A reference clip is converted to WAV with ffmpeg, which is not installed on the server. Install ffmpeg, or upload a WAV file (this one is {}).",
                mime.split(';').next().unwrap_or_default()
            ));
        }
        return Ok(data.to_vec());
    }
    let dir = std::env::temp_dir().join(format!("octipus-clip-{}", uuid::Uuid::new_v4()));
    let fail = |e: &dyn std::fmt::Display| {
        format!("The reference clip could not be converted to WAV: {e}")
    };
    let run = async {
        tokio::fs::DirBuilder::new()
            .mode(0o700) // owner-only: the clip is user audio
            .create(&dir)
            .await
            .map_err(|e| fail(&e))?;
        let source = dir.join(format!("in.{}", audio_extension(mime)));
        let out = dir.join("clip.wav");
        tokio::fs::write(&source, data)
            .await
            .map_err(|e| fail(&e))?;
        let status = tokio::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .args(safe_input(&source))
            .args([
                "-t",
                &MAX_CLIP_SECONDS.to_string(),
                "-map_metadata",
                "-1",
                "-ac",
                "1",
                "-ar",
                &CLIP_RATE.to_string(),
                "-c:a",
                "pcm_s16le",
                "-f",
                "wav",
            ])
            .arg(&out)
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(std::time::Duration::from_mins(1), status)
            .await
            .map_err(|_| fail(&"ffmpeg timed out"))?
            .map_err(|e| fail(&e))?;
        if !output.status.success() {
            return Err(fail(&String::from_utf8_lossy(&output.stderr).trim()));
        }
        tokio::fs::read(&out).await.map_err(|e| fail(&e))
    };
    let res = run.await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    res
}

/// A profile save's input, as the route parsed it.
pub(crate) struct Input {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) voice: Option<String>,
    pub(crate) instructions: Option<String>,
    pub(crate) ref_text: Option<String>,
    pub(crate) speed: Option<Value>,
    pub(crate) model: Option<String>,
    /// `None`: keep; `Some(None)`: remove; `Some(Some((data, mime)))`: new.
    /// Absent (keep), `null` (remove) or a new clip, as the JSON body says.
    #[expect(clippy::option_option, reason = "the body's absent / null / set")]
    pub(crate) clip: Option<Option<(Vec<u8>, String)>>,
}

/// `text(v, max)`: trimmed, cut, `None` when empty.
fn text(v: Option<&String>, max: usize) -> Option<Value> {
    let t = v?.trim();
    (!t.is_empty()).then(|| Value::from(t.chars().take(max).collect::<String>()))
}

/// `saveVoiceProfile(input, userId)`; `Ok(Err(text))`: what it throws.
#[allow(clippy::too_many_lines)] // one step per check in profiles.ts saveVoiceProfile
pub(crate) async fn save(
    ctx: &Ctx<'_>,
    input: Input,
    user: &str,
) -> Result<Result<Profile, String>, Failure> {
    let name = input.name.trim().to_owned();
    if !valid_name(&name) {
        return Ok(Err(
            "A voice profile name is 1–60 letters, digits, spaces, dots, dashes or underscores."
                .into(),
        ));
    }
    if let Some(s) = &input.speed
        && !s
            .as_f64()
            .is_some_and(|s| s.is_finite() && (0.5..=2.0).contains(&s))
    {
        return Ok(Err("Speed is between 0.5 and 2.".into()));
    }
    if let Some(Some((data, mime))) = &input.clip {
        if !mime.starts_with("audio/") {
            return Ok(Err("A reference clip must be an audio file.".into()));
        }
        if data.is_empty() || data.len() > MAX_CLIP_BYTES {
            return Ok(Err(
                "A reference clip is at most 10 MB (5–30 seconds of clear speech is enough)."
                    .into(),
            ));
        }
    }
    let previous = get(ctx, &name).await?;
    let prev_clip = previous
        .as_ref()
        .and_then(|p| p.get("refAudio"))
        .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
        .cloned();
    let keeps_clip = input.clip.is_none() && prev_clip.is_some();
    let new_clip = matches!(input.clip, Some(Some(_)));
    let has_voice = text(input.voice.as_ref(), 200).is_some();
    let has_instructions = text(input.instructions.as_ref(), 1000).is_some();
    if !has_voice && !has_instructions && !keeps_clip && !new_clip {
        return Ok(Err(
            "A voice profile needs a voice, a description or a reference clip.".into(),
        ));
    }

    let mut written: Option<PathBuf> = None;
    let mut clip_keys = keeps_clip.then(|| {
        (
            prev_clip.clone(),
            previous
                .as_ref()
                .and_then(|p| p.get("refAudioType"))
                .filter(|v| !v.is_null())
                .cloned(),
        )
    });
    if let Some(Some((data, mime))) = &input.clip {
        let wav = match normalize_clip(data, mime).await {
            Ok(w) => w,
            Err(e) => return Ok(Err(e)),
        };
        let dir = voices_dir();
        let file = format!("{}.wav", uuid::Uuid::new_v4());
        let path = dir.join(&file);
        let stored = async {
            tokio::fs::create_dir_all(&dir).await?;
            tokio::fs::write(&path, wav).await?;
            set_private(&path).await
        };
        stored
            .await
            .map_err(|e| Failure::internal(format!("voice clip not stored: {e}")))?;
        written = Some(path);
        clip_keys = Some((Some(file.into()), Some("audio/wav".into())));
    }
    // Node's key order: the object literal's, unset keys dropped.
    let (ref_audio, ref_audio_type) = clip_keys.unwrap_or((None, None));
    let mut profile = Profile::new();
    for (k, v) in [
        ("name", Some(Value::from(name.clone()))),
        ("description", text(input.description.as_ref(), 300)),
        ("voice", text(input.voice.as_ref(), 200)),
        ("instructions", text(input.instructions.as_ref(), 1000)),
        ("refAudio", ref_audio),
        ("refAudioType", ref_audio_type),
        (
            "refText",
            (keeps_clip || new_clip)
                .then(|| text(input.ref_text.as_ref(), 2000))
                .flatten(),
        ),
        ("speed", input.speed.clone()),
        ("model", text(input.model.as_ref(), 200)),
    ] {
        if let Some(v) = v {
            profile.insert(k.into(), v);
        }
    }
    let lower = name.to_lowercase();
    let saved = profile.clone();
    let res = ctx
        .update("voice.profiles", user, move |current| {
            let mut all: Vec<Value> = as_profiles(&current)
                .into_iter()
                .filter(|p| name_of(p).to_lowercase() != lower)
                .map(Value::Object)
                .collect();
            all.push(Value::Object(saved));
            Ok(Value::Array(all))
        })
        .await;
    if !matches!(res, Ok(Ok(_)))
        && let Some(p) = &written
    {
        let _ = tokio::fs::remove_file(p).await;
    }
    match res? {
        Ok(_) => {}
        Err(e) => return Ok(Err(e)),
    }
    ctx.settle().await;
    let now = profile.get("refAudio").and_then(Value::as_str);
    if let Some(old) = prev_clip.as_ref().and_then(Value::as_str)
        && Some(old) != now
        && clip_file(old)
    {
        let _ = tokio::fs::remove_file(voices_dir().join(old)).await;
    }
    Ok(Ok(profile))
}

#[cfg(unix)]
async fn set_private(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await
}

#[cfg(not(unix))]
async fn set_private(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// `deleteVoiceProfile(name, userId)`: false when there is none.
pub(crate) async fn delete(ctx: &Ctx<'_>, name: &str, user: &str) -> Result<bool, Failure> {
    let Some(profile) = get(ctx, name).await? else {
        return Ok(false);
    };
    let exact = name_of(&profile).to_owned();
    let kept = exact.clone();
    match ctx
        .update("voice.profiles", user, move |current| {
            Ok(Value::Array(
                as_profiles(&current)
                    .into_iter()
                    .filter(|p| name_of(p) != kept)
                    .map(Value::Object)
                    .collect(),
            ))
        })
        .await?
    {
        Ok(_) => {}
        Err(e) => return Err(Failure::Internal(e)),
    }
    ctx.settle().await;
    if let Some(file) = profile
        .get("refAudio")
        .and_then(Value::as_str)
        .filter(|f| clip_file(f))
    {
        let _ = tokio::fs::remove_file(voices_dir().join(file)).await;
    }
    if active_name(ctx).await?.to_lowercase() == exact.to_lowercase() {
        // The profile is gone already; a locked setting keeps naming it.
        if let Err(e) = ctx.set("voice.profile", "".into(), user).await?
            && crate::policy::current().refusal("voice.profile").is_none()
        {
            return Err(Failure::Internal(e));
        }
        ctx.settle().await;
    }
    Ok(true)
}

/// `voiceProfileClip(profile)`: the clip's bytes and type; a missing file is
/// no clip.
pub(crate) async fn clip(profile: &Profile) -> Result<Option<(Vec<u8>, String)>, Failure> {
    let Some(file) = profile
        .get("refAudio")
        .and_then(Value::as_str)
        .filter(|f| !f.is_empty())
    else {
        return Ok(None);
    };
    if !clip_file(file) {
        return Err(Failure::Internal(format!(
            "Voice profile \"{}\" names an invalid clip.",
            name_of(profile)
        )));
    }
    match tokio::fs::read(voices_dir().join(file)).await {
        Ok(data) => {
            let mime = profile
                .get("refAudioType")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .unwrap_or("audio/wav");
            Ok(Some((data, mime.to_owned())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                profile = name_of(profile),
                file,
                "The reference clip of a voice profile is missing; speaking without it"
            );
            Ok(None)
        }
        Err(e) => Err(Failure::internal(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_reads_only_the_local_clip_through_media_demuxers() {
        let args: Vec<_> = safe_input(std::path::Path::new("/tmp/x/in.wav"))
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args[..5],
            [
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                MEDIA_DEMUXERS,
                "-i"
            ]
        );
        assert_eq!(args[5], "/tmp/x/in.wav");
        let demuxers: Vec<_> = MEDIA_DEMUXERS.split(',').collect();
        for refused in ["hls", "concat", "image2", "lavfi", "data", "tty"] {
            assert!(!demuxers.contains(&refused), "{refused}");
        }
    }

    #[test]
    fn names_and_clip_files() {
        assert!(valid_name("Conformance Narrator"));
        assert!(valid_name("Stimme_ä.1"));
        assert!(!valid_name("invalid!"));
        assert!(!valid_name(" lead"));
        assert!(!valid_name(&"a".repeat(61)));
        assert!(clip_file("0f8fad5b-d9cb-469f-a165-70867728950e.wav"));
        assert!(!clip_file("../etc/passwd"));
        assert!(!clip_file("0F8FAD5B-D9CB-469F-A165-70867728950E.wav"));
        assert_eq!(audio_extension("audio/x-m4a"), "m4a");
        assert_eq!(audio_extension("audio/webm;codecs=opus"), "webm");
        assert_eq!(audio_extension("audio/vnd.wave"), "wav");
    }
}
