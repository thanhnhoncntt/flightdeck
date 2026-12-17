//! Machine-local identity, auth profiles, heavy lock probe, and registered workspaces index.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::paths;

/// Environment variables injected when running forge/tracker commands under a named profile.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthProfile {
    #[serde(default)]
    pub env: HashMap<String, String>,
}

/// Host-local configuration stored in `~/.config/flightdeck/machine.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineConfig {
    #[serde(default = "default_machine_id")]
    pub machine_id: String,
    #[serde(default = "default_machine_id")]
    pub hc_name: String,
    #[serde(default = "default_max_swarms")]
    pub max_swarms: u32,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default = "default_heavy_lock")]
    pub heavy_lock: String,
    #[serde(default)]
    pub state_repo: Option<String>,
    #[serde(default)]
    pub profiles: HashMap<String, AuthProfile>,
}

impl Default for MachineConfig {
    fn default() -> Self {
        let host = default_machine_id();
        Self {
            machine_id: host.clone(),
            hc_name: host,
            max_swarms: default_max_swarms(),
            capabilities: Vec::new(),
            heavy_lock: default_heavy_lock(),
            state_repo: None,
            profiles: HashMap::new(),
        }
    }
}

/// One registered workspace entry in `~/.config/flightdeck/workspaces.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceEntry {
    pub id: String,
    pub root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_ws_id: Option<String>,
}

/// Validates a remote machine name (`[A-Za-z0-9._-]+`, rejecting empty, `.`, `..`, or leading `-`).
pub fn validate_machine_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "invalid machine name {raw:?} (allowed: A-Z, a-z, 0-9, ., _, -; no leading -)"
        ));
    }
    Ok(trimmed.to_string())
}

/// Index of all workspaces tracked by this machine.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRegistry {
    #[serde(default)]
    pub workspaces: Vec<WorkspaceEntry>,
}

fn default_machine_id() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `gethostname` writes at most `buf.len()` bytes into our stack buffer.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(raw) = std::str::from_utf8(&buf[..len]) {
            let short = raw.split('.').next().unwrap_or(raw).trim();
            if !short.is_empty() {
                return paths::safe_slug(short);
            }
        }
    }
    "local".into()
}

fn default_max_swarms() -> u32 {
    3
}

fn default_heavy_lock() -> String {
    paths::locks_dir()
        .join("heavy")
        .to_string_lossy()
        .into_owned()
}

/// Loads `~/.config/flightdeck/machine.json`, falling back to sensible host defaults.
pub fn load_machine() -> MachineConfig {
    load_machine_from(&paths::machine_json())
}

/// Loads a `MachineConfig` from an explicit path, falling back to defaults if missing or invalid.
pub fn load_machine_from(path: &Path) -> MachineConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Saves `MachineConfig` atomically to `~/.config/flightdeck/machine.json`.
pub fn save_machine(cfg: &MachineConfig) -> Result<(), String> {
    save_machine_to(&paths::machine_json(), cfg)
}

/// Saves `MachineConfig` atomically to an explicit path.
pub fn save_machine_to(path: &Path, cfg: &MachineConfig) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?;
    paths::write_atomic(path, &bytes).map_err(|e| e.to_string())
}

/// Loads a `WorkspaceRegistry` from an explicit path.
pub fn load_registry_from(path: &Path) -> WorkspaceRegistry {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Saves `WorkspaceRegistry` atomically to an explicit path.
pub fn save_registry_to(path: &Path, reg: &WorkspaceRegistry) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(reg).map_err(|e| e.to_string())?;
    paths::write_atomic(path, &bytes).map_err(|e| e.to_string())
}

/// Reports whether this machine's configured heavy E2E/simulator lock is currently held.
pub fn is_heavy_locked(cfg: &MachineConfig) -> bool {
    let raw = cfg.heavy_lock.trim();
    if raw.is_empty() {
        return false;
    }
    let expanded = paths::expand_tilde(raw);
    Path::new(&expanded).exists()
}

/// Returns a compact, secret-free JSON summary of host capabilities for AI/workspace contexts.
pub fn summary_json(cfg: &MachineConfig) -> serde_json::Value {
    serde_json::json!({
        "machine_id": cfg.machine_id,
        "hc_name": cfg.hc_name,
        "max_swarms": cfg.max_swarms,
        "capabilities": cfg.capabilities,
        "heavy_locked": is_heavy_locked(cfg),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "flightdeck-machine-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn machine_config_roundtrip_and_heavy_lock() {
        let root = temp_dir("cfg");
        let cfg_path = root.join("machine.json");
        let lock_path = root.join("locks/heavy");

        let mut profiles = HashMap::new();
        profiles.insert(
            "digiex".into(),
            AuthProfile {
                env: HashMap::from([("GH_CONFIG_DIR".into(), "~/.config/gh-digiex".into())]),
            },
        );
        let cfg = MachineConfig {
            machine_id: "pc-a".into(),
            hc_name: "mac-studio".into(),
            max_swarms: 4,
            capabilities: vec!["ios-sim".into(), "docker".into()],
            heavy_lock: lock_path.to_string_lossy().into_owned(),
            state_repo: Some("git@github.com:org/flightdeck-state.git".into()),
            profiles,
        };

        save_machine_to(&cfg_path, &cfg).unwrap();
        let loaded = load_machine_from(&cfg_path);
        assert_eq!(loaded, cfg);

        assert!(!is_heavy_locked(&loaded));
        std::fs::create_dir_all(&lock_path).unwrap();
        assert!(is_heavy_locked(&loaded));
        std::fs::remove_dir(&lock_path).unwrap();
        assert!(!is_heavy_locked(&loaded));

        std::fs::write(&lock_path, "pid=42\n").unwrap();
        assert!(is_heavy_locked(&loaded));
        std::fs::remove_file(&lock_path).unwrap();
        assert!(!is_heavy_locked(&loaded));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_roundtrip_and_missing_fallback() {
        let root = temp_dir("reg");
        let reg_path = root.join("workspaces.json");
        assert!(load_registry_from(&reg_path).workspaces.is_empty());

        let reg = WorkspaceRegistry {
            workspaces: vec![WorkspaceEntry {
                id: "bfg".into(),
                root: "/tmp/bfg".into(),
                machine: None,
                remote_ws_id: None,
            }],
        };
        save_registry_to(&reg_path, &reg).unwrap();
        let saved_raw = std::fs::read_to_string(&reg_path).unwrap();
        assert!(!saved_raw.contains("\"machine\""));
        assert!(!saved_raw.contains("\"remote_ws_id\""));
        assert_eq!(load_registry_from(&reg_path), reg);

        let legacy = r#"{"workspaces":[{"id":"legacy","root":"/tmp/legacy"}]}"#;
        std::fs::write(&reg_path, legacy).unwrap();
        let loaded_legacy = load_registry_from(&reg_path);
        assert_eq!(loaded_legacy.workspaces.len(), 1);
        assert_eq!(loaded_legacy.workspaces[0].id, "legacy");
        assert!(loaded_legacy.workspaces[0].machine.is_none());
        assert!(loaded_legacy.workspaces[0].remote_ws_id.is_none());

        assert_eq!(
            validate_machine_name("nhons-macbook-pro").unwrap(),
            "nhons-macbook-pro"
        );
        assert_eq!(validate_machine_name("box_1.local").unwrap(), "box_1.local");
        for bad in ["", "   ", "-evil", "--on", "..", ".", "a b", "a/b", "a;ls"] {
            assert!(
                validate_machine_name(bad).is_err(),
                "expected rejection for machine {bad:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn summary_json_omits_auth_profile_secrets() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "corp".into(),
            AuthProfile {
                env: HashMap::from([("GH_TOKEN".into(), "ghp_super_secret_token".into())]),
            },
        );
        let cfg = MachineConfig {
            machine_id: "pc-a".into(),
            hc_name: "mac-studio".into(),
            max_swarms: 4,
            capabilities: vec!["ios-sim".into()],
            heavy_lock: String::new(),
            state_repo: Some("git@github.com:org/state.git".into()),
            profiles,
        };
        let summary = summary_json(&cfg);
        assert_eq!(summary["machine_id"], "pc-a");
        assert_eq!(summary["heavy_locked"], false);
        assert!(summary.get("profiles").is_none());
        assert!(!summary.to_string().contains("ghp_super_secret_token"));
    }
}
