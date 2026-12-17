//! GitHub Issues 2-way sync and bounded issue-close helper backed by `gh -R <owner/repo>`.

use std::collections::HashMap;
use std::process::Command;

use serde::{Deserialize, Serialize};

use super::{
    BoardStore, Card, ColumnKind, load_board, load_cards_with_paths, load_manifest, next_card_id,
    prefix_for_manifest, safe_card_filename, validate_card_id, validate_gh_label, validate_gh_repo,
    write_card, write_typed_json,
};
use crate::board_ops;
use crate::machine::{self, AuthProfile};

/// GitHub issue payload returned by `gh issue list --json number,title,body,labels,url`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhIssue {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub url: String,
}

/// Summary report emitted by GitHub issue synchronization.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhSyncReport {
    pub workspace_id: String,
    pub repo: String,
    pub dry_run: bool,
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub skipped: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawGhLabel {
    Name(String),
    Object { name: String },
}

#[derive(Deserialize)]
struct RawGhIssue {
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    labels: Vec<RawGhLabel>,
    #[serde(default)]
    url: Option<String>,
}

/// Parses JSON output from `gh issue list --json number,title,body,labels,url` (accepting both
/// `[{"name": "..."}]` label objects and plain string labels).
pub fn parse_gh_issues(json_str: &str) -> Result<Vec<GhIssue>, String> {
    let raw: Vec<RawGhIssue> = serde_json::from_str(json_str.trim())
        .map_err(|e| format!("invalid GitHub issues JSON: {e}"))?;
    Ok(raw
        .into_iter()
        .map(|item| GhIssue {
            number: item.number,
            title: item.title,
            body: item.body.unwrap_or_default(),
            labels: item
                .labels
                .into_iter()
                .map(|l| match l {
                    RawGhLabel::Name(s) => s,
                    RawGhLabel::Object { name } => name,
                })
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            url: item.url.unwrap_or_default(),
        })
        .collect())
}

fn match_leading_card_id(title: &str) -> Option<(String, &str)> {
    let trimmed = title.trim();
    let (candidate_src, had_bracket) = match trimmed.strip_prefix('[') {
        Some(rest) => (rest, true),
        None => (trimmed, false),
    };

    let bytes = candidate_src.as_bytes();
    let &first = bytes.first()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let mut i = 1usize;
    while i < bytes.len() && i < 8 && bytes[i].is_ascii_alphanumeric() {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'-' {
        return None;
    }
    let digits_start = i + 1;
    let mut j = digits_start;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j == digits_start {
        return None;
    }

    let rest = if had_bracket {
        if bytes.get(j) != Some(&b']') {
            return None;
        }
        &candidate_src[(j + 1)..]
    } else {
        match candidate_src[j..].chars().next() {
            None => "",
            Some(ch) if ch.is_whitespace() || matches!(ch, ':' | '-' | '—' | '–' | ')' | '/') => {
                &candidate_src[j..]
            }
            _ => return None,
        }
    };

    let token = &candidate_src[..j];
    validate_card_id(token).ok()?;
    Some((token.to_string(), rest))
}

fn strip_issue_id_prefix(title: &str) -> String {
    let trimmed = title.trim();
    if let Some((_, rest)) = match_leading_card_id(trimmed) {
        let cleaned = rest
            .trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, ':' | '-' | '—' | '–' | ')' | '/')
            })
            .trim();
        if !cleaned.is_empty() {
            return cleaned.to_string();
        }
    }
    trimmed.to_string()
}

/// Extracts an explicit card ID prefix from `issue.title` (e.g. `"BL-315 Fix crash"` or
/// `"[BL-315] Fix crash"` -> `"BL-315"`), falling back to `"<prefix>-<number>"`.
pub fn extract_card_id_from_issue(issue: &GhIssue, prefix: &str) -> String {
    if let Some((token, _)) = match_leading_card_id(&issue.title) {
        return token;
    }

    let clean_prefix: String = prefix
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let fallback_prefix = if clean_prefix
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
    {
        clean_prefix
    } else {
        "GH".into()
    };
    format!("{fallback_prefix}-{}", issue.number)
}

/// Closes a GitHub issue explicitly targeting `-R <repo>` with optional `AuthProfile` env injection.
pub fn close_gh_issue(
    repo: &str,
    number: u64,
    comment: &str,
    profile: Option<&AuthProfile>,
) -> Result<String, String> {
    let valid_repo = validate_gh_repo(repo)?;
    if number == 0 {
        return Err("GitHub issue number must be greater than zero".into());
    }
    let num_str = number.to_string();
    let mut cmd = Command::new("gh");
    cmd.args(["issue", "close", &num_str, "-R", &valid_repo]);
    let trimmed_comment = comment.trim();
    if !trimmed_comment.is_empty() {
        cmd.args(["--comment", trimmed_comment]);
    }
    if let Some(p) = profile {
        board_ops::apply_auth_profile(&mut cmd, p);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to spawn gh issue close: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(format!("gh issue close failed: {detail}"));
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() {
        Ok(format!("Closed {valid_repo}#{number}"))
    } else {
        Ok(stdout)
    }
}

fn issue_brief_lines(issue: &GhIssue) -> Vec<String> {
    let mut lines: Vec<String> = issue
        .body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(5)
        .map(str::to_string)
        .collect();
    let url = issue.url.trim();
    if !url.is_empty() && !lines.iter().any(|l| l.contains(url)) {
        lines.push(url.to_string());
    }
    lines
}

fn issue_scopes(labels: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for label in labels {
        let lower = label.trim().to_ascii_lowercase();
        if let Some(scope) = lower.strip_prefix("scope:") {
            let s = scope.trim();
            if !s.is_empty() && !out.iter().any(|existing| existing == s) {
                out.push(s.to_string());
            }
        }
    }
    out
}

impl BoardStore {
    /// Synchronizes parsed GitHub issues into `ws_id` without clobbering local `tracks`,
    /// `attempt_epoch`, `decisions`, `steps`, or cards already in `Gate`/`Done` columns.
    pub fn sync_gh_issues_into_workspace(
        &self,
        ws_id: &str,
        issues: &[GhIssue],
        dry_run: bool,
    ) -> Result<GhSyncReport, String> {
        let report = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            if manifest.autopilot
                && manifest
                    .gh_label
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
            {
                return Err(format!(
                    "workspace {ws_id:?} has autopilot enabled without gh_label; configure a maintainer-applied gh_label before syncing GitHub issues"
                ));
            }
            let board = load_board(&root)?;
            if board.columns.is_empty() {
                return Err(format!("workspace {ws_id:?} has no columns"));
            }

            let queue_col = board
                .columns
                .iter()
                .find(|c| c.kind == ColumnKind::Queue)
                .unwrap_or(&board.columns[0])
                .id
                .clone();
            let active_col = board
                .columns
                .iter()
                .find(|c| c.kind == ColumnKind::Active)
                .map(|c| c.id.clone())
                .unwrap_or_else(|| queue_col.clone());
            let col_kinds: HashMap<&str, ColumnKind> = board
                .columns
                .iter()
                .map(|c| (c.id.as_str(), c.kind))
                .collect();

            let prefix = prefix_for_manifest(&manifest);
            let repo = manifest.gh_repo.clone().unwrap_or_default();
            let machine_cfg = machine::load_machine_from(&self.machine_path);
            let mut existing = load_cards_with_paths(&root);

            let mut report = GhSyncReport {
                workspace_id: manifest.id.clone(),
                repo: repo.clone(),
                dry_run,
                created: Vec::new(),
                updated: Vec::new(),
                skipped: Vec::new(),
            };

            for issue in issues {
                let raw_title = issue.title.trim();
                if raw_title.is_empty() {
                    continue;
                }
                let title = strip_issue_id_prefix(raw_title);
                let derived_id = extract_card_id_from_issue(issue, &prefix);
                let ext_ref = if repo.is_empty() {
                    format!("gh:#{}", issue.number)
                } else {
                    format!("gh:{repo}#{}", issue.number)
                };

                let labels_lower: Vec<String> = issue
                    .labels
                    .iter()
                    .map(|l| l.trim().to_ascii_lowercase())
                    .collect();
                let is_blocked = labels_lower
                    .iter()
                    .any(|l| l == "status:blocked" || l == "blocked");
                let is_in_progress = labels_lower
                    .iter()
                    .any(|l| l == "status:in-progress" || l == "in-progress");
                let is_ready = labels_lower
                    .iter()
                    .any(|l| l == "status:ready" || l == "ready");
                let priority = u8::from(
                    labels_lower
                        .iter()
                        .any(|l| l == "size:l" || l == "class" || l == "priority:high")
                        || raw_title.to_ascii_lowercase().contains("(class)"),
                );

                let mapped_col = if is_in_progress {
                    Some(active_col.as_str())
                } else if is_ready {
                    Some(queue_col.as_str())
                } else {
                    None
                };

                let matched_idx = existing
                    .iter()
                    .position(|(c, _)| c.external_ref.as_deref() == Some(ext_ref.as_str()));

                if let Some(idx) = matched_idx {
                    let (existing_card, existing_path) = &mut existing[idx];
                    let before = existing_card.clone();
                    existing_card.title = title;
                    existing_card.external_ref = Some(ext_ref);
                    existing_card.priority = priority;

                    let cur_kind = col_kinds.get(existing_card.col.as_str()).copied();
                    if !matches!(
                        cur_kind,
                        Some(ColumnKind::Active | ColumnKind::Gate | ColumnKind::Done)
                    ) && let Some(target_col) = mapped_col
                    {
                        existing_card.col = target_col.to_string();
                    }
                    if is_blocked
                        && existing_card.hold_reason.is_none()
                        && !matches!(cur_kind, Some(ColumnKind::Done))
                    {
                        existing_card.hold_reason = Some("Blocked on GitHub".into());
                    }

                    if *existing_card != before {
                        if !dry_run {
                            write_typed_json(existing_path, existing_card)?;
                        }
                        report.updated.push(existing_card.id.clone());
                    } else {
                        report.skipped.push(existing_card.id.clone());
                    }
                } else {
                    let derived_path = root
                        .join(".flightdeck/tasks")
                        .join(format!("{}.json", safe_card_filename(&derived_id)));
                    let id_collides = existing
                        .iter()
                        .any(|(c, _)| c.id.eq_ignore_ascii_case(&derived_id))
                        || derived_path.exists();
                    let card_id = if id_collides {
                        let existing_cards: Vec<Card> =
                            existing.iter().map(|(c, _)| c.clone()).collect();
                        next_card_id(&root, &manifest, &existing_cards)
                    } else {
                        derived_id
                    };

                    let new_card = Card {
                        id: card_id.clone(),
                        title,
                        col: mapped_col.unwrap_or(&queue_col).to_string(),
                        scopes: issue_scopes(&issue.labels),
                        owner_machine: Some(machine_cfg.machine_id.clone()),
                        hold_reason: is_blocked.then(|| "Blocked on GitHub".into()),
                        brief: issue_brief_lines(issue),
                        external_ref: Some(ext_ref),
                        priority,
                        ..Card::default()
                    };
                    if !dry_run {
                        write_card(&root, &new_card)?;
                    }
                    let fake_path = root
                        .join(".flightdeck/tasks")
                        .join(format!("{}.json", safe_card_filename(&new_card.id)));
                    existing.push((new_card, fake_path));
                    report.created.push(card_id);
                }
            }

            report
        };

        if !dry_run && (!report.created.is_empty() || !report.updated.is_empty()) {
            self.refresh_and_bump();
        }
        Ok(report)
    }

    /// Fetches open GitHub issues via `gh issue list -R <gh_repo>` with `AuthProfile` env injection
    /// and syncs them into `ws_id`.
    pub fn sync_workspace_gh(&self, ws_id: &str, dry_run: bool) -> Result<GhSyncReport, String> {
        let (manifest, machine_cfg) = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let machine_cfg = machine::load_machine_from(&self.machine_path);
            (manifest, machine_cfg)
        };

        let raw_repo = manifest
            .gh_repo
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("workspace {ws_id:?} has no gh_repo configured"))?;
        let repo = validate_gh_repo(raw_repo)?;
        let raw_label = manifest
            .gh_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "workspace {ws_id:?} has no gh_label configured; set a maintainer-applied gh_label before syncing GitHub issues"
                )
            })?;
        let label = validate_gh_label(raw_label)?;
        let profile = manifest
            .profile
            .as_deref()
            .and_then(|name| machine_cfg.profiles.get(name));

        let mut cmd = Command::new("gh");
        cmd.args([
            "issue",
            "list",
            "-R",
            &repo,
            "--label",
            &label,
            "--state",
            "open",
            "--limit",
            "100",
            "--json",
            "number,title,body,labels,url",
        ]);
        if let Some(p) = profile {
            board_ops::apply_auth_profile(&mut cmd, p);
        }

        let out = cmd
            .output()
            .map_err(|e| format!("failed to spawn gh issue list: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if stderr.is_empty() { stdout } else { stderr };
            return Err(format!("gh issue list -R {repo} failed: {detail}"));
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        let issues = parse_gh_issues(&stdout)?;
        self.sync_gh_issues_into_workspace(ws_id, &issues, dry_run)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::board::{
        Actor, CardStep, DecisionGate, DecisionOption, ExecTrack, ProjectPatch, load_card_with_path,
    };

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "flightdeck-ghsync-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_gh_issues_and_extract_card_id_handle_both_label_shapes() {
        let json = r#"[
            {
                "number": 315,
                "title": "BL-315 Fix offline cart crash",
                "body": "Repro steps\nSecond line",
                "labels": [{"name": "status:ready"}, {"name": "size:L"}, {"name": "scope:mobile"}],
                "url": "https://github.com/acme/shop/issues/315"
            },
            {
                "number": 42,
                "title": "[SHOP-42] (class) Unify toast errors",
                "body": "",
                "labels": ["status:in-progress", "scope:web"],
                "url": "https://github.com/acme/shop/issues/42"
            },
            {
                "number": 99,
                "title": "2026-01-01 daily report drift",
                "body": "Check timezone",
                "labels": [{"name": "status:blocked"}],
                "url": ""
            }
        ]"#;
        let issues = parse_gh_issues(json).unwrap();
        assert_eq!(issues.len(), 3);
        assert_eq!(
            issues[0].labels,
            vec!["status:ready", "size:L", "scope:mobile"]
        );
        assert_eq!(issues[1].labels, vec!["status:in-progress", "scope:web"]);
        assert_eq!(extract_card_id_from_issue(&issues[0], "BL"), "BL-315");
        assert_eq!(extract_card_id_from_issue(&issues[1], "BL"), "SHOP-42");
        assert_eq!(extract_card_id_from_issue(&issues[2], "BL"), "BL-99");
        assert!(parse_gh_issues("not json").is_err());
    }

    #[test]
    fn sync_gh_issues_maps_labels_preserves_local_state_and_supports_dry_run() {
        let root = temp_dir("sync");
        let ws_dir = root.join("shop");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&ws_dir, "shared-trunk", Some("Shop"), Some("Personal"))
            .unwrap();
        store
            .patch_project(
                "shop",
                ProjectPatch {
                    gh_repo: Some(Some("acme/shop".into())),
                    gh_label: Some(Some("board:shop".into())),
                    id_prefix: Some(Some("BL".into())),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();

        let issues = vec![
            GhIssue {
                number: 315,
                title: "BL-315 Fix offline checkout (class)".into(),
                body: "Preserve queued scans.".into(),
                labels: vec!["status:ready".into(), "scope:mobile".into()],
                url: "https://github.com/acme/shop/issues/315".into(),
            },
            GhIssue {
                number: 316,
                title: "Improve receipt latency".into(),
                body: "Trim query.".into(),
                labels: vec!["status:in-progress".into(), "size:L".into()],
                url: "https://github.com/acme/shop/issues/316".into(),
            },
            GhIssue {
                number: 317,
                title: "Wait on payment webhook docs".into(),
                body: String::new(),
                labels: vec!["status:blocked".into()],
                url: String::new(),
            },
        ];

        let ver_before = store.version();
        let dry = store
            .sync_gh_issues_into_workspace("shop", &issues, true)
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.created, vec!["BL-315", "BL-316", "BL-317"]);
        assert_eq!(store.version(), ver_before);
        assert!(load_card_with_path(&ws_dir, "BL-315").is_err());

        let applied = store
            .sync_gh_issues_into_workspace("shop", &issues, false)
            .unwrap();
        assert_eq!(applied.created, vec!["BL-315", "BL-316", "BL-317"]);
        assert!(applied.updated.is_empty());

        let c315 = load_card_with_path(&ws_dir, "BL-315").unwrap().0;
        assert_eq!(c315.title, "Fix offline checkout (class)");
        assert_eq!(c315.col, "ready");
        assert_eq!(c315.priority, 1);
        assert_eq!(c315.scopes, vec!["mobile"]);
        assert_eq!(c315.external_ref.as_deref(), Some("gh:acme/shop#315"));

        let c316 = load_card_with_path(&ws_dir, "BL-316").unwrap().0;
        assert_eq!(c316.col, "swarm");
        assert_eq!(c316.priority, 1);

        let c317 = load_card_with_path(&ws_dir, "BL-317").unwrap().0;
        assert_eq!(c317.hold_reason.as_deref(), Some("Blocked on GitHub"));

        let idem = store
            .sync_gh_issues_into_workspace("shop", &issues, false)
            .unwrap();
        assert!(idem.created.is_empty());
        assert!(idem.updated.is_empty());
        assert_eq!(idem.skipped, vec!["BL-315", "BL-316", "BL-317"]);

        let mut gate_card = load_card_with_path(&ws_dir, "BL-315").unwrap().0;
        gate_card.col = "commit_gate".into();
        gate_card.attempt_epoch = 2;
        gate_card.tracks.push(ExecTrack {
            label: "shop".into(),
            status: "review".into(),
            repo: "shop".into(),
            branch: "master".into(),
            worktree: String::new(),
            merge: None,
            pr: Some("#90".into()),
            after: vec![],
            terminal: Some("t5".into()),
        });
        gate_card.decisions.push(DecisionGate {
            id: "D-1".into(),
            title: "Retry mode".into(),
            options: vec![DecisionOption {
                title: "Queue".into(),
                desc: String::new(),
            }],
            picked: Some(0),
        });
        gate_card.steps.push(CardStep {
            name: "Verified".into(),
            status: "ok".into(),
            summary: "Green".into(),
            dur: String::new(),
            log: String::new(),
        });
        write_card(&ws_dir, &gate_card).unwrap();

        let renamed = vec![GhIssue {
            number: 315,
            title: "BL-315 Fix offline checkout v2".into(),
            body: "Updated body".into(),
            labels: vec!["status:ready".into()],
            url: "https://github.com/acme/shop/issues/315".into(),
        }];
        let resync = store
            .sync_gh_issues_into_workspace("shop", &renamed, false)
            .unwrap();
        assert_eq!(resync.updated, vec!["BL-315"]);

        let preserved = load_card_with_path(&ws_dir, "BL-315").unwrap().0;
        assert_eq!(preserved.title, "Fix offline checkout v2");
        assert_eq!(preserved.col, "commit_gate");
        assert_eq!(preserved.attempt_epoch, 2);
        assert_eq!(preserved.tracks.len(), 1);
        assert_eq!(preserved.decisions.len(), 1);
        assert_eq!(preserved.decisions[0].picked, Some(0));
        assert_eq!(preserved.steps.len(), 1);

        let local_todo = store
            .create_card("shop", Some("BL-2"), "Local todo card", None, vec![], None)
            .unwrap();
        assert_eq!(local_todo.col, "ready");
        let local_active = store
            .create_card(
                "shop",
                Some("BL-3"),
                "Local active card",
                Some("swarm"),
                vec![],
                None,
            )
            .unwrap();
        assert_eq!(local_active.col, "swarm");

        let colliding = vec![
            GhIssue {
                number: 2,
                title: "Unrelated public issue".into(),
                body: "Public body".into(),
                labels: vec!["status:ready".into()],
                url: String::new(),
            },
            GhIssue {
                number: 777,
                title: "[BL-3] Attempt to hijack active".into(),
                body: String::new(),
                labels: vec!["status:ready".into()],
                url: String::new(),
            },
        ];
        let hijack_rep = store
            .sync_gh_issues_into_workspace("shop", &colliding, false)
            .unwrap();
        assert_eq!(hijack_rep.created.len(), 2);
        assert!(hijack_rep.updated.is_empty());
        assert!(!hijack_rep.created.contains(&"BL-2".to_string()));
        assert!(!hijack_rep.created.contains(&"BL-3".to_string()));
        let intact_2 = load_card_with_path(&ws_dir, "BL-2").unwrap().0;
        assert_eq!(intact_2.title, "Local todo card");
        assert!(intact_2.external_ref.is_none());
        let intact_3 = load_card_with_path(&ws_dir, "BL-3").unwrap().0;
        assert_eq!(intact_3.title, "Local active card");
        assert_eq!(intact_3.col, "swarm");
        assert!(intact_3.external_ref.is_none());

        let active_issue_ready = vec![GhIssue {
            number: 316,
            title: "Improve receipt latency".into(),
            body: "Trim query.".into(),
            labels: vec!["status:ready".into(), "size:L".into()],
            url: "https://github.com/acme/shop/issues/316".into(),
        }];
        store
            .sync_gh_issues_into_workspace("shop", &active_issue_ready, false)
            .unwrap();
        assert_eq!(
            load_card_with_path(&ws_dir, "BL-316").unwrap().0.col,
            "swarm"
        );

        assert!(close_gh_issue("-evil/repo", 1, "done", None).is_err());
        assert!(close_gh_issue("acme/shop", 0, "done", None).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_workspace_gh_requires_configured_gh_repo_and_gh_label() {
        let root = temp_dir("no-repo");
        let ws_dir = root.join("local");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&ws_dir, "simple", Some("Local"), None)
            .unwrap();
        let err = store.sync_workspace_gh("local", true).unwrap_err();
        assert!(err.contains("gh_repo"), "got: {err}");

        store
            .patch_project(
                "local",
                ProjectPatch {
                    gh_repo: Some(Some("acme/local".into())),
                    autopilot: Some(true),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();
        let label_err = store.sync_workspace_gh("local", true).unwrap_err();
        assert!(label_err.contains("gh_label"), "got: {label_err}");
        let auto_err = store
            .sync_gh_issues_into_workspace("local", &[], false)
            .unwrap_err();
        assert!(auto_err.contains("gh_label"), "got: {auto_err}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
