//! This installation: its version, and where its files are.

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};

use crate::config::Env;

/// The version of Octipus. The release sets it in `package.json`, from where
/// the build takes it: an installation has no such file.
#[must_use]
pub fn version() -> &'static str {
    static VERSION: LazyLock<String> = LazyLock::new(|| {
        let file = include_str!("../../../../package.json");
        let file: serde_json::Value = serde_json::from_str(file).unwrap_or_default();
        file["version"].as_str().unwrap_or("0.0.0").to_owned()
    });
    &VERSION
}

/// The folder with the manual and the personas: the working directory or the
/// nearest one above it. A binary alone has none.
#[must_use]
pub fn root() -> Option<PathBuf> {
    root_from(&std::env::current_dir().ok()?)
}

fn root_from(start: &Path) -> Option<PathBuf> {
    let has_files = |dir: &&Path| dir.join("docs").is_dir() && dir.join("personas").is_dir();
    start.ancestors().find(has_files).map(Path::to_path_buf)
}

static ENV: OnceLock<Env> = OnceLock::new();

/// Take the settings of `env`, which knows the `.env` file too, for
/// [`models_dir`]. The program calls it once at its start.
pub fn configure(env: &Env) {
    let _ = ENV.set(env.clone());
}

/// Where local models are kept: `OCTIPUS_MODELS_DIR`, else `models` in the
/// installation, and for a binary alone in the data directory.
#[must_use]
pub fn models_dir() -> PathBuf {
    match ENV.get() {
        Some(env) => models_dir_from(|name| env.get(name).cloned(), root()),
        None => models_dir_from(|name| std::env::var(name).ok(), root()),
    }
}

/// [`models_dir`], or `models` in the installation when only that has the file
/// `part`: it was installed there before `OCTIPUS_MODELS_DIR` counted for it.
#[must_use]
pub fn models_dir_with(part: &str) -> PathBuf {
    dir_with(part, models_dir(), root().map(|root| root.join("models")))
}

fn dir_with(part: &str, now: PathBuf, before: Option<PathBuf>) -> PathBuf {
    let has = |dir: &PathBuf| dir.join(part).is_file();
    match before.filter(|before| !has(&now) && has(before)) {
        Some(before) => before,
        None => now,
    }
}

fn models_dir_from(var: impl Fn(&str) -> Option<String>, root: Option<PathBuf>) -> PathBuf {
    let var = |name: &str| var(name).filter(|v| !v.is_empty());
    let dir = var("OCTIPUS_MODELS_DIR")
        .map(PathBuf::from)
        .or_else(|| Some(root?.join("models")))
        .unwrap_or_else(|| {
            let data = var("DATA_DIR").unwrap_or_else(|| "~/.octipus/data".to_owned());
            let home = PathBuf::from(var("HOME").unwrap_or_default());
            let data = data
                .strip_prefix("~/")
                .map_or_else(|| PathBuf::from(&data), |d| home.join(d));
            data.join("models")
        });
    std::path::absolute(&dir).unwrap_or(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installation_without_a_checkout() {
        assert!(version().split('.').count() == 3 && version() != "0.0.0");
        // As in the image: no package.json.
        let app = tempfile::tempdir().unwrap();
        let below = app.path().join("rust/crates");
        std::fs::create_dir_all(&below).unwrap();
        std::fs::create_dir(app.path().join("docs")).unwrap();
        assert_eq!(root_from(&below), None);
        std::fs::create_dir(app.path().join("personas")).unwrap();
        assert_eq!(root_from(&below).as_deref(), Some(app.path()));
        assert!(models_dir().is_absolute());
        // `octipus setup` writes DATA_DIR to the `.env` file.
        let with = |name: &str, value: &str| {
            let env = Env::from([(name.to_owned(), value.to_owned())]);
            move |name: &str| env.get(name).cloned()
        };
        let data = with("DATA_DIR", "/srv/octipus");
        assert_eq!(
            models_dir_from(&data, None),
            Path::new("/srv/octipus/models")
        );
        assert_eq!(
            models_dir_from(&data, Some("/app".into())),
            Path::new("/app/models")
        );
        let models = with("OCTIPUS_MODELS_DIR", "/big");
        assert_eq!(
            models_dir_from(models, Some("/app".into())),
            Path::new("/big")
        );
        // What was installed before that setting counted stays in use.
        let (now, before) = (app.path().join("now"), app.path().join("before"));
        let found = || dir_with("whisper/cli", now.clone(), Some(before.clone()));
        std::fs::create_dir_all(before.join("whisper")).unwrap();
        std::fs::create_dir_all(now.join("whisper")).unwrap();
        assert_eq!(found(), now, "removed there");
        std::fs::write(before.join("whisper/cli"), "").unwrap();
        assert_eq!(found(), before);
        std::fs::write(now.join("whisper/cli"), "").unwrap();
        assert_eq!(found(), now);
    }
}
