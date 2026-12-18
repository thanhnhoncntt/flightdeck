//! Hybrid Git State Repo sync engine: isolated cache clone, non-destructive 3-way card merge,
//! offline ID collision protection, single auto-rebase push retry, and non-blocking peer poke.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    BoardConfig, BoardStore, Card, CardStep, ColumnDef, DecisionGate, EvidenceBadge, ExecTrack,
    PendingAsk, ProjectManifest, ScreenshotRef, SyncStateInfo, effective_project_key, fnv1a_64,
    load_board, load_manifest, next_card_id, remote_board, safe_card_filename, write_card,
    write_typed_json,
};
use crate::board_ops;
use crate::machine::{self, AuthProfile, MachineConfig};
use crate::paths;

const GIT_TIMEOUT_SECS: u64 = 30;

/// Summary report emitted after synchronizing a workspace with its configured `state_repo`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSyncReport {
    pub workspace_id: String,
    pub board_slug: String,
    pub pulled: usize,
    pub pushed: usize,
    pub conflicts_rebased: usize,
    pub status: String,
    pub note: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Tombstones {
    #[serde(default)]
    deleted: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SyncedColumns {
    columns: Vec<ColumnDef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at_ms: Option<u64>,
}

struct CloneLock(File);

impl CloneLock {
    fn acquire(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("failed to open sync lock {}: {e}", path.display()))?;
        let fd = file.as_raw_fd();
        loop {
            // SAFETY: `fd` belongs to `file` and stays open for the lifetime of this guard.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self(file));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("failed to lock {}: {err}", path.display()));
        }
    }
}

impl Drop for CloneLock {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an open file descriptor locked by this guard.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Resolves the effective `state_repo` URL/path: explicit `manifest.state_repo` always opts in;
/// machine-level `machine.state_repo` is inherited ONLY when `manifest.sync_enabled == true`
/// and the workspace is not in the `Company` group.
pub fn effective_state_repo(manifest: &ProjectManifest, machine: &MachineConfig) -> Option<String> {
    if let Some(ws_repo) = manifest
        .state_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(ws_repo.to_string());
    }
    if !manifest.sync_enabled || manifest.group.trim().eq_ignore_ascii_case("company") {
        return None;
    }
    machine
        .state_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolves the effective `state_repo` for a local workspace checkout, additionally requiring a
/// non-empty git `project_key` (via `effective_project_key`) before inheriting `machine.state_repo`.
pub fn effective_state_repo_for(
    root: &Path,
    manifest: &ProjectManifest,
    machine: &MachineConfig,
) -> Option<String> {
    if let Some(ws_repo) = manifest
        .state_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(ws_repo.to_string());
    }
    effective_project_key(root, manifest)?;
    effective_state_repo(manifest, machine)
}

/// Derives a deterministic `[a-z0-9-]` board slug from `project_key` (or `fallback_ws_id`).
pub fn board_slug_for(project_key: Option<&str>, fallback_ws_id: &str) -> String {
    let raw = project_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_ws_id);
    sanitize_board_slug(raw)
}

fn sanitize_board_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "board".into()
    } else {
        trimmed.to_string()
    }
}

fn validate_state_repo(raw: &str) -> Result<String, String> {
    let valid = machine::validate_state_repo_url(raw)?;
    Ok(paths::expand_tilde(&valid))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct LastSyncedStore {
    #[serde(default)]
    commits: BTreeMap<String, String>,
}

fn last_synced_key(board_slug: &str, ws_root: &Path) -> String {
    format!("{board_slug}::{}", ws_root.to_string_lossy())
}

fn load_last_synced_commit(path: &Path, board_slug: &str, ws_root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let store: LastSyncedStore = serde_json::from_str(&text).ok()?;
    store
        .commits
        .get(&last_synced_key(board_slug, ws_root))
        .cloned()
        .filter(|s| !s.trim().is_empty())
}

fn save_last_synced_commit(
    path: &Path,
    board_slug: &str,
    ws_root: &Path,
    commit_sha: &str,
) -> Result<(), String> {
    let mut store = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<LastSyncedStore>(&text).ok())
        .unwrap_or_default();
    store.commits.insert(
        last_synced_key(board_slug, ws_root),
        commit_sha.trim().to_string(),
    );
    write_typed_json(path, &store)
}

fn load_base_card(
    clone_dir: &Path,
    base_commit: Option<&str>,
    board_slug: &str,
    card_id: &str,
) -> Option<Card> {
    let commit = base_commit.map(str::trim).filter(|s| !s.is_empty())?;
    let spec = format!(
        "{commit}:boards/{board_slug}/cards/{}.md",
        safe_card_filename(card_id)
    );
    let raw = run_git_non_interactive(
        Command::new("git")
            .arg("-C")
            .arg(clone_dir)
            .args(["show", &spec]),
        None,
    )
    .ok()?;
    parse_card_markdown(&raw)
}

pub(crate) fn record_local_tombstone(
    ws_root: &Path,
    card_id: &str,
    now_ms: u64,
) -> Result<(), String> {
    let path = ws_root.join(".flightdeck/tombstones.json");
    let mut tomb = load_tombstones(&path);
    tomb.deleted
        .entry(card_id.to_string())
        .and_modify(|ts| *ts = (*ts).max(now_ms))
        .or_insert(now_ms);
    write_typed_json(&path, &tomb)
}

fn repo_cache_slug(repo_url: &str) -> String {
    let prefix = sanitize_board_slug(
        repo_url
            .rsplit('/')
            .next()
            .unwrap_or(repo_url)
            .trim_end_matches(".git"),
    );
    let short_prefix: String = prefix.chars().take(24).collect();
    let hash = fnv1a_64(repo_url.as_bytes());
    format!("{short_prefix}-{hash:016x}")
}

fn resolve_sync_profile<'a>(
    manifest: &ProjectManifest,
    machine_cfg: &'a MachineConfig,
) -> Option<&'a AuthProfile> {
    manifest
        .profile
        .as_deref()
        .and_then(|name| machine_cfg.profiles.get(name))
        .or_else(|| machine_cfg.profiles.get("state"))
}

fn run_git_non_interactive(
    cmd: &mut Command,
    profile: Option<&AuthProfile>,
) -> Result<String, String> {
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(p) = profile {
        board_ops::apply_auth_profile(cmd, p);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(GIT_TIMEOUT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_reader.join();
                    let _ = err_reader.join();
                    return Err(format!("git timed out after {GIT_TIMEOUT_SECS}s"));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(format!("git wait failed: {e}"));
            }
        }
    };

    let stdout_bytes = out_reader.join().unwrap_or_default();
    let stderr_bytes = err_reader.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        let detail = if stderr.is_empty() {
            stdout.trim().to_string()
        } else {
            stderr
        };
        return Err(format!("git failed: {detail}"));
    }
    Ok(stdout)
}

fn detect_remote_branch(clone_dir: &Path) -> Option<String> {
    if let Ok(raw) = run_git_non_interactive(
        Command::new("git").arg("-C").arg(clone_dir).args([
            "symbolic-ref",
            "--quiet",
            "refs/remotes/origin/HEAD",
        ]),
        None,
    ) && let Some(branch) = raw.trim().strip_prefix("refs/remotes/origin/")
        && !branch.is_empty()
    {
        return Some(branch.to_string());
    }

    for cand in ["main", "master"] {
        let ref_name = format!("refs/remotes/origin/{cand}");
        if run_git_non_interactive(
            Command::new("git")
                .arg("-C")
                .arg(clone_dir)
                .args(["show-ref", "--verify", "--quiet", &ref_name]),
            None,
        )
        .is_ok()
        {
            return Some(cand.to_string());
        }
    }

    let refs = run_git_non_interactive(
        Command::new("git").arg("-C").arg(clone_dir).args([
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/remotes/origin",
        ]),
        None,
    )
    .ok()?;
    refs.lines()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix("origin/"))
        .find(|b| !b.is_empty() && *b != "HEAD")
        .map(str::to_string)
}

fn ensure_clone_synced(
    repo_url: &str,
    clone_dir: &Path,
    profile: Option<&AuthProfile>,
) -> Result<String, String> {
    if !clone_dir.join(".git").exists() {
        if clone_dir.exists() {
            let _ = std::fs::remove_dir_all(clone_dir);
        }
        if let Some(parent) = clone_dir.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        run_git_non_interactive(
            Command::new("git")
                .args(["clone", "--quiet", "--"])
                .arg(repo_url)
                .arg(clone_dir),
            profile,
        )?;
    } else {
        let _ = run_git_non_interactive(
            Command::new("git")
                .arg("-C")
                .arg(clone_dir)
                .args(["remote", "set-url", "origin", "--", repo_url]),
            None,
        );
        run_git_non_interactive(
            Command::new("git")
                .arg("-C")
                .arg(clone_dir)
                .args(["fetch", "--prune", "origin"]),
            profile,
        )?;
    }

    if let Some(branch) = detect_remote_branch(clone_dir) {
        let remote_ref = format!("origin/{branch}");
        run_git_non_interactive(
            Command::new("git").arg("-C").arg(clone_dir).args([
                "checkout",
                "-B",
                &branch,
                &remote_ref,
            ]),
            None,
        )?;
        let _ = run_git_non_interactive(
            Command::new("git")
                .arg("-C")
                .arg(clone_dir)
                .args(["clean", "-fd"]),
            None,
        );
        Ok(branch)
    } else {
        let _ = run_git_non_interactive(
            Command::new("git").arg("-C").arg(clone_dir).args([
                "symbolic-ref",
                "HEAD",
                "refs/heads/main",
            ]),
            None,
        );
        Ok("main".into())
    }
}

fn reset_clone_to_remote(
    clone_dir: &Path,
    fallback_branch: &str,
    profile: Option<&AuthProfile>,
) -> Result<String, String> {
    run_git_non_interactive(
        Command::new("git")
            .arg("-C")
            .arg(clone_dir)
            .args(["fetch", "--prune", "origin"]),
        profile,
    )?;
    let branch = detect_remote_branch(clone_dir).unwrap_or_else(|| fallback_branch.to_string());
    let remote_ref = format!("origin/{branch}");
    run_git_non_interactive(
        Command::new("git")
            .arg("-C")
            .arg(clone_dir)
            .args(["checkout", "-B", &branch, &remote_ref]),
        None,
    )?;
    let _ = run_git_non_interactive(
        Command::new("git")
            .arg("-C")
            .arg(clone_dir)
            .args(["clean", "-fd"]),
        None,
    );
    Ok(branch)
}

fn is_push_conflict_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("non-fast-forward")
        || lower.contains("rejected")
        || lower.contains("fetch first")
        || lower.contains("failed to push some refs")
        || lower.contains("cannot lock ref")
}

fn file_mtime_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn format_card_markdown(card: &Card) -> Result<String, String> {
    let frontmatter = serde_json::to_string_pretty(card).map_err(|e| e.to_string())?;
    let mut out = String::with_capacity(frontmatter.len() + 256);
    out.push_str("---\n");
    out.push_str(&frontmatter);
    out.push_str("\n---\n\n");
    out.push_str(&format!("# {}: {}\n\n", card.id, card.title));
    out.push_str(&format!("- Column: `{}`\n", card.col));
    if !card.scopes.is_empty() {
        out.push_str(&format!("- Scopes: `{}`\n", card.scopes.join("`, `")));
    }
    if let Some(ref ext) = card.external_ref {
        out.push_str(&format!("- Ref: `{ext}`\n"));
    }
    if !card.brief.is_empty() {
        out.push_str("\n## Brief\n\n");
        for line in &card.brief {
            out.push_str(&format!("- {line}\n"));
        }
    }
    if card.summary_changed.is_some()
        || card.summary_verified.is_some()
        || card.summary_risk.is_some()
    {
        out.push_str("\n## Summary\n\n");
        if let Some(ref s) = card.summary_changed {
            out.push_str(&format!("- Changed: {s}\n"));
        }
        if let Some(ref s) = card.summary_verified {
            out.push_str(&format!("- Verified: {s}\n"));
        }
        if let Some(ref s) = card.summary_risk {
            out.push_str(&format!("- Risk: {s}\n"));
        }
    }
    Ok(out)
}

fn parse_card_markdown(text: &str) -> Option<Card> {
    let trimmed = text.trim_start_matches('\u{feff}');
    let rest = trimmed
        .strip_prefix("---\r\n")
        .or_else(|| trimmed.strip_prefix("---\n"))?;
    let end_idx = rest.find("\n---").or_else(|| rest.find("\r\n---"))?;
    let json_block = rest[..end_idx].trim();
    let card: Card = serde_json::from_str(json_block).ok()?;
    (!card.id.trim().is_empty()).then_some(card)
}

fn load_remote_cards(cards_dir: &Path) -> BTreeMap<String, (Card, PathBuf, u64)> {
    let mut map = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(cards_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Some(card) = parse_card_markdown(&text)
        {
            let mtime = file_mtime_ms(&path);
            map.insert(card.id.clone(), (card, path, mtime));
        }
    }
    map
}

fn load_cards_strict(ws_root: &Path) -> Result<Vec<(Card, PathBuf)>, String> {
    let dir = ws_root.join(".flightdeck/tasks");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let entries =
        std::fs::read_dir(&dir).map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
    let mut cards = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("corrupt card file {}: {e}", path.display()))?;
        let card: Card = serde_json::from_str(&text)
            .map_err(|e| format!("corrupt card file {}: {e}", path.display()))?;
        if card.id.trim().is_empty() {
            return Err(format!("corrupt card file {}: empty id", path.display()));
        }
        cards.push((card, path));
    }
    Ok(cards)
}

fn load_tombstones(path: &Path) -> Tombstones {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn card_recency_ms(card: &Card, mtime_ms: u64) -> u64 {
    card.updated_at_ms
        .or(card.last_activity_ms)
        .or(card.started_at_ms)
        .or(card.created_at_ms)
        .unwrap_or(mtime_ms)
}

fn card_created_ms(card: &Card, mtime_ms: u64) -> u64 {
    card.created_at_ms
        .or(card.started_at_ms)
        .or(card.updated_at_ms)
        .unwrap_or(mtime_ms)
}

fn cards_semantically_equal(a: &Card, b: &Card) -> bool {
    a.id == b.id
        && a.title == b.title
        && a.col == b.col
        && a.scopes == b.scopes
        && a.needs == b.needs
        && a.owner_machine == b.owner_machine
        && a.attempt_epoch == b.attempt_epoch
        && a.last_writer_model == b.last_writer_model
        && a.head_sha == b.head_sha
        && a.stale_evidence == b.stale_evidence
        && a.hold_reason == b.hold_reason
        && a.tracks == b.tracks
        && a.evidence == b.evidence
        && a.screenshots == b.screenshots
        && a.decisions == b.decisions
        && a.asks == b.asks
        && a.brief == b.brief
        && a.steps == b.steps
        && a.external_ref == b.external_ref
        && a.summary_changed == b.summary_changed
        && a.summary_verified == b.summary_verified
        && a.summary_risk == b.summary_risk
        && a.priority == b.priority
}

fn is_same_logical_card(local: &Card, remote: &Card) -> bool {
    if local.external_ref.is_some() && local.external_ref == remote.external_ref {
        return true;
    }
    if local.created_at_ms.is_some() && local.created_at_ms == remote.created_at_ms {
        return true;
    }
    if local.title.trim().eq_ignore_ascii_case(remote.title.trim()) {
        return true;
    }
    if !local.steps.is_empty()
        && !remote.steps.is_empty()
        && local.steps.first() == remote.steps.first()
    {
        return true;
    }
    false
}

fn manifest_synced_fields_equal(a: &ProjectManifest, b: &ProjectManifest) -> bool {
    a.name == b.name
        && a.group == b.group
        && a.project_key == b.project_key
        && a.isolation == b.isolation
        && a.mode_label == b.mode_label
        && a.scopes == b.scopes
        && a.repos == b.repos
        && a.max_attempts == b.max_attempts
        && a.autopilot == b.autopilot
        && a.orchestration_mode == b.orchestration_mode
        && a.coordinator_terminal == b.coordinator_terminal
        && a.coordinator_tool == b.coordinator_tool
        && a.autopilot_tool == b.autopilot_tool
        && a.autopilot_review_tool == b.autopilot_review_tool
        && a.autopilot_timeout_mins == b.autopilot_timeout_mins
        && a.autopilot_machine == b.autopilot_machine
        && a.autopilot_workers == b.autopilot_workers
        && a.allow_parallel_scopes == b.allow_parallel_scopes
        && a.autopilot_skip_permissions == b.autopilot_skip_permissions
        && a.gh_repo == b.gh_repo
        && a.gh_label == b.gh_label
        && a.id_prefix == b.id_prefix
}

fn apply_synced_manifest_fields(local: &mut ProjectManifest, remote: &ProjectManifest) {
    local.name = remote.name.clone();
    local.group = remote.group.clone();
    if remote.project_key.is_some() {
        local.project_key = remote.project_key.clone();
    }
    local.isolation = remote.isolation;
    local.mode_label = remote.mode_label.clone();
    local.scopes = remote.scopes.clone();
    if !remote.repos.is_empty() {
        local.repos = remote.repos.clone();
    }
    local.max_attempts = remote.max_attempts;
    local.autopilot = remote.autopilot;
    local.orchestration_mode = remote.orchestration_mode;
    local.coordinator_terminal = remote.coordinator_terminal.clone();
    local.coordinator_tool = remote.coordinator_tool.clone();
    local.autopilot_tool = remote.autopilot_tool.clone();
    local.autopilot_review_tool = remote.autopilot_review_tool.clone();
    local.autopilot_timeout_mins = remote.autopilot_timeout_mins;
    local.autopilot_machine = remote.autopilot_machine.clone();
    local.autopilot_workers = remote.autopilot_workers;
    local.allow_parallel_scopes = remote.allow_parallel_scopes;
    local.autopilot_skip_permissions = remote.autopilot_skip_permissions;
    local.gh_repo = remote.gh_repo.clone();
    local.gh_label = remote.gh_label.clone();
    local.id_prefix = remote.id_prefix.clone();
}

fn pick_scalar<T: PartialEq + Clone>(
    base: Option<&T>,
    local: &T,
    remote: &T,
    local_wins_tie: bool,
) -> T {
    if local == remote {
        return local.clone();
    }
    if let Some(b) = base {
        if local == b {
            return remote.clone();
        }
        if remote == b {
            return local.clone();
        }
    }
    if local_wins_tie {
        local.clone()
    } else {
        remote.clone()
    }
}

fn pick_opt_scalar<T: PartialEq + Clone>(
    base: Option<&Option<T>>,
    local: &Option<T>,
    remote: &Option<T>,
    local_wins_tie: bool,
) -> Option<T> {
    if local == remote {
        return local.clone();
    }
    if let Some(b) = base {
        if local == b {
            return remote.clone();
        }
        if remote == b {
            return local.clone();
        }
    } else if local.is_some() != remote.is_some() {
        return local.clone().or_else(|| remote.clone());
    }
    if local_wins_tie {
        local.clone()
    } else {
        remote.clone()
    }
}

fn merge_string_vec(base: Option<&[String]>, local: &[String], remote: &[String]) -> Vec<String> {
    if local == remote {
        return local.to_vec();
    }
    if let Some(b) = base {
        if local == b {
            return remote.to_vec();
        }
        if remote == b {
            return local.to_vec();
        }
        let mut out = Vec::new();
        for item in b {
            if local.contains(item) && remote.contains(item) && !out.contains(item) {
                out.push(item.clone());
            }
        }
        for item in local {
            if !b.contains(item) && !out.contains(item) {
                out.push(item.clone());
            }
        }
        for item in remote {
            if !b.contains(item) && !out.contains(item) {
                out.push(item.clone());
            }
        }
        return out;
    }
    let mut out = local.to_vec();
    for item in remote {
        if !out.contains(item) {
            out.push(item.clone());
        }
    }
    out
}

fn merge_steps(local: &[CardStep], remote: &[CardStep], local_wins_tie: bool) -> Vec<CardStep> {
    if local == remote {
        return local.to_vec();
    }
    let step_key = |s: &CardStep| {
        (
            s.name.clone(),
            s.status.clone(),
            s.summary.clone(),
            s.log.clone(),
        )
    };
    let (first, second) = if local_wins_tie {
        (remote, local)
    } else {
        (local, remote)
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(first.len() + second.len());
    for s in first.iter().chain(second.iter()) {
        if seen.insert(step_key(s)) {
            out.push(s.clone());
        }
    }
    out
}

fn track_key(t: &ExecTrack) -> String {
    let lbl = t.label.trim();
    if !lbl.is_empty() {
        return lbl.to_ascii_lowercase();
    }
    let repo = t.repo.trim();
    if !repo.is_empty() {
        return repo.to_ascii_lowercase();
    }
    t.terminal
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn merge_single_track(
    base: Option<&ExecTrack>,
    local: &ExecTrack,
    remote: &ExecTrack,
    local_wins_tie: bool,
) -> ExecTrack {
    let pick_str = |b: Option<&String>, l: &String, r: &String| -> String {
        if l == r {
            return l.clone();
        }
        if let Some(bv) = b {
            if l == bv {
                return r.clone();
            }
            if r == bv {
                return l.clone();
            }
        } else {
            if l.trim().is_empty() && !r.trim().is_empty() {
                return r.clone();
            }
            if r.trim().is_empty() && !l.trim().is_empty() {
                return l.clone();
            }
        }
        if local_wins_tie { l.clone() } else { r.clone() }
    };

    ExecTrack {
        label: pick_str(base.map(|b| &b.label), &local.label, &remote.label),
        status: pick_str(base.map(|b| &b.status), &local.status, &remote.status),
        repo: pick_str(base.map(|b| &b.repo), &local.repo, &remote.repo),
        branch: pick_str(base.map(|b| &b.branch), &local.branch, &remote.branch),
        worktree: pick_str(base.map(|b| &b.worktree), &local.worktree, &remote.worktree),
        merge: pick_opt_scalar(
            base.map(|b| &b.merge),
            &local.merge,
            &remote.merge,
            local_wins_tie,
        ),
        pr: pick_opt_scalar(base.map(|b| &b.pr), &local.pr, &remote.pr, local_wins_tie),
        after: merge_string_vec(
            base.map(|b| b.after.as_slice()),
            &local.after,
            &remote.after,
        ),
        terminal: pick_opt_scalar(
            base.map(|b| &b.terminal),
            &local.terminal,
            &remote.terminal,
            local_wins_tie,
        ),
    }
}

fn merge_tracks(
    base: Option<&[ExecTrack]>,
    local: &[ExecTrack],
    remote: &[ExecTrack],
    local_wins_tie: bool,
) -> Vec<ExecTrack> {
    if local == remote {
        return local.to_vec();
    }
    if let Some(b) = base {
        if local == b {
            return remote.to_vec();
        }
        if remote == b {
            return local.to_vec();
        }
    }
    let mut base_map: BTreeMap<String, &ExecTrack> = BTreeMap::new();
    if let Some(b) = base {
        for t in b {
            base_map.insert(track_key(t), t);
        }
    }
    let local_map: BTreeMap<String, &ExecTrack> = local.iter().map(|t| (track_key(t), t)).collect();
    let remote_map: BTreeMap<String, &ExecTrack> =
        remote.iter().map(|t| (track_key(t), t)).collect();

    let mut keys = Vec::new();
    for t in remote.iter().chain(local.iter()) {
        let k = track_key(t);
        if !keys.contains(&k) {
            keys.push(k);
        }
    }

    let mut out = Vec::new();
    for k in keys {
        let bt = base_map.get(&k).copied();
        match (local_map.get(&k).copied(), remote_map.get(&k).copied()) {
            (Some(lt), Some(rt)) => out.push(merge_single_track(bt, lt, rt, local_wins_tie)),
            (Some(lt), None) => {
                if bt.is_none_or(|b| b != lt) {
                    out.push(lt.clone());
                }
            }
            (None, Some(rt)) => {
                if bt.is_none_or(|b| b != rt) {
                    out.push(rt.clone());
                }
            }
            (None, None) => {}
        }
    }
    out
}

fn merge_evidence(
    base: Option<&[EvidenceBadge]>,
    local: &[EvidenceBadge],
    remote: &[EvidenceBadge],
    local_wins_tie: bool,
) -> Vec<EvidenceBadge> {
    if local == remote {
        return local.to_vec();
    }
    if let Some(b) = base {
        if local == b {
            return remote.to_vec();
        }
        if remote == b {
            return local.to_vec();
        }
    }
    let mut base_map: BTreeMap<&str, &EvidenceBadge> = BTreeMap::new();
    if let Some(b) = base {
        for ev in b {
            base_map.insert(ev.text.as_str(), ev);
        }
    }
    let local_map: BTreeMap<&str, &EvidenceBadge> =
        local.iter().map(|e| (e.text.as_str(), e)).collect();
    let remote_map: BTreeMap<&str, &EvidenceBadge> =
        remote.iter().map(|e| (e.text.as_str(), e)).collect();

    let mut keys: Vec<&str> = Vec::new();
    for ev in remote.iter().chain(local.iter()) {
        if !keys.contains(&ev.text.as_str()) {
            keys.push(ev.text.as_str());
        }
    }

    let mut out = Vec::new();
    for k in keys {
        let be = base_map.get(k).copied();
        match (local_map.get(k).copied(), remote_map.get(k).copied()) {
            (Some(le), Some(re)) => {
                let ok = pick_scalar(be.map(|b| &b.ok), &le.ok, &re.ok, local_wins_tie);
                out.push(EvidenceBadge {
                    text: le.text.clone(),
                    ok,
                });
            }
            (Some(le), None) => {
                if be.is_none_or(|b| b != le) {
                    out.push(le.clone());
                }
            }
            (None, Some(re)) => {
                if be.is_none_or(|b| b != re) {
                    out.push(re.clone());
                }
            }
            (None, None) => {}
        }
    }
    out
}

fn merge_screenshots(
    base: Option<&[ScreenshotRef]>,
    local: &[ScreenshotRef],
    remote: &[ScreenshotRef],
) -> Vec<ScreenshotRef> {
    if local == remote {
        return local.to_vec();
    }
    if let Some(b) = base {
        if local == b {
            return remote.to_vec();
        }
        if remote == b {
            return local.to_vec();
        }
    }
    let shot_key = |s: &ScreenshotRef| (s.label.clone(), s.path.clone());
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for s in remote.iter().chain(local.iter()) {
        if seen.insert(shot_key(s)) {
            out.push(s.clone());
        }
    }
    out
}

fn merge_decisions(
    base: Option<&[DecisionGate]>,
    local: &[DecisionGate],
    remote: &[DecisionGate],
    local_wins_tie: bool,
) -> Vec<DecisionGate> {
    if local == remote {
        return local.to_vec();
    }
    if let Some(b) = base {
        if local == b {
            return remote.to_vec();
        }
        if remote == b {
            return local.to_vec();
        }
    }
    let mut base_map: BTreeMap<&str, &DecisionGate> = BTreeMap::new();
    if let Some(b) = base {
        for d in b {
            base_map.insert(d.id.as_str(), d);
        }
    }
    let local_map: BTreeMap<&str, &DecisionGate> =
        local.iter().map(|d| (d.id.as_str(), d)).collect();
    let remote_map: BTreeMap<&str, &DecisionGate> =
        remote.iter().map(|d| (d.id.as_str(), d)).collect();

    let mut keys: Vec<&str> = Vec::new();
    for d in remote.iter().chain(local.iter()) {
        if !keys.contains(&d.id.as_str()) {
            keys.push(d.id.as_str());
        }
    }

    let mut out = Vec::new();
    for k in keys {
        let bd = base_map.get(k).copied();
        match (local_map.get(k).copied(), remote_map.get(k).copied()) {
            (Some(ld), Some(rd)) => {
                let picked = match (ld.picked, rd.picked) {
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    _ => pick_opt_scalar(
                        bd.map(|b| &b.picked),
                        &ld.picked,
                        &rd.picked,
                        local_wins_tie,
                    ),
                };
                out.push(DecisionGate {
                    id: ld.id.clone(),
                    title: pick_scalar(bd.map(|b| &b.title), &ld.title, &rd.title, local_wins_tie),
                    options: pick_scalar(
                        bd.map(|b| &b.options),
                        &ld.options,
                        &rd.options,
                        local_wins_tie,
                    ),
                    picked,
                });
            }
            (Some(ld), None) => {
                if bd.is_none_or(|b| b != ld) {
                    out.push(ld.clone());
                }
            }
            (None, Some(rd)) => {
                if bd.is_none_or(|b| b != rd) {
                    out.push(rd.clone());
                }
            }
            (None, None) => {}
        }
    }
    out
}

fn merge_asks(
    base: Option<&[PendingAsk]>,
    local: &[PendingAsk],
    remote: &[PendingAsk],
    local_wins_tie: bool,
) -> Vec<PendingAsk> {
    if local == remote {
        return local.to_vec();
    }
    if let Some(b) = base {
        if local == b {
            return remote.to_vec();
        }
        if remote == b {
            return local.to_vec();
        }
    }
    let mut base_map: BTreeMap<&str, &PendingAsk> = BTreeMap::new();
    if let Some(b) = base {
        for a in b {
            base_map.insert(a.id.as_str(), a);
        }
    }
    let local_map: BTreeMap<&str, &PendingAsk> = local.iter().map(|a| (a.id.as_str(), a)).collect();
    let remote_map: BTreeMap<&str, &PendingAsk> =
        remote.iter().map(|a| (a.id.as_str(), a)).collect();

    let mut keys: Vec<&str> = Vec::new();
    for a in remote.iter().chain(local.iter()) {
        if !keys.contains(&a.id.as_str()) {
            keys.push(a.id.as_str());
        }
    }

    let mut out = Vec::new();
    for k in keys {
        let ba = base_map.get(k).copied();
        match (local_map.get(k).copied(), remote_map.get(k).copied()) {
            (Some(la), Some(ra)) => {
                let (answer, answered_at_ms) = match (la.answered_at_ms, ra.answered_at_ms) {
                    (Some(ts), None) => (la.answer.clone(), Some(ts)),
                    (None, Some(ts)) => (ra.answer.clone(), Some(ts)),
                    _ => (
                        pick_opt_scalar(
                            ba.map(|b| &b.answer),
                            &la.answer,
                            &ra.answer,
                            local_wins_tie,
                        ),
                        pick_opt_scalar(
                            ba.map(|b| &b.answered_at_ms),
                            &la.answered_at_ms,
                            &ra.answered_at_ms,
                            local_wins_tie,
                        ),
                    ),
                };
                out.push(PendingAsk {
                    id: la.id.clone(),
                    from_terminal: pick_opt_scalar(
                        ba.map(|b| &b.from_terminal),
                        &la.from_terminal,
                        &ra.from_terminal,
                        local_wins_tie,
                    ),
                    question: pick_scalar(
                        ba.map(|b| &b.question),
                        &la.question,
                        &ra.question,
                        local_wins_tie,
                    ),
                    created_at_ms: la.created_at_ms.min(ra.created_at_ms),
                    answered_at_ms,
                    answer,
                    escalated_to_po: la.escalated_to_po || ra.escalated_to_po,
                });
            }
            (Some(la), None) => {
                if ba.is_none_or(|b| b != la) {
                    out.push(la.clone());
                }
            }
            (None, Some(ra)) => {
                if ba.is_none_or(|b| b != ra) {
                    out.push(ra.clone());
                }
            }
            (None, None) => {}
        }
    }
    out
}

fn merge_cards_3way(
    base: Option<&Card>,
    local: &Card,
    remote: &Card,
    local_wins_tie: bool,
    now_ms: u64,
) -> Card {
    let started_at_ms = match (local.started_at_ms, remote.started_at_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let last_activity_ms = match (local.last_activity_ms, remote.last_activity_ms) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let created_at_ms = match (local.created_at_ms, remote.created_at_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let merged_ts = match (local.updated_at_ms, remote.updated_at_ms) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => Some(now_ms),
    };

    Card {
        id: local.id.clone(),
        title: pick_scalar(
            base.map(|b| &b.title),
            &local.title,
            &remote.title,
            local_wins_tie,
        ),
        col: pick_scalar(
            base.map(|b| &b.col),
            &local.col,
            &remote.col,
            local_wins_tie,
        ),
        scopes: merge_string_vec(
            base.map(|b| b.scopes.as_slice()),
            &local.scopes,
            &remote.scopes,
        ),
        needs: merge_string_vec(
            base.map(|b| b.needs.as_slice()),
            &local.needs,
            &remote.needs,
        ),
        owner_machine: pick_opt_scalar(
            base.map(|b| &b.owner_machine),
            &local.owner_machine,
            &remote.owner_machine,
            local_wins_tie,
        ),
        attempt_epoch: local.attempt_epoch.max(remote.attempt_epoch),
        last_writer_model: pick_opt_scalar(
            base.map(|b| &b.last_writer_model),
            &local.last_writer_model,
            &remote.last_writer_model,
            local_wins_tie,
        ),
        head_sha: pick_opt_scalar(
            base.map(|b| &b.head_sha),
            &local.head_sha,
            &remote.head_sha,
            local_wins_tie,
        ),
        stale_evidence: pick_scalar(
            base.map(|b| &b.stale_evidence),
            &local.stale_evidence,
            &remote.stale_evidence,
            local_wins_tie,
        ),
        hold_reason: pick_opt_scalar(
            base.map(|b| &b.hold_reason),
            &local.hold_reason,
            &remote.hold_reason,
            local_wins_tie,
        ),
        tracks: merge_tracks(
            base.map(|b| b.tracks.as_slice()),
            &local.tracks,
            &remote.tracks,
            local_wins_tie,
        ),
        evidence: merge_evidence(
            base.map(|b| b.evidence.as_slice()),
            &local.evidence,
            &remote.evidence,
            local_wins_tie,
        ),
        screenshots: merge_screenshots(
            base.map(|b| b.screenshots.as_slice()),
            &local.screenshots,
            &remote.screenshots,
        ),
        decisions: merge_decisions(
            base.map(|b| b.decisions.as_slice()),
            &local.decisions,
            &remote.decisions,
            local_wins_tie,
        ),
        asks: merge_asks(
            base.map(|b| b.asks.as_slice()),
            &local.asks,
            &remote.asks,
            local_wins_tie,
        ),
        brief: merge_string_vec(
            base.map(|b| b.brief.as_slice()),
            &local.brief,
            &remote.brief,
        ),
        steps: merge_steps(&local.steps, &remote.steps, local_wins_tie),
        external_ref: pick_opt_scalar(
            base.map(|b| &b.external_ref),
            &local.external_ref,
            &remote.external_ref,
            local_wins_tie,
        ),
        summary_changed: pick_opt_scalar(
            base.map(|b| &b.summary_changed),
            &local.summary_changed,
            &remote.summary_changed,
            local_wins_tie,
        ),
        summary_verified: pick_opt_scalar(
            base.map(|b| &b.summary_verified),
            &local.summary_verified,
            &remote.summary_verified,
            local_wins_tie,
        ),
        summary_risk: pick_opt_scalar(
            base.map(|b| &b.summary_risk),
            &local.summary_risk,
            &remote.summary_risk,
            local_wins_tie,
        ),
        started_at_ms,
        last_activity_ms,
        created_at_ms,
        updated_at_ms: merged_ts,
        priority: pick_scalar(
            base.map(|b| &b.priority),
            &local.priority,
            &remote.priority,
            local_wins_tie,
        ),
    }
}

fn serialize_remote_project_json(manifest: &ProjectManifest, updated_at_ms: u64) -> Value {
    let mut val = serde_json::to_value(manifest).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.remove("profile");
        obj.insert("updated_at_ms".into(), json!(updated_at_ms));
    }
    val
}

fn load_remote_project(path: &Path) -> Option<(ProjectManifest, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let updated_at_ms = val["updated_at_ms"]
        .as_u64()
        .unwrap_or_else(|| file_mtime_ms(path));
    let manifest: ProjectManifest = serde_json::from_value(val).ok()?;
    Some((manifest, updated_at_ms))
}

fn load_remote_columns(path: &Path) -> Option<(BoardConfig, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: SyncedColumns = serde_json::from_str(&text).ok()?;
    let updated_at_ms = parsed.updated_at_ms.unwrap_or_else(|| file_mtime_ms(path));
    Some((
        BoardConfig {
            columns: parsed.columns,
        },
        updated_at_ms,
    ))
}

struct MergeCounts {
    pulled: usize,
    pushed: usize,
    conflicts_rebased: usize,
    local_changed: bool,
}

fn merge_workspace_and_board_dir(
    ws_root: &Path,
    clone_dir: &Path,
    board_slug: &str,
    base_commit: Option<&str>,
    project_key: Option<&str>,
) -> Result<MergeCounts, String> {
    let board_dir = clone_dir.join("boards").join(board_slug);
    let fd_dir = ws_root.join(".flightdeck");
    let local_project_path = fd_dir.join("project.json");
    let local_board_path = fd_dir.join("board.json");
    let local_tombstones_path = fd_dir.join("tombstones.json");

    let mut local_manifest = load_manifest(ws_root)?;
    if local_manifest.project_key.is_none()
        && let Some(pk) = project_key
    {
        local_manifest.project_key = Some(pk.to_string());
    }
    let mut local_board = load_board(ws_root)?;
    let local_cards_vec = load_cards_strict(ws_root)?;
    let mut local_cards: BTreeMap<String, (Card, PathBuf, u64)> = BTreeMap::new();
    for (card, path) in local_cards_vec {
        let mtime = file_mtime_ms(&path);
        local_cards.insert(card.id.clone(), (card, path, mtime));
    }

    let remote_project_path = board_dir.join("project.json");
    let remote_columns_path = board_dir.join("columns.json");
    let remote_cards_dir = board_dir.join("cards");
    let remote_tombstones_path = board_dir.join("tombstones.json");

    let remote_project = load_remote_project(&remote_project_path);
    let remote_columns = load_remote_columns(&remote_columns_path);
    let remote_cards = load_remote_cards(&remote_cards_dir);

    let local_tomb = load_tombstones(&local_tombstones_path);
    let remote_tomb = load_tombstones(&remote_tombstones_path);
    let mut merged_tomb = Tombstones::default();
    for (id, ts) in local_tomb.deleted.iter().chain(remote_tomb.deleted.iter()) {
        merged_tomb
            .deleted
            .entry(id.clone())
            .and_modify(|cur| *cur = (*cur).max(*ts))
            .or_insert(*ts);
    }

    let local_was_empty = local_cards.is_empty();
    let remote_has_cards = !remote_cards.is_empty();
    let mut local_changed = false;
    let mut pulled = 0usize;
    let mut pushed = 0usize;
    let mut conflicts_rebased = 0usize;

    let now = paths::now_ms();
    let local_board_mtime = file_mtime_ms(&local_board_path);
    let local_proj_mtime = file_mtime_ms(&local_project_path);

    std::fs::create_dir_all(&remote_cards_dir)
        .map_err(|e| format!("failed to create {}: {e}", remote_cards_dir.display()))?;

    let should_write_remote_columns = match remote_columns {
        Some((r_board, r_ts)) => {
            if r_board.columns == local_board.columns {
                false
            } else if (local_was_empty && remote_has_cards) || r_ts > local_board_mtime {
                local_board = r_board;
                write_typed_json(&local_board_path, &local_board)?;
                local_changed = true;
                false
            } else {
                true
            }
        }
        None => true,
    };
    if should_write_remote_columns {
        let payload = SyncedColumns {
            columns: local_board.columns.clone(),
            updated_at_ms: Some(now),
        };
        write_typed_json(&remote_columns_path, &payload)?;
    }

    let should_write_remote_project = match remote_project {
        Some((r_manifest, r_ts)) => {
            if manifest_synced_fields_equal(&local_manifest, &r_manifest) {
                false
            } else if (local_was_empty && remote_has_cards) || r_ts > local_proj_mtime {
                apply_synced_manifest_fields(&mut local_manifest, &r_manifest);
                write_typed_json(&local_project_path, &local_manifest)?;
                local_changed = true;
                false
            } else {
                true
            }
        }
        None => true,
    };
    if should_write_remote_project {
        let proj_val = serialize_remote_project_json(&local_manifest, now);
        write_typed_json(&remote_project_path, &proj_val)?;
    }

    let mut all_ids: BTreeSet<String> = BTreeSet::new();
    all_ids.extend(local_cards.keys().cloned());
    all_ids.extend(remote_cards.keys().cloned());

    let mut final_cards: BTreeMap<String, Card> = BTreeMap::new();
    let mut to_reassign: Vec<(Card, bool)> = Vec::new();

    for id in all_ids {
        let tomb_ts = merged_tomb.deleted.get(&id).copied();
        match (local_cards.get(&id), remote_cards.get(&id)) {
            (None, Some((r_card, r_path, r_mtime))) => {
                let r_ts = card_recency_ms(r_card, *r_mtime);
                if tomb_ts.is_some_and(|del| del >= r_ts) {
                    let _ = std::fs::remove_file(r_path);
                    continue;
                }
                write_card(ws_root, r_card)?;
                local_changed = true;
                pulled += 1;
                final_cards.insert(r_card.id.clone(), r_card.clone());
            }
            (Some((l_card, l_path, l_mtime)), None) => {
                let l_ts = card_recency_ms(l_card, *l_mtime);
                if tomb_ts.is_some_and(|del| del >= l_ts) {
                    let _ = std::fs::remove_file(l_path);
                    local_changed = true;
                    continue;
                }
                let md = format_card_markdown(l_card)?;
                let dest = remote_cards_dir.join(format!("{}.md", safe_card_filename(&l_card.id)));
                paths::write_atomic(&dest, md.as_bytes()).map_err(|e| e.to_string())?;
                pushed += 1;
                final_cards.insert(l_card.id.clone(), l_card.clone());
            }
            (Some((l_card, l_path, l_mtime)), Some((r_card, r_path, r_mtime))) => {
                let l_ts = card_recency_ms(l_card, *l_mtime);
                let r_ts = card_recency_ms(r_card, *r_mtime);
                if tomb_ts.is_some_and(|del| del >= l_ts && del >= r_ts) {
                    let _ = std::fs::remove_file(l_path);
                    let _ = std::fs::remove_file(r_path);
                    local_changed = true;
                    continue;
                }
                if cards_semantically_equal(l_card, r_card) {
                    final_cards.insert(l_card.id.clone(), l_card.clone());
                    continue;
                }
                let base_card = load_base_card(clone_dir, base_commit, board_slug, &id);
                if base_card.is_some() || is_same_logical_card(l_card, r_card) {
                    let l_rank = (l_ts, l_card.steps.len() + l_card.attempt_epoch as usize);
                    let r_rank = (r_ts, r_card.steps.len() + r_card.attempt_epoch as usize);
                    let local_wins_tie = l_rank >= r_rank;
                    let merged =
                        merge_cards_3way(base_card.as_ref(), l_card, r_card, local_wins_tie, now);
                    if !cards_semantically_equal(&merged, l_card) {
                        write_card(ws_root, &merged)?;
                        local_changed = true;
                        pulled += 1;
                    }
                    if !cards_semantically_equal(&merged, r_card) {
                        let md = format_card_markdown(&merged)?;
                        paths::write_atomic(r_path, md.as_bytes()).map_err(|e| e.to_string())?;
                        pushed += 1;
                    }
                    final_cards.insert(merged.id.clone(), merged);
                } else {
                    let l_created = card_created_ms(l_card, *l_mtime);
                    let r_created = card_created_ms(r_card, *r_mtime);
                    conflicts_rebased += 1;
                    if l_created < r_created {
                        let md = format_card_markdown(l_card)?;
                        paths::write_atomic(r_path, md.as_bytes()).map_err(|e| e.to_string())?;
                        pushed += 1;
                        final_cards.insert(l_card.id.clone(), l_card.clone());
                        to_reassign.push((r_card.clone(), true));
                    } else {
                        write_card(ws_root, r_card)?;
                        local_changed = true;
                        pulled += 1;
                        final_cards.insert(r_card.id.clone(), r_card.clone());
                        to_reassign.push((l_card.clone(), false));
                    }
                }
            }
            (None, None) => {}
        }
    }

    for (mut card, was_remote) in to_reassign {
        let existing_vec: Vec<Card> = final_cards.values().cloned().collect();
        let new_id = next_card_id(ws_root, &local_manifest, &existing_vec);
        card.id = new_id.clone();
        card.updated_at_ms = Some(now);
        write_card(ws_root, &card)?;
        local_changed = true;
        let md = format_card_markdown(&card)?;
        let dest = remote_cards_dir.join(format!("{}.md", safe_card_filename(&new_id)));
        paths::write_atomic(&dest, md.as_bytes()).map_err(|e| e.to_string())?;
        pushed += 1;
        if was_remote {
            pulled += 1;
        }
        final_cards.insert(new_id, card);
    }

    if !merged_tomb.deleted.is_empty() {
        if merged_tomb.deleted != remote_tomb.deleted {
            write_typed_json(&remote_tombstones_path, &merged_tomb)?;
        }
        if merged_tomb.deleted != local_tomb.deleted {
            write_typed_json(&local_tombstones_path, &merged_tomb)?;
            local_changed = true;
        }
    }

    Ok(MergeCounts {
        pulled,
        pushed,
        conflicts_rebased,
        local_changed,
    })
}

/// Synchronizes a single workspace against its effective `state_repo` (pull + non-destructive
/// 3-way merge + commit + push with 1 auto-rebase retry on push conflict).
pub fn sync_workspace_state(store: &BoardStore, ws_id: &str) -> Result<StateSyncReport, String> {
    let cache_root = paths::cache_dir().join("state-sync");
    sync_workspace_state_impl(store, ws_id, &cache_root, None)
}

#[cfg(test)]
pub(crate) fn sync_workspace_state_with_cache(
    store: &BoardStore,
    ws_id: &str,
    cache_root: &Path,
) -> Result<StateSyncReport, String> {
    sync_workspace_state_impl(store, ws_id, cache_root, None)
}

fn sync_workspace_state_impl(
    store: &BoardStore,
    ws_id: &str,
    cache_root: &Path,
    before_first_push_hook: Option<&dyn Fn()>,
) -> Result<StateSyncReport, String> {
    let (local_ws_id, ws_root) = store
        .local_checkout_for_ws(ws_id)
        .ok_or_else(|| format!("workspace {ws_id:?} has no local checkout to sync"))?;

    let manifest = load_manifest(&ws_root)?;
    let machine_cfg = machine::load_machine_from(store.machine_path());
    let project_key = effective_project_key(&ws_root, &manifest);
    let board_slug = board_slug_for(project_key.as_deref(), &local_ws_id);

    let Some(raw_repo) = effective_state_repo_for(&ws_root, &manifest, &machine_cfg) else {
        let note = if manifest.group.trim().eq_ignore_ascii_case("company") {
            "Company workspace requires explicit manifest.state_repo"
        } else if project_key.is_none() {
            "Workspace has no git project_key"
        } else if machine_cfg
            .state_repo
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            "Sync not enabled for this workspace (set sync_enabled: true or manifest.state_repo)"
        } else {
            "No state_repo configured"
        };
        return Ok(StateSyncReport {
            workspace_id: local_ws_id,
            board_slug,
            pulled: 0,
            pushed: 0,
            conflicts_rebased: 0,
            status: "skipped".into(),
            note: note.into(),
        });
    };

    let redacted_repo = machine::redact_repo_url(&raw_repo);
    let ctx = SyncContext {
        local_ws_id: &local_ws_id,
        ws_root: &ws_root,
        manifest: &manifest,
        machine_cfg: &machine_cfg,
        project_key: project_key.as_deref(),
        board_slug: &board_slug,
        raw_repo: &raw_repo,
        cache_root,
        before_first_push_hook,
    };
    let result = sync_workspace_state_inner(&ctx);

    match result {
        Ok((report, local_changed)) => {
            store.set_sync_state(
                &local_ws_id,
                SyncStateInfo {
                    repo: Some(redacted_repo),
                    last_sync_ms: Some(paths::now_ms()),
                    status: "synced".into(),
                    error: None,
                },
            );
            if local_changed {
                store.check_hot_reload();
            } else {
                store.refresh_and_bump();
            }
            Ok(report)
        }
        Err(err) => {
            store.set_sync_state(
                &local_ws_id,
                SyncStateInfo {
                    repo: Some(redacted_repo),
                    last_sync_ms: Some(paths::now_ms()),
                    status: "error".into(),
                    error: Some(err.clone()),
                },
            );
            store.refresh_and_bump();
            Err(err)
        }
    }
}

struct SyncContext<'a> {
    local_ws_id: &'a str,
    ws_root: &'a Path,
    manifest: &'a ProjectManifest,
    machine_cfg: &'a MachineConfig,
    project_key: Option<&'a str>,
    board_slug: &'a str,
    raw_repo: &'a str,
    cache_root: &'a Path,
    before_first_push_hook: Option<&'a dyn Fn()>,
}

fn sync_workspace_state_inner(ctx: &SyncContext<'_>) -> Result<(StateSyncReport, bool), String> {
    let repo_url = validate_state_repo(ctx.raw_repo)?;
    let slug_hash = repo_cache_slug(&repo_url);
    let _lock = CloneLock::acquire(&ctx.cache_root.join(format!("{slug_hash}.lock")))?;
    let clone_dir = ctx.cache_root.join(&slug_hash);
    let last_synced_path = ctx.cache_root.join(format!("{slug_hash}.last-synced.json"));
    let base_commit = load_last_synced_commit(&last_synced_path, ctx.board_slug, ctx.ws_root);
    let profile = resolve_sync_profile(ctx.manifest, ctx.machine_cfg);

    let mut branch = ensure_clone_synced(&repo_url, &clone_dir, profile)?;
    let board_rel = format!("boards/{}", ctx.board_slug);

    let mut total_pulled = 0usize;
    let mut total_pushed = 0usize;
    let mut total_conflicts = 0usize;
    let mut any_local_changed = false;

    for attempt in 0..2 {
        let counts = merge_workspace_and_board_dir(
            ctx.ws_root,
            &clone_dir,
            ctx.board_slug,
            base_commit.as_deref(),
            ctx.project_key,
        )?;
        total_pulled += counts.pulled;
        total_pushed += counts.pushed;
        total_conflicts += counts.conflicts_rebased;
        any_local_changed |= counts.local_changed;

        let status_out = run_git_non_interactive(
            Command::new("git").arg("-C").arg(&clone_dir).args([
                "status",
                "--porcelain",
                "--",
                &board_rel,
            ]),
            None,
        )?;
        if status_out.trim().is_empty() {
            break;
        }

        run_git_non_interactive(
            Command::new("git")
                .arg("-C")
                .arg(&clone_dir)
                .args(["add", "-A", "--", &board_rel]),
            None,
        )?;

        let author_name = if ctx.machine_cfg.machine_id.trim().is_empty() {
            "flightdeck"
        } else {
            ctx.machine_cfg.machine_id.trim()
        };
        let author_email = format!("{author_name}@flightdeck.local");
        let commit_msg = format!("flightdeck sync: {} ({author_name})", ctx.board_slug);

        run_git_non_interactive(
            Command::new("git").arg("-C").arg(&clone_dir).args([
                "-c",
                &format!("user.name={author_name}"),
                "-c",
                &format!("user.email={author_email}"),
                "commit",
                "-m",
                &commit_msg,
            ]),
            None,
        )?;

        if attempt == 0
            && let Some(hook) = ctx.before_first_push_hook
        {
            hook();
        }

        let push_refspec = format!("HEAD:{branch}");
        match run_git_non_interactive(
            Command::new("git")
                .arg("-C")
                .arg(&clone_dir)
                .args(["push", "origin", &push_refspec]),
            profile,
        ) {
            Ok(_) => break,
            Err(push_err) if attempt == 0 && is_push_conflict_error(&push_err) => {
                total_conflicts += 1;
                branch = reset_clone_to_remote(&clone_dir, &branch, profile)?;
                continue;
            }
            Err(push_err) => return Err(push_err),
        }
    }

    if let Ok(head_sha) = run_git_non_interactive(
        Command::new("git")
            .arg("-C")
            .arg(&clone_dir)
            .args(["rev-parse", "--verify", "HEAD"]),
        None,
    ) {
        let sha = head_sha.trim();
        if !sha.is_empty() {
            let _ = save_last_synced_commit(&last_synced_path, ctx.board_slug, ctx.ws_root, sha);
        }
    }

    let note = if total_pulled == 0 && total_pushed == 0 && total_conflicts == 0 {
        "Up to date".into()
    } else if total_conflicts > 0 {
        format!("Synced ({total_pulled} pulled, {total_pushed} pushed, {total_conflicts} rebased)")
    } else {
        format!("Synced ({total_pulled} pulled, {total_pushed} pushed)")
    };

    let report = StateSyncReport {
        workspace_id: ctx.local_ws_id.to_string(),
        board_slug: ctx.board_slug.to_string(),
        pulled: total_pulled,
        pushed: total_pushed,
        conflicts_rebased: total_conflicts,
        status: "synced".into(),
        note,
    };
    Ok((report, any_local_changed))
}

/// Synchronizes all registered local workspaces that have an effective `state_repo`,
/// caching each workspace's latest `SyncStateInfo` on `store`.
pub fn sync_all_state_repos(store: &BoardStore) -> Vec<StateSyncReport> {
    let reg = machine::load_registry_from(store.registry_path());
    let machine_cfg = machine::load_machine_from(store.machine_path());
    let mut reports = Vec::new();

    for entry in reg.workspaces {
        if entry.machine.is_some() {
            continue;
        }
        let root = PathBuf::from(&entry.root);
        let Ok(manifest) = load_manifest(&root) else {
            continue;
        };
        if effective_state_repo_for(&root, &manifest, &machine_cfg).is_none() {
            continue;
        }
        let pk = effective_project_key(&root, &manifest);
        let slug = board_slug_for(pk.as_deref(), &entry.id);
        match sync_workspace_state(store, &entry.id) {
            Ok(rep) => reports.push(rep),
            Err(err) => reports.push(StateSyncReport {
                workspace_id: entry.id,
                board_slug: slug,
                pulled: 0,
                pushed: 0,
                conflicts_rebased: 0,
                status: "error".into(),
                note: err,
            }),
        }
    }

    reports
}

/// Spawns detached non-blocking background threads to notify any bridged peer machines
/// sharing `ws_id`'s `project_key` via `hc exec --on <peer> flightdeck board sync-state <peer_ws_id>`.
pub fn poke_peer_machines(store: &BoardStore, ws_id: &str) {
    let reg = machine::load_registry_from(store.registry_path());
    let remote_map = store.remote_snapshots_clone();

    let project_key = if let Some((_, local_root)) = store.local_checkout_for_ws(ws_id) {
        load_manifest(&local_root)
            .ok()
            .and_then(|m| effective_project_key(&local_root, &m))
    } else {
        reg.workspaces
            .iter()
            .find(|w| w.id == ws_id || w.remote_ws_id.as_deref() == Some(ws_id))
            .and_then(|entry| {
                remote_board::extract_remote_project_key(entry, remote_map.get(&entry.id))
            })
    };

    let Some(target_key) = project_key else {
        return;
    };

    let mut targets: Vec<(String, String)> = Vec::new();
    for entry in &reg.workspaces {
        let Some(ref peer_machine) = entry.machine else {
            continue;
        };
        let peer_key = remote_board::extract_remote_project_key(entry, remote_map.get(&entry.id));
        if peer_key
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case(&target_key))
        {
            let peer_ws = entry.remote_ws_id.as_deref().unwrap_or(&entry.id);
            if let (Ok(valid_m), Ok(valid_ws)) = (
                machine::validate_machine_name(peer_machine),
                remote_board::validate_remote_id(peer_ws, "peer_ws_id"),
            ) {
                targets.push((valid_m, valid_ws));
            }
        }
    }

    for (peer_machine, peer_ws_id) in targets {
        std::thread::spawn(move || {
            let _ = Command::new("hc")
                .args([
                    "exec",
                    "--on",
                    &peer_machine,
                    "--timeout",
                    "15",
                    "--",
                    "flightdeck",
                    "board",
                    "sync-state",
                    &peer_ws_id,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::board::{
        Actor, CardStep, ColumnKind, DecisionGate, DecisionOption, EvidenceBadge, ProjectPatch,
        load_cards,
    };

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "flightdeck-statesync-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_project_repo(dir: &Path, origin_url: &str) {
        std::fs::create_dir_all(dir).unwrap();
        git_ok(dir, &["init", "-q", "-b", "main"]);
        git_ok(dir, &["config", "user.name", "Tester"]);
        git_ok(dir, &["config", "user.email", "tester@example.com"]);
        git_ok(dir, &["remote", "add", "origin", origin_url]);
        std::fs::write(dir.join("README.md"), "# repo\n").unwrap();
        git_ok(dir, &["add", "README.md"]);
        git_ok(dir, &["commit", "-q", "-m", "initial"]);
    }

    fn init_bare_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let out = Command::new("git")
            .args(["init", "--bare", "-q", "-b", "main"])
            .arg(dir)
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    #[test]
    fn board_slug_and_card_markdown_roundtrip() {
        assert_eq!(
            board_slug_for(Some("github.com/thanhnhoncntt/shopms"), "osshop"),
            "github-com-thanhnhoncntt-shopms"
        );
        assert_eq!(board_slug_for(None, "My_Board 01"), "my-board-01");

        let card = Card {
            id: "FD-7".into(),
            title: "Roundtrip card".into(),
            col: "review".into(),
            scopes: vec!["api".into(), "web".into()],
            brief: vec!["Line A".into(), "Line B".into()],
            evidence: vec![EvidenceBadge {
                text: "unit ok".into(),
                ok: true,
            }],
            decisions: vec![DecisionGate {
                id: "D-1".into(),
                title: "Strategy".into(),
                options: vec![DecisionOption {
                    title: "Fast".into(),
                    desc: "Low risk".into(),
                }],
                picked: Some(0),
            }],
            steps: vec![CardStep {
                name: "Build".into(),
                status: "ok".into(),
                summary: "Built".into(),
                dur: "1m".into(),
                log: "clean".into(),
            }],
            summary_changed: Some("Added sync".into()),
            summary_verified: Some("All green".into()),
            summary_risk: Some("Low".into()),
            created_at_ms: Some(1_700_000_000_000),
            updated_at_ms: Some(1_700_000_005_000),
            ..Card::default()
        };
        let md = format_card_markdown(&card).unwrap();
        assert!(md.contains("# FD-7: Roundtrip card"));
        let parsed = parse_card_markdown(&md).unwrap();
        assert_eq!(parsed, card);
    }

    #[test]
    fn two_mac_hybrid_sync_bootstrap_collision_protection_and_push_race() {
        let root = temp_dir("two-mac");
        let bare_state = root.join("state-repo.git");
        init_bare_repo(&bare_state);
        let bare_url = bare_state.to_string_lossy().into_owned();

        let mac_a_cfg = root.join("mac-a-cfg");
        let mac_b_cfg = root.join("mac-b-cfg");
        let mac_a_cache = root.join("mac-a-cache");
        let mac_b_cache = root.join("mac-b-cache");
        let osshop_dir = root.join("mac_a/osshop");
        let shopms_dir = root.join("mac_b/shopms");

        init_project_repo(&osshop_dir, "https://github.com/ThanhNhonCNTT/ShopMS.git");
        init_project_repo(&shopms_dir, "git@github.com:thanhnhoncntt/shopms.git");

        let store_a = BoardStore::new(
            mac_a_cfg.join("workspaces.json"),
            mac_a_cfg.join("machine.json"),
            Arc::new(|| {}),
        );
        let store_b = BoardStore::new(
            mac_b_cfg.join("workspaces.json"),
            mac_b_cfg.join("machine.json"),
            Arc::new(|| {}),
        );

        store_a
            .save_machine(MachineConfig {
                machine_id: "mac-a".into(),
                hc_name: "mac-a".into(),
                state_repo: None,
                ..Default::default()
            })
            .unwrap();
        store_b
            .save_machine(MachineConfig {
                machine_id: "mac-b".into(),
                hc_name: "mac-b".into(),
                state_repo: Some(bare_url.clone()),
                ..Default::default()
            })
            .unwrap();

        store_a
            .init_and_register(&osshop_dir, "simple", Some("osshop"), Some("Personal"))
            .unwrap();
        let skipped = sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        assert_eq!(skipped.status, "skipped");

        machine::set_state_repo(&mac_a_cfg.join("machine.json"), Some(bare_url.clone())).unwrap();
        let opt_in_skipped =
            sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        assert_eq!(
            opt_in_skipped.status, "skipped",
            "must stay skipped until sync_enabled is explicitly enabled"
        );
        store_a
            .patch_project(
                "osshop",
                ProjectPatch {
                    sync_enabled: Some(true),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();

        let mut manifest_b = store_b
            .init_and_register(
                &shopms_dir,
                "shared-trunk",
                Some("ShopMS"),
                Some("Personal"),
            )
            .unwrap();
        manifest_b.profile = Some("secret-host-profile".into());
        manifest_b.id_prefix = Some("FD".into());
        manifest_b.sync_enabled = true;
        write_typed_json(&shopms_dir.join(".flightdeck/project.json"), &manifest_b).unwrap();

        let custom_cols = vec![
            ColumnDef {
                id: "ready".into(),
                name: "Ready".into(),
                kind: ColumnKind::Queue,
                playbook: String::new(),
                heavy_lock: false,
                diff_last_writer: false,
                requires_capability: None,
                ddl_lock: false,
                approve_label: None,
                approve_to: None,
                bounce_to: None,
                gate_hook: crate::board::GateHook::None,
            },
            ColumnDef {
                id: "swarm".into(),
                name: "Swarm".into(),
                kind: ColumnKind::Active,
                playbook: String::new(),
                heavy_lock: false,
                diff_last_writer: false,
                requires_capability: None,
                ddl_lock: false,
                approve_label: None,
                approve_to: None,
                bounce_to: None,
                gate_hook: crate::board::GateHook::None,
            },
            ColumnDef {
                id: "commit_gate".into(),
                name: "Lead Commit Gate".into(),
                kind: ColumnKind::Gate,
                playbook: String::new(),
                heavy_lock: false,
                diff_last_writer: false,
                requires_capability: None,
                ddl_lock: false,
                approve_label: Some("Commit".into()),
                approve_to: Some("closed".into()),
                bounce_to: Some("swarm".into()),
                gate_hook: crate::board::GateHook::None,
            },
            ColumnDef {
                id: "closed".into(),
                name: "Closed".into(),
                kind: ColumnKind::Done,
                playbook: String::new(),
                heavy_lock: false,
                diff_last_writer: false,
                requires_capability: None,
                ddl_lock: false,
                approve_label: None,
                approve_to: None,
                bounce_to: None,
                gate_hook: crate::board::GateHook::None,
            },
        ];
        store_b
            .save_columns_checked("shopms", custom_cols.clone(), false, Actor::Human)
            .unwrap();

        store_b
            .create_card(
                "shopms",
                Some("FD-1"),
                "Checkout discount tax",
                Some("ready"),
                vec!["api".into()],
                Some("Verify VAT rounding"),
            )
            .unwrap();
        store_b
            .create_card(
                "shopms",
                Some("FD-2"),
                "Receipt printer reconnect",
                Some("commit_gate"),
                vec!["mobile".into()],
                Some("Auto-reconnect BLE"),
            )
            .unwrap();

        let push_b = sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap();
        assert_eq!(push_b.status, "synced");
        assert_eq!(push_b.board_slug, "github-com-thanhnhoncntt-shopms");
        assert_eq!(push_b.pushed, 2);
        assert_eq!(push_b.pulled, 0);

        let clone_b = mac_b_cache.join(repo_cache_slug(&bare_url));
        let remote_proj_raw = std::fs::read_to_string(
            clone_b.join("boards/github-com-thanhnhoncntt-shopms/project.json"),
        )
        .unwrap();
        assert!(!remote_proj_raw.contains("secret-host-profile"));
        assert!(
            clone_b
                .join("boards/github-com-thanhnhoncntt-shopms/cards/FD-1.md")
                .is_file()
        );
        assert!(
            clone_b
                .join("boards/github-com-thanhnhoncntt-shopms/cards/FD-2.md")
                .is_file()
        );

        let pull_a = sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        assert_eq!(pull_a.status, "synced");
        assert_eq!(pull_a.pulled, 2);
        assert_eq!(pull_a.pushed, 0);

        let cards_a = load_cards(&osshop_dir);
        assert_eq!(cards_a.len(), 2);
        assert_eq!(cards_a[0].id, "FD-1");
        assert_eq!(cards_a[1].id, "FD-2");
        let board_a = load_board(&osshop_dir).unwrap();
        assert_eq!(board_a.columns.len(), custom_cols.len());
        assert_eq!(board_a.columns[2].id, "commit_gate");
        let manifest_a = load_manifest(&osshop_dir).unwrap();
        assert_eq!(
            manifest_a.id, "osshop",
            "local workspace id must stay intact"
        );
        assert_eq!(manifest_a.name, "ShopMS");
        assert_eq!(manifest_a.id_prefix.as_deref(), Some("FD"));

        let view_a = store_a.view_json();
        assert_eq!(view_a["workspaces"][0]["sync_mode"], "hybrid");
        assert_eq!(view_a["workspaces"][0]["sync_state"]["status"], "synced");

        let mut card_a3 = store_a
            .create_card(
                "osshop",
                Some("FD-3"),
                "Offline task from Mac A",
                None,
                vec![],
                None,
            )
            .unwrap();
        card_a3.created_at_ms = Some(1_700_000_001_000);
        card_a3.updated_at_ms = Some(1_700_000_001_000);
        write_card(&osshop_dir, &card_a3).unwrap();

        let mut card_b3 = store_b
            .create_card(
                "shopms",
                Some("FD-3"),
                "Offline task from Mac B",
                None,
                vec![],
                None,
            )
            .unwrap();
        card_b3.created_at_ms = Some(1_700_000_002_000);
        card_b3.updated_at_ms = Some(1_700_000_002_000);
        write_card(&shopms_dir, &card_b3).unwrap();

        let sync_a_3 = sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        assert_eq!(sync_a_3.pushed, 1);

        let sync_b_3 = sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap();
        assert!(sync_b_3.conflicts_rebased >= 1);
        let cards_b_after = load_cards(&shopms_dir);
        assert_eq!(cards_b_after.len(), 4);
        assert!(
            cards_b_after
                .iter()
                .any(|c| c.id == "FD-3" && c.title == "Offline task from Mac A")
        );
        assert!(
            cards_b_after
                .iter()
                .any(|c| c.id == "FD-4" && c.title == "Offline task from Mac B")
        );

        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        let cards_a_after = load_cards(&osshop_dir);
        assert_eq!(cards_a_after.len(), 4);
        assert!(
            cards_a_after
                .iter()
                .any(|c| c.id == "FD-3" && c.title == "Offline task from Mac A")
        );
        assert!(
            cards_a_after
                .iter()
                .any(|c| c.id == "FD-4" && c.title == "Offline task from Mac B")
        );

        let mut race_a = store_a
            .create_card(
                "osshop",
                Some("FD-5"),
                "Race commit from Mac A",
                None,
                vec![],
                None,
            )
            .unwrap();
        race_a.created_at_ms = Some(1_700_000_010_000);
        race_a.updated_at_ms = Some(1_700_000_010_000);
        write_card(&osshop_dir, &race_a).unwrap();

        let store_b_ref = Arc::clone(&store_b);
        let shopms_ref = shopms_dir.clone();
        let cache_b_ref = mac_b_cache.clone();
        let race_hook = move || {
            let mut race_b = store_b_ref
                .create_card(
                    "shopms",
                    Some("FD-5"),
                    "Race commit from Mac B",
                    None,
                    vec![],
                    None,
                )
                .unwrap();
            race_b.created_at_ms = Some(1_700_000_009_000);
            race_b.updated_at_ms = Some(1_700_000_009_000);
            write_card(&shopms_ref, &race_b).unwrap();
            sync_workspace_state_with_cache(&store_b_ref, "shopms", &cache_b_ref).unwrap();
        };

        let race_rep =
            sync_workspace_state_impl(&store_a, "osshop", &mac_a_cache, Some(&race_hook)).unwrap();
        assert_eq!(race_rep.status, "synced");
        assert!(
            race_rep.conflicts_rebased >= 2,
            "expected push conflict retry + offline ID collision rebase, got {race_rep:?}"
        );

        sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap();
        let final_a = load_cards(&osshop_dir);
        let final_b = load_cards(&shopms_dir);
        assert_eq!(final_a.len(), 6);
        assert_eq!(final_b.len(), 6);
        for cards in [&final_a, &final_b] {
            assert!(
                cards
                    .iter()
                    .any(|c| c.id == "FD-5" && c.title == "Race commit from Mac B")
            );
            assert!(
                cards
                    .iter()
                    .any(|c| c.id == "FD-6" && c.title == "Race commit from Mac A")
            );
        }

        let clean_a = Command::new("git")
            .arg("-C")
            .arg(&osshop_dir)
            .args(["status", "--porcelain", "--untracked-files=no"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&clean_a.stdout).trim().is_empty(),
            "user project repo must remain untouched"
        );

        store_a
            .move_card_as("osshop", "FD-3", "swarm", Actor::Human)
            .unwrap();
        store_b
            .link_terminal("shopms", "FD-3", "t-test-1", None)
            .unwrap();
        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap();
        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();

        let merged_a = load_cards(&osshop_dir)
            .into_iter()
            .find(|c| c.id == "FD-3")
            .unwrap();
        let merged_b = load_cards(&shopms_dir)
            .into_iter()
            .find(|c| c.id == "FD-3")
            .unwrap();
        assert_eq!(merged_a.col, "swarm");
        assert_eq!(merged_b.col, "swarm");
        assert!(
            merged_a
                .tracks
                .iter()
                .any(|t| t.terminal.as_deref() == Some("t-test-1")),
            "Mac A must keep Mac B's linked terminal"
        );
        assert!(
            merged_b
                .tracks
                .iter()
                .any(|t| t.terminal.as_deref() == Some("t-test-1")),
            "Mac B must keep its linked terminal alongside Mac A's move"
        );

        assert!(
            store_a.delete_card("osshop", "FD-2", Actor::Agent).is_err(),
            "agents must not delete cards"
        );
        store_a.delete_card("osshop", "FD-2", Actor::Human).unwrap();
        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap();
        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        assert!(
            !load_cards(&osshop_dir).iter().any(|c| c.id == "FD-2"),
            "deleted card must not resurrect on Mac A"
        );
        assert!(
            !load_cards(&shopms_dir).iter().any(|c| c.id == "FD-2"),
            "tombstone must propagate delete to Mac B"
        );

        std::fs::remove_file(osshop_dir.join(".flightdeck/tasks/FD-1.json")).unwrap();
        let restored = sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        assert_eq!(restored.pulled, 1);
        assert!(
            load_cards(&osshop_dir).iter().any(|c| c.id == "FD-1"),
            "missing file without explicit tombstone must be pulled back, never inferred as deleted"
        );
        sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap();
        assert!(load_cards(&shopms_dir).iter().any(|c| c.id == "FD-1"));

        store_a
            .move_card_as("osshop", "FD-1", "swarm", Actor::Human)
            .unwrap();
        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap();

        let mut a_move = store_a
            .move_card_as("osshop", "FD-1", "commit_gate", Actor::Human)
            .unwrap();
        a_move.updated_at_ms = Some(1_800_000_001_000);
        write_card(&osshop_dir, &a_move).unwrap();

        let mut b_move = store_b
            .move_card_as("shopms", "FD-1", "ready", Actor::Human)
            .unwrap();
        b_move.updated_at_ms = Some(1_800_000_002_000);
        write_card(&shopms_dir, &b_move).unwrap();

        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        let b_wins = sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap();
        assert_eq!(b_wins.pushed, 1);
        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        assert_eq!(
            load_cards(&osshop_dir)
                .into_iter()
                .find(|c| c.id == "FD-1")
                .unwrap()
                .col,
            "ready",
            "later edit updated_at_ms must win same-field conflict even when earlier edit synced later"
        );
        assert_eq!(
            load_cards(&shopms_dir)
                .into_iter()
                .find(|c| c.id == "FD-1")
                .unwrap()
                .col,
            "ready"
        );

        let fd9_path = shopms_dir.join(".flightdeck/tasks/FD-9.json");
        store_b
            .create_card(
                "shopms",
                Some("FD-9"),
                "Must survive truncation",
                Some("ready"),
                vec![],
                None,
            )
            .unwrap();
        sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap();
        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        assert!(load_cards(&osshop_dir).iter().any(|c| c.id == "FD-9"));

        let raw_fd9 = std::fs::read(&fd9_path).unwrap();
        std::fs::write(&fd9_path, &raw_fd9[..40.min(raw_fd9.len())]).unwrap();
        let corrupt_err =
            sync_workspace_state_with_cache(&store_b, "shopms", &mac_b_cache).unwrap_err();
        assert!(
            corrupt_err.contains("corrupt card file"),
            "expected corrupt card abort, got: {corrupt_err}"
        );
        assert_eq!(
            store_b.view_json()["workspaces"][0]["sync_state"]["status"],
            "error"
        );
        sync_workspace_state_with_cache(&store_a, "osshop", &mac_a_cache).unwrap();
        assert!(
            load_cards(&osshop_dir).iter().any(|c| c.id == "FD-9"),
            "truncated card on Mac B must NEVER wipe FD-9 from state repo or Mac A"
        );
        std::fs::write(&fd9_path, raw_fd9).unwrap();

        store_a
            .patch_project(
                "osshop",
                ProjectPatch {
                    state_repo: Some(None),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();
        poke_peer_machines(&store_a, "osshop");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opt_in_sync_skips_company_unkeyed_and_disabled_and_redacts_secrets() {
        let root = temp_dir("opt-in-privacy");
        let bare = root.join("state.git");
        init_bare_repo(&bare);
        let bare_url = bare.to_string_lossy().into_owned();
        let cache_dir = root.join("cache");

        let company_dir = root.join("bfg");
        let unkeyed_dir = root.join("azluma");
        let disabled_dir = root.join("postluma");
        let opted_dir = root.join("shopms");
        init_project_repo(&company_dir, "git@github.com:digiex-asia/bfg-fo-doc.git");
        std::fs::create_dir_all(&unkeyed_dir).unwrap();
        init_project_repo(&disabled_dir, "git@github.com:user/postluma.git");
        init_project_repo(&opted_dir, "git@github.com:thanhnhoncntt/shopms.git");

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .save_machine(MachineConfig {
                machine_id: "mac-priv".into(),
                hc_name: "mac-priv".into(),
                state_repo: Some(bare_url),
                ..Default::default()
            })
            .unwrap();

        store
            .init_and_register(&company_dir, "simple", Some("BFG"), Some("Company"))
            .unwrap();
        store
            .init_and_register(&unkeyed_dir, "simple", Some("Azluma"), Some("Personal"))
            .unwrap();
        store
            .init_and_register(&disabled_dir, "simple", Some("PostLuma"), Some("Personal"))
            .unwrap();
        store
            .init_and_register(&opted_dir, "simple", Some("ShopMS"), Some("Personal"))
            .unwrap();

        for ws_id in ["bfg", "azluma", "shopms"] {
            store
                .patch_project(
                    ws_id,
                    ProjectPatch {
                        sync_enabled: Some(true),
                        ..Default::default()
                    },
                    false,
                    Actor::Human,
                )
                .unwrap();
        }
        let mut legacy_shop = load_manifest(&opted_dir).unwrap();
        legacy_shop.project_key = None;
        write_typed_json(&opted_dir.join(".flightdeck/project.json"), &legacy_shop).unwrap();

        assert_eq!(
            sync_workspace_state_with_cache(&store, "bfg", &cache_dir)
                .unwrap()
                .status,
            "skipped"
        );
        assert_eq!(
            sync_workspace_state_with_cache(&store, "azluma", &cache_dir)
                .unwrap()
                .status,
            "skipped"
        );
        assert_eq!(
            sync_workspace_state_with_cache(&store, "postluma", &cache_dir)
                .unwrap()
                .status,
            "skipped"
        );
        assert_eq!(
            sync_workspace_state_with_cache(&store, "shopms", &cache_dir)
                .unwrap()
                .status,
            "synced"
        );

        let view = store.view_json();
        let ws_list = view["workspaces"].as_array().unwrap();
        let mode_of = |id: &str| {
            ws_list.iter().find(|w| w["id"] == id).unwrap()["sync_mode"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(mode_of("bfg"), "local");
        assert_eq!(mode_of("azluma"), "local");
        assert_eq!(mode_of("postluma"), "local");
        assert_eq!(mode_of("shopms"), "hybrid");

        let mut cfg = machine::load_machine_from(&root.join("machine.json"));
        cfg.state_repo = Some("https://user:TOP_SECRET_TOKEN@github.com/org/state.git".into());
        machine::save_machine_to(&root.join("machine.json"), &cfg).unwrap();
        let redacted_view = store.view_json().to_string();
        assert!(
            !redacted_view.contains("TOP_SECRET_TOKEN"),
            "view_json must redact credentials from state_repo"
        );
        assert!(redacted_view.contains("https://github.com/org/state.git"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_all_state_repos_skips_unconfigured_and_reports_configured() {
        struct CacheEnvGuard(Option<String>);
        impl Drop for CacheEnvGuard {
            fn drop(&mut self) {
                // SAFETY: guarded by `board::tests::CACHE_ENV_LOCK` for the lifetime of this test.
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("FLIGHTDECK_CACHE_DIR", v),
                        None => std::env::remove_var("FLIGHTDECK_CACHE_DIR"),
                    }
                }
            }
        }

        let _env_lock = crate::board::tests::CACHE_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = temp_dir("sync-all");
        let cache_dir = root.join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let prev = std::env::var("FLIGHTDECK_CACHE_DIR").ok();
        let _guard = CacheEnvGuard(prev);
        // SAFETY: guarded by `board::tests::CACHE_ENV_LOCK` and restored by `CacheEnvGuard`.
        unsafe {
            std::env::set_var("FLIGHTDECK_CACHE_DIR", &cache_dir);
        }

        let bare = root.join("state.git");
        init_bare_repo(&bare);
        let ws_dir = root.join("alpha");
        init_project_repo(&ws_dir, "git@github.com:org/alpha.git");

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .save_machine(MachineConfig {
                machine_id: "mac-all".into(),
                hc_name: "mac-all".into(),
                state_repo: None,
                ..Default::default()
            })
            .unwrap();
        store
            .init_and_register(&ws_dir, "simple", Some("Alpha"), None)
            .unwrap();

        assert!(sync_all_state_repos(&store).is_empty());

        store
            .patch_project(
                "alpha",
                ProjectPatch {
                    state_repo: Some(Some(bare.to_string_lossy().into_owned())),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();
        store
            .create_card("alpha", Some("A-1"), "First", None, vec![], None)
            .unwrap();

        let rep = sync_workspace_state(&store, "alpha").unwrap();
        assert_eq!(rep.status, "synced");
        assert_eq!(rep.pushed, 1);

        let all = sync_all_state_repos(&store);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].status, "synced");
        assert_eq!(all[0].workspace_id, "alpha");

        drop(_guard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn three_way_merge_preserves_card_asks_and_orchestration_mode() {
        let base_ask = PendingAsk {
            id: "ask-1".into(),
            from_terminal: Some("t10".into()),
            question: "Use SQLite or Postgres?".into(),
            created_at_ms: 1000,
            answered_at_ms: None,
            answer: None,
            escalated_to_po: false,
        };
        let base = Card {
            id: "FD-9".into(),
            title: "Original title".into(),
            col: "active".into(),
            asks: vec![base_ask.clone()],
            ..Card::default()
        };
        let mut local = base.clone();
        local.title = "Updated title locally".into();

        let mut remote = base.clone();
        remote.asks[0].answer = Some("Use Postgres".into());
        remote.asks[0].answered_at_ms = Some(2000);
        remote.asks[0].escalated_to_po = true;
        remote.asks.push(PendingAsk {
            id: "ask-2".into(),
            from_terminal: Some("t10".into()),
            question: "Need migration script?".into(),
            created_at_ms: 2100,
            answered_at_ms: None,
            answer: None,
            escalated_to_po: false,
        });

        let merged = merge_cards_3way(Some(&base), &local, &remote, true, 3000);
        assert_eq!(merged.title, "Updated title locally");
        assert_eq!(merged.asks.len(), 2);
        assert_eq!(merged.asks[0].id, "ask-1");
        assert_eq!(merged.asks[0].answer.as_deref(), Some("Use Postgres"));
        assert_eq!(merged.asks[0].answered_at_ms, Some(2000));
        assert!(merged.asks[0].escalated_to_po);
        assert_eq!(merged.asks[1].id, "ask-2");

        let root = temp_dir("sync-orch-mode");
        let ws_dir = root.join("shop");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&ws_dir, "simple", Some("Shop"), Some("Personal"))
            .unwrap();
        let mut local_m = load_manifest(&ws_dir).unwrap();
        let mut remote_m = local_m.clone();
        remote_m.orchestration_mode = Some(crate::board::OrchestrationMode::Coordinator);
        remote_m.autopilot = true;
        remote_m.coordinator_terminal = Some("nhons-macbook-pro/t112".into());
        remote_m.coordinator_tool = Some("codex".into());

        assert!(!manifest_synced_fields_equal(&local_m, &remote_m));
        apply_synced_manifest_fields(&mut local_m, &remote_m);
        assert!(manifest_synced_fields_equal(&local_m, &remote_m));
        assert_eq!(
            local_m.orchestration_mode,
            Some(crate::board::OrchestrationMode::Coordinator)
        );
        assert_eq!(
            local_m.coordinator_terminal.as_deref(),
            Some("nhons-macbook-pro/t112")
        );
        assert_eq!(local_m.coordinator_tool.as_deref(), Some("codex"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
