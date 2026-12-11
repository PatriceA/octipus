//! `manifest.ts`: the pinned llama.cpp release and the GGUF embedding models.
//!
//! `manifest.json` is a copy of src/capabilities/local-engine/manifest.json;
//! `tests/local_engine_parity.rs` fails when the two differ.

use std::sync::OnceLock;

use serde::{Deserialize, Deserializer, Serialize};

/// One platform's release asset: a file-name pattern and its pinned SHA-256
/// (`None`: taken from GitHub's release API at install time).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineAsset {
    pub pattern: String,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefixes {
    pub query: String,
    pub document: String,
}

/// `LocalEmbeddingModel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalEmbeddingModel {
    pub id: String,
    pub label: String,
    pub repo: String,
    pub revision: String,
    pub file: String,
    pub sha256: String,
    pub size: u64,
    pub dims: usize,
    /// `mean`, `cls` or `last` (llama-server's `--pooling`).
    pub pooling: String,
    pub context_length: u32,
    pub prefixes: Prefixes,
    pub license: String,
}

/// Assets in the manifest's own key order (Node's `Object.entries`).
pub type Assets = Vec<(String, EngineAsset)>;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Gpu {
    #[serde(default, deserialize_with = "ordered")]
    pub vulkan: Assets,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Engine {
    pub name: String,
    pub repo: String,
    pub tag: String,
    pub binary: String,
    #[serde(deserialize_with = "ordered")]
    pub assets: Assets,
    #[serde(default)]
    pub gpu: Gpu,
}

/// `LocalEngineManifest`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalEngineManifest {
    pub engine: Engine,
    pub default_model: String,
    pub models: Vec<LocalEmbeddingModel>,
}

fn ordered<'de, D: Deserializer<'de>>(d: D) -> Result<Assets, D::Error> {
    // `serde_json` keeps insertion order in this crate (`preserve_order`).
    let map = serde_json::Map::<String, serde_json::Value>::deserialize(d)?;
    map.into_iter()
        .map(|(k, v)| {
            serde_json::from_value(v)
                .map(|a| (k, a))
                .map_err(serde::de::Error::custom)
        })
        .collect()
}

/// `EngineVariant`: `cpu` is the default build (Metal on Apple silicon),
/// `vulkan` the opt-in GPU build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineVariant {
    #[default]
    Cpu,
    Vulkan,
}

impl EngineVariant {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Vulkan => "vulkan",
        }
    }
}

/// `LOCAL_ENGINE_MANIFEST`.
///
/// # Panics
/// Never at run time: the embedded file is checked by the crate's tests.
#[must_use]
#[allow(clippy::expect_used)] // a compile-time asset, checked by tests
pub fn manifest() -> &'static LocalEngineManifest {
    static M: OnceLock<LocalEngineManifest> = OnceLock::new();
    M.get_or_init(|| {
        serde_json::from_str(include_str!("manifest.json")).expect("embedded manifest.json")
    })
}

/// Node's `process.platform`/`process.arch` names of this machine.
#[must_use]
pub fn current_platform() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    };
    (os, arch)
}

/// `platformKey(platform, arch)`: the manifest key, or `None` where no build exists.
#[must_use]
pub fn platform_key(platform: &str, arch: &str) -> Option<String> {
    let key = format!("{platform}-{arch}");
    manifest()
        .engine
        .assets
        .iter()
        .any(|(k, _)| *k == key)
        .then_some(key)
}

/// This machine's platform key.
#[must_use]
pub fn this_platform_key() -> Option<String> {
    let (os, arch) = current_platform();
    platform_key(os, arch)
}

/// `localEmbeddingModel(id)`: the default model when `id` is `None`.
#[must_use]
pub fn local_embedding_model(id: Option<&str>) -> Option<&'static LocalEmbeddingModel> {
    let m = manifest();
    let id = id.unwrap_or(&m.default_model);
    m.models.iter().find(|x| x.id == id)
}

/// `engineAsset(key, variant, manifest)`.
#[must_use]
pub fn engine_asset<'a>(
    m: &'a LocalEngineManifest,
    key: &str,
    variant: EngineVariant,
) -> Option<&'a EngineAsset> {
    let list = match variant {
        EngineVariant::Cpu => &m.engine.assets,
        EngineVariant::Vulkan => &m.engine.gpu.vulkan,
    };
    list.iter().find(|(k, _)| k == key).map(|(_, a)| a)
}

/// `modelUrl`: the model at its pinned revision (never `main`).
#[must_use]
pub fn model_url(base: &str, model: &LocalEmbeddingModel) -> String {
    format!(
        "{base}/{}/resolve/{}/{}",
        model.repo, model.revision, model.file
    )
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `manifestProblems`. Patterns are checked with the `regex` crate, which
/// accepts the manifest's (plain) patterns as `new RegExp` does.
#[must_use]
#[allow(clippy::case_sensitive_file_extension_comparisons)] // as Node
pub fn manifest_problems(m: &LocalEngineManifest) -> Vec<String> {
    let mut problems = Vec::new();
    let tag = &m.engine.tag;
    if !(tag.len() > 1 && tag.starts_with('b') && tag[1..].bytes().all(|b| b.is_ascii_digit())) {
        problems.push(format!("engine tag {tag} is not a llama.cpp build tag"));
    }
    let gpu = m
        .engine
        .gpu
        .vulkan
        .iter()
        .map(|(k, a)| (format!("vulkan {k}"), a));
    for (key, asset) in m
        .engine
        .assets
        .iter()
        .map(|(k, a)| (k.clone(), a))
        .chain(gpu)
    {
        if regex::Regex::new(&asset.pattern).is_err() {
            problems.push(format!("{key}: pattern is not a regular expression"));
        }
        if asset.sha256.as_deref().is_some_and(|s| !is_hex(s, 64)) {
            problems.push(format!("{key}: sha256 is not a SHA-256"));
        }
    }
    let mut ids = std::collections::HashSet::new();
    for model in &m.models {
        if !ids.insert(model.id.as_str()) {
            problems.push(format!("duplicate model {}", model.id));
        }
        if !is_hex(&model.revision, 40) {
            problems.push(format!("{}: revision is not a commit", model.id));
        }
        if !is_hex(&model.sha256, 64) {
            problems.push(format!("{}: sha256 is not a SHA-256", model.id));
        }
        if !model.file.ends_with(".gguf") {
            problems.push(format!("{}: not a GGUF file", model.id));
        }
        if model.size == 0 || model.dims == 0 {
            problems.push(format!("{}: size and dims must be positive", model.id));
        }
    }
    if !ids.contains(m.default_model.as_str()) {
        problems.push(format!("default model {} is not listed", m.default_model));
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_manifest_has_no_problems() {
        assert!(manifest_problems(manifest()).is_empty());
        assert_eq!(platform_key("linux", "x64").as_deref(), Some("linux-x64"));
        assert_eq!(platform_key("freebsd", "x64"), None);
        assert_eq!(
            local_embedding_model(None).map(|m| m.id.as_str()),
            Some("embeddinggemma-2")
        );
    }
}
