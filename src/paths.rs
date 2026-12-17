//! Filesystem paths and atomic JSON helpers for Flightdeck.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

/// Returns the user's home directory, respecting `FLIGHTDECK_HOME` when set for isolated runs or tests.
pub fn home() -> PathBuf {
    if let Ok(custom) = std::env::var("FLIGHTDECK_HOME")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

/// Returns the Flightdeck configuration directory (`FLIGHTDECK_CONFIG_DIR`, else `~/.config/flightdeck`).
pub fn config_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("FLIGHTDECK_CONFIG_DIR")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    home().join(".config/flightdeck")
}

/// Returns the Flightdeck cache directory (`FLIGHTDECK_CACHE_DIR`, else `~/.cache/flightdeck`).
pub fn cache_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("FLIGHTDECK_CACHE_DIR")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    home().join(".cache/flightdeck")
}

/// Returns the directory holding Markdown routine definitions.
pub fn routines_dir() -> PathBuf {
    config_dir().join("routines")
}

/// Returns the directory holding per-routine run journals and step outputs.
pub fn runs_dir() -> PathBuf {
    cache_dir().join("routines")
}

/// Returns the directory holding isolated Git worktrees created by routines.
pub fn worktrees_dir() -> PathBuf {
    cache_dir().join("worktrees")
}

/// Returns the machine identity and auth-profile config path (`~/.config/flightdeck/machine.json`).
pub fn machine_json() -> PathBuf {
    config_dir().join("machine.json")
}

/// Returns the registered workspaces index path (`~/.config/flightdeck/workspaces.json`).
pub fn workspaces_json() -> PathBuf {
    config_dir().join("workspaces.json")
}

/// Returns the directory holding host-level lock files (`~/.cache/flightdeck/locks`).
pub fn locks_dir() -> PathBuf {
    cache_dir().join("locks")
}

/// Returns the Herdr desktop app home (`HERDR_APP_HOME`, else `~/.config/herdr-app`).
pub fn herdr_app_home() -> PathBuf {
    if let Ok(custom) = std::env::var("HERDR_APP_HOME")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    home().join(".config/herdr-app")
}

/// Returns the `herdr-app` CLI path (`HERDR_APP_BIN`, else `~/.local/bin/herdr-app`).
pub fn herdr_app_bin() -> PathBuf {
    if let Ok(custom) = std::env::var("HERDR_APP_BIN")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    home().join(".local/bin/herdr-app")
}

/// Returns the TCP connection info file written by `flightdeck hub`.
pub fn hub_json() -> PathBuf {
    cache_dir().join("hub.json")
}

/// Returns the Unix domain socket path for `flightdeck hub`.
pub fn hub_sock() -> PathBuf {
    cache_dir().join("hub.sock")
}

/// Returns the marker file written by `flightdeck hub stop`.
pub fn hub_stopped() -> PathBuf {
    cache_dir().join("hub.stopped")
}

/// Returns the hub log file path.
pub fn hub_log() -> PathBuf {
    cache_dir().join("hub.log")
}

/// Expands a leading `~` or `~/` using `home()`.
pub fn expand_tilde(raw: &str) -> String {
    if raw == "~" {
        return home().to_string_lossy().into_owned();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return format!("{}/{rest}", home().to_string_lossy());
    }
    raw.to_string()
}

/// Loads a JSON file if it exists and parses cleanly.
pub fn load_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Writes JSON atomically through a sibling temporary file so readers never see partial bytes.
pub fn write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    write_atomic(path, &bytes)
}

/// Writes raw bytes atomically through a sibling temporary file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), n));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Sanitizes an identifier for safe use as a single file or directory name.
pub fn safe_slug(raw: &str) -> String {
    let slug: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "routine".into()
    } else {
        trimmed.to_string()
    }
}

/// Returns the current Unix timestamp in milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
