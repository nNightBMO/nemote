//! Пути, общие для CLI, демона и системной службы.

use std::env;
use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    #[cfg(windows)]
    let primary = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME"));
    #[cfg(not(windows))]
    let primary = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));

    primary
        .map(PathBuf::from)
        .or_else(|| {
            let drive = env::var_os("HOMEDRIVE")?;
            let path = env::var_os("HOMEPATH")?;
            let mut p = PathBuf::from(drive);
            p.push(path);
            Some(p)
        })
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn state_dir() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(dir).join("claude-at");
    }
    #[cfg(windows)]
    if let Some(dir) = env::var_os("LOCALAPPDATA") {
        return PathBuf::from(dir).join("claude-at");
    }
    home().join(".local/state/claude-at")
}

#[cfg(target_os = "linux")]
pub fn config_dir() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir);
    }
    home().join(".config")
}

pub fn jobs_dir() -> PathBuf {
    state_dir().join("jobs")
}

pub fn default_dir() -> PathBuf {
    env::var_os("NEMOTE_DIR")
        .or_else(|| env::var_os("CLAUDE_AT_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join("code/claude-at/temp"))
}

pub fn projects_dir() -> PathBuf {
    env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".claude"))
        .join("projects")
}

pub fn tilde(path: &Path) -> String {
    let text = path.display().to_string();
    let home = home().display().to_string();
    match text.strip_prefix(&home) {
        Some(rest) => format!("~{rest}"),
        None => text,
    }
}
