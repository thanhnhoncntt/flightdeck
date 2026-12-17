//! Git & multi-PC execution operations for Flightdeck Board:
//! overlap radar, temp-index scoped trunk commits, atomic state-repo claims, and auth profiles.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::board::{Card, ForgeKind, RepoSpec};
use crate::machine::AuthProfile;
use crate::paths;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";

static COMMIT_MUTEX: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// One file modified concurrently by two or more active card branches in the same repo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overlap {
    pub repo: String,
    pub file: String,
    pub cards: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ClaimPayload {
    claim_key: String,
    machine_id: String,
    claimed_at: u64,
    expires_at: u64,
}

struct TempPathGuard(PathBuf);

impl TempPathGuard {
    fn new(prefix: &str) -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("flightdeck-{prefix}-{}-{n}", std::process::id()));
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if self.0.is_dir() {
            let _ = std::fs::remove_dir_all(&self.0);
        } else {
            let _ = std::fs::remove_file(&self.0);
            let mut lock = self.0.as_os_str().to_os_string();
            lock.push(".lock");
            let _ = std::fs::remove_file(PathBuf::from(lock));
        }
    }
}

/// Scans active card tracks via `git diff --name-only <target>...<branch>` and reports
/// files touched by two or more cards in the same repository.
pub fn detect_file_overlaps(root: &Path, repos: &[RepoSpec], cards: &[Card]) -> Vec<Overlap> {
    let repo_map: HashMap<&str, &RepoSpec> = repos.iter().map(|r| (r.name.as_str(), r)).collect();
    let mut touched: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();

    for card in cards {
        for track in &card.tracks {
            let branch = track.branch.trim();
            if branch.is_empty() || matches!(track.status.as_str(), "merged" | "done") {
                continue;
            }
            let spec = repo_map
                .get(track.repo.as_str())
                .copied()
                .or_else(|| (track.repo.is_empty() && repos.len() == 1).then_some(&repos[0]));
            let repo_name = if !track.repo.trim().is_empty() {
                track.repo.trim().to_string()
            } else if let Some(s) = spec {
                s.name.clone()
            } else {
                continue;
            };

            let mut repo_dir = match spec {
                Some(s) => resolve_repo_dir(root, &s.path),
                None if !track.worktree.trim().is_empty() => {
                    PathBuf::from(paths::expand_tilde(track.worktree.trim()))
                }
                None => root.join(&repo_name),
            };
            if !repo_dir.is_dir() && !track.worktree.trim().is_empty() {
                repo_dir = PathBuf::from(paths::expand_tilde(track.worktree.trim()));
            }
            if !repo_dir.is_dir() {
                continue;
            }

            let target = spec
                .map(|s| s.target.as_str())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or("main");
            for file in git_diff_names(&repo_dir, target, branch) {
                touched
                    .entry((repo_name.clone(), file))
                    .or_default()
                    .insert(card.id.clone());
            }
        }
    }

    touched
        .into_iter()
        .filter(|(_, ids)| ids.len() >= 2)
        .map(|((repo, file), ids)| Overlap {
            repo,
            file,
            cards: ids.into_iter().collect(),
        })
        .collect()
}

fn resolve_repo_dir(root: &Path, spec_path: &str) -> PathBuf {
    let trimmed = spec_path.trim();
    if trimmed.is_empty() || trimmed == "." {
        return root.to_path_buf();
    }
    let expanded = paths::expand_tilde(trimmed);
    let p = PathBuf::from(expanded);
    if p.is_absolute() { p } else { root.join(p) }
}

struct FileLockGuard(File);

impl FileLockGuard {
    fn acquire(lock_path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)
            .map_err(|e| format!("failed to open commit lock {}: {e}", lock_path.display()))?;
        let fd = file.as_raw_fd();
        loop {
            // SAFETY: `fd` is owned by `file` and remains open for the duration of this `flock` call.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self(file));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("failed to lock {}: {err}", lock_path.display()));
        }
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an open `File` descriptor locked by this guard.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_repo_commit_lock(repo_dir: &Path) -> Result<FileLockGuard, String> {
    let raw = run_git(
        Command::new("git")
            .arg("-C")
            .arg(repo_dir)
            .args(["rev-parse", "--git-common-dir"]),
    )?;
    let trimmed = raw.trim();
    let common_dir = {
        let p = PathBuf::from(trimmed);
        if p.is_absolute() { p } else { repo_dir.join(p) }
    };
    FileLockGuard::acquire(&common_dir.join("flightdeck-commit.lock"))
}

pub(crate) fn is_safe_git_ref(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && !name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
}

fn git_diff_names(repo_dir: &Path, target: &str, branch: &str) -> Vec<String> {
    if !is_safe_git_ref(target) || !is_safe_git_ref(branch) {
        return Vec::new();
    }
    let range = format!("{target}...{branch}");
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(["diff", "--name-only", "--end-of-options", &range, "--"])
        .output();
    let stdout = match out {
        Ok(o) if o.status.success() => o.stdout,
        _ => {
            let fallback = format!("origin/{target}...{branch}");
            match Command::new("git")
                .arg("-C")
                .arg(repo_dir)
                .args(["diff", "--name-only", "--end-of-options", &fallback, "--"])
                .output()
            {
                Ok(o) if o.status.success() => o.stdout,
                _ => return Vec::new(),
            }
        }
    };
    String::from_utf8_lossy(&stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Serializes trunk commits through a temporary `GIT_INDEX_FILE` populated from `HEAD`,
/// staging and committing ONLY `leased_paths` while leaving unrelated dirty files untouched.
pub fn commit_scoped_trunk(
    repo_dir: &Path,
    leased_paths: &[String],
    message: &str,
) -> Result<String, String> {
    let tmp_idx = TempPathGuard::new("idx");
    commit_scoped_trunk_with_index(repo_dir, leased_paths, message, tmp_idx.path())
}

fn commit_scoped_trunk_with_index(
    repo_dir: &Path,
    leased_paths: &[String],
    message: &str,
    tmp_idx_path: &Path,
) -> Result<String, String> {
    let _thread_guard = COMMIT_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    commit_scoped_trunk_flocked(repo_dir, leased_paths, message, tmp_idx_path)
}

fn commit_scoped_trunk_flocked(
    repo_dir: &Path,
    leased_paths: &[String],
    message: &str,
    tmp_idx_path: &Path,
) -> Result<String, String> {
    if leased_paths.is_empty() {
        return Err("leased_paths must not be empty".into());
    }
    for raw in leased_paths {
        validate_leased_path(raw)?;
    }
    if message.trim().is_empty() {
        return Err("commit message must not be empty".into());
    }

    let _file_lock = acquire_repo_commit_lock(repo_dir)?;
    let has_head = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(["rev-parse", "--verify", "HEAD"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    if has_head {
        run_git(
            Command::new("git")
                .arg("-C")
                .arg(repo_dir)
                .env("GIT_INDEX_FILE", tmp_idx_path)
                .args(["read-tree", "HEAD"]),
        )?;
    }

    let mut add_cmd = Command::new("git");
    add_cmd
        .arg("-C")
        .arg(repo_dir)
        .env("GIT_INDEX_FILE", tmp_idx_path)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(["add", "-A", "--"])
        .args(leased_paths);
    run_git(&mut add_cmd)?;

    if has_head {
        let unchanged = Command::new("git")
            .arg("-C")
            .arg(repo_dir)
            .env("GIT_INDEX_FILE", tmp_idx_path)
            .args(["diff", "--cached", "--quiet"])
            .status()
            .map_err(|e| format!("git diff failed: {e}"))?;
        if unchanged.success() {
            return Err("no changes in leased paths to commit".into());
        }
    }

    run_git(
        Command::new("git")
            .arg("-C")
            .arg(repo_dir)
            .env("GIT_INDEX_FILE", tmp_idx_path)
            .args(["commit", "-m", message]),
    )?;

    // Refresh ONLY leased_paths in the real index so committed files appear clean
    // without disturbing any other dirty or staged files in the workspace.
    let mut reset_cmd = Command::new("git");
    reset_cmd
        .arg("-C")
        .arg(repo_dir)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(["reset", "-q", "HEAD", "--"])
        .args(leased_paths);
    run_git(&mut reset_cmd)?;

    let sha = run_git(
        Command::new("git")
            .arg("-C")
            .arg(repo_dir)
            .args(["rev-parse", "HEAD"]),
    )?;
    Ok(sha.trim().to_string())
}

/// Atomically claims or renews `refs/claims/<claim_key>` in a dedicated private state repo
/// using commit objects and `git push --force-with-lease`.
pub fn claim_state_ref(
    state_repo_url: &str,
    claim_key: &str,
    machine_id: &str,
    ttl_secs: u64,
    now_ms: u64,
    profile: Option<&AuthProfile>,
) -> Result<String, String> {
    validate_remote_url(state_repo_url)?;
    validate_claim_key(claim_key)?;
    if machine_id.trim().is_empty() {
        return Err("machine_id must not be empty".into());
    }
    if ttl_secs == 0 {
        return Err("ttl_secs must be greater than zero".into());
    }

    let ref_name = format!("refs/claims/{claim_key}");
    let scratch = TempPathGuard::new("state-claim");
    std::fs::create_dir_all(scratch.path()).map_err(|e| e.to_string())?;
    run_git(
        Command::new("git")
            .args(["init", "--bare", "-q"])
            .arg(scratch.path()),
    )?;

    let existing_oid = remote_ref_oid(scratch.path(), state_repo_url, &ref_name, profile)?;
    let expected_oid = match &existing_oid {
        None => ZERO_OID.to_string(),
        Some(oid) => {
            let payload = fetch_claim_payload(scratch.path(), state_repo_url, &ref_name, profile)?;
            if payload.machine_id != machine_id && payload.expires_at > now_ms {
                return Err(format!(
                    "claim {claim_key:?} held by {} until {}",
                    payload.machine_id, payload.expires_at
                ));
            }
            oid.clone()
        }
    };

    let empty_tree = create_empty_tree(scratch.path())?;
    let payload = ClaimPayload {
        claim_key: claim_key.to_string(),
        machine_id: machine_id.to_string(),
        claimed_at: now_ms,
        expires_at: now_ms.saturating_add(ttl_secs.saturating_mul(1000)),
    };
    let msg = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
    let ts = format!("{} +0000", now_ms / 1000);

    let mut commit_cmd = Command::new("git");
    commit_cmd
        .arg("--git-dir")
        .arg(scratch.path())
        .env("GIT_AUTHOR_NAME", machine_id)
        .env("GIT_AUTHOR_EMAIL", format!("{machine_id}@flightdeck.local"))
        .env("GIT_COMMITTER_NAME", machine_id)
        .env(
            "GIT_COMMITTER_EMAIL",
            format!("{machine_id}@flightdeck.local"),
        )
        .env("GIT_AUTHOR_DATE", &ts)
        .env("GIT_COMMITTER_DATE", &ts)
        .args(["commit-tree", &empty_tree]);
    if let Some(parent) = &existing_oid {
        commit_cmd.args(["-p", parent]);
    }
    commit_cmd.args(["-m", &msg]);
    let new_oid = run_git(&mut commit_cmd)?.trim().to_string();

    let lease = format!("--force-with-lease={ref_name}:{expected_oid}");
    let refspec = format!("{new_oid}:{ref_name}");
    let mut push_cmd = Command::new("git");
    push_cmd
        .arg("--git-dir")
        .arg(scratch.path())
        .args(["push", &lease, state_repo_url, &refspec]);
    if let Some(p) = profile {
        apply_auth_profile(&mut push_cmd, p);
    }
    run_git(&mut push_cmd)?;

    Ok(new_oid)
}

/// Releases `refs/claims/<claim_key>` if held by `machine_id`, using atomic `--force-with-lease`.
pub fn release_state_ref(
    state_repo_url: &str,
    claim_key: &str,
    machine_id: &str,
    profile: Option<&AuthProfile>,
) -> Result<(), String> {
    validate_remote_url(state_repo_url)?;
    validate_claim_key(claim_key)?;
    let ref_name = format!("refs/claims/{claim_key}");
    let scratch = TempPathGuard::new("state-release");
    std::fs::create_dir_all(scratch.path()).map_err(|e| e.to_string())?;
    run_git(
        Command::new("git")
            .args(["init", "--bare", "-q"])
            .arg(scratch.path()),
    )?;

    let Some(existing_oid) = remote_ref_oid(scratch.path(), state_repo_url, &ref_name, profile)?
    else {
        return Ok(());
    };
    let payload = fetch_claim_payload(scratch.path(), state_repo_url, &ref_name, profile)?;
    if payload.machine_id != machine_id {
        return Err(format!(
            "cannot release claim {claim_key:?} owned by {}",
            payload.machine_id
        ));
    }

    let lease = format!("--force-with-lease={ref_name}:{existing_oid}");
    let delete_spec = format!(":{ref_name}");
    let mut push_cmd = Command::new("git");
    push_cmd.arg("--git-dir").arg(scratch.path()).args([
        "push",
        &lease,
        state_repo_url,
        &delete_spec,
    ]);
    if let Some(p) = profile {
        apply_auth_profile(&mut push_cmd, p);
    }
    run_git(&mut push_cmd)?;
    Ok(())
}

/// Injects an `AuthProfile`'s environment variables onto a child process `Command`.
pub fn apply_auth_profile(cmd: &mut Command, profile: &AuthProfile) {
    for (k, v) in &profile.env {
        if !k.trim().is_empty() {
            cmd.env(k, paths::expand_tilde(v));
        }
    }
}

/// Read-only git metadata extracted from a local repository without network access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitRepoInfo {
    pub remote_host: Option<String>,
    pub remote_org: Option<String>,
    pub forge: ForgeKind,
    pub default_branch: String,
    pub has_worktrees: bool,
    pub is_submodule: bool,
}

/// Reads local git metadata (origin remote, forge kind, default branch, worktrees) without network or writes.
pub(crate) fn read_repo_git_info(repo_dir: &Path) -> Option<GitRepoInfo> {
    let (git_dir, common_dir, is_linked_worktree, is_submodule) = resolve_git_dirs(repo_dir)?;
    let has_worktrees = is_linked_worktree
        || std::fs::read_dir(common_dir.join("worktrees"))
            .ok()
            .is_some_and(|mut it| it.any(|e| e.ok().is_some_and(|entry| entry.path().is_dir())));

    let config_url = std::fs::read_to_string(common_dir.join("config"))
        .ok()
        .and_then(|text| parse_git_config_origin(&text));
    let remote_url = config_url.or_else(|| git_origin_url(repo_dir));
    let remote_host = remote_url.as_deref().and_then(extract_remote_host);
    let remote_org = remote_url.as_deref().and_then(extract_remote_org);
    let forge = classify_forge(remote_host.as_deref(), repo_dir);
    let default_branch = read_default_branch(&git_dir, &common_dir);

    Some(GitRepoInfo {
        remote_host,
        remote_org,
        forge,
        default_branch,
        has_worktrees,
        is_submodule,
    })
}

/// Prepares an isolated git worktree at `wt_path` on `branch` for a local repository with commits.
pub(crate) fn prepare_worktree(
    repo_dir: &Path,
    wt_path: &Path,
    branch: &str,
) -> Result<PathBuf, String> {
    if !is_safe_git_ref(branch) {
        return Err(format!("invalid branch name {branch:?}"));
    }
    let has_head = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(["rev-parse", "--verify", "HEAD"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_head {
        return Err("repository has no commits".into());
    }
    if wt_path.is_dir() && wt_path.join(".git").exists() {
        return Ok(wt_path.to_path_buf());
    }
    if let Some(parent) = wt_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let ref_name = format!("refs/heads/{branch}");
    let branch_exists = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(["show-ref", "--verify", "--quiet", &ref_name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_dir).args(["worktree", "add"]);
    if branch_exists {
        cmd.arg(wt_path).arg(branch);
    } else {
        cmd.args(["-b", branch]).arg(wt_path).arg("HEAD");
    }
    run_git(&mut cmd)?;
    Ok(wt_path.to_path_buf())
}

fn resolve_git_dirs(repo_dir: &Path) -> Option<(PathBuf, PathBuf, bool, bool)> {
    let dot_git = repo_dir.join(".git");
    if dot_git.is_dir() {
        return Some((dot_git.clone(), dot_git, false, false));
    }
    if !dot_git.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let raw = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("gitdir:"))?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    let git_dir = if p.is_absolute() { p } else { repo_dir.join(p) };
    let norm = git_dir.to_string_lossy().replace('\\', "/");
    let is_submodule = norm.contains("/.git/modules/") || norm.contains("/modules/");
    let is_linked_worktree = norm.contains("/worktrees/");
    let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|raw_common| {
            let cp = PathBuf::from(raw_common);
            if cp.is_absolute() {
                cp
            } else {
                git_dir.join(cp)
            }
        })
        .unwrap_or_else(|| git_dir.clone());
    Some((git_dir, common_dir, is_linked_worktree, is_submodule))
}

fn parse_git_config_origin(text: &str) -> Option<String> {
    let mut in_origin = false;
    let mut in_any_remote = false;
    let mut fallback = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line[1..line.len() - 1].trim();
            in_origin = header.eq_ignore_ascii_case("remote \"origin\"");
            in_any_remote = header.to_ascii_lowercase().starts_with("remote ");
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("url")
        {
            let val = v.trim().trim_matches('"').to_string();
            if !val.is_empty() {
                if in_origin {
                    return Some(val);
                }
                if in_any_remote && fallback.is_none() {
                    fallback = Some(val);
                }
            }
        }
    }
    fallback
}

fn git_origin_url(repo_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!url.is_empty()).then_some(url)
}

/// Reads the `origin` remote URL of `repo_dir` purely read-only via `git remote get-url origin`,
/// falling back to parsing `.git/config`.
pub(crate) fn read_origin_url(repo_dir: &Path) -> Option<String> {
    if !repo_dir.is_dir() {
        return None;
    }
    if let Some(url) = git_origin_url(repo_dir) {
        return Some(url);
    }
    let (_, common_dir, _, _) = resolve_git_dirs(repo_dir)?;
    std::fs::read_to_string(common_dir.join("config"))
        .ok()
        .and_then(|text| parse_git_config_origin(&text))
}

/// Reads the current git branch name and short HEAD SHA of `repo_dir` without mutating state.
pub(crate) fn read_current_branch_and_head(repo_dir: &Path) -> (Option<String>, Option<String>) {
    if !repo_dir.is_dir() {
        return (None, None);
    }
    let branch = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Command::new("git")
                .arg("-C")
                .arg(repo_dir)
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty() && s != "HEAD")
        });
    let head = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    (branch, head)
}

pub(crate) fn extract_remote_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with("file://")
    {
        return None;
    }
    if let Some((_, rest)) = trimmed.split_once("://") {
        let authority = rest.split('/').next().unwrap_or("");
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = if let Some(stripped) = host_port.strip_prefix('[') {
            stripped.split(']').next().unwrap_or("")
        } else {
            host_port.split(':').next().unwrap_or("")
        };
        let host = host.trim().to_ascii_lowercase();
        return (!host.is_empty()).then_some(host);
    }
    if let Some((left, right)) = trimmed.split_once(':')
        && !right.is_empty()
        && !left.contains('/')
    {
        let host = left
            .rsplit('@')
            .next()
            .unwrap_or(left)
            .trim()
            .to_ascii_lowercase();
        return (!host.is_empty()).then_some(host);
    }
    None
}

fn extract_remote_org(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with("file://")
    {
        return None;
    }
    let path_part = if let Some((_, rest)) = trimmed.split_once("://") {
        rest.split_once('/').map(|(_, p)| p)?
    } else if let Some((left, right)) = trimmed.split_once(':')
        && !left.contains('/')
    {
        right
    } else {
        return None;
    };
    let org = path_part
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or("")
        .trim_end_matches(".git")
        .trim()
        .to_ascii_lowercase();
    (!org.is_empty()).then_some(org)
}

fn classify_forge(host: Option<&str>, repo_dir: &Path) -> ForgeKind {
    let Some(host) = host else {
        return ForgeKind::Local;
    };
    if host == "github.com" || host.ends_with(".github.com") || host.contains("github") {
        ForgeKind::Github
    } else if host.contains("gitlab") || repo_dir.join(".gitlab-ci.yml").exists() {
        ForgeKind::Gitlab
    } else {
        ForgeKind::Local
    }
}

fn read_default_branch(git_dir: &Path, common_dir: &Path) -> String {
    if let Ok(origin_head) = std::fs::read_to_string(common_dir.join("refs/remotes/origin/HEAD"))
        && let Some(sym) = origin_head.trim().strip_prefix("ref:")
        && let Some(branch) = sym.trim().strip_prefix("refs/remotes/origin/")
        && !branch.is_empty()
    {
        return branch.to_string();
    }

    let head_branch = std::fs::read_to_string(git_dir.join("HEAD"))
        .ok()
        .and_then(|s| {
            s.trim()
                .strip_prefix("ref:")
                .and_then(|r| r.trim().strip_prefix("refs/heads/"))
                .map(str::to_string)
        })
        .filter(|b| !b.is_empty());

    const PREFERRED: &[&str] = &["main", "master", "stg", "staging"];
    if let Some(ref b) = head_branch
        && PREFERRED.contains(&b.as_str())
    {
        return b.clone();
    }

    let packed = std::fs::read_to_string(common_dir.join("packed-refs")).unwrap_or_default();
    for cand in PREFERRED {
        let local_ref = common_dir.join("refs/heads").join(cand);
        let remote_ref = common_dir.join("refs/remotes/origin").join(cand);
        let packed_local = format!("refs/heads/{cand}");
        let packed_remote = format!("refs/remotes/origin/{cand}");
        if local_ref.exists()
            || remote_ref.exists()
            || packed.lines().any(|line| {
                let Some(r) = line.split_whitespace().nth(1) else {
                    return false;
                };
                r == packed_local || r == packed_remote
            })
        {
            return (*cand).to_string();
        }
    }

    head_branch.unwrap_or_else(|| "main".into())
}

fn validate_leased_path(raw: &str) -> Result<(), String> {
    if raw.is_empty()
        || raw != raw.trim()
        || raw.starts_with(':')
        || raw
            .chars()
            .any(|c| matches!(c, '*' | '?' | '[' | '\0') || c.is_control())
    {
        return Err(format!("invalid leased path {raw:?}"));
    }
    let p = Path::new(raw);
    let mut has_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("invalid leased path {raw:?}"));
            }
        }
    }
    if p.is_absolute() || !has_normal {
        return Err(format!("invalid leased path {raw:?}"));
    }
    Ok(())
}

fn validate_remote_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(format!("invalid state repo url {url:?}"));
    }
    Ok(())
}

fn validate_claim_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.starts_with('/') || key.ends_with('/') {
        return Err(format!("invalid claim key {key:?}"));
    }
    for seg in key.split('/') {
        if seg.is_empty()
            || seg.starts_with('.')
            || seg.ends_with('.')
            || seg.ends_with(".lock")
            || seg.contains("..")
            || seg.contains("@{")
            || !seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(format!("invalid claim key {key:?}"));
        }
    }
    Ok(())
}

fn remote_ref_oid(
    git_dir: &Path,
    remote_url: &str,
    ref_name: &str,
    profile: Option<&AuthProfile>,
) -> Result<Option<String>, String> {
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(git_dir)
        .args(["ls-remote", remote_url, ref_name]);
    if let Some(p) = profile {
        apply_auth_profile(&mut cmd, p);
    }
    let out = run_git(&mut cmd)?;
    for line in out.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(oid), Some(name)) = (parts.next(), parts.next())
            && name == ref_name
        {
            return Ok(Some(oid.to_string()));
        }
    }
    Ok(None)
}

fn fetch_claim_payload(
    git_dir: &Path,
    remote_url: &str,
    ref_name: &str,
    profile: Option<&AuthProfile>,
) -> Result<ClaimPayload, String> {
    let refspec = format!("+{ref_name}:refs/fetched/claim");
    let mut fetch_cmd = Command::new("git");
    fetch_cmd.arg("--git-dir").arg(git_dir).args([
        "fetch",
        "--no-tags",
        "--depth=1",
        remote_url,
        &refspec,
    ]);
    if let Some(p) = profile {
        apply_auth_profile(&mut fetch_cmd, p);
    }
    run_git(&mut fetch_cmd)?;
    let body = run_git(Command::new("git").arg("--git-dir").arg(git_dir).args([
        "log",
        "-1",
        "--format=%B",
        "refs/fetched/claim",
    ]))?;
    serde_json::from_str(body.trim())
        .map_err(|e| format!("corrupt claim payload on {ref_name}: {e}"))
}

fn create_empty_tree(git_dir: &Path) -> Result<String, String> {
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .arg("mktree")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git mktree spawn failed: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"");
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("git mktree failed: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_git(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.output().map_err(|e| format!("git spawn failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(format!("git command failed: {detail}"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{ExecTrack, ForgeKind, MergeStrategy};

    fn temp_dir(label: &str) -> PathBuf {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("flightdeck-ops-{label}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        run_git(Command::new("git").arg("-C").arg(dir).args(args)).unwrap()
    }

    fn init_repo(dir: &Path) {
        git_in(dir, &["init", "-b", "main"]);
        git_in(dir, &["config", "user.email", "dev@flightdeck.test"]);
        git_in(dir, &["config", "user.name", "Flightdeck Test"]);
    }

    #[test]
    fn commit_scoped_trunk_commits_only_leased_paths_and_cleans_temp_index() {
        let root = temp_dir("scoped-trunk");
        init_repo(&root);
        std::fs::write(root.join("leased.txt"), "v1\n").unwrap();
        std::fs::write(root.join("removable.txt"), "gone\n").unwrap();
        std::fs::write(root.join("other.txt"), "v1\n").unwrap();
        git_in(&root, &["add", "."]);
        git_in(&root, &["commit", "-m", "init"]);

        std::fs::write(root.join("leased.txt"), "v2\n").unwrap();
        std::fs::write(root.join("other.txt"), "dirty-unrelated\n").unwrap();

        let tmp_idx = TempPathGuard::new("test-idx");
        let idx_path = tmp_idx.path().to_path_buf();
        let sha = {
            let guard = tmp_idx;
            commit_scoped_trunk_with_index(
                &root,
                &["leased.txt".into()],
                "feat: leased slice only",
                guard.path(),
            )
            .unwrap()
        };
        assert_eq!(sha.len(), 40);
        assert!(!idx_path.exists(), "temp index file must be cleaned up");

        let committed_files = git_in(&root, &["show", "--pretty=", "--name-only", &sha]);
        assert_eq!(committed_files.trim(), "leased.txt");

        let status = git_in(&root, &["status", "--porcelain"]);
        assert_eq!(status.trim_end(), " M other.txt");
        assert_eq!(
            std::fs::read_to_string(root.join("other.txt")).unwrap(),
            "dirty-unrelated\n"
        );

        std::fs::write(root.join("staged_other.txt"), "staged-by-human\n").unwrap();
        git_in(&root, &["add", "staged_other.txt"]);
        std::fs::write(root.join("leased_new.txt"), "brand new\n").unwrap();
        let sha2 =
            commit_scoped_trunk(&root, &["leased_new.txt".into()], "feat: add leased_new").unwrap();
        assert_ne!(sha2, sha);
        assert_eq!(
            git_in(&root, &["show", "--pretty=", "--name-only", &sha2]).trim(),
            "leased_new.txt"
        );
        let status2 = git_in(&root, &["status", "--porcelain"]);
        assert!(status2.contains(" M other.txt"), "got: {status2}");
        assert!(status2.contains("A  staged_other.txt"), "got: {status2}");
        assert!(!status2.contains("leased_new.txt"), "got: {status2}");

        std::fs::remove_file(root.join("removable.txt")).unwrap();
        let sha3 =
            commit_scoped_trunk(&root, &["removable.txt".into()], "chore: delete leased").unwrap();
        assert_eq!(
            git_in(&root, &["show", "--pretty=", "--name-only", &sha3]).trim(),
            "removable.txt"
        );
        let status3 = git_in(&root, &["status", "--porcelain"]);
        assert!(!status3.contains("removable.txt"), "got: {status3}");
        assert!(status3.contains(" M other.txt"), "got: {status3}");

        for bad in [
            ".",
            "./",
            "./.",
            ":/",
            ":(top)other.txt",
            "*.txt",
            "other?.txt",
            "other[0].txt",
            " leased.txt",
            "leased.txt ",
            "../other.txt",
            "/etc/passwd",
        ] {
            assert!(
                commit_scoped_trunk(&root, &[bad.into()], "bad path").is_err(),
                "expected rejection for path {bad:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn commit_scoped_trunk_flock_serializes_concurrent_commits_under_slow_hook() {
        let root = temp_dir("flock-race");
        init_repo(&root);
        std::fs::write(root.join("a.txt"), "a0\n").unwrap();
        std::fs::write(root.join("b.txt"), "b0\n").unwrap();
        git_in(&root, &["add", "."]);
        git_in(&root, &["commit", "-m", "init"]);

        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nsleep 0.25\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        std::fs::write(root.join("a.txt"), "a1\n").unwrap();
        std::fs::write(root.join("b.txt"), "b1\n").unwrap();

        let r1 = root.clone();
        let t1 = std::thread::spawn(move || {
            let idx = TempPathGuard::new("flock-a");
            commit_scoped_trunk_flocked(&r1, &["a.txt".into()], "commit A", idx.path())
        });
        let r2 = root.clone();
        let t2 = std::thread::spawn(move || {
            let idx = TempPathGuard::new("flock-b");
            commit_scoped_trunk_flocked(&r2, &["b.txt".into()], "commit B", idx.path())
        });

        let sha_a = t1.join().unwrap().unwrap();
        let sha_b = t2.join().unwrap().unwrap();
        assert_ne!(sha_a, sha_b);
        assert_eq!(
            git_in(&root, &["show", "--pretty=%s", "--no-patch", &sha_a]).trim(),
            "commit A"
        );
        assert_eq!(
            git_in(&root, &["show", "--pretty=", "--name-only", &sha_a]).trim(),
            "a.txt"
        );
        assert_eq!(
            git_in(&root, &["show", "--pretty=%s", "--no-patch", &sha_b]).trim(),
            "commit B"
        );
        assert_eq!(
            git_in(&root, &["show", "--pretty=", "--name-only", &sha_b]).trim(),
            "b.txt"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn claim_state_ref_enforces_cas_ttl_steal_and_release() {
        let root = temp_dir("state-claims");
        let bare = root.join("flightdeck-state.git");
        std::fs::create_dir_all(&bare).unwrap();
        run_git(
            Command::new("git")
                .args(["init", "--bare", "-q"])
                .arg(&bare),
        )
        .unwrap();
        let url = bare.to_string_lossy().into_owned();

        let t0: u64 = 1_700_000_000_000;
        let oid_a = claim_state_ref(&url, "bfg/C11", "PC-A", 60, t0, None).unwrap();
        assert_eq!(oid_a.len(), 40);

        let err = claim_state_ref(&url, "bfg/C11", "PC-B", 60, t0 + 30_000, None).unwrap_err();
        assert!(err.contains("PC-A"), "unexpected error: {err}");

        assert!(release_state_ref(&url, "bfg/C11", "PC-B", None).is_err());

        let oid_b = claim_state_ref(&url, "bfg/C11", "PC-B", 60, t0 + 60_000, None).unwrap();
        assert_ne!(oid_b, oid_a);

        release_state_ref(&url, "bfg/C11", "PC-B", None).unwrap();
        let refs = run_git(
            Command::new("git")
                .arg("--git-dir")
                .arg(&bare)
                .arg("show-ref"),
        )
        .unwrap_or_default();
        assert!(refs.trim().is_empty(), "expected empty refs, got: {refs}");

        for bad_key in [
            "foo/.bar",
            "foo.lock/bar",
            "foo/bar.",
            "foo//bar",
            "foo/@{bar}",
            ".hidden",
            "a..b",
        ] {
            assert!(
                claim_state_ref(&url, bad_key, "PC-A", 60, t0, None).is_err(),
                "expected invalid claim key {bad_key:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_file_overlaps_reports_exact_shared_file_and_cards() {
        let root = temp_dir("overlaps");
        let api_dir = root.join("api");
        std::fs::create_dir_all(&api_dir).unwrap();
        init_repo(&api_dir);
        std::fs::write(api_dir.join("shared.rs"), "fn base() {}\n").unwrap();
        std::fs::write(api_dir.join("unique_a.rs"), "fn a() {}\n").unwrap();
        git_in(&api_dir, &["add", "."]);
        git_in(&api_dir, &["commit", "-m", "init"]);

        git_in(&api_dir, &["checkout", "-b", "feat/c1"]);
        std::fs::write(api_dir.join("shared.rs"), "fn c1() {}\n").unwrap();
        std::fs::write(api_dir.join("unique_a.rs"), "fn a1() {}\n").unwrap();
        git_in(&api_dir, &["add", "."]);
        git_in(&api_dir, &["commit", "-m", "c1"]);

        git_in(&api_dir, &["checkout", "main"]);
        git_in(&api_dir, &["checkout", "-b", "feat/c2"]);
        std::fs::write(api_dir.join("shared.rs"), "fn c2() {}\n").unwrap();
        std::fs::write(api_dir.join("unique_b.rs"), "fn b2() {}\n").unwrap();
        git_in(&api_dir, &["add", "."]);
        git_in(&api_dir, &["commit", "-m", "c2"]);

        let repos = vec![RepoSpec {
            name: "api".into(),
            path: "api".into(),
            target: "main".into(),
            forge: ForgeKind::Github,
            merge: MergeStrategy::Squash,
            after: vec![],
        }];
        let card = |id: &str, branch: &str| Card {
            id: id.into(),
            title: id.into(),
            col: "build".into(),
            scopes: vec![],
            needs: vec![],
            owner_machine: None,
            attempt_epoch: 1,
            last_writer_model: None,
            head_sha: None,
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![ExecTrack {
                label: "api".into(),
                status: "active".into(),
                repo: "api".into(),
                branch: branch.into(),
                worktree: String::new(),
                merge: Some(MergeStrategy::Squash),
                pr: None,
                after: vec![],
                terminal: None,
            }],
            evidence: vec![],
            screenshots: vec![],
            decisions: vec![],
            brief: vec![],
            steps: vec![],
            ..Card::default()
        };

        let overlaps = detect_file_overlaps(
            &root,
            &repos,
            &[card("C-1", "feat/c1"), card("C-2", "feat/c2")],
        );
        assert_eq!(
            overlaps,
            vec![Overlap {
                repo: "api".into(),
                file: "shared.rs".into(),
                cards: vec!["C-1".into(), "C-2".into()],
            }]
        );

        let pwn_prefix = root.join("pwned-file");
        let injected_repos = vec![RepoSpec {
            name: "api".into(),
            path: "api".into(),
            target: format!("--output={}", pwn_prefix.display()),
            forge: ForgeKind::Github,
            merge: MergeStrategy::Squash,
            after: vec![],
        }];
        let injected = detect_file_overlaps(
            &root,
            &injected_repos,
            &[card("C-1", "feat/c1"), card("C-2", "feat/c2")],
        );
        assert!(injected.is_empty());
        assert!(!pwn_prefix.exists());
        let pwn_with_suffix = PathBuf::from(format!("{}...feat/c1", pwn_prefix.display()));
        assert!(!pwn_with_suffix.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_auth_profile_injects_env_vars() {
        let profile = AuthProfile {
            env: HashMap::from([("FD_TEST_TOKEN".into(), "ok-value".into())]),
        };
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf '%s' \"$FD_TEST_TOKEN\""]);
        apply_auth_profile(&mut cmd, &profile);
        let out = cmd.output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok-value");
    }

    #[test]
    fn read_repo_git_info_and_prepare_worktree_cover_forges_and_branches() {
        assert_eq!(
            extract_remote_host("git@github.com:org/repo.git").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            extract_remote_host("ssh://git@gitlab.corp.io:2222/team/svc.git").as_deref(),
            Some("gitlab.corp.io")
        );
        assert_eq!(
            extract_remote_host("https://token@github.com/org/repo").as_deref(),
            Some("github.com")
        );
        assert_eq!(extract_remote_host("/tmp/local-bare.git"), None);
        assert_eq!(extract_remote_host("file:///tmp/local-bare.git"), None);

        let root = temp_dir("git-info");
        let gh_repo = root.join("gh-app");
        std::fs::create_dir_all(&gh_repo).unwrap();
        init_repo(&gh_repo);
        git_in(
            &gh_repo,
            &["remote", "add", "origin", "git@github.com:alice/gh-app.git"],
        );
        std::fs::write(gh_repo.join("README.md"), "hi\n").unwrap();
        git_in(&gh_repo, &["add", "."]);
        git_in(&gh_repo, &["commit", "-m", "init"]);

        let info = read_repo_git_info(&gh_repo).unwrap();
        assert_eq!(info.forge, ForgeKind::Github);
        assert_eq!(info.default_branch, "main");
        assert!(!info.has_worktrees);

        let wt = gh_repo.join(".flightdeck/worktrees/T-1");
        let created = prepare_worktree(&gh_repo, &wt, "fd/t-1").unwrap();
        assert_eq!(created, wt);
        assert!(wt.join(".git").exists());
        assert_eq!(prepare_worktree(&gh_repo, &wt, "fd/t-1").unwrap(), wt);

        let info_after = read_repo_git_info(&gh_repo).unwrap();
        assert!(info_after.has_worktrees);

        let gl_repo = root.join("gl-svc");
        std::fs::create_dir_all(&gl_repo).unwrap();
        git_in(&gl_repo, &["init", "-b", "stg"]);
        git_in(
            &gl_repo,
            &[
                "remote",
                "add",
                "origin",
                "https://git.corp.internal/team/gl-svc.git",
            ],
        );
        std::fs::write(gl_repo.join(".gitlab-ci.yml"), "stages: [test]\n").unwrap();
        let gl_info = read_repo_git_info(&gl_repo).unwrap();
        assert_eq!(gl_info.forge, ForgeKind::Gitlab);
        assert_eq!(gl_info.default_branch, "stg");

        assert!(prepare_worktree(&gh_repo, &root.join("bad-wt"), "--evil").is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
