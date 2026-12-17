//! Zero-LEAD Autopilot scheduler, deterministic dispatch planner, and Herdr `hc` executor.

use std::collections::{HashMap, HashSet};
use std::process::Command;

use serde::Serialize;

use super::{
    BoardConfig, BoardStore, Card, CardStep, ColumnDef, ColumnKind, IsolationMode, ProjectManifest,
    RunPlan, load_board, load_card_with_path, load_cards, load_manifest, natural_card_key,
    normalize_model_family, parse_agent_tool, write_typed_json,
};
use crate::board_ops::Overlap;
use crate::machine::{self, MachineConfig};
use crate::paths;

/// Timed-out active card flagged to be placed on human hold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TimeoutAction {
    pub card_id: String,
    pub col: String,
    pub elapsed_mins: u64,
    pub timeout_mins: u32,
    pub reason: String,
}

/// Planned or executed agent dispatch for a queued or cross-review card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DispatchAction {
    pub card_id: String,
    pub from_col: String,
    pub target_col: String,
    pub tool: String,
    pub is_review: bool,
    pub priority: u8,
    pub machine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
}

/// Diagnostic explanation for why a candidate card was not dispatched on this tick.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkippedReason {
    pub card_id: String,
    pub col: String,
    pub reason: String,
}

/// Full deterministic plan produced by one workspace autopilot tick.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AutopilotPlan {
    pub workspace_id: String,
    pub autopilot_enabled: bool,
    pub running_count: usize,
    pub max_swarms: u32,
    pub heavy_locked: bool,
    pub timeouts: Vec<TimeoutAction>,
    pub dispatches: Vec<DispatchAction>,
    pub skipped: Vec<SkippedReason>,
}

/// Spawns an agent `RunPlan` and returns the resulting terminal address.
pub trait DispatchExecutor: Send + Sync {
    fn spawn(&self, plan: &RunPlan) -> Result<String, String>;
}

/// Production `DispatchExecutor` backed by Herdr Core's `hc run --bg --json` CLI (argv-only).
#[derive(Clone, Debug, Default)]
pub struct HcDispatchExecutor {
    pub local_machine_id: String,
    pub local_hc_name: String,
}

impl HcDispatchExecutor {
    /// Builds an `HcDispatchExecutor` using the host's configured `MachineConfig` identity.
    pub fn from_machine(cfg: &MachineConfig) -> Self {
        Self {
            local_machine_id: cfg.machine_id.clone(),
            local_hc_name: cfg.hc_name.clone(),
        }
    }

    pub(crate) fn build_hc_args(&self, plan: &RunPlan) -> Result<Vec<String>, String> {
        let is_remote = !plan.machine.trim().is_empty()
            && plan.machine != self.local_machine_id
            && plan.machine != self.local_hc_name;
        if is_remote {
            machine::validate_machine_name(&plan.machine)?;
        }
        if plan.argv.is_empty() {
            return Err("run plan argv must not be empty".into());
        }

        let safe_name = sanitize_hc_name(&plan.tab_name);
        let mut args = vec![
            "run".into(),
            "--bg".into(),
            "--json".into(),
            "--no-parent".into(),
            "--outlive-parent".into(),
            "--name".into(),
            safe_name,
            "--cwd".into(),
            plan.folder.clone(),
        ];
        if is_remote {
            args.push("--on".into());
            args.push(plan.machine.clone());
        }
        args.push("--".into());
        let is_agy = plan.argv.first().map(String::as_str) == Some("agy");
        args.extend(plan.argv.iter().cloned());
        if is_agy
            && plan.skip_permissions
            && !plan
                .argv
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
        {
            args.push("--dangerously-skip-permissions".into());
        }
        if !plan.prompt.trim().is_empty() {
            if is_agy {
                args.push("-i".into());
            }
            args.push(plan.prompt.clone());
        }
        Ok(args)
    }
}

impl DispatchExecutor for HcDispatchExecutor {
    fn spawn(&self, plan: &RunPlan) -> Result<String, String> {
        let args = self.build_hc_args(plan)?;
        let out = Command::new("hc")
            .args(&args)
            .output()
            .map_err(|e| format!("failed to spawn hc: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if stderr.is_empty() { stdout } else { stderr };
            return Err(format!("hc run failed: {detail}"));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let fallback_name = sanitize_hc_name(&plan.tab_name);
        Ok(parse_hc_spawn_address(&stdout).unwrap_or(fallback_name))
    }
}

fn sanitize_hc_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "fd-worker".into()
    } else {
        trimmed.to_string()
    }
}

fn parse_hc_spawn_address(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(addr) = val["address"]
            .as_str()
            .or_else(|| val["terminal"]["address"].as_str())
            .or_else(|| val["name"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Some(addr.to_string());
    }
    trimmed
        .lines()
        .last()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn has_active_hold(card: &Card) -> bool {
    card.hold_reason
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

fn has_live_track(card: &Card) -> bool {
    card.tracks.iter().any(|t| {
        t.status == "active"
            && t.terminal
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
    })
}

fn needs_cross_review(col: &ColumnDef, card: &Card) -> bool {
    col.kind == ColumnKind::Active
        && col.diff_last_writer
        && !has_active_hold(card)
        && !has_live_track(card)
        && (card.started_at_ms.is_none()
            || card
                .last_writer_model
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty()))
}

fn needs_active_dispatch(manifest: &ProjectManifest, col: &ColumnDef, card: &Card) -> bool {
    if col.kind != ColumnKind::Active
        || col.diff_last_writer
        || has_active_hold(card)
        || has_live_track(card)
    {
        return false;
    }
    let max_attempts = manifest.max_attempts.max(1);
    if card.stale_evidence {
        card.attempt_epoch < max_attempts
    } else {
        card.started_at_ms.is_none() && card.attempt_epoch <= max_attempts
    }
}

fn is_card_running(manifest: &ProjectManifest, col: &ColumnDef, card: &Card) -> bool {
    col.kind == ColumnKind::Active
        && !has_active_hold(card)
        && !needs_cross_review(col, card)
        && !needs_active_dispatch(manifest, col, card)
}

fn count_workspace_running(
    manifest: &ProjectManifest,
    board: &BoardConfig,
    cards: &[Card],
) -> usize {
    let col_map: HashMap<&str, &ColumnDef> =
        board.columns.iter().map(|c| (c.id.as_str(), c)).collect();
    cards
        .iter()
        .filter(|card| {
            col_map
                .get(card.col.as_str())
                .is_some_and(|col| is_card_running(manifest, col, card))
        })
        .count()
}

fn canonical_tool_family(raw: &str, fallback: &'static str) -> &'static str {
    if let Ok((_, family, _)) = parse_agent_tool(raw) {
        return family;
    }
    let norm = normalize_model_family(raw);
    if norm == "other" { fallback } else { norm }
}

/// Chooses the agent tool for `target_col`, guaranteeing a distinct model family on `diff_last_writer` columns.
pub fn select_dispatch_tool(
    manifest: &ProjectManifest,
    target_col: &ColumnDef,
    card: &Card,
) -> String {
    let build_tool = canonical_tool_family(&manifest.autopilot_tool, "agy");
    if !target_col.diff_last_writer {
        return build_tool.to_string();
    }
    let review_tool = canonical_tool_family(&manifest.autopilot_review_tool, "claude");
    let prev_family = card
        .last_writer_model
        .as_deref()
        .map(normalize_model_family)
        .unwrap_or("other");
    if review_tool != prev_family {
        return review_tool.to_string();
    }
    if build_tool != prev_family {
        return build_tool.to_string();
    }
    for cand in ["claude", "codex", "agy"] {
        if cand != prev_family {
            return cand.to_string();
        }
    }
    "claude".into()
}

struct Candidate<'a> {
    card: &'a Card,
    from_col: &'a ColumnDef,
    target_col: &'a ColumnDef,
    is_review: bool,
}

/// Computes a pure deterministic autopilot plan (timeouts, dispatches, and skipped candidates)
/// without mutating disk state or spawning processes.
pub fn plan_workspace_tick(
    manifest: &ProjectManifest,
    board: &BoardConfig,
    cards: &[Card],
    overlaps: &[Overlap],
    machine_cfg: &MachineConfig,
    now_ms: u64,
    slot_budget: Option<usize>,
) -> AutopilotPlan {
    let heavy_locked = machine::is_heavy_locked(machine_cfg);
    let timeout_mins = manifest.autopilot_timeout_mins.clamp(5, 240);
    let timeout_ms = u64::from(timeout_mins).saturating_mul(60_000);

    let col_idx_map: HashMap<&str, usize> = board
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id.as_str(), i))
        .collect();
    let done_card_ids: HashSet<&str> = cards
        .iter()
        .filter(|c| {
            col_idx_map
                .get(c.col.as_str())
                .and_then(|&i| board.columns.get(i))
                .is_some_and(|col| col.kind == ColumnKind::Done)
        })
        .map(|c| c.id.as_str())
        .collect();

    let mut running_card_ids: HashSet<&str> = HashSet::new();
    let mut running_ddl_ids: HashSet<&str> = HashSet::new();
    let mut running_scopes: HashMap<String, Vec<&str>> = HashMap::new();
    let mut timeouts = Vec::new();

    for card in cards {
        let Some(&idx) = col_idx_map.get(card.col.as_str()) else {
            continue;
        };
        let col = &board.columns[idx];
        if !is_card_running(manifest, col, card) {
            continue;
        }
        running_card_ids.insert(card.id.as_str());
        if col.ddl_lock {
            running_ddl_ids.insert(card.id.as_str());
        }
        for scope in &card.scopes {
            let key = scope.trim().to_ascii_lowercase();
            if !key.is_empty() {
                running_scopes
                    .entry(key)
                    .or_default()
                    .push(card.id.as_str());
            }
        }

        let last_ts = match (card.started_at_ms, card.last_activity_ms) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        if let Some(ts) = last_ts {
            let elapsed_ms = now_ms.saturating_sub(ts);
            if elapsed_ms > timeout_ms {
                timeouts.push(TimeoutAction {
                    card_id: card.id.clone(),
                    col: card.col.clone(),
                    elapsed_mins: elapsed_ms / 60_000,
                    timeout_mins,
                    reason: format!(
                        "Agent timed out (>{timeout_mins}m without progress) — continue or stop?"
                    ),
                });
            }
        }
    }

    let running_count = running_card_ids.len();
    let mut skipped = Vec::new();
    let mut eligible: Vec<Candidate<'_>> = Vec::new();

    for card in cards {
        let Some(&idx) = col_idx_map.get(card.col.as_str()) else {
            continue;
        };
        let col = &board.columns[idx];

        let candidate = if col.kind == ColumnKind::Queue {
            let Some(next_col) = board.columns.get(idx + 1) else {
                skipped.push(SkippedReason {
                    card_id: card.id.clone(),
                    col: card.col.clone(),
                    reason: "no active next column".into(),
                });
                continue;
            };
            if next_col.kind != ColumnKind::Active {
                skipped.push(SkippedReason {
                    card_id: card.id.clone(),
                    col: card.col.clone(),
                    reason: format!("next column {:?} is not active", next_col.id),
                });
                continue;
            }
            Candidate {
                card,
                from_col: col,
                target_col: next_col,
                is_review: false,
            }
        } else if col.kind == ColumnKind::Active && col.diff_last_writer {
            if has_active_hold(card) {
                skipped.push(SkippedReason {
                    card_id: card.id.clone(),
                    col: card.col.clone(),
                    reason: "card is on hold".into(),
                });
                continue;
            }
            if !needs_cross_review(col, card) {
                continue;
            }
            Candidate {
                card,
                from_col: col,
                target_col: col,
                is_review: true,
            }
        } else if col.kind == ColumnKind::Active && !col.diff_last_writer {
            if has_active_hold(card) {
                if card.stale_evidence || (card.started_at_ms.is_none() && !has_live_track(card)) {
                    skipped.push(SkippedReason {
                        card_id: card.id.clone(),
                        col: card.col.clone(),
                        reason: "card is on hold".into(),
                    });
                }
                continue;
            }
            if !needs_active_dispatch(manifest, col, card) {
                continue;
            }
            Candidate {
                card,
                from_col: col,
                target_col: col,
                is_review: false,
            }
        } else {
            continue;
        };

        if has_active_hold(card) {
            skipped.push(SkippedReason {
                card_id: card.id.clone(),
                col: card.col.clone(),
                reason: "card is on hold".into(),
            });
            continue;
        }

        if let Some(missing) = card
            .needs
            .iter()
            .map(|s| s.trim())
            .find(|need| !need.is_empty() && !done_card_ids.contains(need))
        {
            skipped.push(SkippedReason {
                card_id: card.id.clone(),
                col: card.col.clone(),
                reason: format!("waiting on unmet dependency {missing}"),
            });
            continue;
        }

        if let Some(ov) = overlaps.iter().find(|o| {
            o.cards.iter().any(|id| id == &card.id)
                && o.cards
                    .iter()
                    .any(|id| id != &card.id && running_card_ids.contains(id.as_str()))
        }) {
            skipped.push(SkippedReason {
                card_id: card.id.clone(),
                col: card.col.clone(),
                reason: format!("file overlap on {} with active card", ov.file),
            });
            continue;
        }

        if manifest.isolation == IsolationMode::SharedTrunk
            && !manifest.allow_parallel_scopes
            && let Some(conflict_scope) = card.scopes.iter().find(|s| {
                let key = s.trim().to_ascii_lowercase();
                running_scopes
                    .get(&key)
                    .is_some_and(|holders| holders.iter().any(|&h| h != card.id.as_str()))
            })
        {
            skipped.push(SkippedReason {
                card_id: card.id.clone(),
                col: card.col.clone(),
                reason: format!("shared-trunk scope {conflict_scope:?} busy with active card"),
            });
            continue;
        }

        if candidate.target_col.heavy_lock && heavy_locked {
            skipped.push(SkippedReason {
                card_id: card.id.clone(),
                col: card.col.clone(),
                reason: "machine heavy_lock is active".into(),
            });
            continue;
        }

        if candidate.target_col.ddl_lock && running_ddl_ids.iter().any(|&id| id != card.id.as_str())
        {
            skipped.push(SkippedReason {
                card_id: card.id.clone(),
                col: card.col.clone(),
                reason: "ddl_lock already held by an active card".into(),
            });
            continue;
        }

        eligible.push(candidate);
    }

    eligible.sort_by(|a, b| {
        b.card
            .priority
            .cmp(&a.card.priority)
            .then_with(|| natural_card_key(&a.card.id).cmp(&natural_card_key(&b.card.id)))
    });

    let ws_cap = manifest
        .autopilot_workers
        .map(|w| w.clamp(1, 12) as usize)
        .unwrap_or(machine_cfg.max_swarms as usize);
    let ws_slots_left = ws_cap.saturating_sub(running_count);
    let mut slots_left = match slot_budget {
        Some(global_budget) => global_budget.min(ws_slots_left),
        None => ws_slots_left,
    };
    let mut batch_ddl_locked = !running_ddl_ids.is_empty();
    let mut batch_scopes: HashSet<String> = running_scopes.keys().cloned().collect();
    let mut dispatches = Vec::new();

    for cand in eligible {
        if slots_left == 0 {
            skipped.push(SkippedReason {
                card_id: cand.card.id.clone(),
                col: cand.card.col.clone(),
                reason: "max_swarms capacity reached".into(),
            });
            continue;
        }
        if cand.target_col.ddl_lock && batch_ddl_locked {
            skipped.push(SkippedReason {
                card_id: cand.card.id.clone(),
                col: cand.card.col.clone(),
                reason: "ddl_lock reserved by higher-priority dispatch".into(),
            });
            continue;
        }
        if manifest.isolation == IsolationMode::SharedTrunk
            && !manifest.allow_parallel_scopes
            && let Some(scope) = cand
                .card
                .scopes
                .iter()
                .find(|s| batch_scopes.contains(&s.trim().to_ascii_lowercase()))
        {
            skipped.push(SkippedReason {
                card_id: cand.card.id.clone(),
                col: cand.card.col.clone(),
                reason: format!("shared-trunk scope {scope:?} reserved by earlier dispatch"),
            });
            continue;
        }

        let tool = select_dispatch_tool(manifest, cand.target_col, cand.card);
        dispatches.push(DispatchAction {
            card_id: cand.card.id.clone(),
            from_col: cand.from_col.id.clone(),
            target_col: cand.target_col.id.clone(),
            tool,
            is_review: cand.is_review,
            priority: cand.card.priority,
            machine: None,
            terminal: None,
        });
        slots_left -= 1;
        if cand.target_col.ddl_lock {
            batch_ddl_locked = true;
        }
        if manifest.isolation == IsolationMode::SharedTrunk {
            for scope in &cand.card.scopes {
                let key = scope.trim().to_ascii_lowercase();
                if !key.is_empty() {
                    batch_scopes.insert(key);
                }
            }
        }
    }

    AutopilotPlan {
        workspace_id: manifest.id.clone(),
        autopilot_enabled: manifest.autopilot,
        running_count,
        max_swarms: machine_cfg.max_swarms,
        heavy_locked,
        timeouts,
        dispatches,
        skipped,
    }
}

impl BoardStore {
    /// Runs one autopilot tick across `ws_id` (or all local workspaces with `manifest.autopilot == true`
    /// when `ws_id` is `None`). When `dry_run` is true, returns the computed plans with zero mutations.
    pub fn autopilot_tick(
        &self,
        ws_id: Option<&str>,
        dry_run: bool,
        executor: &dyn DispatchExecutor,
    ) -> Result<Vec<AutopilotPlan>, String> {
        let machine_cfg = machine::load_machine_from(&self.machine_path);
        let reg = machine::load_registry_from(&self.registry_path);
        let overlaps_map = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.overlaps.clone()
        };

        let total_running: usize = reg
            .workspaces
            .iter()
            .filter(|w| w.machine.is_none())
            .filter_map(|w| {
                let root = std::path::PathBuf::from(&w.root);
                let manifest = load_manifest(&root).ok()?;
                let board = load_board(&root).ok()?;
                let cards = load_cards(&root);
                Some(count_workspace_running(&manifest, &board, &cards))
            })
            .sum();
        let mut global_slots_left = (machine_cfg.max_swarms as usize).saturating_sub(total_running);

        let targets: Vec<(String, std::path::PathBuf)> = match ws_id {
            Some(id) => {
                let entry = reg
                    .workspaces
                    .into_iter()
                    .find(|w| w.id == id)
                    .ok_or_else(|| format!("workspace {id:?} not found"))?;
                if let Some(m) = entry.machine {
                    return Err(format!(
                        "workspace {id:?} is on remote machine {m:?}; run autopilot on that host"
                    ));
                }
                vec![(entry.id, std::path::PathBuf::from(entry.root))]
            }
            None => reg
                .workspaces
                .into_iter()
                .filter(|w| w.machine.is_none())
                .filter_map(|w| {
                    let root = std::path::PathBuf::from(&w.root);
                    let manifest = load_manifest(&root).ok()?;
                    manifest.autopilot.then_some((w.id, root))
                })
                .collect(),
        };

        let now_ms = paths::now_ms();
        let mut plans = Vec::with_capacity(targets.len());

        for (id, root) in targets {
            let manifest = load_manifest(&root)?;
            if let Some(target_m) = manifest
                .autopilot_machine
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && target_m != machine_cfg.machine_id
                && target_m != machine_cfg.hc_name
            {
                if ws_id.is_some() {
                    plans.push(AutopilotPlan {
                        workspace_id: manifest.id,
                        autopilot_enabled: manifest.autopilot,
                        running_count: 0,
                        max_swarms: machine_cfg.max_swarms,
                        heavy_locked: machine::is_heavy_locked(&machine_cfg),
                        timeouts: Vec::new(),
                        dispatches: Vec::new(),
                        skipped: Vec::new(),
                    });
                }
                continue;
            }
            let board = load_board(&root)?;
            let cards = load_cards(&root);
            let overlaps = overlaps_map.get(&id).cloned().unwrap_or_default();

            if !dry_run && !manifest.autopilot {
                plans.push(AutopilotPlan {
                    workspace_id: manifest.id,
                    autopilot_enabled: false,
                    running_count: 0,
                    max_swarms: machine_cfg.max_swarms,
                    heavy_locked: machine::is_heavy_locked(&machine_cfg),
                    timeouts: Vec::new(),
                    dispatches: Vec::new(),
                    skipped: Vec::new(),
                });
                continue;
            }

            let mut plan = plan_workspace_tick(
                &manifest,
                &board,
                &cards,
                &overlaps,
                &machine_cfg,
                now_ms,
                Some(global_slots_left),
            );

            if dry_run {
                global_slots_left = global_slots_left.saturating_sub(plan.dispatches.len());
            } else {
                let mut mutated_timeouts = false;
                for timeout in &plan.timeouts {
                    let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let (mut card, path) = load_card_with_path(&root, &timeout.card_id)?;
                    if !has_active_hold(&card) {
                        card.hold_reason = Some(timeout.reason.clone());
                        card.steps.push(CardStep {
                            name: "Timeout".into(),
                            status: "hold".into(),
                            summary: timeout.reason.clone(),
                            dur: format!("{}m", timeout.elapsed_mins),
                            log: format!(
                                "Auto-held in {} after {}m without activity (limit {}m)",
                                timeout.col, timeout.elapsed_mins, timeout.timeout_mins
                            ),
                        });
                        write_typed_json(&path, &card)?;
                        mutated_timeouts = true;
                    }
                }
                if mutated_timeouts {
                    self.refresh_and_bump();
                }

                let planned_dispatches = std::mem::take(&mut plan.dispatches);
                for mut action in planned_dispatches {
                    let (prev_card, card_path) = {
                        let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        match load_card_with_path(&root, &action.card_id) {
                            Ok(pair) => pair,
                            Err(e) => {
                                plan.skipped.push(SkippedReason {
                                    card_id: action.card_id,
                                    col: action.from_col,
                                    reason: format!("card load failed: {e}"),
                                });
                                continue;
                            }
                        }
                    };
                    let (_card, mut run_plan) = match self.prepare_run_agent(
                        &id,
                        &action.card_id,
                        &action.tool,
                        action.machine.as_deref(),
                    ) {
                        Ok(res) => res,
                        Err(e) => {
                            plan.skipped.push(SkippedReason {
                                card_id: action.card_id,
                                col: action.from_col,
                                reason: format!("prepare failed: {e}"),
                            });
                            continue;
                        }
                    };
                    run_plan.skip_permissions = manifest.autopilot_skip_permissions;
                    match executor.spawn(&run_plan) {
                        Ok(terminal) => {
                            let track_label = if action.is_review {
                                Some("review")
                            } else {
                                None
                            };
                            if let Err(e) =
                                self.link_terminal(&id, &action.card_id, &terminal, track_label)
                            {
                                plan.skipped.push(SkippedReason {
                                    card_id: action.card_id,
                                    col: action.from_col,
                                    reason: format!("link_terminal failed: {e}"),
                                });
                            } else {
                                action.terminal = Some(terminal);
                                plan.dispatches.push(action);
                            }
                            global_slots_left = global_slots_left.saturating_sub(1);
                        }
                        Err(spawn_err) => {
                            let mut reverted = prev_card;
                            let same_last = reverted
                                .steps
                                .last()
                                .is_some_and(|s| s.name == "Dispatch failed" && s.log == spawn_err);
                            if !same_last {
                                reverted.steps.push(CardStep {
                                    name: "Dispatch failed".into(),
                                    status: "error".into(),
                                    summary: format!("Spawn failed for {}", action.tool),
                                    dur: String::new(),
                                    log: spawn_err.clone(),
                                });
                            }
                            {
                                let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
                                let _ = write_typed_json(&card_path, &reverted);
                            }
                            self.refresh_and_bump();
                            plan.skipped.push(SkippedReason {
                                card_id: action.card_id,
                                col: action.from_col,
                                reason: format!("spawn failed: {spawn_err}"),
                            });
                        }
                    }
                }
            }

            plans.push(plan);
        }

        Ok(plans)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::board::{Actor, ColumnKind, ProjectPatch, WorkerReport, col_def, write_card};

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "flightdeck-autopilot-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct MockExecutor {
        calls: Mutex<Vec<RunPlan>>,
        seq: AtomicUsize,
    }

    impl MockExecutor {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                seq: AtomicUsize::new(1),
            }
        }
    }

    impl DispatchExecutor for MockExecutor {
        fn spawn(&self, plan: &RunPlan) -> Result<String, String> {
            self.calls.lock().unwrap().push(plan.clone());
            let n = self.seq.fetch_add(1, Ordering::SeqCst);
            Ok(format!("mock-t{n}"))
        }
    }

    fn base_manifest(isolation: IsolationMode) -> ProjectManifest {
        ProjectManifest {
            id: "demo".into(),
            name: "Demo".into(),
            group: "Personal".into(),
            project_key: None,
            profile: None,
            isolation,
            tracker: crate::board::TrackerKind::Local,
            mode_label: String::new(),
            scopes: vec!["api".into(), "web".into()],
            repos: vec![],
            max_attempts: 3,
            state_repo: None,
            sync_enabled: false,
            autopilot: true,
            autopilot_tool: "agy".into(),
            autopilot_review_tool: "claude".into(),
            autopilot_timeout_mins: 25,
            autopilot_machine: None,
            autopilot_workers: None,
            allow_parallel_scopes: false,
            autopilot_skip_permissions: false,
            gh_repo: None,
            gh_label: None,
            id_prefix: Some("BL".into()),
        }
    }

    #[test]
    fn plan_workspace_tick_handles_priority_locks_needs_overlaps_scopes_review_and_timeouts() {
        let root = temp_dir("plan");
        let lock_file = root.join("heavy.lock");
        let machine_cfg = MachineConfig {
            machine_id: "mac".into(),
            hc_name: "mac".into(),
            max_swarms: 4,
            heavy_lock: lock_file.to_string_lossy().into_owned(),
            ..Default::default()
        };

        let mut build = col_def("build", "Build", ColumnKind::Active);
        build.ddl_lock = true;
        let mut review = col_def("review", "Review", ColumnKind::Active);
        review.diff_last_writer = true;
        review.heavy_lock = true;
        let gate = col_def("gate", "Gate", ColumnKind::Gate);
        let board = BoardConfig {
            columns: vec![
                col_def("todo", "Todo", ColumnKind::Queue),
                build,
                review,
                gate,
                col_def("done", "Done", ColumnKind::Done),
            ],
        };

        let now_ms: u64 = 10_000_000;
        let manifest = base_manifest(IsolationMode::WorktreePr);

        let cards = vec![
            Card {
                id: "BL-10".into(),
                title: "Normal task".into(),
                col: "todo".into(),
                priority: 0,
                ..Card::default()
            },
            Card {
                id: "BL-2".into(),
                title: "Earlier normal".into(),
                col: "todo".into(),
                priority: 0,
                ..Card::default()
            },
            Card {
                id: "BL-9".into(),
                title: "Class issue".into(),
                col: "todo".into(),
                priority: 1,
                ..Card::default()
            },
            Card {
                id: "BL-11".into(),
                title: "Needs unmet dep".into(),
                col: "todo".into(),
                needs: vec!["BL-99".into()],
                priority: 1,
                ..Card::default()
            },
            Card {
                id: "BL-12".into(),
                title: "Needs satisfied dep".into(),
                col: "todo".into(),
                needs: vec!["BL-1".into()],
                priority: 1,
                ..Card::default()
            },
            Card {
                id: "BL-1".into(),
                title: "Already done".into(),
                col: "done".into(),
                ..Card::default()
            },
            Card {
                id: "BL-5".into(),
                title: "Waiting cross review".into(),
                col: "review".into(),
                last_writer_model: Some("Claude Code".into()),
                ..Card::default()
            },
        ];

        std::fs::write(&lock_file, "1").unwrap();
        let plan_locked =
            plan_workspace_tick(&manifest, &board, &cards, &[], &machine_cfg, now_ms, None);
        assert!(plan_locked.heavy_locked);
        assert_eq!(plan_locked.dispatches.len(), 1);
        assert_eq!(plan_locked.dispatches[0].card_id, "BL-9");
        assert_eq!(plan_locked.dispatches[0].tool, "agy");
        assert!(
            plan_locked
                .skipped
                .iter()
                .any(|s| s.card_id == "BL-11" && s.reason.contains("BL-99"))
        );
        assert!(
            plan_locked
                .skipped
                .iter()
                .any(|s| s.card_id == "BL-12" && s.reason.contains("ddl_lock"))
        );
        assert!(
            plan_locked
                .skipped
                .iter()
                .any(|s| s.card_id == "BL-5" && s.reason.contains("heavy_lock"))
        );

        std::fs::remove_file(&lock_file).unwrap();
        let plan_unlocked =
            plan_workspace_tick(&manifest, &board, &cards, &[], &machine_cfg, now_ms, None);
        assert!(!plan_unlocked.heavy_locked);
        let review_dispatch = plan_unlocked
            .dispatches
            .iter()
            .find(|d| d.card_id == "BL-5")
            .expect("review dispatch");
        assert!(review_dispatch.is_review);
        assert_ne!(review_dispatch.tool, "claude");
        assert_eq!(review_dispatch.tool, "agy");

        let trunk_manifest = base_manifest(IsolationMode::SharedTrunk);
        let trunk_board = BoardConfig {
            columns: vec![
                col_def("ready", "Ready", ColumnKind::Queue),
                col_def("swarm", "Swarm", ColumnKind::Active),
                col_def("done", "Done", ColumnKind::Done),
            ],
        };
        let trunk_cards = vec![
            Card {
                id: "S-1".into(),
                title: "Timed out active".into(),
                col: "swarm".into(),
                scopes: vec!["api".into()],
                started_at_ms: Some(now_ms - 30 * 60_000),
                ..Card::default()
            },
            Card {
                id: "S-2".into(),
                title: "Conflicting api scope".into(),
                col: "ready".into(),
                scopes: vec!["api".into()],
                ..Card::default()
            },
            Card {
                id: "S-3".into(),
                title: "Overlapping file".into(),
                col: "ready".into(),
                scopes: vec!["mobile".into()],
                ..Card::default()
            },
            Card {
                id: "S-4".into(),
                title: "Independent web scope".into(),
                col: "ready".into(),
                scopes: vec!["web".into()],
                ..Card::default()
            },
            Card {
                id: "S-5".into(),
                title: "Second web scope".into(),
                col: "ready".into(),
                scopes: vec!["web".into()],
                ..Card::default()
            },
        ];
        let overlaps = vec![Overlap {
            repo: "shop".into(),
            file: "checkout.ts".into(),
            cards: vec!["S-1".into(), "S-3".into()],
        }];
        let trunk_plan = plan_workspace_tick(
            &trunk_manifest,
            &trunk_board,
            &trunk_cards,
            &overlaps,
            &machine_cfg,
            now_ms,
            None,
        );
        assert_eq!(trunk_plan.running_count, 1);
        assert_eq!(trunk_plan.timeouts.len(), 1);
        assert_eq!(trunk_plan.timeouts[0].card_id, "S-1");
        assert!(trunk_plan.timeouts[0].reason.contains(">25m"));
        assert_eq!(trunk_plan.dispatches.len(), 1);
        assert_eq!(trunk_plan.dispatches[0].card_id, "S-4");
        assert!(
            trunk_plan
                .skipped
                .iter()
                .any(|s| s.card_id == "S-2" && s.reason.contains("scope"))
        );
        assert!(
            trunk_plan
                .skipped
                .iter()
                .any(|s| s.card_id == "S-3" && s.reason.contains("overlap"))
        );
        assert!(
            trunk_plan
                .skipped
                .iter()
                .any(|s| s.card_id == "S-5" && s.reason.contains("scope"))
        );

        let gated_board = BoardConfig {
            columns: vec![
                col_def("todo", "Todo", ColumnKind::Queue),
                col_def("po_gate", "PO Gate", ColumnKind::Gate),
                col_def("build", "Build", ColumnKind::Active),
                col_def("done", "Done", ColumnKind::Done),
            ],
        };
        let gated_cards = vec![Card {
            id: "G-1".into(),
            title: "Needs PO decision before build".into(),
            col: "todo".into(),
            ..Card::default()
        }];
        let gated_plan = plan_workspace_tick(
            &manifest,
            &gated_board,
            &gated_cards,
            &[],
            &machine_cfg,
            now_ms,
            None,
        );
        assert!(gated_plan.dispatches.is_empty());
        assert!(
            gated_plan
                .skipped
                .iter()
                .any(|s| s.card_id == "G-1" && s.reason.contains("not active"))
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn autopilot_tick_respects_observer_mode_dry_run_timeout_and_mock_spawn_linking() {
        let root = temp_dir("tick-e2e");
        let ws_dir = root.join("shop");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .save_machine(MachineConfig {
                machine_id: "mac-a".into(),
                hc_name: "mac-a".into(),
                max_swarms: 3,
                heavy_lock: root.join("no-lock").to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();
        store
            .init_and_register(&ws_dir, "shared-trunk", Some("Shop"), Some("Personal"))
            .unwrap();

        let queued = store
            .create_card(
                "shop",
                Some("SH-1"),
                "Fix cart total",
                None,
                vec!["web".into()],
                None,
            )
            .unwrap();
        assert_eq!(queued.col, "ready");

        let mock = MockExecutor::new();
        let obs_plans = store.autopilot_tick(None, false, &mock).unwrap();
        assert!(obs_plans.is_empty());
        assert!(mock.calls.lock().unwrap().is_empty());

        store
            .patch_project(
                "shop",
                ProjectPatch {
                    autopilot: Some(true),
                    autopilot_timeout_mins: Some(15),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();

        let mut stale = store
            .create_card(
                "shop",
                Some("SH-2"),
                "Stuck worker",
                Some("swarm"),
                vec!["api".into()],
                None,
            )
            .unwrap();
        stale.started_at_ms = Some(1);
        stale.last_activity_ms = Some(1);
        write_card(&ws_dir, &stale).unwrap();

        let dry_plans = store.autopilot_tick(Some("shop"), true, &mock).unwrap();
        assert_eq!(dry_plans.len(), 1);
        assert_eq!(dry_plans[0].timeouts.len(), 1);
        assert_eq!(dry_plans[0].dispatches.len(), 1);
        assert_eq!(dry_plans[0].dispatches[0].card_id, "SH-1");
        assert!(mock.calls.lock().unwrap().is_empty());
        assert_eq!(load_card_with_path(&ws_dir, "SH-1").unwrap().0.col, "ready");
        assert!(
            load_card_with_path(&ws_dir, "SH-2")
                .unwrap()
                .0
                .hold_reason
                .is_none()
        );

        let live_plans = store.autopilot_tick(None, false, &mock).unwrap();
        assert_eq!(live_plans.len(), 1);
        assert_eq!(live_plans[0].dispatches.len(), 1);
        assert_eq!(
            live_plans[0].dispatches[0].terminal.as_deref(),
            Some("mock-t1")
        );
        assert_eq!(mock.calls.lock().unwrap().len(), 1);

        let sh1 = load_card_with_path(&ws_dir, "SH-1").unwrap().0;
        assert_eq!(sh1.col, "swarm");
        assert!(sh1.started_at_ms.is_some());
        assert!(sh1.last_activity_ms.is_some());
        assert_eq!(sh1.tracks[0].terminal.as_deref(), Some("mock-t1"));

        let sh2 = load_card_with_path(&ws_dir, "SH-2").unwrap().0;
        assert!(
            sh2.hold_reason
                .as_deref()
                .is_some_and(|r| r.contains(">15m"))
        );
        assert!(
            sh2.steps
                .iter()
                .any(|s| s.name == "Timeout" && s.status == "hold")
        );

        store
            .report_worker_result(
                "shop",
                "SH-1",
                WorkerReport {
                    verdict: "pass".into(),
                    summary: Some("Fixed".into()),
                    head_sha: Some("abcdef1".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let review_plans = store.autopilot_tick(None, false, &mock).unwrap();
        assert_eq!(review_plans[0].dispatches.len(), 1);
        assert!(review_plans[0].dispatches[0].is_review);
        assert_eq!(review_plans[0].dispatches[0].tool, "claude");
        assert_eq!(
            review_plans[0].dispatches[0].terminal.as_deref(),
            Some("mock-t2")
        );

        let idle_plans = store.autopilot_tick(None, false, &mock).unwrap();
        assert!(idle_plans[0].dispatches.is_empty());

        let hc_exec = HcDispatchExecutor::from_machine(&MachineConfig {
            machine_id: "mac-a".into(),
            hc_name: "mac-a".into(),
            ..Default::default()
        });
        let local_args = hc_exec
            .build_hc_args(&RunPlan {
                folder: "/tmp/repo".into(),
                tab_name: "SH-1 Agy".into(),
                argv: vec!["agy".into()],
                prompt: "Do task".into(),
                machine: "mac-a".into(),
                branch: None,
                worktree: None,
                skip_permissions: false,
            })
            .unwrap();
        assert!(!local_args.iter().any(|a| a == "--on"));
        assert!(local_args.contains(&"sh-1-agy".to_string()));

        let remote_args = hc_exec
            .build_hc_args(&RunPlan {
                folder: "/tmp/repo".into(),
                tab_name: "sh-1".into(),
                argv: vec!["claude".into()],
                prompt: "Review".into(),
                machine: "nhons-macbook-pro".into(),
                branch: None,
                worktree: None,
                skip_permissions: false,
            })
            .unwrap();
        assert!(
            remote_args
                .windows(2)
                .any(|w| w == ["--on", "nhons-macbook-pro"])
        );
        assert_eq!(
            parse_hc_spawn_address(r#"{"address":"t42"}"#).as_deref(),
            Some("t42")
        );
        assert_eq!(
            parse_hc_spawn_address(r#"{"terminal":{"address":"box/t9"}}"#).as_deref(),
            Some("box/t9")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn autopilot_enforces_global_max_swarms_reverts_spawn_error_and_redispatches_bounced() {
        let root = temp_dir("global-and-bounce");
        let ws_a = root.join("ws-a");
        let ws_b = root.join("ws-b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .save_machine(MachineConfig {
                machine_id: "mac-a".into(),
                hc_name: "mac-a".into(),
                max_swarms: 2,
                heavy_lock: root.join("no-lock").to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();
        store
            .init_and_register(&ws_a, "simple", Some("Alpha"), Some("Personal"))
            .unwrap();
        store
            .init_and_register(&ws_b, "simple", Some("Beta"), Some("Personal"))
            .unwrap();
        for id in ["alpha", "beta"] {
            store
                .patch_project(
                    id,
                    ProjectPatch {
                        autopilot: Some(true),
                        ..Default::default()
                    },
                    false,
                    Actor::Human,
                )
                .unwrap();
        }

        store
            .create_card("alpha", Some("A-1"), "Alpha one", None, vec![], None)
            .unwrap();
        store
            .create_card("alpha", Some("A-2"), "Alpha two", None, vec![], None)
            .unwrap();
        store
            .create_card("beta", Some("B-1"), "Beta one", None, vec![], None)
            .unwrap();

        struct FailFirstExecutor {
            fail_tab_prefix: String,
            seq: AtomicUsize,
        }
        impl DispatchExecutor for FailFirstExecutor {
            fn spawn(&self, plan: &RunPlan) -> Result<String, String> {
                if plan.tab_name.starts_with(&self.fail_tab_prefix) {
                    return Err("hc offline".into());
                }
                let n = self.seq.fetch_add(1, Ordering::SeqCst);
                Ok(format!("ok-t{n}"))
            }
        }

        let partial = FailFirstExecutor {
            fail_tab_prefix: "a-1".into(),
            seq: AtomicUsize::new(1),
        };
        let plans = store.autopilot_tick(None, false, &partial).unwrap();
        assert_eq!(plans.len(), 2);
        let total_dispatched: usize = plans.iter().map(|p| p.dispatches.len()).sum();
        assert_eq!(total_dispatched, 2);

        let a1 = load_card_with_path(&ws_a, "A-1").unwrap().0;
        assert_eq!(a1.col, "todo");
        assert!(a1.tracks.is_empty());
        assert!(a1.steps.iter().any(|s| s.name == "Dispatch failed"));

        let a2 = load_card_with_path(&ws_a, "A-2").unwrap().0;
        assert_eq!(a2.col, "active");
        assert_eq!(a2.tracks[0].terminal.as_deref(), Some("ok-t1"));

        let b1 = load_card_with_path(&ws_b, "B-1").unwrap().0;
        assert_eq!(b1.col, "active");
        assert_eq!(b1.tracks[0].terminal.as_deref(), Some("ok-t2"));

        let mock = MockExecutor::new();
        let capped = store.autopilot_tick(None, false, &mock).unwrap();
        assert_eq!(capped.iter().map(|p| p.dispatches.len()).sum::<usize>(), 0);

        store
            .report_worker_result(
                "alpha",
                "A-2",
                WorkerReport {
                    verdict: "fail".into(),
                    summary: Some("Fix test".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let bounced = load_card_with_path(&ws_a, "A-2").unwrap().0;
        assert_eq!(bounced.col, "active");
        assert!(bounced.stale_evidence);
        assert_eq!(bounced.attempt_epoch, 2);
        assert_eq!(bounced.tracks[0].status, "bounced");

        store
            .move_card_as("beta", "B-1", "done", Actor::Human)
            .unwrap();
        let redispatch = store.autopilot_tick(Some("alpha"), false, &mock).unwrap();
        assert!(
            redispatch[0]
                .dispatches
                .iter()
                .any(|d| d.card_id == "A-2" && d.terminal.is_some())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agy_cli_flags_unstarted_active_dispatch_machine_filter_and_parallel_workers() {
        let executor = HcDispatchExecutor {
            local_machine_id: "mac-pro".into(),
            local_hc_name: "mac-pro".into(),
        };
        let agy_manual = RunPlan {
            folder: "/tmp/shop".into(),
            tab_name: "fd-1-agy".into(),
            argv: vec!["agy".into()],
            prompt: "Fix checkout".into(),
            machine: "mac-pro".into(),
            branch: None,
            worktree: None,
            skip_permissions: false,
        };
        let manual_args = executor.build_hc_args(&agy_manual).unwrap();
        let m_dash = manual_args.iter().position(|a| a == "--").unwrap();
        assert_eq!(&manual_args[(m_dash + 1)..], &["agy", "-i", "Fix checkout"]);

        let agy_auto = RunPlan {
            skip_permissions: true,
            ..agy_manual.clone()
        };
        let agy_args = executor.build_hc_args(&agy_auto).unwrap();
        let dash_pos = agy_args.iter().position(|a| a == "--").unwrap();
        assert_eq!(
            &agy_args[(dash_pos + 1)..],
            &[
                "agy",
                "--dangerously-skip-permissions",
                "-i",
                "Fix checkout"
            ]
        );

        let claude_plan = RunPlan {
            argv: vec!["claude".into()],
            ..agy_manual
        };
        let claude_args = executor.build_hc_args(&claude_plan).unwrap();
        let c_dash = claude_args.iter().position(|a| a == "--").unwrap();
        assert_eq!(&claude_args[(c_dash + 1)..], &["claude", "Fix checkout"]);

        let mut manifest = base_manifest(IsolationMode::SharedTrunk);
        manifest.autopilot_workers = Some(4);
        manifest.allow_parallel_scopes = true;
        manifest.autopilot_tool = "agy".into();
        manifest.autopilot_review_tool = "claude".into();
        let mut verify = col_def("verify", "Verify", ColumnKind::Active);
        verify.diff_last_writer = true;
        let board = BoardConfig {
            columns: vec![
                col_def("ready", "Ready", ColumnKind::Queue),
                col_def("swarm", "Swarm", ColumnKind::Active),
                verify,
                col_def("done", "Done", ColumnKind::Done),
            ],
        };
        let machine_cfg = MachineConfig {
            machine_id: "nhons-macbook-pro".into(),
            hc_name: "nhons-macbook-pro".into(),
            max_swarms: 4,
            ..Default::default()
        };
        let cards = vec![
            Card {
                id: "FD-1".into(),
                title: "Unstarted active task 1".into(),
                col: "swarm".into(),
                scopes: vec!["apps/admin-shadcn".into()],
                ..Card::default()
            },
            Card {
                id: "FD-2".into(),
                title: "Unstarted verify review task".into(),
                col: "verify".into(),
                last_writer_model: Some("Antigravity".into()),
                scopes: vec!["apps/admin-shadcn".into()],
                ..Card::default()
            },
            Card {
                id: "FD-3".into(),
                title: "Queued task 3".into(),
                col: "ready".into(),
                scopes: vec!["apps/admin-shadcn".into()],
                ..Card::default()
            },
            Card {
                id: "FD-4".into(),
                title: "Queued task 4".into(),
                col: "ready".into(),
                scopes: vec!["apps/api".into()],
                ..Card::default()
            },
            Card {
                id: "FD-5".into(),
                title: "Queued task 5 capped by workers".into(),
                col: "ready".into(),
                scopes: vec!["apps/web".into()],
                ..Card::default()
            },
        ];

        let plan = plan_workspace_tick(&manifest, &board, &cards, &[], &machine_cfg, 10_000, None);
        assert_eq!(plan.running_count, 0);
        assert_eq!(plan.dispatches.len(), 4);
        assert!(
            plan.dispatches
                .iter()
                .any(|d| d.card_id == "FD-1" && d.target_col == "swarm" && d.tool == "agy")
        );
        assert!(plan.dispatches.iter().any(|d| {
            d.card_id == "FD-2" && d.target_col == "verify" && d.is_review && d.tool == "claude"
        }));
        assert!(
            plan.skipped
                .iter()
                .any(|s| s.card_id == "FD-5" && s.reason.contains("max_swarms"))
        );

        let root = temp_dir("machine-filter");
        let ws_dir = root.join("shop");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .save_machine(MachineConfig {
                machine_id: "mac-local".into(),
                hc_name: "mac-local".into(),
                max_swarms: 4,
                ..Default::default()
            })
            .unwrap();
        store
            .init_and_register(&ws_dir, "shared-trunk", Some("Shop"), Some("Personal"))
            .unwrap();
        store
            .patch_project(
                "shop",
                ProjectPatch {
                    autopilot: Some(true),
                    autopilot_machine: Some(Some("nhons-macbook-pro".into())),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();
        store
            .create_card(
                "shop",
                Some("FD-1"),
                "Remote target task",
                None,
                vec![],
                None,
            )
            .unwrap();

        let mock = MockExecutor::new();
        let skipped_all = store.autopilot_tick(None, false, &mock).unwrap();
        assert!(skipped_all.is_empty());
        assert!(mock.calls.lock().unwrap().is_empty());
        let skipped_single = store.autopilot_tick(Some("shop"), false, &mock).unwrap();
        assert_eq!(skipped_single.len(), 1);
        assert!(skipped_single[0].dispatches.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
