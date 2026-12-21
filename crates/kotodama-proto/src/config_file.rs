//! Where the binaries look for `kotodama.toml`.
//!
//! One file configures every Kotodama binary: each reads its own section
//! (`[client]`, `[gateway]`) and ignores the others. Command-line flags
//! override the file; the file overrides built-in defaults.

use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "kotodama.toml";
pub const ENV_VAR: &str = "KOTODAMA_CONFIG";

/// The per-user config directory (`~/.config/kotodama`,
/// `~/Library/Application Support/kotodama`, `%APPDATA%\kotodama`).
pub fn user_config_dir() -> Option<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support"))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))
    };
    base.map(|b| b.join("kotodama"))
}

/// Candidates in priority order: `--config`, `$KOTODAMA_CONFIG`,
/// `./kotodama.toml`, next to the executable, the user config dir.
pub fn candidates(explicit: Option<&Path>) -> Vec<PathBuf> {
    if let Some(p) = explicit {
        return vec![p.to_path_buf()];
    }
    if let Some(p) = std::env::var_os(ENV_VAR).filter(|v| !v.is_empty()) {
        return vec![PathBuf::from(p)];
    }
    let mut v = vec![PathBuf::from(FILE_NAME)];
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        v.push(dir.join(FILE_NAME));
    }
    if let Some(dir) = user_config_dir() {
        v.push(dir.join(FILE_NAME));
    }
    v
}

/// The config file to use, if any. An explicit path (flag or env var) must
/// exist; the implicit locations are optional.
pub fn find(explicit: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let strict = explicit.is_some() || std::env::var_os(ENV_VAR).is_some_and(|v| !v.is_empty());
    for c in candidates(explicit) {
        if c.is_file() {
            return Ok(Some(c));
        }
        if strict {
            return Err(format!("config file {} not found", c.display()));
        }
    }
    Ok(None)
}

/// Resolves a path written in a config file relative to that file's directory.
pub fn resolve(config_file: Option<&Path>, p: &Path) -> PathBuf {
    match config_file.and_then(Path::parent) {
        Some(dir) if p.is_relative() && !dir.as_os_str().is_empty() => dir.join(p),
        _ => p.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_path_must_exist() {
        assert!(find(Some(Path::new("/definitely/not/here.toml"))).is_err());
    }

    #[test]
    fn relative_paths_follow_the_config_file() {
        let cfg = Path::new("/etc/kotodama/kotodama.toml");
        assert_eq!(
            resolve(Some(cfg), Path::new("rec")),
            PathBuf::from("/etc/kotodama/rec")
        );
        assert_eq!(resolve(Some(cfg), Path::new("/abs")), PathBuf::from("/abs"));
        assert_eq!(
            resolve(Some(Path::new("kotodama.toml")), Path::new("rec")),
            PathBuf::from("rec")
        );
        assert_eq!(resolve(None, Path::new("rec")), PathBuf::from("rec"));
    }
}
