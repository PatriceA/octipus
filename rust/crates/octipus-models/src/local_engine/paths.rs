//! `paths.ts`: where the engine lives, beside whisper under the install root.
//!
//! ```text
//! models/engines/llama.cpp/<tag>/<platform-arch>[-vulkan]/   the extracted release
//! models/engines/llama.cpp/active.json                       the build in use
//! models/embeddings/<model-id>/<file>.gguf                   the verified model
//! ```

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::manifest::{EngineVariant, LocalEmbeddingModel};

/// `ActiveEngine`: the build last installed and probed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveEngine {
    pub tag: String,
    pub variant: EngineVariant,
}

/// The models root all other paths hang off.
#[derive(Debug, Clone)]
pub struct EnginePaths {
    root: PathBuf,
}

/// `octipusRoot()`: the nearest ancestor of the working directory whose
/// `package.json` is named `octipus`.
fn octipus_root() -> Option<PathBuf> {
    let start = std::env::current_dir().ok()?;
    start.ancestors().find_map(|dir| {
        let raw = std::fs::read_to_string(dir.join("package.json")).ok()?;
        let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
        (v.get("name")?.as_str()? == "octipus").then(|| dir.to_path_buf())
    })
}

impl EnginePaths {
    #[must_use]
    pub fn new(models_root: impl Into<PathBuf>) -> Self {
        Self {
            root: models_root.into(),
        }
    }

    /// `modelsRoot()`: `OCTIPUS_MODELS_DIR` (made absolute), else
    /// `<install root>/models`.
    ///
    /// # Errors
    /// Neither is available (Node throws from `octipusRoot`).
    pub fn from_env() -> Result<Self, String> {
        if let Some(dir) = std::env::var_os("OCTIPUS_MODELS_DIR").filter(|d| !d.is_empty()) {
            return std::path::absolute(PathBuf::from(dir))
                .map(Self::new)
                .map_err(|e| e.to_string());
        }
        octipus_root()
            .map(|r| Self::new(r.join("models")))
            .ok_or_else(|| "Cannot locate the Octipus installation".to_owned())
    }

    #[must_use]
    pub fn models_root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn engines_root(&self) -> PathBuf {
        self.root.join("engines").join("llama.cpp")
    }

    #[must_use]
    pub fn engine_dir(&self, key: &str, tag: &str, variant: EngineVariant) -> PathBuf {
        let leaf = match variant {
            EngineVariant::Cpu => key.to_owned(),
            v @ EngineVariant::Vulkan => format!("{key}-{}", v.as_str()),
        };
        self.engines_root().join(tag).join(leaf)
    }

    /// `activeEngine()`: written only after its probe passed; `None` when
    /// missing or malformed (an unknown variant reads as `cpu`).
    #[must_use]
    pub fn active_engine(&self) -> Option<ActiveEngine> {
        let raw = std::fs::read_to_string(self.engines_root().join("active.json")).ok()?;
        let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let tag = v.get("tag")?.as_str()?;
        if !(tag.len() > 1 && tag.starts_with('b') && tag[1..].bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        let variant = if v.get("variant").and_then(|x| x.as_str()) == Some("vulkan") {
            EngineVariant::Vulkan
        } else {
            EngineVariant::Cpu
        };
        Some(ActiveEngine {
            tag: tag.to_owned(),
            variant,
        })
    }

    #[must_use]
    pub fn model_dir(&self, model: &LocalEmbeddingModel) -> PathBuf {
        self.root.join("embeddings").join(&model.id)
    }

    #[must_use]
    pub fn model_file_path(&self, model: &LocalEmbeddingModel) -> PathBuf {
        self.model_dir(model).join(&model.file)
    }
}
