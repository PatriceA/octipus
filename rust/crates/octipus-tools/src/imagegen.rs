//! `imagegen` (src/tools/imagegen/index.ts): draw images with the Image
//! generation lane. Images are saved in the workspace and shown to the
//! person with the answer (turn media); everything that can be refused is
//! refused before anything is paid for.
//!
//! Not here yet: space roots (`assertWritable` refuses coding-agent
//! configuration only in a space) and the lane's services, which the caller
//! supplies as the [`LaneHost`].

use octipus_models::image_lane::{
    GeneratedImages, LaneContext, LaneError, LaneHost, generate_with_lane, takes_references,
};
use octipus_models::images::{
    EgressCheck, ImageAspect, ImageData, MAX_SOURCE_IMAGE_BYTES, image_dimensions, sniff_image_type,
};
use octipus_models::js;
use serde_json::{Map, Value, json};

use crate::git::{EgressJudge, js_string};
use crate::paths::is_inside;
use crate::permissions::{Level, Permission};
use crate::turn_media::{TurnMediaItem, add_turn_media};
use crate::{Handler, ToolContext, ToolError, ToolGroup, WorkspaceConfig, WorkspaceFs};

pub const MAX_IMAGES: u32 = 4;
pub const MAX_REFERENCES: usize = 4;
pub const MAX_PROMPT_CHARS: usize = 4000;
const ID: &str = "imagegen";

const PERMISSIONS: &[Permission] = &[Permission {
    action: "generate",
    description: "Create an image",
    default_level: Level::Allow,
    dangerous: false,
}];

/// The `imagegen` tool group over a lane host.
pub struct ImageGen<H> {
    host: H,
    workspace: WorkspaceConfig,
    handlers: Vec<Handler>,
    egress: Option<std::sync::Arc<dyn EgressJudge>>,
}

impl<H: LaneHost> ImageGen<H> {
    #[must_use]
    pub fn new(host: H, workspace: WorkspaceConfig) -> Self {
        let parameters = json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": format!("What to draw (at most {MAX_PROMPT_CHARS} characters)") },
                "aspect_ratio": { "type": "string", "description": "Shape of the image", "default": "square", "enum": ["square", "landscape", "portrait"] },
                "n": { "type": "number", "description": format!("How many images (1–{MAX_IMAGES})"), "default": 1 },
                "reference_images": { "type": "array", "description": "Workspace paths of images to edit or follow", "items": { "type": "string" } },
                "output_path": { "type": "string", "description": "Workspace path for the image (a new file); default .octipus/media/generated/<id>.png" },
            },
            "required": ["prompt"],
        });
        let handlers = vec![Handler {
            name: "generate_image",
            description: "Create images from a prompt with the Image generation model. Put any text that must appear in the image in quotes in the prompt. The images are saved in the workspace and shown to the person with your answer; to check one yourself, call vision__view_image with its path. `reference_images` (workspace paths) edits or follows given images, on models that take them.",
            parameters,
            permission_action: "generate",
        }];
        Self {
            host,
            workspace,
            handlers,
            egress: None,
        }
    }

    /// Under the operator's egress policy: an image URL a provider answers
    /// with is judged on every hop before it is fetched (path `fetch`).
    #[must_use]
    pub fn with_egress(mut self, judge: std::sync::Arc<dyn EgressJudge>) -> Self {
        self.egress = Some(judge);
        self
    }

    /// One download hop under the egress policy, if any.
    fn hop(
        &self,
        ctx: &ToolContext,
        url: &str,
        resolved: Option<&[std::net::IpAddr]>,
    ) -> Result<(), String> {
        self.egress.as_ref().map_or(Ok(()), |judge| {
            crate::egress_policy::hop_refusal(judge.as_ref(), ctx, ID, url, resolved)
        })
    }

    /// The lane call, with image URLs fetched under the egress policy.
    async fn draw(
        &self,
        prompt: &str,
        n: u32,
        aspect: ImageAspect,
        references: &[ImageData],
        ctx: &ToolContext,
    ) -> Result<GeneratedImages, ToolError> {
        let lane_ctx = lane_context(ctx);
        let hop = |url: &str, resolved: Option<&[std::net::IpAddr]>| self.hop(ctx, url, resolved);
        let egress = self.egress.is_some().then_some(EgressCheck(&hop));
        generate_with_lane(&self.host, prompt, n, aspect, references, &lane_ctx, egress)
            .await
            .map_err(|e| match e {
                // A spend budget refused before anything was drawn: a definite no-op.
                LaneError::SpendExceeded(m) => ToolError::NotExecuted(m),
                other => ToolError::Failed(other.message().to_owned()),
            })
    }

    async fn generate(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let refuse = |m: String| ToolError::NotExecuted(m);
        let prompt_text = args
            .get("prompt")
            .filter(|v| !v.is_null())
            .map(js_string)
            .unwrap_or_default();
        let prompt = js::trim(&prompt_text);
        if prompt.is_empty() {
            return Err(refuse("prompt is required".into()));
        }
        let len = js::utf16_len(prompt);
        if len > MAX_PROMPT_CHARS {
            return Err(refuse(format!(
                "prompt is {len} characters; at most {MAX_PROMPT_CHARS}."
            )));
        }
        let aspect = ImageAspect::from_arg(args.get("aspect_ratio"));
        let n = image_count(args.get("n"));
        let fs = WorkspaceFs::for_agent(&self.workspace, ctx).map_err(ToolError::Failed)?;
        fs.ensure_root()
            .map_err(|e| ToolError::Failed(e.to_string()))?;

        // Where every image of the call will go, checked before paying.
        let requested = args
            .get("output_path")
            .and_then(Value::as_str)
            .map(js::trim)
            .filter(|p| !p.is_empty());
        let planned = plan_outputs(&fs, requested, n)?;
        let ref_paths: Vec<String> = match args.get("reference_images") {
            Some(Value::Array(a)) => a.iter().map(js_string).filter(|s| !s.is_empty()).collect(),
            _ => Vec::new(),
        };
        if ref_paths.len() > MAX_REFERENCES {
            return Err(refuse(format!(
                "At most {MAX_REFERENCES} reference images."
            )));
        }
        if !ref_paths.is_empty() && !takes_references(&self.host).await {
            return Err(refuse(
                "The bound image model does not take reference images; describe the image instead."
                    .into(),
            ));
        }
        let references = read_references(&fs, &ref_paths)?;

        let result = self.draw(prompt, n, aspect, &references, ctx).await?;

        let mut images = Vec::new();
        for (index, image) in result.images.iter().take(n as usize).enumerate() {
            let ext = match image.mime_type.as_str() {
                "image/jpeg" => "jpg",
                "image/webp" => "webp",
                "image/gif" => "gif",
                _ => "png",
            };
            let (rel, target) = if let Some(p) = planned.get(index).cloned().flatten() {
                p
            } else {
                let rel = format!(".octipus/media/generated/{}.{ext}", uuid::Uuid::new_v4());
                let target = workspace_path(&fs, &rel)?;
                (rel, target)
            };
            write_new(&target, &image.data)?;
            let mut entry = Map::new();
            entry.insert("path".into(), rel.clone().into());
            entry.insert("mimeType".into(), image.mime_type.clone().into());
            if let Some((w, h)) = image_dimensions(&image.data) {
                entry.insert("width".into(), w.into());
                entry.insert("height".into(), h.into());
            }
            images.push(Value::Object(entry));
            let filename = rel.rsplit('/').next().map(str::to_owned);
            add_turn_media(
                ctx.run_id.as_deref(),
                TurnMediaItem {
                    kind: "image",
                    path: target,
                    mime_type: image.mime_type.clone(),
                    deliver: "attach",
                    filename,
                },
            );
        }
        let mut out = Map::new();
        out.insert("images".into(), Value::Array(images));
        out.insert("model".into(), result.model.into());
        if let Some(revised) = result.revised_prompt.filter(|p| !p.is_empty()) {
            out.insert("revisedPrompt".into(), revised.into());
        }
        out.insert("note".into(), "Saved and shown to the person with your answer. To check an image yourself, call vision__view_image with its path.".into());
        Ok(Value::Object(out))
    }
}

impl<H: LaneHost> ToolGroup for ImageGen<H> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        if name != "generate_image" {
            return Err(ToolError::Failed(format!("Unknown function {name}")));
        }
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.generate(args, ctx))
    }
}

/// The lane's view of the agent (`ImageGenerationContext`).
fn lane_context(ctx: &ToolContext) -> LaneContext {
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_owned());
    LaneContext {
        user_id: non_empty(&ctx.user_id),
        session_id: non_empty(&ctx.session_id),
        agent_id: non_empty(&ctx.agent_id),
        workspace_id: ctx.workspace_id.clone(),
        role: non_empty(&ctx.role),
        space_id: None,
        funding: ctx.funding.clone(),
        allow_hosted: None,
    }
}

/// Where every image of the call goes when an `output_path` is given: each
/// a new file inside the workspace (`<stem>-<i>.<ext>` after the first).
fn plan_outputs(
    fs: &WorkspaceFs,
    requested: Option<&str>,
    n: u32,
) -> Result<Vec<Option<(String, String)>>, ToolError> {
    let refuse = |m: String| ToolError::NotExecuted(m);
    let mut planned: Vec<Option<(String, String)>> = Vec::new();
    for i in 0..n {
        let Some(requested) = requested else {
            planned.push(None);
            continue;
        };
        let rel = if i == 0 {
            requested.to_owned()
        } else {
            let ext = extname(requested);
            let stem = basename(requested, ext);
            let ext = if ext.is_empty() { ".png" } else { ext };
            join(dirname(requested), &format!("{stem}-{}{ext}", i + 1))
        };
        let target = workspace_path(fs, &rel)?;
        if std::fs::metadata(&target).is_ok() {
            return Err(refuse(format!(
                "'{rel}' already exists; generate_image writes new files only."
            )));
        }
        planned.push(Some((rel, target)));
    }
    Ok(planned)
}

/// The reference images, each refused unless it is a readable image file in the workspace.
fn read_references(fs: &WorkspaceFs, ref_paths: &[String]) -> Result<Vec<ImageData>, ToolError> {
    let refuse = |m: String| ToolError::NotExecuted(m);
    let mut references = Vec::new();
    for r in ref_paths {
        let abs = fs.resolve(r).map_err(|_| {
            refuse(format!(
                "Path '{r}' is outside allowed workspace directories"
            ))
        })?;
        let info = std::fs::metadata(&abs)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .ok_or_else(|| refuse(format!("No image at '{r}'.")))?;
        if info.len() > MAX_SOURCE_IMAGE_BYTES {
            return Err(refuse(format!("'{r}' is too large.")));
        }
        let data = std::fs::read(&abs).map_err(|e| ToolError::Failed(e.to_string()))?;
        let mime =
            sniff_image_type(&data).ok_or_else(|| refuse(format!("'{r}' is not an image.")))?;
        references.push(ImageData {
            data,
            mime_type: mime.to_owned(),
        });
    }
    Ok(references)
}

/// `Math.min(4, Math.max(1, Math.floor(Number(n) || 1)))`.
fn image_count(v: Option<&Value>) -> u32 {
    let number = match v {
        None | Some(Value::Object(_)) => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(x)) => x.as_f64().unwrap_or(f64::NAN),
        Some(other) => js::string_to_number(&js_string(other)).unwrap_or(f64::NAN),
    };
    let n = if number.is_nan() || number == 0.0 {
        1.0
    } else {
        number
    };
    // Clamped to 1..=4 before the cast.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = n.floor().clamp(1.0, f64::from(MAX_IMAGES)) as u32;
    n
}

/// `workspacePath`: a path inside the workspace itself (not an extra allowed root).
fn workspace_path(fs: &WorkspaceFs, path: &str) -> Result<String, ToolError> {
    let outside = || {
        ToolError::NotExecuted(format!(
            "Path '{path}' is outside allowed workspace directories"
        ))
    };
    let target = fs.resolve(path).map_err(|_| outside())?;
    let real_root = std::fs::canonicalize(&fs.root)
        .map_or_else(|_| fs.root.clone(), |p| p.to_string_lossy().into_owned());
    if !is_inside(&real_root, &target) && !is_inside(&fs.root, &target) {
        return Err(outside());
    }
    Ok(target)
}

/// `mkdir -p` the parent, then `writeFile(target, data, { flag: 'wx', mode: 0o600 })`.
fn write_new(target: &str, data: &[u8]) -> Result<(), ToolError> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if let Some(parent) = std::path::Path::new(target).parent() {
        std::fs::create_dir_all(parent).map_err(|e| ToolError::Failed(e.to_string()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)
        .map_err(|e| {
            ToolError::Failed(if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!("EEXIST: file already exists, open '{target}'")
            } else {
                e.to_string()
            })
        })?;
    file.write_all(data)
        .map_err(|e| ToolError::Failed(e.to_string()))
}

// Node's POSIX `path` functions on relative user paths.

fn strip_trailing(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    if t.is_empty() && p.starts_with('/') {
        "/"
    } else {
        t
    }
}

/// `path.basename(p, ext)`.
fn basename<'a>(p: &'a str, ext: &str) -> &'a str {
    let p = strip_trailing(p);
    let name = p.rsplit('/').next().unwrap_or(p);
    match name.strip_suffix(ext) {
        Some(stem) if !ext.is_empty() && !stem.is_empty() => stem,
        _ => name,
    }
}

/// `path.dirname(p)`.
fn dirname(p: &str) -> &str {
    let p = strip_trailing(p);
    match p.rfind('/') {
        None => ".",
        Some(0) => "/",
        Some(i) => strip_trailing(&p[..i]),
    }
}

/// `path.extname(p)`.
fn extname(p: &str) -> &str {
    let name = basename(p, "");
    if name.bytes().all(|b| b == b'.') {
        return "";
    }
    match name.rfind('.') {
        Some(i) if i > 0 => &name[i..],
        _ => "",
    }
}

/// `path.join(a, b)` (normalised; leading `..` of a relative path kept).
fn join(a: &str, b: &str) -> String {
    let joined = format!("{a}/{b}");
    let absolute = joined.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|l| *l != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            p => parts.push(p),
        }
    }
    let body = parts.join("/");
    match (absolute, body.is_empty()) {
        (true, _) => format!("/{body}"),
        (false, true) => ".".into(),
        (false, false) => body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_size_limit_is_inclusive() {
        let dir = tempfile::tempdir().unwrap();
        let fs = WorkspaceFs::with_root(&dir.path().to_string_lossy(), &[]);
        let path = dir.path().join("boundary.png");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n\0").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_SOURCE_IMAGE_BYTES).unwrap();
        let refs = vec!["boundary.png".to_owned()];
        let accepted = read_references(&fs, &refs).unwrap();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].data.len(), 25 * 1024 * 1024);
        assert_eq!(accepted[0].mime_type, "image/png");
        drop(accepted);

        file.set_len(MAX_SOURCE_IMAGE_BYTES + 1).unwrap();
        assert!(matches!(
            read_references(&fs, &refs),
            Err(ToolError::NotExecuted(message)) if message == "'boundary.png' is too large."
        ));
    }

    #[test]
    fn node_path_and_count_rules() {
        assert_eq!(
            (
                dirname("cat.png"),
                basename("cat.png", ".png"),
                extname("cat.png")
            ),
            (".", "cat", ".png")
        );
        assert_eq!(join(dirname("art/./cat.png"), "cat-2.png"), "art/cat-2.png");
        assert_eq!(join(".", "x-2.png"), "x-2.png");
        assert_eq!(join("../a", "b"), "../a/b");
        assert_eq!(extname(".hidden"), "");
        assert_eq!(extname("x.tar.gz"), ".gz");
        assert_eq!(extname(".."), "");
        assert_eq!(basename("dir/", ""), "dir");
        assert_eq!(image_count(None), 1);
        assert_eq!(image_count(Some(&json!(0))), 1);
        assert_eq!(image_count(Some(&json!(-3))), 1);
        assert_eq!(image_count(Some(&json!(2.9))), 2);
        assert_eq!(image_count(Some(&json!("3"))), 3);
        assert_eq!(image_count(Some(&json!(99))), 4);
        assert_eq!(image_count(Some(&json!(true))), 1);
    }
}
