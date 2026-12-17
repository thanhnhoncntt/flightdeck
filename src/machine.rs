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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,
}

fn is_valid_remote_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.starts_with('-')
        && !host.contains("..")
        && host.chars().any(|c| c.is_ascii_alphanumeric())
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

fn normalize_remote_path(raw: &str) -> Option<String> {
    let without_query = raw.split(['?', '#']).next().unwrap_or("");
    if without_query.contains('\\') {
        return None;
    }
    let lowered = without_query.trim_matches('/').to_ascii_lowercase();
    let stripped = lowered
        .strip_suffix(".git")
        .unwrap_or(&lowered)
        .trim_end_matches('/');
    if stripped.is_empty() {
        return None;
    }
    let mut segments = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
        {
            return None;
        }
        segments.push(seg);
    }
    Some(segments.join("/"))
}

/// Normalizes a git remote URL (SSH, HTTPS, or custom-port SSH) into a canonical lowercase
/// `<host>/<path>` key with credentials, ports, `.git`, and trailing slashes stripped.
pub fn normalize_git_remote_key(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
        || trimmed.starts_with('/')
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with("~/")
    {
        return None;
    }

    if let Some((scheme, rest)) = trimmed.split_once("://") {
        if scheme.is_empty()
            || scheme.eq_ignore_ascii_case("file")
            || !scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return None;
        }
        let (authority, raw_path) = rest.split_once('/')?;
        if authority.is_empty() {
            return None;
        }
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = if let Some(stripped) = host_port.strip_prefix('[') {
            stripped.split(']').next().unwrap_or("")
        } else {
            host_port.split(':').next().unwrap_or("")
        }
        .to_ascii_lowercase();
        if !is_valid_remote_host(&host) {
            return None;
        }
        let path = normalize_remote_path(raw_path)?;
        return Some(format!("{host}/{path}"));
    }

    let (left, right) = trimmed.split_once(':')?;
    if left.is_empty() || right.is_empty() || left.contains('/') {
        return None;
    }
    let host = left.rsplit('@').next().unwrap_or(left).to_ascii_lowercase();
    if !is_valid_remote_host(&host) {
        return None;
    }
    let path = normalize_remote_path(right)?;
    Some(format!("{host}/{path}"))
}

/// Validates a `state_repo` URL or local path, rejecting empty values, leading `-`,
/// whitespace/control chars, git remote helpers (`ext::`), and embedded HTTP(S)/password credentials.
pub fn validate_state_repo_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
    {
        return Err(format!("invalid state_repo {raw:?}"));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("ext::") || lower.starts_with("fd::") {
        return Err(format!("invalid state_repo {raw:?}: unsafe git helper"));
    }
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let authority = rest.split('/').next().unwrap_or("");
        if let Some((userinfo, _)) = authority.rsplit_once('@')
            && (scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || userinfo.contains(':'))
        {
            return Err(
                "state_repo must not embed credentials/userinfo; use SSH keys, credential helper, or an AuthProfile"
                    .into(),
            );
        }
    } else if let Some((userinfo, rest)) = trimmed.split_once('@')
        && !userinfo.contains('/')
        && rest.contains(':')
        && userinfo.contains(':')
    {
        return Err(
            "state_repo must not embed credentials/userinfo; use SSH keys, credential helper, or an AuthProfile"
                .into(),
        );
    }
    Ok(trimmed.to_string())
}

/// Redacts embedded credentials/userinfo from a git repository URL before displaying it in UI/JSON.
pub fn redact_repo_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let (authority, tail) = match rest.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (rest, None),
        };
        if let Some((userinfo, host_port)) = authority.rsplit_once('@')
            && (scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || userinfo.contains(':'))
        {
            return match tail {
                Some(p) => format!("{scheme}://{host_port}/{p}"),
                None => format!("{scheme}://{host_port}"),
            };
        }
        return trimmed.to_string();
    }
    if let Some((userinfo, rest)) = trimmed.split_once('@')
        && !userinfo.contains('/')
        && rest.contains(':')
        && userinfo.contains(':')
    {
        let user = userinfo.split(':').next().unwrap_or("git");
        return format!("{user}@{rest}");
    }
    trimmed.to_string()
}

/// Validates and persists `state_repo` in `machine.json` at `path`.
pub fn set_state_repo(path: &Path, url: Option<String>) -> Result<MachineConfig, String> {
    let validated = match url {
        None => None,
        Some(raw) => Some(validate_state_repo_url(&raw)?),
    };
    let mut cfg = load_machine_from(path);
    cfg.state_repo = validated;
    save_machine_to(path, &cfg)?;
    Ok(cfg)
}

/// Validates and persists `max_swarms` (`1..=12`) in `machine.json` at `path`.
pub fn set_max_swarms(path: &Path, n: u32) -> Result<MachineConfig, String> {
    if !(1..=12).contains(&n) {
        return Err(format!("max_swarms must be between 1 and 12 (got {n})"));
    }
    let mut cfg = load_machine_from(path);
    cfg.max_swarms = n;
    save_machine_to(path, &cfg)?;
    Ok(cfg)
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
                project_key: None,
            }],
        };
        save_registry_to(&reg_path, &reg).unwrap();
        let saved_raw = std::fs::read_to_string(&reg_path).unwrap();
        assert!(!saved_raw.contains("\"machine\""));
        assert!(!saved_raw.contains("\"remote_ws_id\""));
        assert!(!saved_raw.contains("\"project_key\""));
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

    #[test]
    fn normalize_git_remote_key_and_set_state_repo() {
        assert_eq!(
            normalize_git_remote_key("git@github.com:Org/Repo.git").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_git_remote_key("https://github.com/Org/Repo.git").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_git_remote_key("https://user:secret@GITHUB.COM/Org/Repo/").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_git_remote_key("ssh://git@gitlab.example.com:2222/team/sub/repo.git")
                .as_deref(),
            Some("gitlab.example.com/team/sub/repo")
        );
        assert_eq!(
            normalize_git_remote_key("git@github.com:ThanhNhonCNTT/ShopMS.GIT").as_deref(),
            Some("github.com/thanhnhoncntt/shopms")
        );

        for bad in [
            "",
            "   ",
            "/tmp/local/repo",
            "./relative/repo",
            "file:///tmp/repo.git",
            "https://github.com/",
            "https://github.com/.git",
            "git@:org/repo",
            "not-a-url",
            "https://github.com/org/../repo",
            "https://github.com/org/repo with space",
        ] {
            assert_eq!(
                normalize_git_remote_key(bad),
                None,
                "expected None for {bad:?}"
            );
        }

        let root = temp_dir("state-repo");
        let cfg_path = root.join("machine.json");
        for bad in [
            "",
            "   ",
            "-evil",
            "git@github.com:a/b bad",
            "a\nb",
            "ext::sh -c id",
            "https://user:TOKEN@github.com/org/state.git",
            "https://ghp_secret@github.com/org/state.git",
            "ssh://git:pass@gitlab.example.com/org/state.git",
            "git:pass@github.com:org/state.git",
        ] {
            assert!(
                set_state_repo(&cfg_path, Some(bad.into())).is_err(),
                "expected rejection for {bad:?}"
            );
        }
        assert_eq!(
            redact_repo_url("https://user:SECRET@github.com/org/state.git"),
            "https://github.com/org/state.git"
        );
        assert_eq!(
            redact_repo_url("https://ghp_secret@github.com/org/state.git"),
            "https://github.com/org/state.git"
        );
        assert_eq!(
            redact_repo_url("ssh://git:secret@gitlab.example.com:2222/org/state.git"),
            "ssh://gitlab.example.com:2222/org/state.git"
        );
        assert_eq!(
            redact_repo_url("git@github.com:org/state.git"),
            "git@github.com:org/state.git"
        );
        assert_eq!(
            redact_repo_url("ssh://git@gitlab.example.com:2222/org/state.git"),
            "ssh://git@gitlab.example.com:2222/org/state.git"
        );
        let saved = set_state_repo(
            &cfg_path,
            Some("git@github.com:thanhnhoncntt/flightdeck-state.git".into()),
        )
        .unwrap();
        assert_eq!(
            saved.state_repo.as_deref(),
            Some("git@github.com:thanhnhoncntt/flightdeck-state.git")
        );
        assert_eq!(load_machine_from(&cfg_path).state_repo, saved.state_repo);

        let cleared = set_state_repo(&cfg_path, None).unwrap();
        assert!(cleared.state_repo.is_none());
        assert!(load_machine_from(&cfg_path).state_repo.is_none());

        assert!(set_max_swarms(&cfg_path, 0).is_err());
        assert!(set_max_swarms(&cfg_path, 13).is_err());
        let bumped = set_max_swarms(&cfg_path, 4).unwrap();
        assert_eq!(bumped.max_swarms, 4);
        assert_eq!(load_machine_from(&cfg_path).max_swarms, 4);
        let _ = std::fs::remove_dir_all(&root);
    }
}
